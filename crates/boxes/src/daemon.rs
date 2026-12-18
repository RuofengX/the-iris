//! boxes 守护进程与 Streamable HTTP MCP 传输层。
//!
//! ```text
//! MCP 客户端 --Streamable HTTP over Unix 套接字--> boxes serve
//! ```
//!
//! 租户在 URL 路径里区分：`/tenants/{tenant}/mcp`。每个 HTTP 请求都先按
//! [`validate_tenant`] 校验路径里的租户 id，再用连接方的 Unix peer credentials
//! （`SO_PEERCRED` 里的 uid）按 [`TenantAccess`] 判定能不能访问该租户；拒绝时分别
//! 返回 400 与 403。uid 由每条已接受的连接套接字通过 `SO_PEERCRED` 读取（axum 的
//! `ConnectInfo`），不能用 URL 或请求头伪造；每个请求都要校验，不是只在
//! `initialize` 时校验。
//!
//! 租户默认只允许守护进程自身的 uid 访问（即每用户只能用自己的租户），跨 UID
//! 接入要把对端 uid 写进配置的 `[tenants.<id>] uids = [...]`。套接字权限固定
//! 0660（只可用 `socket_dir` 换目录），便于同组服务（如系统服务 infer）访问；
//! 但套接字可读写不等于能访问任意租户。
//!
//! 每个租户一套 `StreamableHttpService` 与 `LocalSessionManager`：会话 id 只在
//! 所属租户内有效，不能拿 A 租户的会话访问 B 租户。路由、HTTP 与协议全部复用
//! 上游 `rmcp` 与 `axum`；这里只补 `SO_PEERCRED` 取值与租户授权。租户空闲回收后
//! 重新建立的路由会丢弃旧会话表。
//!
//! Streamable HTTP 的请求体上限由本模块显式写死在 [`MAX_REQUEST_BODY_BYTES`]，
//! 不依赖 `rmcp` 默认常量的漂移；超限返回 413。

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get};
use core::config::EndpointToken;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::{TcpListener, UnixListener};

pub use core::daemon::{SocketOptions, bind_unix_with};

use crate::mcp::Handler;
use crate::service::Service;
use crate::tenant::{TenantAccess, validate_tenant};
use crate::upstream::UpstreamHandler;

/// 连接方进程的 Unix 用户 id（来自 `SO_PEERCRED`）。
///
/// 读取失败时为 `None`，授权一律拒绝；uid 绝不从 URL 或请求头取。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerUid(pub Option<u32>);

impl Connected<axum::serve::IncomingStream<'_, UnixListener>> for PeerUid {
    fn connect_info(stream: axum::serve::IncomingStream<'_, UnixListener>) -> Self {
        Self(stream.io().peer_cred().ok().map(|cred| cred.uid()))
    }
}

/// 单个 Streamable HTTP POST 请求体的内存上限。
///
/// 显式写死在这里，不跟 `rmcp` 的默认常量漂移；这是保护共享守护进程的
/// 固定内存上界，不是推理类限制（工具参数与大文件内容走分页/文件接口）。
pub const MAX_REQUEST_BODY_BYTES: usize = 4 * 1024 * 1024;

/// 本次监听使用的 Streamable HTTP 服务配置：显式固定请求体上限与 Host 白名单。
fn server_config() -> StreamableHttpServerConfig {
    StreamableHttpServerConfig::default()
        .with_max_request_body_bytes(MAX_REQUEST_BODY_BYTES)
        .with_allowed_hosts(["localhost", "127.0.0.1", "::1"])
}

/// 守护进程的处理器来源：本地容器引擎，或转发上游 boxes MCP。
///
/// 上游模式不建 `Service`（不连容器引擎、不做对账与回收），只服务
/// 配置里的那个租户，把工具调用转给上游 boxes。
pub enum DaemonBackend {
    /// 本地容器引擎（Podman / Docker / SSH）。
    Local(Arc<Service>),
    /// 转发给上游 boxes MCP；只服务 `tenant` 这一个租户。
    Upstream {
        /// 已握手的上游连接。
        server: Arc<core::McpServer>,
        /// 上游端点 URL（写进服务端 instructions）。
        url: String,
        /// 上游端点上的租户 id。
        tenant: String,
    },
}

impl DaemonBackend {
    /// 本地容器后端的守护后端。
    pub fn local(service: Arc<Service>) -> Arc<Self> {
        Arc::new(Self::Local(service))
    }

    /// 转发上游的守护后端。
    pub fn upstream(
        server: Arc<core::McpServer>,
        url: impl Into<String>,
        tenant: impl Into<String>,
    ) -> Arc<Self> {
        Arc::new(Self::Upstream {
            server,
            url: url.into(),
            tenant: tenant.into(),
        })
    }

    /// 上游模式下的固定租户（本地模式为 `None`）。
    pub fn upstream_tenant(&self) -> Option<&str> {
        match self {
            Self::Local(_) => None,
            Self::Upstream { tenant, .. } => Some(tenant),
        }
    }
}

