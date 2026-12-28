//! 节点作用域：`(graph, node, attempt)` 凭据与节点 MCP 端点。
//!
//! 每次节点尝试都会起一个只属于本次尝试的 Streamable HTTP MCP 端点（路径固定
//! `/mcp`），只注册 `submit` / `fail` / `cancel` 三个工具，不接受 graph、node 或
//! attempt 参数：服务端从连接上的 token 解析出作用域，并用
//! `Actor::node(agent, role, node)` 写图。因此子代理或模型无法通过改参数把
//! 结果写到父节点、别的节点、别的尝试或别的图。
//!
//! 传输与隔离按平台分：
//!
//! - Unix：端点在 `node_socket_dir/<token>.sock` 的 Unix 域套接字上，路径即凭据
//!   （socket 与目录权限默认 0660/0700，可配置）。跨 UID 时目录用 `2710`
//!   （setgid，继承共享组）：组内进程（如 iris-infer）可以按已知的具体路径
//!   穿过并连接，但不能列目录枚举 attempt token。
//! - 非 Unix（Windows）：没有 UDS，端点绑 `127.0.0.1:0` 回环 TCP，用一次尝试
//!   专用的随机 Bearer token 做隔离；端点描述带 `url` 与 `authorization`，
//!   不带 `socket`。
//!
//! 端点生命周期跟尝试绑定：尝试结束或图关闭时撤销 token、关闭监听器并删掉
//! socket 文件；旧 token 再调工具会返回 `attempt_invalid`。此外节点持久状态
//! 记录当前 attempt，节点作用域写入携带 `expected_attempt`，在图会话串行
//! 提交时原子校验；旧尝试即使已经在飞、在撤销后才恢复也会被拒绝。

use std::collections::HashMap;
use std::future::Future;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

use rmcp::handler::server::router::tool::ToolRouter;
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
#[cfg(not(unix))]
use crate::config::EndpointToken;
use crate::graph::{Actor, AttemptBinder, AttemptGrant, AttemptScope, Role, WriteOp};
use crate::util::attempt_token;
#[cfg(unix)]
use core::daemon::{SocketOptions, apply_socket_permissions};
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
    /// 本尝试的 socket 文件路径；非 Unix 没有套接字文件，留空。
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
    #[cfg(unix)]
    let _ = std::fs::remove_file(&attempt.socket);
}

/// 同一进程内的目录创建互斥：多个节点并行启动时不会互相看到半初始化的目录。
#[cfg(unix)]
static SOCKET_DIR_LOCK: Mutex<()> = Mutex::new(());

/// 已存在目录的权限/属组重读次数：容忍另一个进程刚 mkdir 还没 fchmod 的瞬间窗口。
#[cfg(unix)]
const DIR_CHECK_ATTEMPTS: usize = 5;
#[cfg(unix)]
const DIR_CHECK_INTERVAL: Duration = Duration::from_millis(10);

/// 确保节点套接字目录可用（仅 Unix；非 Unix 的节点端点走回环 TCP，不落文件）。
///
/// 只在本次真正新建目录时才设权限与属组，而且作用在已打开的目录 FD 上
/// （`fchmod`/`fchown`）；目录已存在则只校验权限与属组，不符就报错，
/// 不去改可能是别的服务共享的目录。
#[cfg(unix)]
#[allow(clippy::useless_conversion)] // macOS 与 Linux 的 raw mode 类型位宽不同
fn ensure_socket_dir(dir: &Path, mode: u32, group: Option<u32>) -> Result<(), String> {
    let _guard = SOCKET_DIR_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let created = create_dir_if_needed(dir)?;
    let mut last = (0u32, 0u32);
    for attempt in 0..DIR_CHECK_ATTEMPTS {
        let file =
            std::fs::File::open(dir).map_err(|error| format!("打开节点套接字目录失败：{error}"))?;
        let meta = file
            .metadata()
            .map_err(|error| format!("读取节点套接字目录属性失败：{error}"))?;
        if !meta.is_dir() {
            return Err(format!("节点套接字路径 {} 不是目录", dir.display()));
        }
        if created {
            rustix::fs::fchown(&file, None, group.map(rustix::process::Gid::from_raw))
                .map_err(|error| format!("设置节点套接字目录属组失败：{error}"))?;
            rustix::fs::fchmod(
                &file,
                rustix::fs::Mode::from_raw_mode(mode.try_into().unwrap()),
            )
            .map_err(|error| format!("设置节点套接字目录权限失败：{error}"))?;
            return Ok(());
        }
        let actual_mode = meta.permissions().mode() & 0o7777;
        let actual_gid = meta.gid();
        last = (actual_mode, actual_gid);
        if actual_mode == mode && group.is_none_or(|gid| actual_gid == gid) {
            return Ok(());
        }
        if attempt + 1 < DIR_CHECK_ATTEMPTS {
            std::thread::sleep(DIR_CHECK_INTERVAL);
        }
    }
    let (actual_mode, actual_gid) = last;
    let expected_group = group.map_or_else(|| "继承父目录".to_string(), |gid| gid.to_string());
    Err(format!(
        "节点套接字目录 {} 已存在且权限 {actual_mode:04o}、属组 {actual_gid} 与期望 {mode:04o}、{expected_group} 不符；拒绝修改已有目录",
        dir.display()
    ))
}

