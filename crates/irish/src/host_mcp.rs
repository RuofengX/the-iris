//! 本机 shell MCP：把当前交互 shell 包装成给 infer 用的工具服务。
//!
//! 服务只在第一次 `::` 时懒启动：在随机 Unix 域套接字上提供 Streamable HTTP
//! MCP（路径固定 `/mcp`）；infer 的任务通过这个 MCP 调用 `shell` 工具。
//! 工具直接在当前交互 shell 的实例上执行（`Shell::run_string`），所以 `cd`、
//! 环境变量等状态会保留。命令执行前会把 `提示符+命令+换行` 写到终端，像用户
//! 自己输入并敲了回车；命令的 stdout/stderr 合并后一边实时写到同一个终端、一边
//! 捕获返回给模型。写到哪个通道由调用方传入的 [`LineWriter`] 决定：交互 `::`
//! 用 `LineWriter::stdout()` 与模型文字按时间顺序交错，`-p/--print` 用
//! `LineWriter::stderr()` 保证 stdout 只剩最终回答。
//!
//! 协议与传输直接用 `rmcp` 的 Streamable HTTP 服务端与 `axum`，套接字绑定复用
//! [`core::daemon`]；这里只做 shell 执行与终端捕获的胶水。
//!
//! 取消：客户端丢掉本机工具调用时，要么立即发 `notifications/cancelled`
//! （`core::tool::mcp` 走 `rmcp` 的 `call_tool_once`，带 abandon-on-drop 守卫），
//! 要么连接断开后由 `rmcp` 服务端 drain 时取消本次请求。这里监听 rmcp 的
//! `RequestContext` 取消令牌，并在任何退出路径用 RAII 守卫恢复 shell 的 fd、关闭
//! 管道写端、结束读线程，避免命令继续占着 shell 锁或把重定向 fd 留给下一次交互。

use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use axum::Router;
use brush_core::Shell;
use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_interactive::ShellRef;
use core::Cancel;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::config::Host;
use crate::stream::LineWriter;

/// `shell` 工具名。
pub const TOOL_SHELL: &str = "shell";

/// 本机 MCP 服务启动失败。
#[derive(Debug, Error, Clone)]
pub enum HostMcpError {
    /// 生成随机路径名失败。
    #[error("生成随机套接字路径失败：{0}")]
    Random(String),
    /// 所有候选目录都绑不上。
    #[error("启动本机 MCP 套接字失败：{0}")]
    Bind(String),
}

/// 本机 MCP 服务句柄：drop 时中止服务并删除套接字与本次启动的专用目录。
pub struct HostMcp {
    socket: PathBuf,
    dir: PathBuf,
    task: JoinHandle<()>,
    /// 只能写 stderr 之外的方式告诉用户的事（回退到私有目录）。
    note: Option<String>,
}

/// 专用目录名的随机 token 字节数（32 位）；目录权限 0710 不能列目录，真正的
/// 不可预测性由目录内套接字名的 128 位随机 token 提供。
const DIR_TOKEN_BYTES: usize = 4;
/// 套接字文件名的随机 token 字节数（128 位）。
const SOCKET_TOKEN_BYTES: usize = 16;
/// 共享目录下本次启动的专用目录权限：属主可读写进入，属组只能穿过（不能列目录），
/// 其他用户不可访问；保留 setgid 让套接字自动继承共享组。
const SHARED_DIR_MODE: u32 = 0o2710;
/// 私有回退目录下本次启动的专用目录权限。
const PRIVATE_DIR_MODE: u32 = 0o700;

/// 一个候选启动位置。
struct Attempt {
    /// 父目录：共享目录本身，或需要先建好的私有目录。
    root: PathBuf,
    /// 专用子目录权限。
    dir_mode: u32,
    /// 套接字文件权限与属组。
    options: core::daemon::SocketOptions,
    /// 是否先把 `root` 建成仅当前用户可访问（0700）的私有目录。
    private_root: bool,
}

