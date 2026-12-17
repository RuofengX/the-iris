//! 守护进程的共享脚手架：Unix 域套接字、MCP 会话与退出信号。
//!
//! khala、skill、boxes 的守护进程与 infer 的 UDS 入口都在做同一套样板：
//! 清理遗留套接字后绑定监听、给套接字文件设属组与权限、每条连接起一个
//! rmcp 会话、把标准输入输出桥接到套接字。各自的协议处理器与路由不同，
//! 所以这里只留可复用的部分：
//!
//! - [`SocketOptions`] / [`apply_socket_permissions`] / [`apply_socket_permissions_fd`]：
//!   套接字权限与属组（作用在打开的文件系统套接字条目 FD 上，不按路径改权限）；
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
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rmcp::service::ServiceExt;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::stdio_pipes;
use rmcp::{RoleServer, ServerHandler};
use rustix::fs::{AtFlags, FlockOperation, Mode, OFlags};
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

/// 按路径给套接字文件设置所属组与权限（先 chown 再 chmod）。
///
/// 先以 `O_PATH|O_NOFOLLOW` 打开文件系统里的套接字条目、确认确实是套接字，
/// 再作用到该 FD 上（与 [`apply_socket_permissions_fd`] 同一套逻辑）：不跟随
/// 符号链接，也不会误改被替换成普通文件的路径。语义与旧实现一致。
pub fn apply_socket_permissions(path: &Path, options: &SocketOptions) -> io::Result<()> {
    let fd = open_socket_file(path)?;
    apply_socket_permissions_fd(&fd, options)
}

/// 对打开的文件系统套接字条目 FD 设置所属组与权限（先 chown 再 chmod）。
///
/// 要传的是文件系统里套接字文件的 FD（例如 `O_PATH|O_NOFOLLOW` 打开它），
/// **不是**监听用的 socket fd：Linux 上监听 socket fd 的 `fchmod`/`fchown`
/// 只改 sockfs inode，不改文件系统里的套接字文件（`fstat(listener)` 与
/// `stat(path)` 看到的不是同一个 inode）。这里用 `chownat(..., AT_EMPTY_PATH)`
/// 与 `/proc/self/fd/<fd>` 作用在已打开的那个 inode 上，绑定后路径被同目录
/// 进程替换也影响不到它。
pub fn apply_socket_permissions_fd(fd: impl AsFd, options: &SocketOptions) -> io::Result<()> {
    let fd = fd.as_fd();
    if let Some(gid) = options.group {
        rustix::fs::chownat(
            fd,
            "",
            None,
            Some(rustix::fs::Gid::from_raw(gid)),
            AtFlags::EMPTY_PATH,
        )
        .map_err(errno_to_io)?;
    }
    let proc_path = format!("/proc/self/fd/{}", fd.as_raw_fd());
    rustix::fs::chmod(proc_path.as_str(), Mode::from_bits_truncate(options.mode))
        .map_err(errno_to_io)
}

/// 以 `O_PATH|O_NOFOLLOW` 打开套接字文件本身，并确认它确实是套接字。
fn open_socket_file(path: &Path) -> io::Result<OwnedFd> {
    let fd = rustix::fs::open(
        path,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(errno_to_io)?;
    let stat = rustix::fs::fstat(&fd).map_err(errno_to_io)?;
    if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::Socket {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} 不是套接字文件", path.display()),
        ));
    }
    Ok(fd)
}

fn errno_to_io(errno: rustix::io::Errno) -> io::Error {
    io::Error::from_raw_os_error(errno.raw_os_error())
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
///
/// 「探测旧文件、删死套接字、绑定」整段在父目录 FD 的排他 flock 下执行，
/// 两个进程同时启动也不会删掉对方刚绑好的监听。flock 打在父目录上而不是
/// 另建 `<path>.lock` 文件：不留下额外文件，私有目录也能直接清理；flock 与
/// 目录打开都在 `spawn_blocking` 里，不阻塞异步线程。权限改在文件系统套接字
/// 条目的 FD 上（[`apply_socket_permissions_fd`]）。
pub async fn bind_unix_with(
    path: impl AsRef<Path>,
    options: SocketOptions,
) -> Result<UnixListener, DaemonError> {
    let path = path.as_ref().to_path_buf();
    let task_path = path.clone();
    let listener = tokio::task::spawn_blocking(move || bind_unix_blocking(&task_path, options))
        .await
        .map_err(|error| DaemonError::Io(io::Error::other(error)))??;
    listener
        .set_nonblocking(true)
        .map_err(|source| bind_error(&path, source))?;
    UnixListener::from_std(listener).map_err(|source| bind_error(&path, source))
}

/// 在套接字所在目录上排他 flock，返回持有的目录 FD（drop 即解锁）。
fn lock_bind(parent: &Path) -> io::Result<OwnedFd> {
    let fd = rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(errno_to_io)?;
    rustix::fs::flock(&fd, FlockOperation::LockExclusive).map_err(errno_to_io)?;
    Ok(fd)
}

/// 锁内的同步绑定：清理遗留套接字、bind、对套接字文件 FD 设权限。
fn bind_unix_blocking(path: &Path, options: SocketOptions) -> Result<StdUnixListener, DaemonError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|source| bind_error(path, source))?;

    let _lock = lock_bind(parent).map_err(|source| bind_error(path, source))?;

    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(DaemonError::NotASocket {
                    path: path.to_path_buf(),
                });
            }
            // 连得上说明服务还活着；连不上且是拒绝连接/不存在就是上次留下的套接字文件。
            match StdUnixStream::connect(path) {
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
                    match std::fs::remove_file(path) {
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

    let listener = StdUnixListener::bind(path).map_err(|source| bind_error(path, source))?;
    let permissions =
        open_socket_file(path).and_then(|fd| apply_socket_permissions_fd(&fd, &options));
    if let Err(source) = permissions {
        let _ = std::fs::remove_file(path);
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
            // 注册失败不等于收到信号：挂住这一路，只靠剩下的退出信号。
            std::future::pending::<()>().await;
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
    fn 套接字权限不跟随符号链接也不改普通文件() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("perm");
        let target = dir.0.join("target.txt");
        std::fs::write(&target, "keep").unwrap();
        let before = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;

        // 指向普通文件的符号链接：拒绝，目标权限不变。
        let link = dir.0.join("link.sock");
        symlink(&target, &link).unwrap();
        assert!(apply_socket_permissions(&link, &SocketOptions::default()).is_err());
        let after = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(before, after, "不能改链接目标的权限");

        // 普通文件：拒绝，不当成套接字来改权限。
        assert!(apply_socket_permissions(&target, &SocketOptions::default()).is_err());
    }

    #[tokio::test]
    async fn 并发绑定同一路径只成功一个() {
        let dir = TempDir::new("race");
        let socket = dir.0.join("race.sock");

        let (left, right) = tokio::join!(
            bind_unix_with(&socket, SocketOptions::default()),
            bind_unix_with(&socket, SocketOptions::default()),
        );
        let mut success = 0;
        let mut already_running = 0;
        let mut listening = Vec::new();
        for result in [left, right] {
            match result {
                Ok(listener) => {
                    success += 1;
                    listening.push(listener);
                }
                Err(DaemonError::AlreadyRunning { .. }) => already_running += 1,
                Err(other) => panic!("并发 bind 只能报 AlreadyRunning: {other:?}"),
            }
        }
        assert_eq!(success, 1, "只应有一个绑定成功");
        assert_eq!(already_running, 1, "另一个应看到正在运行的监听");
        drop(listening);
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