type TenantMcpService = StreamableHttpService<Handler, LocalSessionManager>;

struct AppState {
    backend: Arc<DaemonBackend>,
    access: Arc<TenantAccess>,
    /// 每个租户一套 MCP 服务与会话表；第一次访问时创建，租户被空闲回收时移除。
    routes: Arc<Mutex<HashMap<String, TenantMcpService>>>,
}

impl AppState {
    fn new(backend: Arc<DaemonBackend>, access: Arc<TenantAccess>) -> Self {
        let routes: Arc<Mutex<HashMap<String, TenantMcpService>>> =
            Arc::new(Mutex::new(HashMap::new()));
        // 用 Weak 避免「Service -> 回调 -> 路由表 -> MCP 服务闭包 -> Service」的
        // Arc 环；守护进程存活时 AppState 持着路由表，回调总能 upgrade 成功。
        let hook_routes = Arc::downgrade(&routes);
        // 租户被空闲回收后移除对应路由：旧会话表随服务一起丢弃，下次请求重新
        // 创建空会话表，路由表也不再随曾访问过的租户无限增长。
        //
        // 并发安全：`handle_mcp` 在调用 `service.handle(request)` 前已经从锁里
        // 克隆出 `TenantMcpService`（内部是 Arc），所以正在处理的请求继续归属
        // 旧实例直到结束，不会被打断；移除只是让之后的新请求重建路由。回调不
        // 跨 await 持锁，也不影响正在服务请求的实例。
        if let DaemonBackend::Local(service) = &*backend {
            service.on_tenant_reaped(move |tenant| {
                let Some(routes) = hook_routes.upgrade() else {
                    return;
                };
                let mut routes = routes.lock().unwrap_or_else(|error| error.into_inner());
                routes.remove(tenant);
            });
        }
        Self {
            backend,
            access,
            routes,
        }
    }

    fn mcp_service(&self, tenant: &str) -> Result<TenantMcpService, String> {
        let mut routes = self
            .routes
            .lock()
            .map_err(|_| "租户路由表锁中毒".to_string())?;
        if let Some(service) = routes.get(tenant) {
            return Ok(service.clone());
        }
        let backend = Arc::clone(&self.backend);
        let bound_tenant = tenant.to_string();
        let mcp = StreamableHttpService::new(
            move || -> Result<Handler, io::Error> {
                match &*backend {
                    DaemonBackend::Local(service) => {
                        let handler = crate::mcp::BoxesHandler::new(
                            Arc::clone(service),
                            bound_tenant.clone(),
                        )
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
                        Ok(Handler::Local(handler))
                    }
                    DaemonBackend::Upstream { server, url, .. } => Ok(Handler::Upstream(Arc::new(
                        UpstreamHandler::new(Arc::clone(server), url.clone()),
                    ))),
                }
            },
            Arc::new(LocalSessionManager::default()),
            server_config(),
        );
        routes.insert(tenant.to_string(), mcp.clone());
        Ok(mcp)
    }
}

/// 建好 `/tenants/{tenant}/mcp` 路由的 axum 应用。
pub fn router(backend: Arc<DaemonBackend>, access: Arc<TenantAccess>) -> Router {
    let state = Arc::new(AppState::new(backend, access));
    Router::new()
        .route("/tenants/{tenant}/mcp", any(handle_mcp))
        .with_state(state)
}

/// 对外 HTTP（loopback TCP）端点允许的租户范围。
///
/// `allow_all` 为真时任意合法租户都可访问（多沙箱管理，仍由 Bearer 凭据保护）；
/// 否则只允许 `tenants` 列出的租户。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpTenants {
    /// 允许访问的租户 id。
    pub tenants: Vec<String>,
    /// 是否允许任意合法租户。
    pub allow_all: bool,
}

impl HttpTenants {
    /// 构造租户范围。
    pub fn new(tenants: impl IntoIterator<Item = impl Into<String>>, allow_all: bool) -> Self {
        Self {
            tenants: tenants.into_iter().map(Into::into).collect(),
            allow_all,
        }
    }

    /// 从配置取对外 HTTP 允许的租户范围。
    pub fn from_config(config: &crate::config::Config) -> Self {
        Self {
            tenants: config.http_tenants(),
            allow_all: config.http.allow_all_tenants,
        }
    }

    /// 是否允许访问指定租户。
    pub fn allows(&self, tenant: &str) -> bool {
        self.allow_all || self.tenants.iter().any(|item| item == tenant)
    }
}