/// 创建节点套接字目录（连同父目录）；返回是否由本次调用新建了这一层。
#[cfg(unix)]
fn create_dir_if_needed(dir: &Path) -> Result<bool, String> {
    match std::fs::create_dir(dir) {
        Ok(()) => return Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("创建节点套接字目录失败：{error}")),
    }
    if let Some(parent) = dir.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建节点套接字目录失败：{error}"))?;
    }
    match std::fs::create_dir(dir) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(format!("创建节点套接字目录失败：{error}")),
    }
}

/// 为一张图绑定节点作用域：起每尝试的 MCP 端点并登记活动尝试。
///
/// 非 Unix 下端点走回环 TCP，不用套接字路径与权限/属组；那几个字段留着，保持
/// 构造签名跨平台一致。
pub struct NodeScoper {
    handle: GraphHandle,
    registry: Arc<AttemptRegistry>,
    #[cfg_attr(not(unix), allow(dead_code))]
    socket_dir: PathBuf,
    #[cfg_attr(not(unix), allow(dead_code))]
    socket_mode: u32,
    #[cfg_attr(not(unix), allow(dead_code))]
    socket_group: Option<u32>,
    #[cfg_attr(not(unix), allow(dead_code))]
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

    /// 登记一次已起好监听器的活动尝试，并返回写入图状态的端点凭据。
    fn register(
        &self,
        scope: &AttemptScope,
        token: String,
        socket: PathBuf,
        abort: tokio::task::AbortHandle,
        endpoint: Value,
    ) -> AttemptGrant {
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
                socket,
                abort,
            },
        );
        AttemptGrant { token, endpoint }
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
        let token = attempt_token();
        #[cfg(unix)]
        {
            ensure_socket_dir(&self.socket_dir, self.dir_mode, self.socket_group)?;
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
                if let Err(error) = super::serve_mcp(listener, handler).await {
                    eprintln!("khala：节点 MCP 监听结束：{error}");
                }
            });
            let endpoint = json!({
                "transport": "http",
                "url": "http://localhost/mcp",
                "socket": socket.display().to_string(),
                "token": token,
                "tools": [NODE_TOOL_SUBMIT, NODE_TOOL_FAIL, NODE_TOOL_CANCEL],
            });
            Ok(self.register(scope, token, socket, join.abort_handle(), endpoint))
        }
        #[cfg(not(unix))]
        {
            // 非 Unix 没有 UDS：改用回环 TCP，凭一次尝试专用的随机 Bearer token 隔离。
            let listener = std::net::TcpListener::bind("127.0.0.1:0")
                .map_err(|error| format!("绑定节点 MCP 回环端口失败：{error}"))?;
            let local_addr = listener
                .local_addr()
                .map_err(|error| format!("读节点 MCP 回环端口失败：{error}"))?;
            listener
                .set_nonblocking(true)
                .map_err(|error| format!("设置节点 MCP 监听非阻塞失败：{error}"))?;
            let listener = tokio::net::TcpListener::from_std(listener)
                .map_err(|error| format!("注册节点 MCP 回环监听失败：{error}"))?;
            let auth = Arc::new(
                EndpointToken::from_token(&token)
                    .map_err(|error| format!("生成节点 MCP 凭据失败：{error}"))?,
            );
            let handler = NodeScopedHandler::new(self.registry.clone(), token.clone());
            let join = tokio::spawn(async move {
                if let Err(error) = super::serve_mcp_tcp(listener, handler, Some(auth)).await {
                    eprintln!("khala：节点 MCP 监听结束：{error}");
                }
            });
            let endpoint = json!({
                "transport": "http",
                "url": format!("http://{local_addr}/mcp"),
                "authorization": format!("Bearer {token}"),
                "token": token,
                "tools": [NODE_TOOL_SUBMIT, NODE_TOOL_FAIL, NODE_TOOL_CANCEL],
            });
            Ok(self.register(scope, token, PathBuf::new(), join.abort_handle(), endpoint))
        }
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
    tool_router: ToolRouter<Self>,
}

impl NodeScopedHandler {
    /// 用活动尝试注册表与本次尝试 token 建处理器；路由只建一次。
    pub fn new(registry: Arc<AttemptRegistry>, token: String) -> Self {
        Self {
            registry,
            token,
            tool_router: Self::tool_router(),
        }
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

#[tool_handler(router = self.tool_router)]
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
        super::mcp::call_routed_tool(self, &self.tool_router, request, context).await
    }
}
