//! 节点作用域：`(graph, node, attempt)` 凭据与节点 MCP 端点。
//!
//! 每次节点尝试都会在 `node_socket_dir/<token>.sock` 上起一个只属于
//! 本次尝试的 MCP 端点（socket 与目录权限默认 0660/0700，可配置；路径里带
//! 随机 token）。端点只注册 `submit` / `fail` / `cancel` 三个工具，不接受
//! graph、node 或 attempt 参数：服务端从连接上的 token 解析出作用域，并用
//! `Actor::node(agent, role, node)` 写图。因此子代理或模型无法通过改参数把
//! 结果写到父节点、别的节点、别的尝试或别的图。
//!
//! 端点生命周期跟尝试绑定：尝试结束或图关闭时撤销 token、关闭监听器并删掉
//! socket 文件；旧 token 再调工具会返回 `attempt_invalid`。此外节点持久状态
//! 记录当前 attempt，节点作用域写入携带 `expected_attempt`，在图会话串行
//! 提交时原子校验；旧尝试即使已经在飞、在撤销后才恢复也会被拒绝。

use std::collections::HashMap;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::{Map, Value, json};

use super::args::{arg_str, opt_str, parse_usage};
use super::error::OpError;
use super::serve_unix;
use super::session::GraphHandle;
use crate::graph::{Actor, AttemptBinder, AttemptGrant, AttemptScope, GraphError, Role, WriteOp};
use crate::util::attempt_token;
use core::infer::Cancel;

/// 节点作用域 MCP 工具：提交本次尝试的结果。
pub const NODE_TOOL_SUBMIT: &str = "submit";
/// 节点作用域 MCP 工具：把本次尝试标记失败。
pub const NODE_TOOL_FAIL: &str = "fail";
/// 节点作用域 MCP 工具：取消本次尝试。
pub const NODE_TOOL_CANCEL: &str = "cancel";

/// 一个活动尝试的完整作用域。
#[derive(Clone)]
pub struct ActiveAttempt {
    /// 图 id。
    pub graph_id: String,
    /// 节点 id。
    pub node_id: String,
    /// 智能体 id。
    pub agent_id: String,
    /// 角色（写图时以图内角色为准，仍会再解析）。
    pub role: Role,
    /// 尝试编号。
    pub attempt: u64,
    /// 所属图的会话句柄。
    pub handle: GraphHandle,
    /// 本次尝试的取消句柄。
    pub cancel: Cancel,
    /// 本尝试的 socket 文件路径。
    pub socket: PathBuf,
    /// 监听任务的取消句柄。
    pub abort: tokio::task::AbortHandle,
}

/// 活动尝试注册表。
#[derive(Default)]
pub struct AttemptRegistry {
    active: Mutex<HashMap<String, ActiveAttempt>>,
}

