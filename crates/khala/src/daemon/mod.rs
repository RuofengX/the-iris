//! khala 守护进程与传输层。
//!
//! ```text
//! 读端点：MCP 客户端 --stdio--> khala mcp                  --Unix 套接字--> khala serve
//! 写端点：MCP 客户端 --stdio--> khala mcp --endpoint write --Unix 套接字--> khala serve
//! 节点端点：infer/boxes --stdio--> khala node-mcp --socket <token.sock> --> 每尝试 MCP
//! ```
//!
//! - `registry`：应用全局状态 [`App`] 与图注册表 [`Registry`]，从 `graphs.db` 恢复。
//! - `session`：每图会话任务，消息通道串行处理读写与节点结果。[`GraphHandle`]
//! - `a2a`：A2A 节点派发器（khala 作为 infer 的客户端）。
//! - `attempts`：`(graph, node, attempt)` 作用域注册表、节点 MCP 端与 `NodeScoper`。
//! - `mcp`：读/写端点处理器 [`Handler`] 与工具定义。
//! - `ops`：读/写工具分发与结果格式。
//! - `args`：工具参数解析。
//! - `serve_unix` 与 `proxy_stdio` 直接用 `core::daemon` 的共享实现
//!   （Unix 套接字监听、每条连接一个 rmcp 会话、stdio 双向代理）；本模块只
//!   补 khala 自己的套接字命名 [`write_socket_path`]。
//!
//! 标准输出是 MCP 协议通道；本模块只往 stderr 写日志与错误。

use std::path::{Path, PathBuf};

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
            let dir = std::env::temp_dir().join(format!(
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

    #[tokio::test]
    async fn 守护进程没启动时报清楚错误() {
        let dir = TempDir::new("missing");
        let socket = dir.0.join("nope.sock");
        let (io, _keep) = tokio::io::duplex(64);
        let (read, write) = tokio::io::split(io);
        let error = core::daemon::bridge(read, write, &socket, &[])
            .await
            .unwrap_err();
        assert!(matches!(error, DaemonError::Connect { .. }));
    }
}
