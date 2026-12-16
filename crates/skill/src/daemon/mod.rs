//! 守护进程与传输层，沿用 khala 的 `serve` + `mcp` 模式：
//!
//! ```text
//! 读端点：MCP 客户端 --stdio--> skill mcp                         --Unix 套接字--> skill serve
//! 写端点：MCP 客户端 --stdio--> skill mcp --endpoint write         --Unix 套接字--> skill serve
//! dangerous：MCP 客户端 --stdio--> skill mcp --endpoint dangerous --Unix 套接字--> skill serve
//! ```
//!
//! - `serve` 监听 Unix 域套接字（默认权限 0660，可用 `socket_mode`/
//!   `socket_dir`/`socket_group` 配置）：读端点路径就是 `socket`，写端点与
//!   dangerous 端点分别追加 `.write` 与 `.dangerous`（同 khala）。读端点只
//!   注册读工具；写端点加创建/改写工具；`skill_delete` 只在 dangerous 端点
//!   （默认不绑定，见配置 `dangerous`）。每个连接起一个 rmcp 会话任务，
//!   用 `AsyncRwTransport` 承载换行分隔的 JSON-RPC。
//! - `mcp` 把标准输入输出桥接到守护进程；默认接读端点（只读）。两端都是
//!   同一套换行分帧，所以只做字节级双向拷贝。
//! - 每个连接克隆一份 handler；共享状态（技能库）放在 `Arc` 里。
//!
//! 套接字绑定、权限、accept 循环与 stdio 桥接直接用 [`core::daemon`] 的
//! 共享实现；这里只保留 skill 的三套工具面与端点命名（`.write`、
//! `.dangerous`）。
//!
//! 标准输出是 MCP 协议通道；本模块只往 stderr 写日志与错误。

use std::path::{Path, PathBuf};

pub use core::daemon::{
    DaemonError, SocketOptions, bind_unix, bind_unix_with, proxy_stdio, serve_unix,
};

pub mod mcp;

pub use mcp::SkillHandler;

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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use rmcp::model::{
        ClientCapabilities, ClientConfig, Implementation, ServerCapabilities, ServerConfig,
    };
    use rmcp::service::{RunningService, ServiceExt};
    use rmcp::transport::async_rw::AsyncRwTransport;
    use rmcp::{RoleClient, ServerHandler};
    use tokio::net::UnixStream;

    use super::*;

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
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
        let stream = UnixStream::connect(socket).await.expect("连接套接字失败");
        let (read, write) = stream.into_split();
        let transport = AsyncRwTransport::<RoleClient, _, _>::new(read, write);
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
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(serve_unix(listener, EmptyHandler, "skill"));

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
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(serve_unix(listener, EmptyHandler, "skill"));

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
    async fn 套接字文件权限是_0600() {
        let dir = TempDir::new("perm");
        let socket = dir.0.join("skill.sock");
        let _listener = bind_unix(&socket).await.unwrap();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn 旧套接字会被清理_活服务与普通文件不覆盖() {
        let dir = TempDir::new("stale");
        let socket = dir.0.join("skill.sock");

        let first = bind_unix(&socket).await.unwrap();
        let error = bind_unix(&socket).await.unwrap_err();
        assert!(matches!(error, DaemonError::AlreadyRunning { .. }));
        drop(first);

        assert!(socket.exists());
        let _second = bind_unix(&socket).await.unwrap();

        let file = dir.0.join("not-a-socket");
        std::fs::write(&file, "keep").unwrap();
        let error = bind_unix(&file).await.unwrap_err();
        assert!(matches!(error, DaemonError::NotASocket { .. }));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    }

    #[tokio::test]
    async fn 桥接把_duplex_上的消息转到套接字并收到响应() {
        let dir = TempDir::new("bridge");
        let socket = dir.0.join("skill.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(serve_unix(listener, EmptyHandler, "skill"));

        let (client_io, bridge_io) = tokio::io::duplex(64 * 1024);
        let (bridge_read, bridge_write) = tokio::io::split(bridge_io);
        let proxy_socket = socket.clone();
        let proxy = tokio::spawn(async move {
            core::daemon::bridge(bridge_read, bridge_write, &proxy_socket, &[]).await
        });

        let (client_read, client_write) = tokio::io::split(client_io);
        let transport = AsyncRwTransport::<RoleClient, _, _>::new(client_read, client_write);
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("the-iris-test", "0.1.0"),
        );
        let client = client.serve(transport).await.expect("握手失败");

        let tools = client.peer().list_tools(None).await.unwrap();
        assert!(tools.tools.is_empty());

        client.cancel().await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), proxy)
            .await
            .expect("代理没有退出")
            .expect("代理任务失败");
        assert!(result.is_ok());
        server.abort();
    }

    #[tokio::test]
    async fn 守护进程没启动时桥接报清楚错误() {
        let dir = TempDir::new("missing");
        let socket = dir.0.join("nope.sock");
        let (io, _keep) = tokio::io::duplex(64);
        let (read, write) = tokio::io::split(io);
        let error = core::daemon::bridge(read, write, &socket, &[])
            .await
            .unwrap_err();
        assert!(matches!(error, DaemonError::Connect { .. }));
        let message = error.to_string();
        assert!(message.contains("请先启动服务"), "实际: {message}");
    }
}