impl HostMcp {
    /// 在配置的套接字目录下启动服务；目录不可用时退回运行时目录/临时目录。
    ///
    /// 每次启动都新建一个随机专用子目录与随机套接字名
    /// （`<root>/irish-<随机>/<随机>.sock`），完整路径只经本轮 A2A metadata
    /// 传给 infer。共享目录（默认 `/run/iris/sockets`）下的专用子目录是
    /// `0710+setgid`：`iris-infer`（`iris-services` 组）只能按传入的具体路径
    /// 穿过并连接，不能列目录猜测路径；套接字 `0660` 与可选属组。回退目录
    /// 收紧为目录 `0700`、套接字 `0600`，只适合同 uid 本地调试；回退时返回的
    /// 句柄带 `note()`，调用方必须把它报给用户（跨 UID 的 infer 连不上）。
    pub async fn start(
        shell: ShellRef,
        host: &Host,
        line: LineWriter,
    ) -> Result<Self, HostMcpError> {
        let uid = current_euid();
        let mut attempts = Vec::new();
        if let Some(dir) = host.socket_dir_path() {
            attempts.push(Attempt {
                root: dir,
                dir_mode: SHARED_DIR_MODE,
                options: core::daemon::SocketOptions {
                    mode: 0o660,
                    group: None,
                },
                private_root: false,
            });
        }
        if let Some(dir) = runtime_dir() {
            attempts.push(Attempt {
                root: dir.join("iris"),
                dir_mode: PRIVATE_DIR_MODE,
                options: core::daemon::SocketOptions {
                    mode: 0o600,
                    group: None,
                },
                private_root: true,
            });
        }
        attempts.push(Attempt {
            root: std::env::temp_dir().join(format!("iris-{uid}")),
            dir_mode: PRIVATE_DIR_MODE,
            options: core::daemon::SocketOptions {
                mode: 0o600,
                group: None,
            },
            private_root: true,
        });

        let mut failures = Vec::new();
        for attempt in attempts {
            if attempt.private_root
                && let Err(error) = create_private_dir(&attempt.root)
            {
                failures.push(format!("{}: {error}", attempt.root.display()));
                continue;
            }
            let dir = match create_launch_dir(&attempt.root, attempt.dir_mode) {
                Ok(dir) => dir,
                Err(error) => {
                    failures.push(format!("{}: {error}", attempt.root.display()));
                    continue;
                }
            };
            let path = match random_name(&dir, ".sock") {
                Ok(path) => path,
                Err(error) => {
                    let _ = std::fs::remove_dir(&dir);
                    failures.push(format!("{}: {error}", dir.display()));
                    continue;
                }
            };
            match core::daemon::bind_unix_with(&path, attempt.options).await {
                Ok(listener) => {
                    // 退回私有目录时，`iris-infer`（另一个 UID）连不上：把原因直接
                    // 交给调用方去告诉用户，不只写 stderr。
                    let note = (!failures.is_empty()).then(|| {
                        format!(
                            "本机 MCP 套接字退到 {}：只有本 uid（{uid}）能连，跨 UID 的 infer 连不上（{}）",
                            path.display(),
                            failures.join("；")
                        )
                    });
                    let handler = HostHandler::new(shell, line);
                    let task = tokio::spawn(async move {
                        if let Err(error) = serve_mcp(listener, handler).await {
                            eprintln!("irish：本机 MCP 服务结束：{error}");
                        }
                    });
                    return Ok(Self {
                        socket: path,
                        dir,
                        task,
                        note,
                    });
                }
                Err(error) => {
                    let _ = std::fs::remove_file(&path);
                    let _ = std::fs::remove_dir(&dir);
                    failures.push(format!("{}: {error}", path.display()));
                }
            }
        }
        Err(HostMcpError::Bind(failures.join("；")))
    }

    /// 本机服务的 Unix 套接字路径。
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// 需要告诉用户的回退说明：套接字只在当前 uid 可用，跨 UID 的 infer 连不上。
    ///
    /// 启动成功的服务也会退回私有目录，所以这不是错误，但用户必须知道：否则后面
    /// `::` 会报成「infer 连不上 MCP」之类的错，看着像 infer 那边的问题。
    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }
}

impl Drop for HostMcp {
    fn drop(&mut self) {
        self.task.abort();
        if let Err(error) = std::fs::remove_file(&self.socket)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "irish：删除本机 MCP 套接字 {} 失败：{error}",
                self.socket.display()
            );
        }
        if let Err(error) = std::fs::remove_dir(&self.dir)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "irish：删除本机 MCP 专用目录 {} 失败：{error}",
                self.dir.display()
            );
        }
    }
}

/// 把本机 shell 处理器挂到 `/mcp` 路由，提供 Streamable HTTP MCP。
fn mcp_router(handler: HostHandler) -> Router {
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    Router::new().route_service("/mcp", service)
}

/// 在 Unix 域套接字上提供 Streamable HTTP MCP（路径固定 `/mcp`），直到监听出错。
async fn serve_mcp(
    listener: tokio::net::UnixListener,
    handler: HostHandler,
) -> std::io::Result<()> {
    axum::serve(listener, mcp_router(handler).into_make_service()).await
}