impl AttemptRegistry {
    /// 空注册表。
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, ActiveAttempt>> {
        self.active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// 登记一个活动尝试。
    pub fn insert(&self, token: String, attempt: ActiveAttempt) {
        self.lock().insert(token, attempt);
    }

    /// 按 token 查活动作用域。
    pub fn scope(&self, token: &str) -> Option<ActiveAttempt> {
        self.lock().get(token).cloned()
    }

    /// token 是否还是活动尝试。
    pub fn is_active(&self, token: &str) -> bool {
        self.lock().contains_key(token)
    }

    /// 移除一个 token 并返回它。
    pub fn finish(&self, token: &str) -> Option<ActiveAttempt> {
        self.lock().remove(token)
    }

    /// 移除一个节点上的所有活动尝试。
    pub fn finish_node(&self, graph_id: &str, node_id: &str) -> Vec<String> {
        let mut map = self.lock();
        let tokens: Vec<String> = map
            .iter()
            .filter(|(_, attempt)| attempt.graph_id == graph_id && attempt.node_id == node_id)
            .map(|(token, _)| token.clone())
            .collect();
        for token in &tokens {
            if let Some(attempt) = map.remove(token) {
                stop(attempt);
            }
        }
        tokens
    }

    /// 移除一张图上的所有活动尝试。
    pub fn finish_graph(&self, graph_id: &str) -> Vec<String> {
        let mut map = self.lock();
        let tokens: Vec<String> = map
            .iter()
            .filter(|(_, attempt)| attempt.graph_id == graph_id)
            .map(|(token, _)| token.clone())
            .collect();
        for token in &tokens {
            if let Some(attempt) = map.remove(token) {
                stop(attempt);
            }
        }
        tokens
    }

    /// 当前活动尝试数。
    pub fn len(&self) -> usize {
        self.lock().len()
    }
}

fn stop(attempt: ActiveAttempt) {
    attempt.abort.abort();
    let _ = std::fs::remove_file(&attempt.socket);
}

/// 为一张图绑定节点作用域：起每尝试的 MCP 端点并登记活动尝试。
pub struct NodeScoper {
    handle: GraphHandle,
    registry: Arc<AttemptRegistry>,
    socket_dir: PathBuf,
    socket_mode: u32,
    socket_group: Option<u32>,
    dir_mode: u32,
}

impl NodeScoper {
    /// 为 `handle` 对应的图建作用域绑定器；端点放在 `socket_dir` 下。
    pub fn new(handle: GraphHandle, registry: Arc<AttemptRegistry>, socket_dir: PathBuf) -> Self {
        Self::with_socket_options(handle, registry, socket_dir, 0o660, None, 0o700)
    }

    /// 建作用域绑定器，并指定节点套接字与目录的权限/组。
    pub fn with_socket_options(
        handle: GraphHandle,
        registry: Arc<AttemptRegistry>,
        socket_dir: PathBuf,
        socket_mode: u32,
        socket_group: Option<u32>,
        dir_mode: u32,
    ) -> Self {
        Self {
            handle,
            registry,
            socket_dir,
            socket_mode,
            socket_group,
            dir_mode,
        }
    }
}

impl AttemptBinder for NodeScoper {
    fn record_attempt(
        &self,
        graph_id: String,
        node_id: String,
        attempt: u64,
        context_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        let handle = self.handle.clone();
        Box::pin(async move {
            if graph_id != handle.id() {
                return Err(format!(
                    "作用域图 {graph_id} 与会话图 {} 不一致",
                    handle.id()
                ));
            }
            for _ in 0..16 {
                let view = handle.snapshot().await.map_err(|error| error.to_string())?;
                let rev = view.graph.rev;
                let op = WriteOp::BeginAttempt {
                    node: node_id.clone(),
                    attempt,
                    context_id: context_id.clone(),
                };
                match handle.write(&Actor::system(), rev, op).await {
                    Ok(_) => return Ok(()),
                    Err(OpError::Graph(GraphError::RevConflict { .. })) => {
                        tokio::task::yield_now().await;
                    }
                    Err(error) => return Err(error.to_string()),
                }
            }
            Err("版本冲突重试过多".to_string())
        })
    }

    fn persists_attempts(&self) -> bool {
        true
    }

