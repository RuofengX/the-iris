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

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::UnixListener;

pub use core::daemon::{SocketOptions, bind_unix_with};

use crate::mcp::BoxesHandler;
use crate::service::Service;
use crate::tenant::{TenantAccess, validate_tenant};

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

type TenantMcpService = StreamableHttpService<BoxesHandler, LocalSessionManager>;

struct AppState {
    service: Arc<Service>,
    access: Arc<TenantAccess>,
    /// 每个租户一套 MCP 服务与会话表；第一次访问时创建，租户被空闲回收时移除。
    routes: Arc<Mutex<HashMap<String, TenantMcpService>>>,
}

impl AppState {
    fn new(service: Arc<Service>, access: Arc<TenantAccess>) -> Self {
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
        service.on_tenant_reaped(move |tenant| {
            let Some(routes) = hook_routes.upgrade() else {
                return;
            };
            let mut routes = routes.lock().unwrap_or_else(|error| error.into_inner());
            routes.remove(tenant);
        });
        Self {
            service,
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
        let service = Arc::clone(&self.service);
        let bound_tenant = tenant.to_string();
        let mcp = StreamableHttpService::new(
            move || {
                BoxesHandler::new(Arc::clone(&service), bound_tenant.clone())
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
            },
            Arc::new(LocalSessionManager::default()),
            server_config(),
        );
        routes.insert(tenant.to_string(), mcp.clone());
        Ok(mcp)
    }
}

/// 建好 `/tenants/{tenant}/mcp` 路由的 axum 应用。
pub fn router(service: Arc<Service>, access: Arc<TenantAccess>) -> Router {
    let state = Arc::new(AppState::new(service, access));
    Router::new()
        .route("/tenants/{tenant}/mcp", any(handle_mcp))
        .with_state(state)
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
    let service = match state.mcp_service(&tenant) {
        Ok(service) => service,
        Err(message) => return (StatusCode::INTERNAL_SERVER_ERROR, message).into_response(),
    };
    service.handle(request).await.map(Body::new)
}

/// 在 Unix 监听套接字上提供 Streamable HTTP MCP 服务，直到监听出错。
pub async fn serve_unix(
    listener: UnixListener,
    service: Arc<Service>,
    access: Arc<TenantAccess>,
) -> Result<(), core::DaemonError> {
    let app = router(service, access);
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
        let app = AppState::new(Arc::clone(&service), access);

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
}