/// 生成指定字节数的随机 token（十六进制文本）。
fn random_token(bytes: usize) -> Result<String, HostMcpError> {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).map_err(|error| HostMcpError::Random(error.to_string()))?;
    let mut token = String::with_capacity(bytes * 2);
    for byte in buffer {
        use std::fmt::Write as _;
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

/// 在 `root` 下建本次启动的专用随机目录并设定权限/属组。
///
/// 共享目录下 `dir_mode` 是 `0710+setgid`，属组只能穿过不能列目录，
/// 继承共享目录的 setgid 组。随机目录名碰撞时重试几次，避免因极小概率撞名
/// 直接回退。
fn create_launch_dir(root: &Path, dir_mode: u32) -> std::io::Result<PathBuf> {
    let mut last_error = None;
    for _ in 0..4 {
        let token = random_token(DIR_TOKEN_BYTES).map_err(std::io::Error::other)?;
        let dir = root.join(format!("irish-{token}"));
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(dir_mode);
        match builder.create(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
                continue;
            }
            Err(error) => return Err(error),
        }
        if let Err(error) =
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(dir_mode))
        {
            let _ = std::fs::remove_dir(&dir);
            return Err(error);
        }
        return Ok(dir);
    }
    Err(last_error.unwrap_or_else(|| std::io::Error::other("生成随机目录名失败")))
}

/// 在目录里生成一个随机套接字文件名。
fn random_name(dir: &Path, suffix: &str) -> Result<PathBuf, HostMcpError> {
    Ok(dir.join(format!("{}{suffix}", random_token(SOCKET_TOKEN_BYTES)?)))
}

/// 当前进程的有效 uid。
fn current_euid() -> u32 {
    // SAFETY: geteuid 没有参数，也没有副作用。
    unsafe { libc::geteuid() as u32 }
}

/// `$XDG_RUNTIME_DIR`（非空时）。
fn runtime_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    (!dir.is_empty()).then(|| PathBuf::from(dir))
}

/// 建一个只有当前用户可访问的目录（0700）。
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    match builder.create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(dir)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("回退目录已存在但不是普通目录: {}", dir.display()),
                ));
            }
        }
        Err(error) => return Err(error),
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// `shell` 工具参数。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellArgs {
    /// 要执行的 shell 命令；直接交给当前 shell，不解析行首冒号引导符。
    pub command: String,
}

/// 本机 shell MCP 处理器。
#[derive(Clone)]
pub struct HostHandler {
    shell: ShellRef,
    exec: Arc<Mutex<()>>,
    line: LineWriter,
}

impl HostHandler {
    /// 绑定当前 shell、执行互斥锁与终端行状态。
    pub fn new(shell: ShellRef, line: LineWriter) -> Self {
        Self {
            shell,
            exec: Arc::new(Mutex::new(())),
            line,
        }
    }
}

#[tool_router]
impl HostHandler {
    #[tool(
        name = "shell",
        description = "在用户当前交互 shell 里执行命令。命令会像用户输入并敲回车一样打印在同一个终端上，输出也实时显示在终端，并返回退出码与输出供模型继续推理。cd、环境变量等 shell 状态会保留。命令直接交给 shell，不解析行首冒号引导符。"
    )]
    async fn shell(
        &self,
        Parameters(args): Parameters<ShellArgs>,
        cancel: Cancel,
    ) -> Result<String, String> {
        execute(&self.shell, &self.exec, &self.line, &args.command, &cancel)
            .await
            .map_err(tool_error)
    }
}

#[tool_handler(router = Self::tool_router())]
impl ServerHandler for HostHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("irish", env!("CARGO_PKG_VERSION")))
    }
}

fn tool_error(error: impl std::fmt::Display) -> String {
    format!("错误: {error}")
}

/// 取消命令时的统一错误文案。
const CANCELLED: &str = "命令已取消";
/// 取消时先发 SIGTERM，短暂等待后仍未退出就发 SIGKILL。
const KILL_GRACE: Duration = Duration::from_millis(50);
/// 停止后读线程最多再排空的固定宽限时间；后台进程持续写也不会无限期等。
const READER_GRACE: Duration = Duration::from_millis(200);