/// 对外 HTTP 端点的 Bearer 凭据：凭据文件，或宿主进程内直传的内存凭据。
///
/// `core` 的 [`EndpointToken`] 只能从 0600/0400 普通文件加载，内部字节不公开，
/// 而嵌入模式（宿主进程内跑 boxes）由宿主在内存里给凭据、不落盘。这里只补一层
/// 来源区分：文件路径直接转调 `EndpointToken::matches_authorization`，内存路径
/// 用 `core` 公开的 [`core::config::bearer_matches`]（同一套 `Bearer <token>`
/// 解析与常量时间比较），构造时的校验规则（非空、无空白与控制字符）与凭据文件
/// 一致。`Debug` 不打印凭据内容。
#[derive(Clone)]
pub enum HttpToken {
    /// 从凭据文件加载的凭据（`IRIS_BOXES__HTTP__TOKEN_FILE`）。
    File(Arc<EndpointToken>),
    /// 内存凭据（嵌入模式）。
    Memory(Arc<str>),
}

impl HttpToken {
    /// 用已经加载好的凭据文件 token 构造。
    pub fn file(token: Arc<EndpointToken>) -> Self {
        Self::File(token)
    }

    /// 用内存字符串构造；规则与凭据文件一致：非空、不含空白或控制字符。
    pub fn memory(token: impl Into<String>) -> Result<Self, String> {
        let token: String = token.into();
        if token.is_empty() {
            return Err("Bearer 凭据不能为空".to_string());
        }
        if token
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(
                "Bearer 凭据含空白或控制字符，不能作为 Authorization Bearer token".to_string(),
            );
        }
        Ok(Self::Memory(token.into()))
    }

    /// `Authorization` 头的值是否携带与配置凭据一致的 Bearer token。
    pub fn matches_authorization(&self, header: Option<&str>) -> bool {
        match self {
            Self::File(token) => token.matches_authorization(header),
            Self::Memory(token) => core::config::bearer_matches(header, token.as_bytes()),
        }
    }
}

impl From<Arc<EndpointToken>> for HttpToken {
    fn from(token: Arc<EndpointToken>) -> Self {
        Self::File(token)
    }
}

impl std::fmt::Debug for HttpToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HttpToken(***)")
    }
}

/// 对外 HTTP（loopback TCP）端点的状态：允许的租户范围与租户服务路由表。
struct HttpState {
    state: Arc<AppState>,
    tenants: HttpTenants,
}

/// 新建沙箱请求体。
#[derive(Debug, serde::Deserialize)]
struct CreateSandboxRequest {
    tenant: String,
}

/// 建好对外 HTTP 路由：租户 MCP 与沙箱管理接口，每个请求都要求 Bearer 凭据。
///
/// `token` 可以是 `Arc<EndpointToken>`（凭据文件），也可以是 [`HttpToken::memory`]
/// 造的内存凭据。
pub fn http_router(
    backend: Arc<DaemonBackend>,
    tenants: HttpTenants,
    token: impl Into<HttpToken>,
) -> Router {
    let token: HttpToken = token.into();
    // 对外 HTTP 不做 uid 校验；租户边界由「允许的租户列表/ALLOW_ALL_TENANTS + Bearer 凭据」保证。
    let access = Arc::new(TenantAccess::new(
        crate::config::current_uid_gid().0,
        &HashMap::new(),
    ));
    let state = Arc::new(HttpState {
        state: Arc::new(AppState::new(backend, access)),
        tenants,
    });
    Router::new()
        .route("/tenants/{tenant}/mcp", any(handle_http_mcp))
        .route(
            "/sandboxes",
            get(list_http_sandboxes).post(create_http_sandbox),
        )
        .route("/sandboxes/{tenant}", delete(delete_http_sandbox))
        .with_state(state)
        .layer(middleware::from_fn_with_state(token, guard_http_token))
}

/// 对外 HTTP 端点鉴权中间件：缺凭据或凭据不对返回 401，不进入 MCP 会话。
async fn guard_http_token(
    State(token): State<HttpToken>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let authorized = token.matches_authorization(
        request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
    );
    if !authorized {
        let mut response = (
            StatusCode::UNAUTHORIZED,
            "对外 HTTP 端点需要 Authorization: Bearer <凭据>",
        )
            .into_response();
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return response;
    }
    next.run(request).await
}

async fn handle_http_mcp(
    State(state): State<Arc<HttpState>>,
    Path(tenant): Path<String>,
    request: Request<Body>,
) -> Response {
    if let Err(message) = validate_tenant(&tenant) {
        return (StatusCode::BAD_REQUEST, message).into_response();
    }
    if !state.tenants.allows(&tenant) {
        return (
            StatusCode::FORBIDDEN,
            format!("无权访问：对外 HTTP 端点不允许租户 {tenant}"),
        )
            .into_response();
    }
    if let Some(upstream) = state.state.backend.upstream_tenant()
        && tenant != upstream
    {
        return (
            StatusCode::FORBIDDEN,
            format!("无权访问：上游转发模式只服务租户 {upstream}"),
        )
            .into_response();
    }
    let service = match state.state.mcp_service(&tenant) {
        Ok(service) => service,
        Err(message) => return (StatusCode::INTERNAL_SERVER_ERROR, message).into_response(),
    };
    service.handle(request).await.map(Body::new)
}

