//! boxes 回环 Streamable HTTP MCP 与管理路由（宿主内嵌使用，Bearer 鉴权）。
//!
//! 每个沙箱 `name` 对应 `/tenants/{name}/mcp` 上独立的 `StreamableHttpService`
//! 与 `LocalSessionManager`，会话表按沙箱隔离；`/sandboxes` 提供 profile 列表、
//! 新增（`{name, command}`）与删除（只断连接删配置，不碰目标容器与文件）。

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get};
use axum::{Json, Router};
use core::config::EndpointToken;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};

use crate::mcp::Handler;
use crate::service::Service;
use crate::tenant::validate_tenant;

/// Streamable HTTP POST 请求体上限（二进制大文件走 fs_push/fs_pull 管道，不走 MCP JSON）。
pub const MAX_REQUEST_BODY_BYTES: usize = 4 * 1024 * 1024;

fn server_config() -> StreamableHttpServerConfig {
    StreamableHttpServerConfig::default()
        .with_max_request_body_bytes(MAX_REQUEST_BODY_BYTES)
        .with_allowed_hosts(["localhost", "127.0.0.1", "::1"])
}

/// 后端来源：本地连接器服务，或转发上游 boxes MCP。
pub enum DaemonBackend {
    Local(Arc<Service>),
    Upstream {
        server: Arc<core::McpServer>,
        url: String,
        tenant: String,
    },
}

impl DaemonBackend {
    pub fn local(service: Arc<Service>) -> Arc<Self> {
        Arc::new(Self::Local(service))
    }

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

    pub fn upstream_tenant(&self) -> Option<&str> {
        match self {
            Self::Local(_) => None,
            Self::Upstream { tenant, .. } => Some(tenant),
        }
    }
}

type TenantMcpService = StreamableHttpService<Handler, LocalSessionManager>;

struct InnerState {
    backend: Arc<DaemonBackend>,
    tenants: HttpTenants,
    routes: Mutex<HashMap<String, TenantMcpService>>,
}