/// 在当前 shell 上执行命令，终端输出与返回给模型的输出同时收集。
///
/// 取消由 rmcp 的请求取消令牌触发：取消时丢弃 `run_string` future（brush 的
/// `kill_external_commands_on_drop` 结束直接子进程），再尽量终止终端前台命令
/// 进程组并把终端前台还给自己，然后返回明确的已取消错误。任何路径（正常、
/// 错误、取消、future 被 drop）都经过 [`Capture`] 的 RAII 清理。
async fn execute(
    shell_ref: &ShellRef,
    exec: &Mutex<()>,
    line: &LineWriter,
    command: &str,
    cancel: &Cancel,
) -> Result<String, String> {
    // 锁顺序：先执行互斥，再 shell 锁；并发工具调用串行执行。等锁期间也响应取消。
    let _exec = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CANCELLED.to_string()),
        guard = exec.lock() => guard,
    };
    let shell_guard = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CANCELLED.to_string()),
        guard = shell_ref.lock() => guard,
    };

    let mut capture = Capture::start(shell_guard, line.clone())?;
    let prompt = capture
        .shell_mut()
        .compose_prompt()
        .await
        .unwrap_or_default();
    line.write_line(&format!("{prompt}{command}"));

    let outcome = {
        let shell = capture.shell_mut();
        let params = shell.default_exec_params();
        let source_info = brush_core::SourceInfo::from("main");
        let command_future = shell.run_string(command.to_string(), &source_info, &params);
        tokio::pin!(command_future);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            result = &mut command_future => Some(result),
        }
    };

    let Some(result) = outcome else {
        terminate_foreground_group().await;
        let output = capture.finish().await;
        // 取消前已经有的输出仍写在终端上，行尾补齐后把明确错误返回给模型。
        line.ensure_newline();
        let _ = output;
        return Err(CANCELLED.to_string());
    };

    let output = capture.finish().await;
    // 命令输出没有换行结尾时补换行，避免模型后续文字粘在命令输出后。
    line.ensure_newline();

    match result {
        Ok(result) => {
            let code = i32::from(u8::from(&result.exit_code));
            Ok(format_tool_output(code, &output))
        }
        Err(error) => {
            let mut text = format!("命令执行失败：{error}");
            if !output.is_empty() {
                text.push('\n');
                text.push_str(&String::from_utf8_lossy(&output));
            }
            Err(text)
        }
    }
}

/// 取消时尽量终止当前终端前台进程组（交互 shell 开作业控制时子命令在独立
/// 进程组）；结束后把终端前台还给当前进程，避免下一轮读终端被挂起。
///
/// 非交互/无终端场景没有独立前台进程组，此时只依靠 `kill_on_drop` 结束直接
/// 子进程。
async fn terminate_foreground_group() {
    use brush_core::sys::terminal;
    let Some(ours) = terminal::get_process_group_id() else {
        return;
    };
    if let Some(foreground) = terminal::get_foreground_pid()
        && foreground > 1
        && foreground != ours
    {
        // SAFETY: 只向确认不是本进程组的 pgid 发信号。
        let sent = unsafe { libc::killpg(foreground, libc::SIGTERM) };
        if sent == 0 {
            tokio::time::sleep(KILL_GRACE).await;
            // SAFETY: 同上；进程组已经结束时 killpg 返回 ESRCH，不会误伤。
            unsafe {
                libc::killpg(foreground, libc::SIGKILL);
            }
        }
    }
    let _ = terminal::move_self_to_foreground();
}

/// 输出捕获的 RAII 守卫。
///
/// 创建时保存 shell 原来的 stdout/stderr 并接上管道；normal/错误/取消/future
/// 被 drop 时都会恢复 fd、关闭管道写端、给读线程设绝对截止时间并有限等待，
/// 不把重定向 fd 与读线程泄漏给下一次交互。
struct Capture<'a> {
    shell: Option<tokio::sync::MutexGuard<'a, Shell>>,
    old_stdout: Option<OpenFile>,
    old_stderr: Option<OpenFile>,
    stop: Arc<StopSignal>,
    reader: Option<std::thread::JoinHandle<()>>,
    captured: Arc<StdMutex<Vec<u8>>>,
    restored: bool,
}

impl<'a> Capture<'a> {
    fn start(
        mut shell: tokio::sync::MutexGuard<'a, Shell>,
        line: LineWriter,
    ) -> Result<Self, String> {
        let (reader, writer) =
            std::io::pipe().map_err(|error| format!("创建输出管道失败：{error}"))?;
        let stop = Arc::new(StopSignal::new());
        let captured = Arc::new(StdMutex::new(Vec::new()));
        let reader_thread = spawn_reader(reader, line, Arc::clone(&stop), Arc::clone(&captured));
        let writer = OpenFile::from(writer);
        let old_stdout = shell
            .open_files_mut()
            .set_fd(OpenFiles::STDOUT_FD, writer.clone());
        let old_stderr = shell.open_files_mut().set_fd(OpenFiles::STDERR_FD, writer);
        Ok(Self {
            shell: Some(shell),
            old_stdout,
            old_stderr,
            stop,
            reader: Some(reader_thread),
            captured,
            restored: false,
        })
    }

