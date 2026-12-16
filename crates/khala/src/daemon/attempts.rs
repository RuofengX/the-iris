//! 节点作用域：`(graph, node, attempt)` 凭据与节点 MCP 端点。
//!
//! 每次节点尝试都会在 `node_socket_dir/<token>.sock` 上起一个只属于
//! 本次尝试的 MCP 端点（socket 与目录权限默认 0660/0700，可配置；路径里带
//! 随机 token）。跨 UID 时目录用 `0710`：组内进程（如 iris-infer）可以按
//! 已知的具体路径穿过并连接，但不能列目录枚举 attempt token。端点只注册
//! `submit` / `fail` / `cancel` 三个工具，不接受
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

use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, JsonObject,
    ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::args::parse_usage;
use super::error::OpError;
use super::mcp::tool_result;
use super::session::GraphHandle;
use crate::graph::{Actor, AttemptBinder, AttemptGrant, AttemptScope, Role, WriteOp};
use crate::util::attempt_token;
use core::daemon::{SocketOptions, apply_socket_permissions, serve_unix};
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
            let op = WriteOp::BeginAttempt {
                node: node_id.clone(),
                attempt,
                context_id: context_id.clone(),
            };
            handle
                .write_current(&Actor::system(), op)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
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
        std::fs::set_permissions(
            &self.socket_dir,
            std::fs::Permissions::from_mode(self.dir_mode),
        )
        .map_err(|error| format!("设置节点套接字目录权限失败：{error}"))?;
        let token = attempt_token();
        let socket = self.socket_dir.join(format!("{token}.sock"));
        let listener = std::os::unix::net::UnixListener::bind(&socket)
            .map_err(|error| format!("绑定节点 MCP 套接字失败：{error}"))?;
        let options = SocketOptions {
            mode: self.socket_mode,
            group: self.socket_group,
        };
        if let Err(error) = apply_socket_permissions(&socket, &options) {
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
            if let Err(error) = serve_unix(listener, handler, "khala 节点").await {
                eprintln!("khala：节点 MCP 监听结束：{error}");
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

/// `submit` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct NodeSubmitParams {
    /// 节点结果文本
    pub result: String,
    /// 可选的模型用量
    #[serde(default)]
    pub usage: Option<JsonObject>,
}

/// `fail` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct NodeFailParams {
    /// 失败说明
    #[serde(default)]
    pub note: Option<String>,
    /// 可选的模型用量
    #[serde(default)]
    pub usage: Option<JsonObject>,
}

/// `cancel` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct NodeCancelParams {
    /// 取消说明
    #[serde(default)]
    pub note: Option<String>,
    /// 可选的模型用量
    #[serde(default)]
    pub usage: Option<JsonObject>,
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

    fn active(&self) -> Result<ActiveAttempt, OpError> {
        self.registry
            .scope(&self.token)
            .ok_or_else(|| OpError::AttemptInvalid("凭据已失效或不是活动尝试".to_string()))
    }
}

/// 节点作用域工具定义。
pub fn node_tool_definitions() -> Vec<Tool> {
    NodeScopedHandler::tool_router().list_all()
}

async fn apply(
    active: ActiveAttempt,
    op: WriteOp,
    status: &'static str,
    cancel: bool,
) -> Result<Value, OpError> {
    let actor = Actor::node(active.agent_id.clone(), active.role, active.node_id.clone());
    let applied = active.handle.write_current(&actor, op).await?;
    if cancel {
        active.cancel.cancel();
    }
    Ok(json!({
        "node": active.node_id,
        "attempt": active.attempt,
        "status": status,
        "rev": applied.rev,
    }))
}

#[tool_router]
impl NodeScopedHandler {
    #[tool(
        name = "submit",
        description = "提交本次节点尝试的结果。凭据已绑定到当前图、节点与尝试，不需要也不能指定节点或图；只允许提交属于本次尝试的结果。result 是要写回图的最终结果文本；usage 可选，格式同 rig 的用量对象。"
    )]
    async fn submit(&self, Parameters(params): Parameters<NodeSubmitParams>) -> CallToolResult {
        let result = async {
            let active = self.active()?;
            let usage = parse_usage(params.usage.as_ref())?;
            let op = WriteOp::Submit {
                node: active.node_id.clone(),
                result: params.result,
                usage,
                expected_attempt: Some(active.attempt),
            };
            apply(active, op, "done", false).await
        }
        .await;
        tool_result(result)
    }

    #[tool(
        name = "fail",
        description = "把本次节点尝试标记为失败。凭据已绑定到当前图、节点与尝试，只能影响本次尝试自己的节点。note 写失败原因；usage 可选。"
    )]
    async fn fail(&self, Parameters(params): Parameters<NodeFailParams>) -> CallToolResult {
        let result = async {
            let active = self.active()?;
            let usage = parse_usage(params.usage.as_ref())?;
            let op = WriteOp::Fail {
                node: active.node_id.clone(),
                note: params.note.unwrap_or_default(),
                usage,
                expected_attempt: Some(active.attempt),
            };
            apply(active, op, "failed", false).await
        }
        .await;
        tool_result(result)
    }

    #[tool(
        name = "cancel",
        description = "取消本次节点尝试。凭据已绑定到当前图、节点与尝试，只能取消本次尝试自己的节点；同时请求取消远端 A2A 任务。note 写取消原因；usage 可选。"
    )]
    async fn cancel(&self, Parameters(params): Parameters<NodeCancelParams>) -> CallToolResult {
        let result = async {
            let active = self.active()?;
            let usage = parse_usage(params.usage.as_ref())?;
            let op = WriteOp::Cancel {
                node: active.node_id.clone(),
                note: params.note.unwrap_or_default(),
                usage,
                expected_attempt: Some(active.attempt),
            };
            apply(active, op, "cancelled", true).await
        }
        .await;
        tool_result(result)
    }
}

#[tool_handler(router = Self::tool_router())]
impl ServerHandler for NodeScopedHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("khala-node", env!("CARGO_PKG_VERSION")))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.to_string();
        let router = Self::tool_router();
        if !router.has_route(name.as_str()) {
            let result = tool_result(Err(OpError::UnknownTool(name)));
            return Ok(CallToolResponse::Complete(result));
        }
        let tcc = ToolCallContext::new(self, request, context);
        let response = router.call(tcc).await?;
        Ok(super::mcp::normalize_deserialize_error(response))
    }
}
