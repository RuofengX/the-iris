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
//! - [`serve_unix`]：每个连接起一个 rmcp 会话任务，用 `AsyncRwTransport`
//!   承载换行分隔的 JSON-RPC；accept 遇到瞬时错误继续循环。
//! - [`proxy_stdio`]：`khala mcp` / `khala node-mcp` 的主体。两端分帧一致，
//!   所以只做字节级双向拷贝。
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

/// 传输层错误。
#[derive(Debug, Error)]
pub enum DaemonError {
    /// 套接字路径被一个正在运行的服务占用。
    #[error("已有 khala 正在监听 {path}，请先停掉它或换一个套接字路径")]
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
    #[error("连不上 khala（{path}）: {source}。请先运行 khala serve。")]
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

/// 写端点套接字路径：读端点路径后面追加 `.write`。
pub fn write_socket_path(read_socket: &Path) -> PathBuf {
    let name = read_socket
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("khala.sock");
    read_socket.with_file_name(format!("{name}.write"))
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

/// 给套接字文件设置所属组与权限（先 chown 再 chmod，避免 chown 清掉权限位）。
pub fn apply_socket_permissions(path: &Path, options: &SocketOptions) -> io::Result<()> {
    if let Some(gid) = options.group {
        std::os::unix::fs::chown(path, None, Some(gid))?;
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(options.mode))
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

    if let Err(source) = apply_socket_permissions(path, &options) {
        let _ = tokio::fs::remove_file(path).await;
        return Err(DaemonError::Bind {
            path: path.to_path_buf(),
            source,
        });
    }

    Ok(listener)
}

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
                eprintln!("MCP 连接结束：{error}");
            }
        });
    }
}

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

/// 把标准输入输出桥接到一个 Unix 套接字（读/写端点或节点作用域端点）。
pub async fn proxy_stdio(socket_path: impl AsRef<Path>) -> Result<(), DaemonError> {
    let (reader, writer) = stdio_pipes();
    bridge(reader, writer, socket_path.as_ref()).await
}

/// 把一对异步读写接到 Unix 套接字上，双向拷贝字节。
async fn bridge<R, W>(reader: R, writer: W, socket_path: &Path) -> Result<(), DaemonError>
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
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
        let error = bridge(read, write, &socket).await.unwrap_err();
        assert!(matches!(error, DaemonError::Connect { .. }));
    }
}