    fn shell_mut(&mut self) -> &mut Shell {
        self.shell.as_mut().expect("Capture 持有 shell 锁")
    }

    /// 恢复 shell 的 fd 并通知读线程收手；重复调用无副作用。
    fn restore(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        if let Some(shell) = self.shell.as_mut() {
            restore_fd(shell, OpenFiles::STDOUT_FD, self.old_stdout.take());
            restore_fd(shell, OpenFiles::STDERR_FD, self.old_stderr.take());
        }
        // 写端引用已经随 fd 恢复被丢弃，再设 stop 让读线程按绝对截止时间退出。
        self.stop.stop();
    }

    /// 正常收尾：恢复 fd、放开 shell 锁、有限等待读线程并取走捕获输出。
    async fn finish(mut self) -> Vec<u8> {
        self.restore();
        // 先放开 shell 锁，避免等读线程时挡住下一条命令。
        self.shell = None;
        if let Some(reader) = self.reader.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = reader.join();
            })
            .await;
        }
        self.captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl Drop for Capture<'_> {
    fn drop(&mut self) {
        self.restore();
        self.shell = None;
        if let Some(reader) = self.reader.take() {
            // 读线程有绝对截止时间（READER_GRACE），这里的同步 join 是有界的。
            let _ = reader.join();
        }
    }
}

/// 恢复 shell 原本的 fd；原本没有映射时移除。
fn restore_fd(shell: &mut Shell, fd: brush_core::ShellFd, old: Option<OpenFile>) {
    match old {
        Some(file) => {
            shell.open_files_mut().set_fd(fd, file);
        }
        None => {
            shell.open_files_mut().remove_fd(fd);
        }
    }
}

/// 停止信号：记录 stop 时刻，读线程据此算绝对截止时间。
struct StopSignal {
    stopped: AtomicBool,
    at: StdMutex<Option<Instant>>,
}

impl StopSignal {
    fn new() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            at: StdMutex::new(None),
        }
    }

    fn stop(&self) {
        let mut at = self.at.lock().unwrap_or_else(|error| error.into_inner());
        if at.is_none() {
            *at = Some(Instant::now());
        }
        self.stopped.store(true, Ordering::SeqCst);
    }

    /// 已停止时返回 stop 时刻加固定宽限，否则 `None`。
    fn deadline(&self) -> Option<Instant> {
        if !self.stopped.load(Ordering::SeqCst) {
            return None;
        }
        let at = *self.at.lock().unwrap_or_else(|error| error.into_inner());
        Some(at.unwrap_or_else(Instant::now) + READER_GRACE)
    }
}

/// 后台读管道：一边实时写终端，一边累积一份给模型。
///
/// stop 后按绝对截止时间收手：即使后台进程持续写管道，到点也退出并关闭读端，
/// 让后台写端得到 EPIPE，`execute` 的 join 不会无限期阻塞。
fn spawn_reader(
    mut reader: std::io::PipeReader,
    line: LineWriter,
    stop: Arc<StopSignal>,
    captured: Arc<StdMutex<Vec<u8>>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let fd = reader.as_raw_fd();
        let mut buffer = [0u8; 4096];
        loop {
            let deadline = stop.deadline();
            if let Some(deadline) = deadline
                && Instant::now() >= deadline
            {
                break;
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    i32::try_from(remaining.as_millis().min(20)).unwrap_or(20)
                }
                None => 50,
            };
            // SAFETY: pfd 指向本函数内有效的 pollfd，nfds 为 1。
            let ready = unsafe { libc::poll(&mut pfd, 1, timeout) };
            if ready > 0 {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = &buffer[..n];
                        line.write_bytes(chunk);
                        captured
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .extend_from_slice(chunk);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            } else if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    break;
                }
            }
        }
    })
}

