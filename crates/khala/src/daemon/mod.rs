//! khala 守护进程与传输层。
//!
//! ```text
//! 读端点：MCP 客户端 --Streamable HTTP /mcp over Unix 套接字（非 Unix 走回环 TCP）--> khala serve
//! 写端点：MCP 客户端 --Streamable HTTP /mcp over Unix 套接字（非 Unix 走回环 TCP）--> khala serve
//! 节点端点：infer --Streamable HTTP /mcp over 每尝试随机套接字（非 Unix 走随机回环端口 + Bearer）--> 每尝试 MCP
//! ```
//!
//! - `registry`：应用全局状态 [`App`] 与图注册表 [`Registry`]，从 `graphs.db` 恢复。
//! - `session`：每图会话任务，消息通道串行处理读写与节点结果。[`GraphHandle`]
//! - `a2a`：A2A 节点派发器（khala 作为 infer 的客户端）。
//! - `attempts`：`(graph, node, attempt)` 作用域注册表、节点 MCP 端与 `NodeScoper`。
//! - `mcp`：读/写端点处理器 [`Handler`] 与工具定义。
//! - `ops`：读/写工具分发与结果格式。
//! - `args`：工具参数解析。
//! - [`serve_mcp`]（Unix）：把任意 [`ServerHandler`] 挂在 Unix 域套接字的 `/mcp` 上，
//!   用 rmcp 的 Streamable HTTP 服务端与本地会话管理；套接字命名由
//!   [`write_socket_path`] 补齐。`serve_mcp_tcp` 是同一套路由的 TCP 监听版本，
//!   供 Windows 桌面端经 WSL2 本机端口转发直连，也是非 Unix 下节点作用域端点的
//!   传输（必须配 Bearer 凭据）。
//! - `embed`：嵌入模式入口 [`serve_embedded`]，宿主进程在自己的 Tokio 运行时里直接
//!   跑读/写 MCP（只用 TCP + 内存 token，不绑 UDS 读/写套接字）。
//!
//! 日志与错误只写 stderr；MCP 协议只走 `/mcp` 的 HTTP 端点。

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

use crate::config::EndpointToken;

pub mod a2a;
mod args;
pub mod attempts;
mod embed;
mod error;
pub(crate) mod expand;
pub mod mcp;
mod ops;
mod registry;
mod session;

pub use attempts::{AttemptRegistry, NodeScopedHandler, NodeScoper};
pub use embed::{EmbedError, EmbeddedServe, serve_embedded};
pub use error::{AppError, OpError};
pub use mcp::{Handler, Surface, read_tool_definitions, write_tool_definitions};
pub use ops::*;
pub use registry::{App, Registry};
pub use session::{GraphHandle, GraphView, StepReport};

/// 写端点套接字路径：读端点路径后面追加 `.write`。
pub fn write_socket_path(read_socket: &Path) -> PathBuf {
    let name = read_socket
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("khala.sock");
    read_socket.with_file_name(format!("{name}.write"))
}

/// 把处理器挂到 `/mcp` 路由，提供 Streamable HTTP MCP。
///
/// `auth` 非空时整个端点要求 `Authorization: Bearer <凭据>`；未配置凭据的
/// UDS 读端点与节点作用域端点传 `None`（节点端点靠套接字路径 token 定作用域）。
pub fn mcp_router<H>(handler: H, auth: Option<Arc<EndpointToken>>) -> Router
where
    H: ServerHandler + Clone + Send + Sync + 'static,
{
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let router = Router::new().route_service("/mcp", service);
    match auth {
        Some(auth) => router.layer(middleware::from_fn_with_state(auth, guard_bearer)),
        None => router,
    }
}

/// 端点鉴权中间件：缺凭据或凭据不对都返回 401，不进入 MCP 会话。
async fn guard_bearer(
    State(token): State<Arc<EndpointToken>>,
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
fn authorized(headers: &HeaderMap, token: &EndpointToken) -> bool {
    token.matches_authorization(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
    )
}

/// 在 Unix 域套接字上提供 Streamable HTTP MCP（路径固定 `/mcp`），直到监听出错。
#[cfg(unix)]
pub async fn serve_mcp<H>(listener: UnixListener, handler: H) -> std::io::Result<()>
where
    H: ServerHandler + Clone + Send + Sync + 'static,
{
    serve_mcp_with_auth(listener, handler, None).await
}

/// 带可选凭据的 Streamable HTTP MCP 监听；写端点与对外 HTTP 端点用 `Some(token)`。
#[cfg(unix)]
pub async fn serve_mcp_with_auth<H>(
    listener: UnixListener,
    handler: H,
    auth: Option<Arc<EndpointToken>>,
) -> std::io::Result<()>
where
    H: ServerHandler + Clone + Send + Sync + 'static,
{
    axum::serve(listener, mcp_router(handler, auth).into_make_service()).await
}

/// 在 TCP 监听上提供同一套 Streamable HTTP MCP（路径固定 `/mcp`）。
///
/// 供 Windows 桌面端经 WSL2 本机端口转发直连，也是非 Unix 下节点作用域端点的
/// 传输（绑 `127.0.0.1:0`，配一次尝试专用的 Bearer 凭据）；对外 HTTP 端点与节点
/// 作用域端点必须传 `Some(token)`。
pub async fn serve_mcp_tcp<H>(
    listener: TcpListener,
    handler: H,
    auth: Option<Arc<EndpointToken>>,
) -> std::io::Result<()>
where
    H: ServerHandler + Clone + Send + Sync + 'static,
{
    axum::serve(listener, mcp_router(handler, auth).into_make_service()).await
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use core::daemon::{DaemonError, bind_unix};

    use super::*;

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from("/tmp").join(format!(
                "the-iris-khala-daemon-{}-{label}-{id}",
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

    #[test]
    fn 写端点只接受_bearer_写凭据() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("auth");
        let path = dir.0.join("token");
        std::fs::write(&path, "write-secret\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let token = EndpointToken::load(&path).unwrap();
        let mut headers = HeaderMap::new();
        assert!(!authorized(&headers, &token), "没头应拒");
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer"));
        assert!(!authorized(&headers, &token), "没凭据应拒");
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer wrong"),
        );
        assert!(!authorized(&headers, &token), "错凭据应拒");
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer write-secret"),
        );
        assert!(authorized(&headers, &token), "正确 bearer 应通过");
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("bearer write-secret"),
        );
        assert!(authorized(&headers, &token), "scheme 大小写不敏感");
    }

    #[tokio::test]
    async fn 套接字权限是_0600_且旧套接字可清理() {
        let dir = TempDir::new("perm");
        let socket = dir.0.join("khala.sock");
        let first = bind_unix(&socket).await.unwrap();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let error = bind_unix(&socket).await.unwrap_err();
        assert!(matches!(error, DaemonError::AlreadyRunning { .. }));
        drop(first);
        let _second = bind_unix(&socket).await.unwrap();
        assert_eq!(write_socket_path(&socket), dir.0.join("khala.sock.write"));
    }
}
