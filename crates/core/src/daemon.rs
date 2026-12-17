//! 守护进程的共享脚手架：Unix 域套接字、MCP 会话与退出信号。
//!
//! khala、skill、boxes 的守护进程与 infer 的 UDS 入口都在做同一套样板：
//! 清理遗留套接字后绑定监听、给套接字文件设属组与权限、每条连接起一个
//! rmcp 会话、把标准输入输出桥接到套接字。各自的协议处理器与路由不同，
//! 所以这里只留可复用的部分：
//!
//! - [`SocketOptions`] / [`apply_socket_permissions`]：套接字权限与属组；
//! - [`bind_unix_with`] / [`bind_unix`]：检查路径（活着的监听报
//!   [`DaemonError::AlreadyRunning`]，普通文件报 [`DaemonError::NotASocket`]，
//!   遗留死套接字删掉）、绑定、设权限；
//! - [`serve_unix`] / [`serve_unix_with`]：accept 循环（跳过瞬时错误），每条
//!   连接交给处理器；[`serve_transport`] 在任意一对读写上跑 MCP 会话；
//! - [`proxy_stdio`] / [`proxy_stdio_with`] / [`bridge`]：把 stdio 与 Unix
//!   套接字双向拷贝；
//! - [`shutdown_signal`]：等 Ctrl-C 或 Unix SIGTERM。
//!
//! 标准输出是 MCP 协议通道；本模块只往 stderr 写日志与错误。

use std::future::Future;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rmcp::service::ServiceExt;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::stdio_pipes;
use rmcp::{RoleServer, ServerHandler};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

/// 传输层错误。
#[derive(Debug, Error)]
pub enum DaemonError {
    /// 套接字路径被一个正在运行的服务占用。
    #[error("已有服务正在监听 {path}，请先停掉它或换一个套接字路径")]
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
    #[error("连不上守护进程（{path}）: {source}。请先启动服务。")]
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

/// 给套接字文件设置所属组与权限（先 chown 再 chmod，避免 chown 清掉权限位）。
pub fn apply_socket_permissions(path: &Path, options: &SocketOptions) -> io::Result<()> {
    if let Some(gid) = options.group {
        std::os::unix::fs::chown(path, None, Some(gid))?;
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(options.mode))
}

/// 绑定 Unix 域套接字，保持 0600 兼容旧调用方（套接字只给当前用户）。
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
/// 或目录时返回 [`DaemonError::NotASocket`]，不删用户文件。遗留的死套接字
/// （连不上，且是拒绝连接或不存在）删掉再绑定。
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
            .map_err(|source| bind_error(path, source))?;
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
                        Err(source) => return Err(bind_error(path, source)),
                    }
                }
                Err(source) => return Err(bind_error(path, source)),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => return Err(bind_error(path, source)),
    }

    let listener = UnixListener::bind(path).map_err(|source| bind_error(path, source))?;
    if let Err(source) = apply_socket_permissions(path, &options) {
        let _ = tokio::fs::remove_file(path).await;
        return Err(bind_error(path, source));
    }
    Ok(listener)
}

fn bind_error(path: &Path, source: io::Error) -> DaemonError {
    DaemonError::Bind {
        path: path.to_path_buf(),
        source,
    }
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

/// 在 Unix 监听套接字上循环 accept，每条连接交给 `handle`；瞬时错误继续循环。
///
/// 连接处理放在独立任务里，失败只往 stderr 写一行（带 `label` 前缀），不结束
/// 监听；`handle` 也能自己做每连接的准备（例如 boxes 读租户前言再建处理器）。
pub async fn serve_unix_with<F, Fut>(
    listener: UnixListener,
    label: &str,
    mut handle: F,
) -> Result<(), DaemonError>
where
    F: FnMut(UnixStream) -> Fut,
    Fut: Future<Output = Result<(), DaemonError>> + Send + 'static,
{
    let label: Arc<str> = Arc::from(label);
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _address)) => stream,
            Err(error) if is_transient_accept_error(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        let future = handle(stream);
        let label = Arc::clone(&label);
        tokio::spawn(async move {
            if let Err(error) = future.await {
                eprintln!("{label}：MCP 连接结束：{error}");
            }
        });
    }
}

/// 在 Unix 监听套接字上为每个连接跑一个 rmcp 会话（handler 按连接 clone），
/// 直到监听出错。
pub async fn serve_unix<H>(
    listener: UnixListener,
    handler: H,
    label: &str,
) -> Result<(), DaemonError>
where
    H: ServerHandler + Clone,
{
    serve_unix_with(listener, label, move |stream| {
        let handler = handler.clone();
        async move {
            let (read, write) = stream.into_split();
            serve_transport(read, write, handler).await
        }
    })
    .await
}

