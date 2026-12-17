//! khala 守护进程与传输层。
//!
//! ```text
//! 读端点：MCP 客户端 --Streamable HTTP /mcp over Unix 套接字--> khala serve
//! 写端点：MCP 客户端 --Streamable HTTP /mcp over Unix 套接字--> khala serve
//! 节点端点：infer --Streamable HTTP /mcp over 随机 Unix 套接字--> 每尝试 MCP
//! ```
//!
//! - `registry`：应用全局状态 [`App`] 与图注册表 [`Registry`]，从 `graphs.db` 恢复。
//! - `session`：每图会话任务，消息通道串行处理读写与节点结果。[`GraphHandle`]
//! - `a2a`：A2A 节点派发器（khala 作为 infer 的客户端）。
//! - `attempts`：`(graph, node, attempt)` 作用域注册表、节点 MCP 端与 `NodeScoper`。
//! - `mcp`：读/写端点处理器 [`Handler`] 与工具定义。
//! - `ops`：读/写工具分发与结果格式。
//! - `args`：工具参数解析。
//! - [`serve_mcp`]：把任意 [`ServerHandler`] 挂在 Unix 域套接字的 `/mcp` 上，
//!   用 rmcp 的 Streamable HTTP 服务端与本地会话管理；套接字命名由
//!   [`write_socket_path`] 补齐。
//!
//! 日志与错误只写 stderr；MCP 协议只走 `/mcp` 的 HTTP 端点。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use rmcp::ServerHandler;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::UnixListener;

pub mod a2a;
mod args;
pub mod attempts;
mod error;
pub mod mcp;
mod ops;
mod registry;
mod session;

pub use attempts::{AttemptRegistry, NodeScopedHandler, NodeScoper};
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
fn mcp_router<H>(handler: H) -> Router
where
    H: ServerHandler + Clone + Send + Sync + 'static,
{
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    Router::new().route_service("/mcp", service)
}

/// 在 Unix 域套接字上提供 Streamable HTTP MCP（路径固定 `/mcp`），直到监听出错。
pub async fn serve_mcp<H>(listener: UnixListener, handler: H) -> std::io::Result<()>
where
    H: ServerHandler + Clone + Send + Sync + 'static,
{
    axum::serve(listener, mcp_router(handler).into_make_service()).await
}

#[cfg(test)]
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
