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
//! 标准输出是 MCP 协议通道；本模块只往 stderr 写日志与错误。

use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rmcp::service::ServiceExt;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::stdio_pipes;
use rmcp::{RoleServer, ServerHandler};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{UnixListener, UnixStream};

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

/// 传输层错误。
#[derive(Debug, Error)]
pub enum DaemonError {
    /// 套接字路径被一个正在运行的服务占用。
    #[error("已有 skill 正在监听 {path}，请先停掉它或换一个套接字路径")]
    AlreadyRunning {
        /// 套接字路径。
        path: PathBuf,
    },

    /// 路径已存在但不是套接字文件，不覆盖。
    #[error("{path} 已存在且不是套接字文件，拒绝覆盖")]
    NotASocket {
        /// 路径。
        path: PathBuf,
    },

    /// 绑定套接字失败。
    #[error("绑定套接字 {path} 失败: {source}")]
    Bind {
        /// 套接字路径。
        path: PathBuf,
        /// 原因。
        #[source]
        source: io::Error,
    },

    /// 连不上守护进程。
    #[error("连不上 skill（{path}）: {source}。请先运行 skill serve。")]
    Connect {
        /// 套接字路径。
        path: PathBuf,
        /// 原因。
        #[source]
        source: io::Error,
    },

    /// 其他读写错误。
    #[error("读写失败: {0}")]
    Io(#[from] io::Error),

    /// MCP 会话失败。
    #[error("MCP 会话失败: {0}")]
    Session(String),
}

/// 套接字文件权限与所属组选项。
#[derive(Debug, Clone, Copy)]
pub struct SocketOptions {
    /// 文件权限位（如 `0o660`）。
    pub mode: u32,
    /// 所属组 gid；`None` 表示不改组。
    pub group: Option<u32>,
}

impl Default for SocketOptions {
    fn default() -> Self {
        Self {
            mode: 0o660,
            group: None,
        }
    }
}

/// 绑定 Unix 域套接字（旧接口，保持 0600 兼容）。
pub async fn bind_unix(path: impl AsRef<Path>) -> Result<UnixListener, DaemonError> {
    bind_unix_with(
        path,
        SocketOptions {
            mode: 0o600,
            group: None,
        },
    )
    .await
}

/// 绑定 Unix 域套接字：建父目录，清理遗留套接字，按选项设置权限与组。
///
/// 路径上已有活着的服务时返回 [`DaemonError::AlreadyRunning`]；已有普通文件
/// 或目录时返回 [`DaemonError::NotASocket`]，不删用户文件。
pub async fn bind_unix_with(
    path: impl AsRef<Path>,
    options: SocketOptions,
) -> Result<UnixListener, DaemonError> {
    let path = path.as_ref();
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| DaemonError::Bind {
                path: path.to_path_buf(),
                source,
            })?;
    }

    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(DaemonError::NotASocket {
                    path: path.to_path_buf(),
                });
            }
            // 连得上说明服务还活着；连不上且是拒绝连接/不存在就是上次留下的套接字文件。
            match UnixStream::connect(path).await {
                Ok(_) => {
                    return Err(DaemonError::AlreadyRunning {
                        path: path.to_path_buf(),
                    });
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                    ) =>
                {
                    match tokio::fs::remove_file(path).await {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(source) => {
                            return Err(DaemonError::Bind {
                                path: path.to_path_buf(),
                                source,
                            });
                        }
                    }
                }
                Err(source) => {
                    return Err(DaemonError::Bind {
                        path: path.to_path_buf(),
                        source,
                    });
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(DaemonError::Bind {
                path: path.to_path_buf(),
                source,
            });
        }
    }

    let listener = UnixListener::bind(path).map_err(|source| DaemonError::Bind {
        path: path.to_path_buf(),
        source,
    })?;

    if let Some(gid) = options.group
        && let Err(source) = std::os::unix::fs::chown(path, None, Some(gid))
    {
        let _ = tokio::fs::remove_file(path).await;
        return Err(DaemonError::Bind {
            path: path.to_path_buf(),
            source,
        });
    }
    if let Err(source) =
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(options.mode)).await
    {
        let _ = tokio::fs::remove_file(path).await;
        return Err(DaemonError::Bind {
            path: path.to_path_buf(),
            source,
        });
    }

    Ok(listener)
}

/// accept 的瞬时错误：继续循环，不结束服务。
fn is_transient_accept_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::WouldBlock
    )
}

/// 在 Unix 监听套接字上为每个连接跑一个 MCP 会话，直到监听出错。
pub async fn serve_unix<H>(listener: UnixListener, handler: H) -> Result<(), DaemonError>
where
    H: ServerHandler + Clone,
{
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _address)) => stream,
            Err(error) if is_transient_accept_error(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        let handler = handler.clone();
        tokio::spawn(async move {
            if let Err(error) = serve_connection(stream, handler).await {
                eprintln!("skill：MCP 连接结束：{error}");
            }
        });
    }
}

/// 在一条连接上完成 MCP 握手并跑到对端断开。
async fn serve_connection<H>(stream: UnixStream, handler: H) -> Result<(), DaemonError>
where
    H: ServerHandler,
{
    let (read, write) = stream.into_split();
    let transport = AsyncRwTransport::<RoleServer, _, _>::new(read, write);
    let running = handler
        .serve(transport)
        .await
        .map_err(|error| DaemonError::Session(error.to_string()))?;
    running
        .waiting()
        .await
        .map_err(|error| DaemonError::Session(error.to_string()))?;
    Ok(())
}

/// 把标准输入输出桥接到正在运行的 skill 守护进程。
pub async fn proxy_stdio(socket_path: impl AsRef<Path>) -> Result<(), DaemonError> {
    let (reader, writer) = stdio_pipes();
    bridge(reader, writer, socket_path.as_ref()).await
}

/// 把一对异步读写接到 Unix 套接字上，双向拷贝字节。
pub async fn bridge<R, W>(reader: R, writer: W, socket_path: &Path) -> Result<(), DaemonError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut remote =
        UnixStream::connect(socket_path)
            .await
            .map_err(|source| DaemonError::Connect {
                path: socket_path.to_path_buf(),
                source,
            })?;
    let mut local = tokio::io::join(reader, writer);
    tokio::io::copy_bidirectional(&mut remote, &mut local).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use rmcp::model::{
        ClientCapabilities, ClientConfig, Implementation, ServerCapabilities, ServerConfig,
    };
    use rmcp::service::RunningService;
    use rmcp::{RoleClient, ServerHandler};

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
        let listener = bind_unix(&socket).await.unwrap();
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
        let server = tokio::spawn(serve_unix(listener, EmptyHandler));

        let (client_io, bridge_io) = tokio::io::duplex(64 * 1024);
        let (bridge_read, bridge_write) = tokio::io::split(bridge_io);
        let proxy_socket = socket.clone();
        let proxy =
            tokio::spawn(async move { bridge(bridge_read, bridge_write, &proxy_socket).await });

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
        let error = bridge(read, write, &socket).await.unwrap_err();
        assert!(matches!(error, DaemonError::Connect { .. }));
        let message = error.to_string();
        assert!(message.contains("skill serve"), "实际: {message}");
    }

    #[test]
    fn 瞬时_accept_错误被识别() {
        for kind in [
            io::ErrorKind::Interrupted,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::WouldBlock,
        ] {
            assert!(is_transient_accept_error(&io::Error::new(kind, "x")));
        }
        assert!(!is_transient_accept_error(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "x"
        )));
    }
}