/// 返回给模型的工具结果。
fn format_tool_output(code: i32, output: &[u8]) -> String {
    let output = String::from_utf8_lossy(output);
    let mut text = format!("退出码: {code}\n");
    if output.is_empty() {
        text.push_str("没有输出\n");
    } else {
        text.push_str("输出:\n");
        text.push_str(&output);
        if !output.ends_with('\n') {
            text.push('\n');
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use rmcp::RoleClient;
    use rmcp::model::{
        CallToolRequest, CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig,
        ClientRequest, ContentBlock, Implementation,
    };
    use rmcp::service::{PeerRequestOptions, RunningService, ServiceExt};
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use rmcp::transport::{StreamableHttpClientTransport, UnixSocketHttpClient};
    use serde_json::{Value, json};

    use super::*;
    use crate::shell as irish_shell;

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(_label: &str) -> Self {
            let id = NEXT_DIR.fetch_add(1, AtomicOrdering::Relaxed);
            // 套接字路径受 Linux SUN_LEN 限制；测试目录固定放 /tmp，避免 TMPDIR 很长时
            // 被误判成主目录不可用而走回退分支。
            let dir = PathBuf::from("/tmp").join(format!("i{}-{id}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn quiet_line() -> LineWriter {
        LineWriter::with_sink(|_| {})
    }

    async fn test_shell() -> ShellRef {
        let settings = irish_shell::Settings::new(false, "irish-test", Vec::new());
        let shell = irish_shell::build(settings, false).await.unwrap();
        Arc::new(Mutex::new(shell))
    }

    async fn setup() -> (
        TempDir,
        ShellRef,
        HostMcp,
        RunningService<RoleClient, ClientConfig>,
    ) {
        let dir = TempDir::new("socket");
        let shell = test_shell().await;
        let host = Host {
            socket_dir: dir.0.to_string_lossy().into_owned(),
        };
        let mcp = HostMcp::start(Arc::clone(&shell), &host, quiet_line())
            .await
            .expect("启动本机 MCP 失败");
        let socket = mcp.socket_path().to_path_buf();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660, "主目录下套接字应为 0660");

        let url = "http://localhost/mcp";
        let transport = StreamableHttpClientTransport::with_client(
            UnixSocketHttpClient::new(&socket.to_string_lossy(), url),
            StreamableHttpClientTransportConfig::with_uri(url),
        );
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("irish-test", "0.1.0"),
        );
        let client = client.serve(transport).await.expect("握手失败");
        (dir, shell, mcp, client)
    }

    async fn call(
        client: &RunningService<RoleClient, ClientConfig>,
        name: &str,
        arguments: Value,
    ) -> CallToolResult {
        let arguments = arguments.as_object().cloned().unwrap_or_default();
        client
            .peer()
            .call_tool(CallToolRequestParams::new(name.to_string()).with_arguments(arguments))
            .await
            .unwrap()
    }

    async fn start_cancellable_call(
        client: &RunningService<RoleClient, ClientConfig>,
        name: &str,
        arguments: Value,
    ) -> rmcp::service::RequestHandle<RoleClient> {
        let arguments = arguments.as_object().cloned().unwrap_or_default();
        let params = CallToolRequestParams::new(name.to_string()).with_arguments(arguments);
        client
            .peer()
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(params)),
                PeerRequestOptions::no_options(),
            )
            .await
            .unwrap()
    }

    fn text(result: &CallToolResult) -> String {
        result
            .content
            .first()
            .and_then(ContentBlock::as_text)
            .map(|text| text.text.clone())
            .unwrap_or_default()
    }

    async fn wait_for_file(path: &Path) -> String {
        for _ in 0..250 {
            if let Ok(content) = std::fs::read_to_string(path)
                && !content.trim().is_empty()
            {
                return content;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("等待文件超时：{}", path.display());
    }

    async fn wait_pid_gone(pid: i32) {
        for _ in 0..200 {
            // SAFETY: 信号 0 只检查进程是否存在。
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("命令进程 {pid} 取消后仍在运行");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 只暴露_shell_工具且命令直接交给_shell() {
        let (_dir, _shell, _mcp, client) = setup().await;

        let info = client.peer().peer_info().expect("缺少握手信息");
        assert_eq!(
            info.server_info.as_ref().map(|info| info.name.as_str()),
            Some("irish")
        );
        let tools = client.peer().list_tools(None).await.unwrap();
        let names: Vec<&str> = tools.tools.iter().map(|tool| tool.name.as_ref()).collect();
        assert_eq!(names, [TOOL_SHELL]);
        let required = tools.tools[0]
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .unwrap();
        assert!(required.iter().any(|item| item == "command"));

        let result = call(&client, TOOL_SHELL, json!({"command": "echo hi"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        let output = text(&result);
        assert!(output.contains("退出码: 0"), "实际: {output}");
        assert!(output.contains("hi"), "实际: {output}");

        // 行首冒号在工具里就是普通 shell 命令，不当成 AI 引导符。
        let result = call(&client, TOOL_SHELL, json!({"command": "echo :foo"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert!(text(&result).contains(":foo"), "实际: {}", text(&result));

        let result = call(&client, TOOL_SHELL, json!({"command": ": 忽略"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert!(
            text(&result).contains("退出码: 0"),
            "实际: {}",
            text(&result)
        );

        let result = call(&client, TOOL_SHELL, json!({"command": "false"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert!(
            text(&result).contains("退出码: 1"),
            "实际: {}",
            text(&result)
        );

        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 保留_cd_与环境状态并在_drop_时清理套接字() {
        let (_dir, _shell, mcp, client) = setup().await;
        let socket = mcp.socket_path().to_path_buf();
        let launch_dir = socket.parent().expect("套接字应在专用目录里").to_path_buf();

        let result = call(&client, TOOL_SHELL, json!({"command": "cd /tmp"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        let result = call(&client, TOOL_SHELL, json!({"command": "pwd"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert!(
            text(&result).contains("/tmp"),
            "cd 状态应保留：{}",
            text(&result)
        );

        let result = call(
            &client,
            TOOL_SHELL,
            json!({"command": "export IRISH_MCP_TEST=ok"}),
        )
        .await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        let result = call(
            &client,
            TOOL_SHELL,
            json!({"command": "echo $IRISH_MCP_TEST"}),
        )
        .await;
        assert!(
            text(&result).contains("ok"),
            "环境变量应保留：{}",
            text(&result)
        );

        client.cancel().await.unwrap();
        drop(mcp);
        assert!(!socket.exists(), "drop 时应删除套接字");
        assert!(!launch_dir.exists(), "drop 时应删除本次启动的专用目录");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 每次启动套接字路径随机且专用目录只允许组穿过() {
        let dir = TempDir::new("perm");
        let host = Host {
            socket_dir: dir.0.to_string_lossy().into_owned(),
        };
        let mcp1 = HostMcp::start(test_shell().await, &host, quiet_line())
            .await
            .unwrap();
        let mcp2 = HostMcp::start(test_shell().await, &host, quiet_line())
            .await
            .unwrap();
        let p1 = mcp1.socket_path().to_path_buf();
        let p2 = mcp2.socket_path().to_path_buf();
        assert_ne!(p1, p2, "每次启动的套接字路径应随机且不同");

        let launch_dir = p1.parent().expect("套接字应在专用子目录里");
        assert_eq!(launch_dir.parent(), Some(dir.0.as_path()));
        assert_eq!(p2.parent().unwrap().parent(), Some(dir.0.as_path()));
        assert_ne!(launch_dir, p2.parent().unwrap(), "专用子目录名也应随机");

        let old_fixed = format!("irish-{}-{}.sock", current_euid(), std::process::id());
        assert_ne!(
            p1.file_name().unwrap(),
            std::ffi::OsStr::new(&old_fixed),
            "不应再使用可预测的固定套接字名"
        );

        let dir_mode = std::fs::metadata(launch_dir).unwrap().permissions();
        assert_eq!(
            dir_mode.mode() & 0o777,
            0o710,
            "专用目录应让属组只能穿过不能列目录"
        );
        assert_ne!(
            dir_mode.mode() & 0o2000,
            0,
            "专用目录保留 setgid 让套接字继承共享组"
        );
        let socket_mode = std::fs::metadata(&p1).unwrap().permissions();
        assert_eq!(
            socket_mode.mode() & 0o777,
            0o660,
            "套接字 0660 供同组 infer 连接"
        );

        drop(mcp1);
        drop(mcp2);
        assert!(!p1.exists());
        assert!(!launch_dir.exists(), "drop 时删除随机专用目录");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 取消长命令后下一条命令立即执行且恢复_fd_与进程() {
        let (dir, shell, _mcp, client) = setup().await;
        let before = {
            let guard = shell.lock().await;
            (
                guard
                    .open_files()
                    .try_fd(OpenFiles::STDOUT_FD)
                    .map(|file| file.to_string()),
                guard
                    .open_files()
                    .try_fd(OpenFiles::STDERR_FD)
                    .map(|file| file.to_string()),
            )
        };

        let marker = dir.path("cancel.pid");
        let command = format!("sh -c 'echo $$ > {}; exec sleep 30'", marker.display());
        let handle = start_cancellable_call(&client, TOOL_SHELL, json!({"command": command})).await;
        let pid: i32 = wait_for_file(&marker)
            .await
            .trim()
            .parse()
            .expect("pid 应为数字");

        let started = Instant::now();
        handle
            .cancel(Some("测试取消".to_string()))
            .await
            .expect("发取消通知失败");
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            call(&client, TOOL_SHELL, json!({"command": "echo next"})),
        )
        .await
        .expect("取消后下一条命令应立即执行，不能被 sleep 30 卡住");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert!(text(&result).contains("next"), "实际: {}", text(&result));

        let after = {
            let guard = shell.lock().await;
            (
                guard
                    .open_files()
                    .try_fd(OpenFiles::STDOUT_FD)
                    .map(|file| file.to_string()),
                guard
                    .open_files()
                    .try_fd(OpenFiles::STDERR_FD)
                    .map(|file| file.to_string()),
            )
        };
        assert_eq!(before, after, "取消后应恢复 shell 原本的 stdout/stderr");
        wait_pid_gone(pid).await;
        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 主目录不可用时回退目录收紧为_0700_与_0600() {
        let dir = TempDir::new("fallback");
        let missing = dir.0.join("missing");
        let host = Host {
            socket_dir: missing.to_string_lossy().into_owned(),
        };
        let mcp = HostMcp::start(test_shell().await, &host, quiet_line())
            .await
            .unwrap();
        let socket = mcp.socket_path().to_path_buf();
        assert!(
            !socket.starts_with(&missing),
            "主目录不存在时应回退：{}",
            socket.display()
        );
        let launch_dir = socket.parent().expect("套接字应在专用子目录里");
        let dir_mode = std::fs::metadata(launch_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "回退专用目录应为 0700");
        let socket_mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(socket_mode, 0o600, "回退套接字应为 0600");
        // 回退要告诉用户：这个套接字只有本 uid 能连，跨 UID 的 infer 连不上。
        let note = mcp.note().expect("回退要有给用户的说明").to_string();
        assert!(note.contains("只有本 uid"), "实际: {note}");
        assert!(note.contains("跨 UID 的 infer 连不上"), "实际: {note}");
        assert!(note.contains(&socket.display().to_string()), "实际: {note}");
        let launch_dir = launch_dir.to_path_buf();
        drop(mcp);
        assert!(!socket.exists());
        assert!(!launch_dir.exists(), "drop 时删除回退专用目录");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 共享目录可用时不提示回退() {
        let dir = TempDir::new("shared-ok");
        let host = Host {
            socket_dir: dir.0.to_string_lossy().into_owned(),
        };
        let mcp = HostMcp::start(test_shell().await, &host, quiet_line())
            .await
            .unwrap();
        assert!(
            mcp.socket_path().starts_with(&dir.0),
            "共享目录可用时就用它：{}",
            mcp.socket_path().display()
        );
        assert!(mcp.note().is_none(), "没回退就不该有提示");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 捕获守卫被_drop_时恢复_fd_并结束读线程() {
        let shell = test_shell().await;
        let before = {
            let guard = shell.lock().await;
            (
                guard
                    .open_files()
                    .try_fd(OpenFiles::STDOUT_FD)
                    .map(|file| file.to_string()),
                guard
                    .open_files()
                    .try_fd(OpenFiles::STDERR_FD)
                    .map(|file| file.to_string()),
            )
        };
        {
            let guard = shell.lock().await;
            let capture = Capture::start(guard, quiet_line()).unwrap();
            // 不调 finish，模拟处理 future 被直接 drop。
            drop(capture);
        }
        let after = {
            let guard = tokio::time::timeout(Duration::from_secs(1), shell.lock())
                .await
                .expect("Drop 应释放 shell 锁并 join 读线程");
            (
                guard
                    .open_files()
                    .try_fd(OpenFiles::STDOUT_FD)
                    .map(|file| file.to_string()),
                guard
                    .open_files()
                    .try_fd(OpenFiles::STDERR_FD)
                    .map(|file| file.to_string()),
            )
        };
        assert_eq!(before, after, "Drop 后应恢复 shell 原本的 stdout/stderr");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 后台持续输出不会让工具调用无限期卡住() {
        let (dir, _shell, _mcp, client) = setup().await;
        let marker = dir.path("bg.pid");
        let command = format!(
            "sh -c 'echo $$ > {}; while :; do echo tick; done' &",
            marker.display()
        );
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            call(&client, TOOL_SHELL, json!({"command": command})),
        )
        .await
        .expect("后台持续输出时工具调用应在有限时间返回");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "应在固定宽限内收手，实际耗时 {elapsed:?}"
        );
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert!(
            text(&result).contains("退出码: 0"),
            "实际: {}",
            text(&result)
        );

        if let Ok(pid) = std::fs::read_to_string(&marker)
            && let Ok(pid) = pid.trim().parse::<i32>()
        {
            // SAFETY: 测试清理自己启动的后台进程。
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        let result = call(&client, TOOL_SHELL, json!({"command": "echo after"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert!(text(&result).contains("after"), "实际: {}", text(&result));
        client.cancel().await.unwrap();
    }
}