/// 沙箱管理：列出允许范围内的沙箱。
async fn list_http_sandboxes(State(state): State<Arc<HttpState>>) -> Response {
    let DaemonBackend::Local(service) = &*state.state.backend else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            "上游转发模式不提供沙箱管理：请在真正的 boxes 服务上管理",
        )
            .into_response();
    };
    match service.list_sandboxes().await {
        Ok(sandboxes) => Json(
            sandboxes
                .into_iter()
                .filter(|sandbox| state.tenants.allows(&sandbox.tenant))
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
    }
}

/// 沙箱管理：新建沙箱（工作目录 + 容器）。
async fn create_http_sandbox(
    State(state): State<Arc<HttpState>>,
    Json(request): Json<CreateSandboxRequest>,
) -> Response {
    let tenant = request.tenant;
    if let Err(message) = validate_tenant(&tenant) {
        return (StatusCode::BAD_REQUEST, message).into_response();
    }
    if !state.tenants.allows(&tenant) {
        return (
            StatusCode::FORBIDDEN,
            format!("无权访问：对外 HTTP 端点不允许租户 {tenant}"),
        )
            .into_response();
    }
    let DaemonBackend::Local(service) = &*state.state.backend else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            "上游转发模式不提供沙箱管理：请在真正的 boxes 服务上管理",
        )
            .into_response();
    };
    match service.create_sandbox(&tenant).await {
        Ok(info) => Json(info).into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, error).into_response(),
    }
}

/// 沙箱管理：删除沙箱（容器 + 工作目录）。
async fn delete_http_sandbox(
    State(state): State<Arc<HttpState>>,
    Path(tenant): Path<String>,
) -> Response {
    if let Err(message) = validate_tenant(&tenant) {
        return (StatusCode::BAD_REQUEST, message).into_response();
    }
    if !state.tenants.allows(&tenant) {
        return (
            StatusCode::FORBIDDEN,
            format!("无权访问：对外 HTTP 端点不允许租户 {tenant}"),
        )
            .into_response();
    }
    let DaemonBackend::Local(service) = &*state.state.backend else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            "上游转发模式不提供沙箱管理：请在真正的 boxes 服务上管理",
        )
            .into_response();
    };
    match service.delete_sandbox(&tenant).await {
        Ok(()) => Json(serde_json::json!({ "tenant": tenant, "deleted": true })).into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, error).into_response(),
    }
}

/// 在 TCP 监听上提供按租户隔离的 Streamable HTTP MCP 服务与沙箱管理接口。
///
/// 仅供 Windows 桌面端经 WSL2 本机端口转发访问；每个请求都要求 Bearer 凭据，
/// URL 里的租户必须在 `tenants` 允许范围内（或 `allow_all`）。
pub async fn serve_tcp(
    listener: TcpListener,
    backend: Arc<DaemonBackend>,
    tenants: HttpTenants,
    token: impl Into<HttpToken>,
) -> std::io::Result<()> {
    axum::serve(
        listener,
        http_router(backend, tenants, token).into_make_service(),
    )
    .await
}

/// 起一个后台空闲回收任务：每拍 `interval` 调一次 `service.reap_idle(now)`。
///
/// `boxes serve` 与嵌入模式共用这一段；调用方负责在退出时 `abort()`。
pub fn spawn_reaper(
    service: Arc<Service>,
    interval: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // 第一次 tick 立刻返回，先跳过，避免启动瞬间就扫一遍。
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let removed = service.reap_idle(std::time::Instant::now()).await;
            if !removed.is_empty() {
                eprintln!("boxes：空闲回收租户容器: {}", removed.join(", "));
            }
        }
    })
}

async fn handle_mcp(
    State(state): State<Arc<AppState>>,
    Path(tenant): Path<String>,
    ConnectInfo(peer): ConnectInfo<PeerUid>,
    request: Request<Body>,
) -> Response {
    if let Err(message) = validate_tenant(&tenant) {
        return (StatusCode::BAD_REQUEST, message).into_response();
    }
    if !peer.0.is_some_and(|uid| state.access.allows(&tenant, uid)) {
        let uid = peer
            .0
            .map(|uid| uid.to_string())
            .unwrap_or_else(|| "未知".to_string());
        return (
            StatusCode::FORBIDDEN,
            format!("无权访问：uid {uid} 无权访问租户 {tenant}"),
        )
            .into_response();
    }
    if let Some(upstream) = state.backend.upstream_tenant()
        && tenant != upstream
    {
        return (
            StatusCode::FORBIDDEN,
            format!("无权访问：上游转发模式只服务租户 {upstream}"),
        )
            .into_response();
    }
    let service = match state.mcp_service(&tenant) {
        Ok(service) => service,
        Err(message) => return (StatusCode::INTERNAL_SERVER_ERROR, message).into_response(),
    };
    service.handle(request).await.map(Body::new)
}

