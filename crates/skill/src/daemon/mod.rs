//! 守护进程与 Streamable HTTP MCP 传输层。
//!
//! ```text
//! 读端点：MCP 客户端 --Streamable HTTP over Unix 套接字--> skill serve
//! 写端点：MCP 客户端 --Streamable HTTP over Unix 套接字--> <socket>.write
//! dangerous：MCP 客户端 --Streamable HTTP over Unix 套接字--> <socket>.dangerous
//! ```
//!
//! - `serve` 监听 Unix 域套接字（权限固定 0660，可用 `socket_dir` 换目录）：
//!   读端点路径就是 `socket`，写端点与 dangerous 端点分别追加 `.write` 与
//!   `.dangerous`（同 khala）。每个端点在路径 `/mcp` 上提供 Streamable HTTP
//!   MCP：读端点只注册读工具；写端点加创建/改写工具；`skill_delete` 只在
//!   dangerous 端点（默认不绑定，见配置 `dangerous`）。
//! - 每个端点一套 `StreamableHttpService` 与 `LocalSessionManager`，会话与
//!   HTTP 协议全部复用上游 `rmcp` 与 `axum`；这里只保留 skill 的三套工具面
//!   与端点命名（`.write`、`.dangerous`）。
//!
//! SEP-2640 的 `skills/list`、`resources/list` 与 `resources/directory/read` 都
//! 按配置的 `page_size` 分页，游标是偏移量字符串：非数字游标是 `-32602`
//! （invalid params），越过末尾的游标返回空页与空 `next_cursor`。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::ServerHandler;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;

#[cfg(unix)]
pub use core::daemon::{SocketOptions, bind_unix, bind_unix_with};

#[cfg(unix)]
pub use core::daemon::DaemonError;

/// 非 Unix 平台的守护进程错误占位类型（非 Unix 不提供 UDS 守护进程）。
#[cfg(not(unix))]
mod non_unix_err {
    /// 守护进程错误。
    #[derive(Debug)]
    pub struct DaemonError(pub std::io::Error);
    impl From<std::io::Error> for DaemonError {
        fn from(e: std::io::Error) -> Self {
            Self(e)
        }
    }
    impl std::fmt::Display for DaemonError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}", self.0)
        }
    }
    impl std::error::Error for DaemonError {}
}
#[cfg(not(unix))]
pub use non_unix_err::DaemonError;

pub mod mcp;

pub use mcp::SkillHandler;

/// MCP 端点的 HTTP 路径。
pub const MCP_PATH: &str = "/mcp";

/// 写端点套接字路径：读端点路径后面追加 `.write`。
pub fn write_socket_path(read_socket: &Path) -> PathBuf {
    sibling_socket(read_socket, "write")
}

/// dangerous 端点套接字路径：读端点路径后面追加 `.dangerous`。
pub fn dangerous_socket_path(read_socket: &Path) -> PathBuf {
    sibling_socket(read_socket, "dangerous")
}

fn sibling_socket(read_socket: &Path, suffix: &str) -> PathBuf {
    let name = read_socket
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("skill.sock");
    read_socket.with_file_name(format!("{name}.{suffix}"))
}

/// 构造 `/mcp` 的 Streamable HTTP MCP 路由；`auth` 非空时整条路由要求
/// `Authorization: Bearer <凭据>`。
///
/// 宿主可以把返回的 `Router` 用 `.nest("/skill", ...)` 挂到自己的回环端口上
/// （boxes 用 `http_router`、khala 用 `mcp_router` 同理嵌套），不必各开端口。
pub fn mcp_router<H>(handler: H, auth: Option<Arc<core::config::EndpointToken>>) -> Router
where
    H: ServerHandler + Clone + Send + Sync + 'static,
{
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let router = Router::new().route_service(MCP_PATH, service);
    match auth {
        Some(auth) => router.layer(middleware::from_fn_with_state(auth, guard_bearer)),
        None => router,
    }
}

/// 端点鉴权中间件：缺凭据或凭据不对都返回 401，不进入 MCP 会话。
async fn guard_bearer(
    State(token): State<Arc<core::config::EndpointToken>>,
    request: Request,
    next: Next,
) -> Response {
    if !authorized(request.headers(), &token) {
        let mut response = (
            StatusCode::UNAUTHORIZED,
            "端点需要 Authorization: Bearer <凭据>",
        )
            .into_response();
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return response;
    }
    next.run(request).await
}

/// 验 `Authorization: Bearer <token>`；与配置的凭据常量时间比较。
fn authorized(headers: &HeaderMap, token: &core::config::EndpointToken) -> bool {
    token.matches_authorization(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
    )
}

/// 在 TCP 监听上提供 `/mcp` 的 Streamable HTTP MCP 服务。
///
/// `auth` 给定时必须配 Bearer 凭据（宿主嵌入模式与跨进程回环接入都用它）。
pub async fn serve_mcp_tcp<H>(
    listener: TcpListener,
    handler: H,
    auth: Option<Arc<core::config::EndpointToken>>,
) -> Result<(), DaemonError>
where
    H: ServerHandler + Clone + Send + Sync + 'static,
{
    axum::serve(listener, mcp_router(handler, auth).into_make_service())
        .await
        .map_err(DaemonError::from)
}