/// 在一对异步读写上完成 MCP 握手并跑到对端断开。
///
/// boxes 那类每连接需要先读前言、再拼一个 reader 的实现直接调它。
pub async fn serve_transport<R, W, H>(read: R, write: W, handler: H) -> Result<(), DaemonError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    H: ServerHandler,
{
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

/// 把标准输入输出桥接到 Unix 套接字（`khala mcp` / `skill mcp` / `node-mcp` 的主体）。
///
/// 两端都是同一套换行分帧，只做字节级双向拷贝。
pub async fn proxy_stdio(socket_path: impl AsRef<Path>) -> Result<(), DaemonError> {
    proxy_stdio_with(socket_path, &[]).await
}

/// 先往套接字写一段 `preamble`（例如 boxes 的租户前言），再把标准输入输出桥接过去。
pub async fn proxy_stdio_with(
    socket_path: impl AsRef<Path>,
    preamble: &[u8],
) -> Result<(), DaemonError> {
    let (reader, writer) = stdio_pipes();
    bridge(reader, writer, socket_path.as_ref(), preamble).await
}

/// 把一对异步读写接到 Unix 套接字上，双向拷贝字节；`preamble` 在转发前写到套接字。
pub async fn bridge<R, W>(
    reader: R,
    writer: W,
    socket_path: &Path,
    preamble: &[u8],
) -> Result<(), DaemonError>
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
    if !preamble.is_empty() {
        remote.write_all(preamble).await?;
        remote.flush().await?;
    }
    let mut local = tokio::io::join(reader, writer);
    tokio::io::copy_bidirectional(&mut remote, &mut local).await?;
    Ok(())
}

/// 等退出信号：Ctrl-C 或 Unix SIGTERM。`label` 是日志里的进程名。
pub async fn shutdown_signal(label: &str) {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            eprintln!("{label}：监听 Ctrl-C 失败：{error}");
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                let _ = signal.recv().await;
            }
            Err(error) => {
                eprintln!("{label}：监听 SIGTERM 失败：{error}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rmcp::RoleClient;
    use rmcp::model::{
        ClientCapabilities, ClientConfig, Implementation, ServerCapabilities, ServerConfig,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from("/tmp").join(format!(
                "the-iris-core-daemon-{}-{label}-{id}",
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
    async fn 绑定清理遗留套接字且不覆盖普通文件() {
        let dir = TempDir::new("bind");
        let socket = dir.0.join("s.sock");
        let first = bind_unix(&socket).await.unwrap();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // 活着的监听不能同时绑两次。
        let error = bind_unix_with(&socket, SocketOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(error, DaemonError::AlreadyRunning { .. }));
        drop(first);

        // 遗留套接字文件会被清理后重新绑定，并按选项设权限。
        assert!(socket.exists());
        let listener = bind_unix_with(&socket, SocketOptions::default())
            .await
            .unwrap();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);
        drop(listener);

        // 普通文件不删。
        let file = dir.0.join("keep.txt");
        std::fs::write(&file, "keep").unwrap();
        let error = bind_unix_with(&file, SocketOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(error, DaemonError::NotASocket { .. }));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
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

    #[tokio::test]
    async fn 桥接先写前言再双向拷贝() {
        let dir = TempDir::new("bridge");
        let socket = dir.0.join("s.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _address) = listener.accept().await.unwrap();
            let mut preamble = [0u8; 5];
            stream.read_exact(&mut preamble).await.unwrap();
            assert_eq!(&preamble, b"hello");
            stream.write_all(b"world").await.unwrap();
        });

        let (mut client_io, proxy_io) = tokio::io::duplex(64);
        let (proxy_read, proxy_write) = tokio::io::split(proxy_io);
        let path = socket.clone();
        let proxy =
            tokio::spawn(async move { bridge(proxy_read, proxy_write, &path, b"hello").await });

        let mut answer = [0u8; 5];
        client_io.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"world");
        drop(client_io);
        proxy.await.unwrap().unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn 守护进程没启动时报清楚错误() {
        let dir = TempDir::new("missing");
        let socket = dir.0.join("nope.sock");
        let (io, _keep) = tokio::io::duplex(64);
        let (read, write) = tokio::io::split(io);
        let error = bridge(read, write, &socket, &[]).await.unwrap_err();
        assert!(matches!(error, DaemonError::Connect { .. }));
    }

    /// 最小处理器：只要握手成功就能验证 accept 循环与 MCP 会话。
    #[derive(Clone)]
    struct KeepaliveHandler;

    impl ServerHandler for KeepaliveHandler {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }
    }

    #[tokio::test]
    async fn uni_套接字上跑_mcp_会话() {
        let dir = TempDir::new("serve");
        let socket = dir.0.join("s.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(serve_unix(listener, KeepaliveHandler, "core-test"));

        let stream = UnixStream::connect(&socket).await.unwrap();
        let (read, write) = stream.into_split();
        let transport = AsyncRwTransport::<RoleClient, _, _>::new(read, write);
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("core-test-client", "0.1.0"),
        );
        let client = client.serve(transport).await.expect("握手失败");
        let info = client.peer().peer_info().expect("缺少握手信息");
        assert_eq!(
            info.server_info.as_ref().map(|info| info.name.as_str()),
            Some("rmcp")
        );
        client.cancel().await.unwrap();
        server.abort();
    }
}