/// 在 Unix 监听套接字上提供 Streamable HTTP MCP 服务，直到监听出错。
pub async fn serve_unix(
    listener: UnixListener,
    backend: Arc<DaemonBackend>,
    access: Arc<TenantAccess>,
) -> Result<(), core::DaemonError> {
    let app = router(backend, access);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<PeerUid>(),
    )
    .await
    .map_err(core::DaemonError::Io)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use serde_json::json;

    use super::*;
    use crate::backend::mock::{MockBackend, MockPlan};
    use crate::config::{TenantConfig, current_uid_gid};
    use crate::test_util::{TempDir, TestEnv, call_tool, connect_mcp, test_config, tool_names};

    /// 当前测试进程的 uid。
    fn my_uid() -> u32 {
        current_uid_gid().0
    }

    fn http_client(socket: &Path) -> reqwest::Client {
        reqwest::Client::builder()
            .unix_socket(socket)
            .build()
            .expect("构造 UDS HTTP 客户端失败")
    }

    fn request_url(tenant: &str) -> String {
        format!("http://localhost/tenants/{tenant}/mcp")
    }

    /// 发一个最小 POST 请求，返回状态码（不要求是合法 MCP 会话）。
    async fn post_status(socket: &Path, path: &str, session: Option<&str>) -> u16 {
        let mut request = http_client(socket)
            .post(format!("http://localhost{path}"))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        request
            .send()
            .await
            .expect("HTTP 请求失败")
            .status()
            .as_u16()
    }

    #[tokio::test]
    async fn 套接字默认权限_清理遗留套接字_不覆盖普通文件() {
        let dir = TempDir::new("daemon-perm");
        let socket = dir.0.join("boxes.sock");
        let options = SocketOptions::default();
        let listener = bind_unix_with(&socket, options).await.unwrap();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);

        // 活着的监听不能同时绑两次。
        let error = bind_unix_with(&socket, options).await.unwrap_err();
        assert!(matches!(error, core::DaemonError::AlreadyRunning { .. }));
        drop(listener);

        // 遗留套接字文件会被清理后重新绑定。
        assert!(socket.exists());
        let listener = bind_unix_with(&socket, options).await.unwrap();
        drop(listener);

        // 普通文件不删。
        let file = dir.0.join("not-a-socket");
        std::fs::write(&file, "keep").unwrap();
        let error = bind_unix_with(&file, options).await.unwrap_err();
        assert!(matches!(error, core::DaemonError::NotASocket { .. }));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    }

    #[tokio::test]
    async fn unix_套接字上按租户路径提供_http_mcp() {
        let env = TestEnv::new("daemon-http").await;
        env.backend.add_plan("echo", MockPlan::stdout("ok\n", 0));

        let alice = connect_mcp(&env.socket, "alice").await;
        let names = tool_names(&alice).await;
        assert_eq!(
            names,
            vec![
                "fs_edit",
                "fs_list",
                "fs_mkdir",
                "fs_read",
                "fs_remove",
                "fs_stat",
                "fs_write",
                "shell",
            ]
        );

        let result = call_tool(
            &alice,
            "fs_write",
            json!({"path": "note.txt", "content": "hello"}),
        )
        .await;
        assert!(result.is_ok(), "实际: {result:?}");
        let result = call_tool(
            &alice,
            "shell",
            json!({"action": "run", "command": "echo", "mode": "foreground"}),
        )
        .await
        .expect("shell 应成功");
        assert!(result.contains("ok"), "实际: {result}");
        assert_eq!(env.backend.container_names(), vec!["boxes-alice"]);

        // 另一个租户路径绑定 bob，看不到 alice 的文件。
        let bob = connect_mcp(&env.socket, "bob").await;
        let result = call_tool(&bob, "fs_read", json!({"path": "note.txt"})).await;
        let error = result.expect_err("bob 不应读到 alice 的文件");
        assert!(error.contains("路径不存在"), "实际: {error}");
        assert_eq!(
            env.backend.container_names(),
            vec!["boxes-alice", "boxes-bob"]
        );
    }

    #[tokio::test]
    async fn 超大请求体被拒绝() {
        let env = TestEnv::new("daemon-body-limit").await;
        let oversized = vec![b'x'; MAX_REQUEST_BODY_BYTES + 1];
        let response = http_client(&env.socket)
            .post(request_url("alice"))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body(oversized)
            .send()
            .await
            .expect("HTTP 请求失败");
        assert_eq!(response.status().as_u16(), 413, "超限请求体应返回 413");
    }

    #[tokio::test]
    async fn 非法租户路径被拒绝() {
        let env = TestEnv::new("daemon-tenant").await;
        for path in [
            "/tenants/-bad/mcp",
            "/tenants/bad%20tenant/mcp",
            "/tenants/bad%2Ftenant/mcp",
        ] {
            let status = post_status(&env.socket, path, None).await;
            assert!(
                status == 400 || status == 404,
                "非法租户路径 {path} 应被拒绝，实际状态 {status}"
            );
        }

        // 过长租户 id 同样在路由层被拒绝。
        let long_tenant = "a".repeat(crate::tenant::MAX_TENANT_LEN + 1);
        let status = post_status(&env.socket, &format!("/tenants/{long_tenant}/mcp"), None).await;
        assert_eq!(status, 400, "过长租户路径应返回 400");
    }

    #[tokio::test]
    async fn 空闲回收后移除租户路由并可重新建立() {
        use std::collections::HashMap;
        use std::time::{Duration, Instant};

        let dir = TempDir::new("daemon-route-reap");
        let backend = Arc::new(MockBackend::new());
        let service = Arc::new(Service::new(test_config(&dir), backend.clone()).unwrap());
        let access = Arc::new(TenantAccess::new(my_uid(), &HashMap::new()));
        let app = AppState::new(DaemonBackend::local(Arc::clone(&service)), access);

        let tenant_state = service.ensure_ready("alice").await.unwrap();
        let _route = app.mcp_service("alice").unwrap();
        assert!(
            app.routes.lock().unwrap().contains_key("alice"),
            "首次访问应建立路由"
        );

        // 让租户空闲超过 TTL 后回收（mock 后端）。
        tenant_state.touch_at(Instant::now() - Duration::from_secs(3600));
        let removed = service.reap_idle(Instant::now()).await;
        assert_eq!(removed, vec!["alice".to_string()]);
        assert!(
            !app.routes.lock().unwrap().contains_key("alice"),
            "空闲回收后应移除对应路由"
        );

        // 之后同一租户的请求能重新建立路由与容器（新会话表）。
        let _new_route = app.mcp_service("alice").unwrap();
        assert!(app.routes.lock().unwrap().contains_key("alice"));
        assert!(backend.container_names().is_empty());
        let restored = service.ensure_ready("alice").await.unwrap();
        assert_eq!(restored.container_name(), "boxes-alice");
        assert_eq!(backend.creates(), 2);
    }

    #[tokio::test]
    async fn 不在允许列表里的租户每个请求都被拒绝() {
        let env = TestEnv::with_config("daemon-forbidden", |config| {
            // alice 只授权给另一个 uid，当前进程（连接方）不该能访问。
            config.tenants.insert(
                "alice".to_string(),
                TenantConfig {
                    uids: vec![my_uid().wrapping_add(1)],
                },
            );
        })
        .await;

        // 不只是 initialize：普通 tools/list 请求（含伪造会话 id）也先被拒。
        assert_eq!(
            post_status(&env.socket, "/tenants/alice/mcp", None).await,
            403
        );
        assert_eq!(
            post_status(&env.socket, "/tenants/alice/mcp", Some("forged-session")).await,
            403
        );
        // 完整握手同样失败。
        let error = core::McpServer::connect(core::McpConfig {
            name: "denied".to_string(),
            url: Some(request_url("alice")),
            socket: Some(env.socket.to_string_lossy().into_owned()),
            ..core::McpConfig::default()
        })
        .await;
        assert!(error.is_err(), "无权访问的租户不应完成握手");

        // bob 没写进允许列表，走默认规则：守护进程自身 uid 可以访问。
        let bob = connect_mcp(&env.socket, "bob").await;
        assert_eq!(tool_names(&bob).await.len(), 8);
        let result = call_tool(
            &bob,
            "fs_write",
            json!({"path": "bob.txt", "content": "hi"}),
        )
        .await;
        assert!(result.is_ok(), "实际: {result:?}");
        assert_eq!(env.backend.container_names(), vec!["boxes-bob"]);
    }

    #[tokio::test]
    async fn 允许列表里写下当前_uid_就能访问租户() {
        let env = TestEnv::with_config("daemon-allowed", |config| {
            config.tenants.insert(
                "alice".to_string(),
                TenantConfig {
                    uids: vec![my_uid()],
                },
            );
        })
        .await;

        let alice = connect_mcp(&env.socket, "alice").await;
        let result = call_tool(
            &alice,
            "fs_write",
            json!({"path": "note.txt", "content": "hello"}),
        )
        .await;
        assert!(result.is_ok(), "实际: {result:?}");
        assert_eq!(env.backend.container_names(), vec!["boxes-alice"]);
    }

    #[tokio::test]
    async fn 对外_http_端点只服务固定租户并要求_bearer_凭据() {
        let dir = TempDir::new("daemon-http-tcp");
        let token_path = dir.0.join("token");
        std::fs::write(&token_path, "box-secret\n").unwrap();
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let token = core::config::EndpointToken::load(&token_path).unwrap();

        let backend = Arc::new(MockBackend::new());
        backend.add_plan("echo", MockPlan::stdout("ok\n", 0));
        let service = Arc::new(Service::new(test_config(&dir), backend.clone()).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_tcp(
            listener,
            DaemonBackend::local(Arc::clone(&service)),
            HttpTenants::new(["alice"], false),
            Arc::new(token),
        ));
        let base = format!("http://{addr}");

        let denied = core::McpServer::connect(core::McpConfig {
            name: "boxes-tcp".to_string(),
            url: Some(format!("{base}/tenants/alice/mcp")),
            ..core::McpConfig::default()
        })
        .await;
        assert!(denied.is_err(), "没有凭据不应完成握手");

        let wrong_tenant = core::McpServer::connect(core::McpConfig {
            name: "boxes-tcp".to_string(),
            url: Some(format!("{base}/tenants/bob/mcp")),
            authorization: Some("Bearer box-secret".to_string()),
            ..core::McpConfig::default()
        })
        .await;
        assert!(wrong_tenant.is_err(), "固定租户以外的路径应被拒绝");

        let alice = core::McpServer::connect(core::McpConfig {
            name: "boxes-tcp".to_string(),
            url: Some(format!("{base}/tenants/alice/mcp")),
            authorization: Some("Bearer box-secret".to_string()),
            ..core::McpConfig::default()
        })
        .await
        .expect("带正确凭据应完成握手");
        let names: Vec<String> = alice
            .tools(false)
            .await
            .expect("列工具失败")
            .iter()
            .map(|tool| tool.name().as_str().to_string())
            .collect();
        assert!(names.iter().any(|name| name == "shell"), "实际: {names:?}");
        let result = alice
            .call_tool("fs_write", json!({"path": "note.txt", "content": "hello"}))
            .await
            .expect("fs_write 调用不应抛协议错误");
        assert_ne!(result.is_error, Some(true), "fs_write 不应失败");
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);

        alice.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn 上游转发模式把_mcp_请求转给另一个_boxes() {
        let dir = TempDir::new("daemon-upstream");
        let token_path = dir.0.join("token");
        std::fs::write(&token_path, "box-secret\n").unwrap();
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let token = core::config::EndpointToken::load(&token_path).unwrap();

        // 上游：本地模拟后端的对外 HTTP boxes（固定租户 alice）。
        let backend = Arc::new(MockBackend::new());
        backend.add_plan("echo", MockPlan::stdout("ok\n", 0));
        let service = Arc::new(Service::new(test_config(&dir), backend.clone()).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let upstream_url = format!("http://{addr}/tenants/alice/mcp");
        let primary = tokio::spawn(serve_tcp(
            listener,
            DaemonBackend::local(Arc::clone(&service)),
            HttpTenants::new(["alice"], false),
            Arc::new(token),
        ));

        let server = Arc::new(
            core::McpServer::connect(core::McpConfig {
                name: "boxes-upstream".to_string(),
                url: Some(upstream_url.clone()),
                authorization: Some("Bearer box-secret".to_string()),
                ..core::McpConfig::default()
            })
            .await
            .expect("应能连上上游 boxes"),
        );

        // 下游：转发模式只在 UDS 上服务上游的租户 alice。
        let proxy_socket = dir.0.join("proxy.sock");
        let proxy_listener = bind_unix_with(
            &proxy_socket,
            SocketOptions {
                mode: 0o660,
                group: None,
            },
        )
        .await
        .unwrap();
        let access = Arc::new(TenantAccess::new(my_uid(), &HashMap::new()));
        let proxy = tokio::spawn(serve_unix(
            proxy_listener,
            DaemonBackend::upstream(server, upstream_url, "alice"),
            access,
        ));

        let client = connect_mcp(&proxy_socket, "alice").await;
        let names = tool_names(&client).await;
        assert_eq!(
            names,
            vec![
                "fs_edit",
                "fs_list",
                "fs_mkdir",
                "fs_read",
                "fs_remove",
                "fs_stat",
                "fs_write",
                "shell",
            ]
        );
        // 工具调用真的落在上游的租户容器上。
        let result = call_tool(
            &client,
            "fs_write",
            json!({"path": "note.txt", "content": "via upstream"}),
        )
        .await
        .expect("fs_write 应转发成功");
        assert!(result.contains("bytes_written"), "实际: {result}");
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);
        let result = call_tool(&client, "fs_read", json!({"path": "note.txt"}))
            .await
            .expect("fs_read 应转发成功");
        assert!(result.contains("via upstream"), "实际: {result}");

        // 上游答案里的工具执行错误同样透传（不变成协议错误）。
        let error = call_tool(&client, "fs_read", json!({"path": "missing.txt"}))
            .await
            .expect_err("不存在的文件应由上游返回工具错误");
        assert!(error.contains("路径不存在"), "实际: {error}");

        // 转发模式只服务上游那个租户，其他租户直接 403。
        let status = post_status(&proxy_socket, "/tenants/bob/mcp", None).await;
        assert_eq!(status, 403, "转发模式应拒绝其他租户");

        client.shutdown().await;
        proxy.abort();
        primary.abort();
    }

    #[tokio::test]
    async fn 沙箱管理接口列出新建删除并支持多租户_mcp() {
        use crate::service::SandboxInfo;

        let dir = TempDir::new("daemon-sandboxes");
        let token_path = dir.0.join("token");
        std::fs::write(&token_path, "box-secret\n").unwrap();
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let token = core::config::EndpointToken::load(&token_path).unwrap();

        let backend = Arc::new(MockBackend::new());
        let service = Arc::new(Service::new(test_config(&dir), backend.clone()).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_tcp(
            listener,
            DaemonBackend::local(Arc::clone(&service)),
            HttpTenants::new(Vec::<String>::new(), true),
            Arc::new(token),
        ));
        let base = format!("http://{addr}");
        let http = reqwest::Client::new();

        // 管理接口同样要 Bearer 凭据。
        assert_eq!(
            http.get(format!("{base}/sandboxes"))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        let sandboxes: Vec<SandboxInfo> = http
            .get(format!("{base}/sandboxes"))
            .bearer_auth("box-secret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(sandboxes.is_empty(), "初始没有沙箱：{sandboxes:?}");

        // 新建两个沙箱。
        for tenant in ["alice", "bob"] {
            let response = http
                .post(format!("{base}/sandboxes"))
                .bearer_auth("box-secret")
                .json(&json!({"tenant": tenant}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let info: SandboxInfo = response.json().await.unwrap();
            assert_eq!(info.tenant, tenant);
            assert_eq!(info.container, format!("boxes-{tenant}"));
            assert!(info.running);
        }
        assert_eq!(backend.container_names(), vec!["boxes-alice", "boxes-bob"]);
        let response = http
            .post(format!("{base}/sandboxes"))
            .bearer_auth("box-secret")
            .json(&json!({"tenant": "../bad"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "非法租户名应拒绝");

        let sandboxes: Vec<SandboxInfo> = http
            .get(format!("{base}/sandboxes"))
            .bearer_auth("box-secret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            sandboxes
                .iter()
                .map(|s| s.tenant.as_str())
                .collect::<Vec<_>>(),
            vec!["alice", "bob"]
        );

        // 同一 Bearer 凭据可访问两个租户的 MCP，且两个沙箱互不可见。
        let alice = core::McpServer::connect(core::McpConfig {
            name: "boxes-tcp".to_string(),
            url: Some(format!("{base}/tenants/alice/mcp")),
            authorization: Some("Bearer box-secret".to_string()),
            ..core::McpConfig::default()
        })
        .await
        .expect("alice 应能握手");
        let bob = core::McpServer::connect(core::McpConfig {
            name: "boxes-tcp".to_string(),
            url: Some(format!("{base}/tenants/bob/mcp")),
            authorization: Some("Bearer box-secret".to_string()),
            ..core::McpConfig::default()
        })
        .await
        .expect("bob 应能握手");
        let written = call_tool(
            &alice,
            "fs_write",
            json!({"path": "only-alice.txt", "content": "alice"}),
        )
        .await;
        assert!(written.is_ok(), "alice 写文件失败：{written:?}");
        let error = call_tool(&bob, "fs_read", json!({"path": "only-alice.txt"}))
            .await
            .expect_err("bob 不应读到 alice 的文件");
        assert!(error.contains("路径不存在"), "实际: {error}");

        // 删除沙箱：容器与工作目录都清掉，列表里消失。
        let response = http
            .delete(format!("{base}/sandboxes/alice"))
            .bearer_auth("box-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(backend.removes().contains(&"boxes-alice".to_string()));
        assert!(!service.workspace_for("alice").exists());
        let sandboxes: Vec<SandboxInfo> = http
            .get(format!("{base}/sandboxes"))
            .bearer_auth("box-secret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            sandboxes
                .iter()
                .map(|s| s.tenant.as_str())
                .collect::<Vec<_>>(),
            vec!["bob"]
        );

        alice.shutdown().await;
        bob.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn 受限租户列表拒绝未授权的_mcp_与管理请求() {
        let dir = TempDir::new("daemon-http-limited");
        let token_path = dir.0.join("token");
        std::fs::write(&token_path, "box-secret\n").unwrap();
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let token = core::config::EndpointToken::load(&token_path).unwrap();
        let backend = Arc::new(MockBackend::new());
        let service = Arc::new(Service::new(test_config(&dir), backend.clone()).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_tcp(
            listener,
            DaemonBackend::local(Arc::clone(&service)),
            HttpTenants::new(["alice"], false),
            Arc::new(token),
        ));
        let base = format!("http://{addr}");
        let http = reqwest::Client::new();
        // bob 不在允许列表：MCP 握手失败、新建也被拒。
        let bob = core::McpServer::connect(core::McpConfig {
            name: "boxes-tcp".to_string(),
            url: Some(format!("{base}/tenants/bob/mcp")),
            authorization: Some("Bearer box-secret".to_string()),
            ..core::McpConfig::default()
        })
        .await;
        assert!(bob.is_err(), "未授权租户不应完成握手");
        let response = http
            .post(format!("{base}/sandboxes"))
            .bearer_auth("box-secret")
            .json(&json!({"tenant": "bob"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
        // 允许列表里的 alice 可以正常新建。
        let response = http
            .post(format!("{base}/sandboxes"))
            .bearer_auth("box-secret")
            .json(&json!({"tenant": "alice"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        server.abort();
    }
}