impl InnerState {
    fn mcp_service(&self, tenant: &str) -> Result<TenantMcpService, String> {
        let mut routes = self.routes.lock().map_err(|_| "路由表锁中毒".to_string())?;
        if let Some(s) = routes.get(tenant) {
            return Ok(s.clone());
        }
        let backend = Arc::clone(&self.backend);
        let bound = tenant.to_string();
        let mcp = StreamableHttpService::new(
            move || -> Result<Handler, io::Error> {
                match &*backend {
                    DaemonBackend::Local(service) => {
                        let h = crate::mcp::BoxesHandler::new(Arc::clone(service), bound.clone())
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                        Ok(Handler::Local(h))
                    }
                    DaemonBackend::Upstream { server, url, .. } => Ok(Handler::Upstream(Arc::new(
                        crate::upstream::UpstreamHandler::new(Arc::clone(server), url.clone()),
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpTenants {
    pub tenants: Vec<String>,
    pub allow_all: bool,
}

impl HttpTenants {
    pub fn new(tenants: impl IntoIterator<Item = impl Into<String>>, allow_all: bool) -> Self {
        Self {
            tenants: tenants.into_iter().map(Into::into).collect(),
            allow_all,
        }
    }

    pub fn allows(&self, tenant: &str) -> bool {
        self.allow_all || self.tenants.iter().any(|t| t == tenant)
    }
}

#[derive(Clone)]
pub enum HttpToken {
    File(Arc<EndpointToken>),
    Memory(Arc<str>),
}

impl HttpToken {
    pub fn file(token: Arc<EndpointToken>) -> Self {
        Self::File(token)
    }

    pub fn memory(token: impl Into<String>) -> Result<Self, String> {
        let token: String = token.into();
        if token.is_empty()
            || token
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err("Bearer 凭据必须非空且不含空白或控制字符".to_string());
        }
        Ok(Self::Memory(token.into()))
    }

    pub fn matches_authorization(&self, header: Option<&str>) -> bool {
        match self {
            Self::File(t) => t.matches_authorization(header),
            Self::Memory(t) => core::config::bearer_matches(header, t.as_bytes()),
        }
    }
}

impl From<Arc<EndpointToken>> for HttpToken {
    fn from(token: Arc<EndpointToken>) -> Self {
        Self::File(token)
    }
}

impl std::fmt::Debug for HttpToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HttpToken(***)")
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSandboxRequest {
    /// 沙箱名；兼容旧字段别名 `tenant` 作为名字，但必须提供 `command`。
    #[serde(alias = "tenant")]
    name: String,
    /// 进入目标的命令行（字符串或参数数组）。
    command: Option<crate::config::CommandSpec>,
}

/// 对外 HTTP 路由：所有请求要求 `Authorization: Bearer <token>`。
pub fn http_router(
    backend: Arc<DaemonBackend>,
    tenants: HttpTenants,
    token: impl Into<HttpToken>,
) -> Router {
    let token: HttpToken = token.into();
    let state = Arc::new(InnerState {
        backend,
        tenants,
        routes: Mutex::new(HashMap::new()),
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

async fn guard_http_token(
    State(token): State<HttpToken>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if token.matches_authorization(
        request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
    ) {
        return next.run(request).await;
    }
    let mut response = (
        StatusCode::UNAUTHORIZED,
        "需要 Authorization: Bearer <凭据>",
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

async fn handle_http_mcp(
    State(state): State<Arc<InnerState>>,
    Path(tenant): Path<String>,
    request: Request<Body>,
) -> Response {
    if let Err(m) = validate_tenant(&tenant) {
        return (StatusCode::BAD_REQUEST, m).into_response();
    }
    if !state.tenants.allows(&tenant) {
        return (StatusCode::FORBIDDEN, format!("无权访问沙箱 {tenant}")).into_response();
    }
    if let Some(up) = state.backend.upstream_tenant()
        && tenant != up
    {
        return (StatusCode::FORBIDDEN, format!("上游转发模式只服务 {up}")).into_response();
    }
    let service = match state.mcp_service(&tenant) {
        Ok(s) => s,
        Err(m) => return (StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    };
    service.handle(request).await.map(Body::new)
}

async fn list_http_sandboxes(State(state): State<Arc<InnerState>>) -> Response {
    let DaemonBackend::Local(service) = &*state.backend else {
        return (StatusCode::NOT_IMPLEMENTED, "上游转发模式不提供沙箱管理").into_response();
    };
    match service.list_sandboxes().await {
        Ok(list) => Json(
            list.into_iter()
                .filter(|s| state.tenants.allows(&s.name))
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

async fn create_http_sandbox(
    State(state): State<Arc<InnerState>>,
    Json(body): Json<CreateSandboxRequest>,
) -> Response {
    if let Err(m) = validate_tenant(&body.name) {
        return (StatusCode::BAD_REQUEST, m).into_response();
    }
    if !state.tenants.allows(&body.name) {
        return (StatusCode::FORBIDDEN, format!("无权创建沙箱 {}", body.name)).into_response();
    }
    let DaemonBackend::Local(service) = &*state.backend else {
        return (StatusCode::NOT_IMPLEMENTED, "上游转发模式不提供沙箱管理").into_response();
    };
    let Some(command) = body.command else {
        return (StatusCode::BAD_REQUEST, "创建沙箱必须提供 command 连接命令").into_response();
    };
    match service.create_sandbox(&body.name, command).await {
        Ok(info) => Json(info).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn delete_http_sandbox(
    State(state): State<Arc<InnerState>>,
    Path(tenant): Path<String>,
) -> Response {
    if let Err(m) = validate_tenant(&tenant) {
        return (StatusCode::BAD_REQUEST, m).into_response();
    }
    if !state.tenants.allows(&tenant) {
        return (StatusCode::FORBIDDEN, format!("无权删除沙箱 {tenant}")).into_response();
    }
    let DaemonBackend::Local(service) = &*state.backend else {
        return (StatusCode::NOT_IMPLEMENTED, "上游转发模式不提供沙箱管理").into_response();
    };
    match service.delete_sandbox(&tenant).await {
        Ok(()) => Json(serde_json::json!({"name": tenant, "deleted": true})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}