/// 在 Unix 监听套接字上提供 `/mcp` 的 Streamable HTTP MCP 服务。
#[cfg(unix)]
pub async fn serve_unix<H>(listener: UnixListener, handler: H) -> Result<(), DaemonError>
where
    H: ServerHandler + Clone,
{
    let app = mcp_router(handler, None);
    axum::serve(listener, app).await.map_err(DaemonError::from)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use rmcp::model::{
        ClientCapabilities, ClientConfig, Implementation, ServerCapabilities, ServerConfig,
    };
    use rmcp::service::{RunningService, ServiceExt};
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use rmcp::{RoleClient, ServerHandler};

    use super::*;

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from("/tmp").join(format!(
                "the-iris-skill-daemon-{}-{label}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone)]
    struct EmptyHandler;

    impl ServerHandler for EmptyHandler {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
                .with_server_info(Implementation::new("skill", "0.1.0"))
        }
    }

    async fn connect_client(socket: &Path) -> RunningService<RoleClient, ClientConfig> {
        let client = reqwest::Client::builder()
            .unix_socket(socket)
            .build()
            .expect("构造 UDS HTTP 客户端失败");
        let transport = StreamableHttpClientTransport::with_client(
            client,
            StreamableHttpClientTransportConfig::with_uri(format!("http://localhost{MCP_PATH}")),
        );
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("the-iris-test", "0.1.0"),
        );
        client.serve(transport).await.expect("握手失败")
    }

    #[tokio::test]
    async fn 套接字上能握手并列出空工具表() {
        let dir = TempDir::new("handshake");
        let socket = dir.0.join("skill.sock");
        let listener = bind_unix_with(
            &socket,
            SocketOptions {
                mode: 0o660,
                group: None,
            },
        )
        .await
        .unwrap();
        let server = tokio::spawn(serve_unix(listener, EmptyHandler));

        let client = connect_client(&socket).await;
        let info = client.peer().peer_info().expect("缺少握手信息");
        assert_eq!(
            info.server_info.as_ref().map(|info| info.name.as_str()),
            Some("skill")
        );
        let tools = client.peer().list_tools(None).await.unwrap();
        assert!(tools.tools.is_empty());

        client.cancel().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn 多个客户端可以同时连接() {
        let dir = TempDir::new("multi-client");
        let socket = dir.0.join("skill.sock");
        let listener = bind_unix_with(
            &socket,
            SocketOptions {
                mode: 0o660,
                group: None,
            },
        )
        .await
        .unwrap();
        let server = tokio::spawn(serve_unix(listener, EmptyHandler));

        let first = connect_client(&socket).await;
        let second = connect_client(&socket).await;
        assert!(
            first
                .peer()
                .list_tools(None)
                .await
                .unwrap()
                .tools
                .is_empty()
        );
        assert!(
            second
                .peer()
                .list_tools(None)
                .await
                .unwrap()
                .tools
                .is_empty()
        );

        first.cancel().await.unwrap();
        second.cancel().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn 套接字文件权限是_0660() {
        let dir = TempDir::new("perm");
        let socket = dir.0.join("skill.sock");
        let _listener = bind_unix_with(
            &socket,
            SocketOptions {
                mode: 0o660,
                group: None,
            },
        )
        .await
        .unwrap();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);
    }

    #[tokio::test]
    async fn 旧套接字会被清理_活服务与普通文件不覆盖() {
        let dir = TempDir::new("stale");
        let socket = dir.0.join("skill.sock");
        let options = SocketOptions {
            mode: 0o660,
            group: None,
        };

        let first = bind_unix_with(&socket, options).await.unwrap();
        let error = bind_unix_with(&socket, options).await.unwrap_err();
        assert!(matches!(error, DaemonError::AlreadyRunning { .. }));
        drop(first);

        assert!(socket.exists());
        let _second = bind_unix_with(&socket, options).await.unwrap();

        let file = dir.0.join("not-a-socket");
        std::fs::write(&file, "keep").unwrap();
        let error = bind_unix_with(&file, options).await.unwrap_err();
        assert!(matches!(error, DaemonError::NotASocket { .. }));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    }

    #[tokio::test]
    async fn 非_mcp_路径被拒绝() {
        let dir = TempDir::new("route");
        let socket = dir.0.join("skill.sock");
        let listener = bind_unix_with(
            &socket,
            SocketOptions {
                mode: 0o660,
                group: None,
            },
        )
        .await
        .unwrap();
        let server = tokio::spawn(serve_unix(listener, EmptyHandler));

        let client = reqwest::Client::builder()
            .unix_socket(socket)
            .build()
            .unwrap();
        let response = tokio::time::timeout(
            Duration::from_secs(3),
            client
                .post("http://localhost/other")
                .header("accept", "application/json, text/event-stream")
                .header("content-type", "application/json")
                .body("{}")
                .send(),
        )
        .await
        .expect("等待响应超时")
        .expect("HTTP 请求失败");
        assert_eq!(response.status().as_u16(), 404);
        server.abort();
    }
}