    fn begin(&self, scope: &AttemptScope) -> Result<AttemptGrant, String> {
        if scope.graph_id != self.handle.id() {
            return Err(format!(
                "作用域图 {} 与会话图 {} 不一致",
                scope.graph_id,
                self.handle.id()
            ));
        }
        std::fs::create_dir_all(&self.socket_dir)
            .map_err(|error| format!("创建节点套接字目录失败：{error}"))?;
        if let Some(gid) = self.socket_group {
            std::os::unix::fs::chown(&self.socket_dir, None, Some(gid))
                .map_err(|error| format!("设置节点套接字目录组失败：{error}"))?;
        }
        std::fs::set_permissions(&self.socket_dir, std::fs::Permissions::from_mode(self.dir_mode))
            .map_err(|error| format!("设置节点套接字目录权限失败：{error}"))?;
        let token = attempt_token();
        let socket = self.socket_dir.join(format!("{token}.sock"));
        let listener = std::os::unix::net::UnixListener::bind(&socket)
            .map_err(|error| format!("绑定节点 MCP 套接字失败：{error}"))?;
        let options = super::SocketOptions {
            mode: self.socket_mode,
            group: self.socket_group,
        };
        if let Err(error) = super::apply_socket_permissions(&socket, &options) {
            let _ = std::fs::remove_file(&socket);
            return Err(format!("设置节点 MCP 套接字权限失败：{error}"));
        }
        if let Err(error) = listener.set_nonblocking(true) {
            let _ = std::fs::remove_file(&socket);
            return Err(format!("设置节点 MCP 套接字非阻塞失败：{error}"));
        }
        let listener = match tokio::net::UnixListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => {
                let _ = std::fs::remove_file(&socket);
                return Err(format!("注册节点 MCP 套接字失败：{error}"));
            }
        };
        let handler = NodeScopedHandler::new(self.registry.clone(), token.clone());
        let join = tokio::spawn(async move {
            if let Err(error) = serve_unix(listener, handler).await {
                eprintln!("khala：节点 MCP 连接结束：{error}");
            }
        });
        let abort = join.abort_handle();
        self.registry.insert(
            token.clone(),
            ActiveAttempt {
                graph_id: scope.graph_id.clone(),
                node_id: scope.node_id.clone(),
                agent_id: scope.agent_id.clone(),
                role: scope.role,
                attempt: scope.attempt,
                handle: self.handle.clone(),
                cancel: scope.cancel.clone(),
                socket: socket.clone(),
                abort,
            },
        );
        let endpoint = json!({
            "transport": "unix",
            "socket": socket.display().to_string(),
            "token": token,
            "tools": [NODE_TOOL_SUBMIT, NODE_TOOL_FAIL, NODE_TOOL_CANCEL],
            "command": ["khala", "node-mcp", "--socket", socket.display().to_string()],
        });
        Ok(AttemptGrant { token, endpoint })
    }

    fn finish(&self, token: &str) {
        if let Some(attempt) = self.registry.finish(token) {
            stop(attempt);
        }
    }

    fn finish_node(&self, graph_id: &str, node_id: &str) {
        self.registry.finish_node(graph_id, node_id);
    }
}

/// 节点作用域的 MCP 服务端：工具面只包含 `submit` / `fail` / `cancel`。
#[derive(Clone)]
pub struct NodeScopedHandler {
    registry: Arc<AttemptRegistry>,
    token: String,
}

impl NodeScopedHandler {
    /// 用活动尝试注册表与本次尝试 token 建处理器。
    pub fn new(registry: Arc<AttemptRegistry>, token: String) -> Self {
        Self { registry, token }
    }
}

fn schema(value: Value) -> Arc<Map<String, Value>> {
    Arc::new(value.as_object().cloned().unwrap_or_default())
}

/// 节点作用域工具定义。
pub fn node_tool_definitions() -> Vec<Tool> {
    vec![
        Tool::new(
            NODE_TOOL_SUBMIT,
            "提交本次节点尝试的结果。凭据已绑定到当前图、节点与尝试，不需要也不能指定节点或图；只允许提交属于本次尝试的结果。result 是要写回图的最终结果文本；usage 可选，格式同 rig 的用量对象。",
            schema(json!({
                "type": "object",
                "properties": {
                    "result": {"type": "string", "description": "节点结果文本"},
                    "usage": {"type": "object", "description": "可选的模型用量"}
                },
                "required": ["result"]
            })),
        ),
        Tool::new(
            NODE_TOOL_FAIL,
            "把本次节点尝试标记为失败。凭据已绑定到当前图、节点与尝试，只能影响本次尝试自己的节点。note 写失败原因；usage 可选。",
            schema(json!({
                "type": "object",
                "properties": {
                    "note": {"type": "string", "description": "失败说明"},
                    "usage": {"type": "object", "description": "可选的模型用量"}
                }
            })),
        ),
        Tool::new(
            NODE_TOOL_CANCEL,
            "取消本次节点尝试。凭据已绑定到当前图、节点与尝试，只能取消本次尝试自己的节点；同时请求取消远端 A2A 任务。note 写取消原因；usage 可选。",
            schema(json!({
                "type": "object",
                "properties": {
                    "note": {"type": "string", "description": "取消说明"},
                    "usage": {"type": "object", "description": "可选的模型用量"}
                }
            })),
        ),
    ]
}

impl ServerHandler for NodeScopedHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("khala-node", env!("CARGO_PKG_VERSION")))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(node_tool_definitions())))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        let registry = self.registry.clone();
        let token = self.token.clone();
        async move {
            let arguments = request.arguments.unwrap_or_default();
            let result =
                match call_node_tool(&registry, &token, request.name.as_ref(), &arguments).await {
                    Ok(value) => CallToolResult::success(vec![ContentBlock::text(
                        serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
                    )]),
                    Err(error) => CallToolResult::error(vec![ContentBlock::text(
                        serde_json::to_string_pretty(&error.to_json())
                            .unwrap_or_else(|_| error.to_string()),
                    )]),
                };
            Ok(CallToolResponse::Complete(result))
        }
    }
}

/// 执行节点作用域工具调用。
///
/// 目标节点与图全部来自 token 解析出的活动尝试，参数里的任何图/节点字段都
/// 不会生效。
pub async fn call_node_tool(
    registry: &AttemptRegistry,
    token: &str,
    tool: &str,
    args: &Map<String, Value>,
) -> Result<Value, OpError> {
    let active = registry
        .scope(token)
        .ok_or_else(|| OpError::AttemptInvalid("凭据已失效或不是活动尝试".to_string()))?;
    let (op, status) = match tool {
        NODE_TOOL_SUBMIT => {
            let result = arg_str(args, "result")?.to_string();
            let usage = parse_usage(args.get("usage"))?;
            (
                WriteOp::Submit {
                    node: active.node_id.clone(),
                    result,
                    usage,
                    expected_attempt: Some(active.attempt),
                },
                "done",
            )
        }
        NODE_TOOL_FAIL => {
            let note = opt_str(args, "note")?.unwrap_or("").to_string();
            let usage = parse_usage(args.get("usage"))?;
            (
                WriteOp::Fail {
                    node: active.node_id.clone(),
                    note,
                    usage,
                    expected_attempt: Some(active.attempt),
                },
                "failed",
            )
        }
        NODE_TOOL_CANCEL => {
            let note = opt_str(args, "note")?.unwrap_or("").to_string();
            let usage = parse_usage(args.get("usage"))?;
            (
                WriteOp::Cancel {
                    node: active.node_id.clone(),
                    note,
                    usage,
                    expected_attempt: Some(active.attempt),
                },
                "cancelled",
            )
        }
        other => return Err(OpError::UnknownTool(other.to_string())),
    };
    let actor = Actor::node(active.agent_id.clone(), active.role, active.node_id.clone());
    for _ in 0..16 {
        let view = active.handle.snapshot().await?;
        let rev = view.graph.rev;
        match active.handle.write(&actor, rev, op.clone()).await {
            Ok(applied) => {
                if tool == NODE_TOOL_CANCEL {
                    active.cancel.cancel();
                }
                return Ok(json!({
                    "node": active.node_id,
                    "attempt": active.attempt,
                    "status": status,
                    "rev": applied.rev,
                }));
            }
            Err(OpError::Graph(GraphError::RevConflict { .. })) => {
                tokio::task::yield_now().await;
            }
            Err(error) => return Err(error),
        }
    }
    Err(OpError::Busy("版本冲突重试过多".to_string()))
}
