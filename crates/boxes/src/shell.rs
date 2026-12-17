//! 容器内 shell 工具：通过 exec 在租户容器里跑命令，管理模式会话。
//!
//! 默认后台运行、立即返回会话名；`mode=foreground` 等待结束并报告退出码与
//! 输出。每个命令都包一层 wrapper：在容器 `/tmp` 下写 pid 文件（setsid 后进程
//! 是会话首进程，pid 即 pgid），超时、取消或 kill 时按进程组终止，避免泄漏。
//! 会话表按租户共享，不同 MCP 连接看到同一批后台会话。

use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecResults};
use futures::StreamExt;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

use crate::backend::{BackendError, ContainerBackend, ExecHandle, WORKSPACE_MOUNT};
use crate::service::{ActiveExecGuard, Service, TenantState};

/// shell 动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShellAction {
    /// 执行命令。
    Run,
    /// 读会话输出尾部。
    Output,
    /// 往会话标准输入写内容。
    Send,
    /// 结束会话。
    Kill,
    /// 列出会话。
    List,
}

/// 运行模式。默认后台，不阻塞工具调用。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShellMode {
    /// 后台运行，立即返回会话名。
    #[default]
    Background,
    /// 前台等待结束（带超时）。
    Foreground,
}

/// shell 工具参数。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellArgs {
    /// 动作
    pub action: ShellAction,
    /// action=run 时要执行的命令
    #[serde(default)]
    pub command: Option<String>,
    /// 运行模式，默认 background（立即返回）
    #[serde(default)]
    pub mode: ShellMode,
    /// 后台会话名，默认 default；只允许字母、数字、下划线、连字符和点
    #[serde(default)]
    pub session: Option<String>,
    /// foreground 等待上限，秒；0 或不给表示不限
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// action=send 要写入标准输入的内容
    #[serde(default)]
    pub input: Option<String>,
    /// action=send 时按原样写入，不自动补换行
    #[serde(default)]
    pub raw: bool,
    /// action=output 取最后多少行，不给则返回全部
    #[serde(default)]
    pub lines: Option<usize>,
}

/// 会话状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    /// 运行中。
    Running,
    /// 已结束；可能已知或未知退出码。
    Exited(Option<i32>),
}

/// 单个会话（或一次前台调用）保留的输出内存上限。
///
/// 这是给共享的 boxes 守护进程一个固定的内存上界，防止单个租户无限输出
/// （如 `yes`）把守护进程 OOM；不是推理类限制：不限制命令、时长、输出
/// 行数或推理步数。超过上限时环形缓冲只保留尾部，并在输出里明确标注丢弃了
/// 多少字节（调用方可以自己把命令输出重定向到工作目录文件）。
const OUTPUT_MEMORY_LIMIT_BYTES: usize = 1024 * 1024;

/// 有界输出缓冲：超过上限丢弃最早的字节，保留尾部。
struct BoundedOutput {
    data: VecDeque<u8>,
    dropped: u64,
}

impl BoundedOutput {
    fn new() -> Self {
        Self {
            data: VecDeque::new(),
            dropped: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.len() >= OUTPUT_MEMORY_LIMIT_BYTES {
            let keep_from = bytes.len() - OUTPUT_MEMORY_LIMIT_BYTES;
            self.dropped += (self.data.len() + keep_from) as u64;
            self.data.clear();
            self.data.extend(&bytes[keep_from..]);
            return;
        }
        let over = (self.data.len() + bytes.len()).saturating_sub(OUTPUT_MEMORY_LIMIT_BYTES);
        if over > 0 {
            self.data.drain(..over);
            self.dropped += over as u64;
        }
        self.data.extend(bytes);
    }

    fn snapshot(&self) -> Vec<u8> {
        let (first, second) = self.data.as_slices();
        let mut out = Vec::with_capacity(first.len() + second.len());
        out.extend_from_slice(first);
        out.extend_from_slice(second);
        out
    }

    fn dropped(&self) -> u64 {
        self.dropped
    }
}

/// 取输出尾部 `lines` 行；`None` 返回全部。
fn render_tail(data: &[u8], lines: Option<usize>) -> String {
    let text = String::from_utf8_lossy(data);
    let all: Vec<&str> = text.lines().collect();
    let start = match lines {
        Some(lines) => all.len().saturating_sub(lines),
        None => 0,
    };
    all[start..].join("\n")
}

/// 丢弃提示行（仅在超过内存上限时出现）。
fn drop_note(dropped: u64) -> Option<String> {
    if dropped == 0 {
        return None;
    }
    Some(format!(
        "[输出超过内存上限 {OUTPUT_MEMORY_LIMIT_BYTES} 字节，已丢弃最早的 {dropped} 字节，只保留尾部]"
    ))
}

/// 一个后台会话。
struct Session {
    name: String,
    container: String,
    pid_file: String,
    output: Mutex<BoundedOutput>,
    status: Mutex<SessionStatus>,
    stdin_tx: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    finished_tx: watch::Sender<bool>,
}

impl Session {
    fn new(
        name: String,
        container: String,
        pid_file: String,
        stdin_tx: mpsc::UnboundedSender<Vec<u8>>,
        finished_tx: watch::Sender<bool>,
    ) -> Self {
        Self {
            name,
            container,
            pid_file,
            output: Mutex::new(BoundedOutput::new()),
            status: Mutex::new(SessionStatus::Running),
            stdin_tx: Mutex::new(Some(stdin_tx)),
            finished_tx,
        }
    }

    fn status(&self) -> SessionStatus {
        *self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn set_status(&self, status: SessionStatus) {
        if let Ok(mut guard) = self.status.lock() {
            *guard = status;
        }
    }

    fn is_running(&self) -> bool {
        matches!(self.status(), SessionStatus::Running)
    }

    fn send_input(&self, bytes: Vec<u8>) -> Result<(), String> {
        let guard = self
            .stdin_tx
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match guard.as_ref() {
            Some(sender) => sender
                .send(bytes)
                .map_err(|_| "会话标准输入已关闭".to_string()),
            None => Err("这个会话没有标准输入".to_string()),
        }
    }
}

/// 每租户共享的后台会话表。
pub struct ShellSessions {
    inner: Mutex<HashMap<String, Arc<Session>>>,
}

impl ShellSessions {
    /// 空会话表。
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    fn get(&self, name: &str) -> Option<Arc<Session>> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(name)
            .cloned()
    }

    fn insert_if_idle(&self, name: String, session: Arc<Session>) -> Result<(), String> {
        let mut map = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = map.get(&name)
            && existing.is_running()
        {
            return Err(format!(
                "会话 {name} 正在运行，请先 action=kill 或使用其他会话名"
            ));
        }
        map.insert(name, session);
        Ok(())
    }

    fn remove(&self, name: &str) -> Option<Arc<Session>> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(name)
    }

    fn list(&self) -> Vec<Arc<Session>> {
        let map = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let mut sessions: Vec<Arc<Session>> = map.values().cloned().collect();
        sessions.sort_by(|left, right| left.name.cmp(&right.name));
        sessions
    }

    /// 清空会话表（容器回收时调用）。
    pub fn clear(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }
}

impl Default for ShellSessions {
    fn default() -> Self {
        Self::new()
    }
}

/// wrapper 脚本：在容器 `/tmp` 记录 pid/pgid，并尽量用 setsid 建立独立进程组。
const WRAPPER: &str = r#"dir=$1
script=$2
umask 077
mkdir -p "$dir" || exit 125
if command -v setsid >/dev/null 2>&1; then
  exec setsid -w /bin/sh -c 'echo $$ > "$1/pid"; exec /bin/sh -c "$2"' boxes "$dir" "$script"
else
  echo $$ > "$dir/pid"
  exec /bin/sh -c "$script"
fi
"#;

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_session_dir() -> String {
    let id = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("/tmp/boxes-{}-{id}", std::process::id())
}

fn wrapper_cmd(dir: &str, script: &str) -> Vec<String> {
    vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        WRAPPER.to_string(),
        "boxes".to_string(),
        dir.to_string(),
        script.to_string(),
    ]
}

fn exec_request(cmd: Vec<String>, stdin: bool) -> CreateExecOptions<String> {
    CreateExecOptions {
        attach_stdin: Some(stdin),
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        tty: Some(false),
        detach_keys: None,
        env: Some(vec!["HOME=/workspace".to_string()]),
        cmd: Some(cmd),
        privileged: Some(false),
        user: None,
        working_dir: Some(WORKSPACE_MOUNT.to_string()),
    }
}

/// 启动 exec；遇到 `ContainerNotFound` 时按租户重新 ensure_ready 后重试一次。
///
/// 这是为了兜住「ensure_ready 快路径刚确认运行，reaper 或外部操作随即停/删了
/// 容器」的竞态；只重试一次，避免在容器反复消失时死循环。
async fn start_exec_with_retry(
    service: &Service,
    state: &Arc<TenantState>,
    options: CreateExecOptions<String>,
) -> Result<ExecHandle, String> {
    let backend = service.backend();
    let container = state.container_name();
    match backend.start_exec(&container, options.clone()).await {
        Ok(handle) => Ok(handle),
        Err(BackendError::ContainerNotFound(_)) => {
            let refreshed = service.ensure_ready(state.tenant()).await?;
            backend
                .start_exec(&refreshed.container_name(), options)
                .await
                .map_err(|error| format!("启动命令失败: {error}"))
        }
        Err(error) => Err(format!("启动命令失败: {error}")),
    }
}

/// 执行 shell 工具调用（不传取消令牌的便捷入口）。
pub async fn execute(
    service: &Service,
    state: &Arc<TenantState>,
    args: ShellArgs,
) -> Result<String, String> {
    execute_cancellable(service, state, args, &core::Cancel::new()).await
}

/// 执行 shell 工具调用；取消令牌置位时尽快结束正在等的前台命令。
pub async fn execute_cancellable(
    service: &Service,
    state: &Arc<TenantState>,
    args: ShellArgs,
    cancel: &core::Cancel,
) -> Result<String, String> {
    if cancel.is_cancelled() {
        return Err("命令已取消".to_string());
    }
    match args.action {
        ShellAction::Run => match args.mode {
            ShellMode::Background => run_background(service, state, &args, cancel).await,
            ShellMode::Foreground => run_foreground(service, state, &args, cancel).await,
        },
        ShellAction::Output => output(state, &args),
        ShellAction::Send => send(state, &args),
        ShellAction::Kill => kill(service, state, &args).await,
        ShellAction::List => list(state),
    }
}

fn require_command(args: &ShellArgs) -> Result<&str, String> {
    match args.command.as_deref() {
        Some(command) if !command.trim().is_empty() => Ok(command),
        _ => Err("action=run 需要非空的 command".to_string()),
    }
}

/// 校验会话名；空值回落为 `default`。
pub fn validate_session_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok("default".to_string());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return Err("会话名只能包含 ASCII 字母、数字、下划线、连字符和点".to_string());
    }
    Ok(trimmed.to_string())
}

fn session_name(args: &ShellArgs) -> Result<String, String> {
    validate_session_name(args.session.as_deref().unwrap_or("default"))
}

async fn run_background(
    service: &Service,
    state: &Arc<TenantState>,
    args: &ShellArgs,
    cancel: &core::Cancel,
) -> Result<String, String> {
    let script = require_command(args)?;
    let name = session_name(args)?;

    if let Some(existing) = state.sessions.get(&name) {
        if existing.is_running() {
            return Err(format!(
                "会话 {name} 正在运行，请先 action=kill 或使用其他会话名"
            ));
        }
        state.sessions.remove(&name);
    }

    let dir = next_session_dir();
    let pid_file = format!("{dir}/pid");
    let container = state.container_name();
    let request = exec_request(wrapper_cmd(&dir, script), true);
    // start_exec 也进 select：启动期间收到取消就竞态杀掉进程组（pid 文件可能
    // 还没写，KILL_SCRIPT 会有限重试）。
    let handle = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = service
                .backend()
                .kill_process_group(&container, &pid_file)
                .await;
            return Err("命令已取消".to_string());
        }
        result = start_exec_with_retry(service, state, request) => result?,
    };
    let ExecHandle { exec_id, results } = handle;
    let StartExecResults::Attached { mut output, input } = results else {
        return Err("exec 意外地以 detach 模式启动".to_string());
    };

    let active: ActiveExecGuard = state.begin_exec();
    let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (finished_tx, finished_rx) = watch::channel(false);
    let session = Arc::new(Session::new(
        name.clone(),
        container.clone(),
        pid_file.clone(),
        stdin_tx,
        finished_tx,
    ));
    if let Err(error) = state
        .sessions
        .insert_if_idle(name.clone(), Arc::clone(&session))
    {
        // 并发同名：结束刚启动的进程。
        let _ = service
            .backend()
            .kill_process_group(&container, &pid_file)
            .await;
        drop(active);
        return Err(error);
    }

    tokio::spawn(stdin_writer(input, stdin_rx, finished_rx));

    let backend = service.backend();
    let reader_session = Arc::clone(&session);
    let reader_exec_id = exec_id;
    tokio::spawn(async move {
        let _active = active;
        while let Some(item) = output.next().await {
            match item {
                Ok(LogOutput::StdOut { message })
                | Ok(LogOutput::Console { message })
                | Ok(LogOutput::StdIn { message })
                | Ok(LogOutput::StdErr { message }) => {
                    reader_session
                        .output
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push(&message);
                }
                Err(error) => {
                    let note = format!("\n[读取输出失败: {error}]\n");
                    reader_session
                        .output
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push(note.as_bytes());
                    break;
                }
            }
        }
        let code = match inspect_exit(backend.as_ref(), &reader_exec_id, None).await {
            Ok(code) => code,
            Err(error) => {
                let note = format!("\n[查询退出码失败: {error}]\n");
                reader_session
                    .output
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(note.as_bytes());
                None
            }
        };
        reader_session.set_status(SessionStatus::Exited(code));
        let _ = reader_session.finished_tx.send(true);
    });

    Ok(format!(
        "已在后台启动，会话 {name}。用 action=output 读输出，action=send 写输入，action=kill 结束。"
    ))
}

/// 把会话输入写进 exec 的标准输入；会话结束或通道关闭时退出。
async fn stdin_writer(
    mut input: Pin<Box<dyn AsyncWrite + Send>>,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    mut finished: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            message = rx.recv() => match message {
                Some(bytes) => {
                    if input.write_all(&bytes).await.is_err() {
                        break;
                    }
                    if input.flush().await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            result = finished.changed() => {
                if result.is_err() || *finished.borrow() {
                    break;
                }
            }
        }
    }
    let _ = input.shutdown().await;
}

/// 取消或超时时尽力杀掉容器内进程组的守卫。
struct KillGuard {
    backend: Arc<dyn ContainerBackend>,
    container: String,
    pid_file: String,
    armed: bool,
}

impl KillGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for KillGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let backend = Arc::clone(&self.backend);
        let container = self.container.clone();
        let pid_file = self.pid_file.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = backend.kill_process_group(&container, &pid_file).await;
            });
        }
    }
}

async fn run_foreground(
    service: &Service,
    state: &Arc<TenantState>,
    args: &ShellArgs,
    cancel: &core::Cancel,
) -> Result<String, String> {
    let script = require_command(args)?;
    let timeout_secs = args
        .timeout_secs
        .unwrap_or(service.config().shell.default_timeout_secs);

    let dir = next_session_dir();
    let pid_file = format!("{dir}/pid");
    let container = state.container_name();
    let backend = service.backend();
    let request = exec_request(wrapper_cmd(&dir, script), false);
    let _active = state.begin_exec();
    let mut kill_guard = KillGuard {
        backend: Arc::clone(&backend),
        container: container.clone(),
        pid_file: pid_file.clone(),
        armed: true,
    };
    // start_exec 与取消竞争：取消落在启动期间也能杀进程组（KILL_SCRIPT 会
    // 有限重试等 pid 文件出现）。
    let handle = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return cancel_foreground(backend.as_ref(), &container, &pid_file, &mut kill_guard)
                .await;
        }
        result = start_exec_with_retry(service, state, request) => match result {
            Ok(handle) => handle,
            Err(error) => {
                kill_guard.disarm();
                return Err(error);
            }
        },
    };
    let ExecHandle { exec_id, results } = handle;
    let StartExecResults::Attached { mut output, input } = results else {
        kill_guard.disarm();
        return Err("exec 意外地以 detach 模式启动".to_string());
    };
    drop(input);

    let mut stdout_buf = BoundedOutput::new();
    let mut stderr_buf = BoundedOutput::new();

    let drain = async {
        while let Some(item) = output.next().await {
            match item {
                Ok(LogOutput::StdErr { message }) => stderr_buf.push(&message),
                Ok(LogOutput::StdOut { message })
                | Ok(LogOutput::Console { message })
                | Ok(LogOutput::StdIn { message }) => stdout_buf.push(&message),
                Err(error) => {
                    stderr_buf.push(format!("读取输出失败: {error}").as_bytes());
                    break;
                }
            }
        }
    };

    let timed_out = if timeout_secs == 0 {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return cancel_foreground(backend.as_ref(), &container, &pid_file, &mut kill_guard).await,
            _ = drain => false,
        }
    } else {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return cancel_foreground(backend.as_ref(), &container, &pid_file, &mut kill_guard).await,
            result = tokio::time::timeout(Duration::from_secs(timeout_secs), drain) => {
                result.is_err()
            }
        }
    };
    if timed_out {
        if let Err(error) = backend.kill_process_group(&container, &pid_file).await {
            eprintln!("boxes：前台超时后结束进程组失败：{error}");
        }
        kill_guard.disarm();
        return Ok(format_timeout(timeout_secs, &stdout_buf, &stderr_buf));
    }
    let code = inspect_exit(backend.as_ref(), &exec_id, Some(cancel)).await;
    if cancel.is_cancelled() {
        return cancel_foreground(backend.as_ref(), &container, &pid_file, &mut kill_guard).await;
    }
    kill_guard.disarm();
    Ok(report_foreground(code, &stdout_buf, &stderr_buf))
}

/// 取消前台命令：尽力终止容器内进程组并返回明确的已取消错误。
async fn cancel_foreground(
    backend: &dyn ContainerBackend,
    container: &str,
    pid_file: &str,
    kill_guard: &mut KillGuard,
) -> Result<String, String> {
    if let Err(error) = backend.kill_process_group(container, pid_file).await {
        eprintln!("boxes：取消后结束进程组失败：{error}");
    }
    kill_guard.disarm();
    Err("命令已取消".to_string())
}

/// 轮询 exec 直到明确终态；只在后端确认终态或报错时返回，不设轮询次数；
/// 传入取消令牌时轮询响应取消。`cancel` 为 `None` 表示后台会话没外部取消者。
async fn inspect_exit(
    backend: &dyn ContainerBackend,
    exec_id: &str,
    cancel: Option<&core::Cancel>,
) -> Result<Option<i32>, BackendError> {
    loop {
        let status = backend.inspect_exec(exec_id).await?;
        if !status.running.unwrap_or(false) {
            return Ok(status.exit_code.map(|code| code as i32));
        }
        match cancel {
            Some(cancel) => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Err(BackendError::Runtime("命令已取消".to_string()));
                    }
                    _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                }
            }
            None => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
}

fn append_stream_sections(text: &mut String, stdout: &[u8], stderr: &[u8]) {
    let out = String::from_utf8_lossy(stdout);
    let err = String::from_utf8_lossy(stderr);
    let out = out.trim_end();
    let err = err.trim_end();
    text.push_str("标准输出:\n");
    if out.is_empty() {
        text.push_str("(空)\n");
    } else {
        text.push_str(out);
        text.push('\n');
    }
    text.push_str("标准错误:\n");
    if err.is_empty() {
        text.push_str("(空)\n");
    } else {
        text.push_str(err);
        text.push('\n');
    }
}

fn report_foreground(
    code: Result<Option<i32>, BackendError>,
    stdout: &BoundedOutput,
    stderr: &BoundedOutput,
) -> String {
    let stdout_data = stdout.snapshot();
    let stderr_data = stderr.snapshot();
    let mut text = match code {
        Ok(Some(code)) => format!("退出码: {code}\n"),
        Ok(None) => "退出码: 未知\n".to_string(),
        Err(error) => format!("退出码: 未知（查询失败: {error}）\n"),
    };
    if let Some(note) = drop_note(stdout.dropped()) {
        text.push_str(&note);
        text.push('\n');
    }
    if let Some(note) = drop_note(stderr.dropped()) {
        text.push_str(&note);
        text.push('\n');
    }
    if stdout_data.is_empty() && stderr_data.is_empty() {
        text.push_str("没有输出\n");
    } else {
        append_stream_sections(&mut text, &stdout_data, &stderr_data);
    }
    text
}

fn format_timeout(timeout_secs: u64, stdout: &BoundedOutput, stderr: &BoundedOutput) -> String {
    let stdout_data = stdout.snapshot();
    let stderr_data = stderr.snapshot();
    let mut text =
        format!("命令超过 {timeout_secs} 秒未结束，已终止。可以改用 mode=background。\n");
    if let Some(note) = drop_note(stdout.dropped()) {
        text.push_str(&note);
        text.push('\n');
    }
    if let Some(note) = drop_note(stderr.dropped()) {
        text.push_str(&note);
        text.push('\n');
    }
    if !stdout_data.is_empty() || !stderr_data.is_empty() {
        append_stream_sections(&mut text, &stdout_data, &stderr_data);
    }
    text
}

fn output(state: &Arc<TenantState>, args: &ShellArgs) -> Result<String, String> {
    let name = session_name(args)?;
    let session = state
        .sessions
        .get(&name)
        .ok_or_else(|| format!("没有名为 {name} 的会话"))?;
    let lines = args.lines;
    let status = session.status();
    let (data, dropped) = {
        let buffer = session
            .output
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (buffer.snapshot(), buffer.dropped())
    };
    let mut text = render_tail(&data, lines);
    if let Some(note) = drop_note(dropped) {
        if text.is_empty() {
            text = note;
        } else {
            text = format!("{note}\n{text}");
        }
    }
    if text.trim().is_empty() {
        text = match status {
            SessionStatus::Running => "（暂无输出，会话仍在运行）".to_string(),
            SessionStatus::Exited(Some(code)) => {
                format!("（无输出，会话已结束，退出码 {code}）")
            }
            SessionStatus::Exited(None) => "（无输出，会话已结束）".to_string(),
        };
    } else if let SessionStatus::Exited(code) = status {
        text.push('\n');
        match code {
            Some(code) => text.push_str(&format!("[会话已结束，退出码 {code}]")),
            None => text.push_str("[会话已结束]"),
        }
    }
    Ok(text)
}

fn send(state: &Arc<TenantState>, args: &ShellArgs) -> Result<String, String> {
    let name = session_name(args)?;
    let input = args
        .input
        .as_deref()
        .ok_or_else(|| "action=send 需要 input".to_string())?;
    let session = state
        .sessions
        .get(&name)
        .ok_or_else(|| format!("没有名为 {name} 的会话"))?;
    if !session.is_running() {
        return Err(format!("会话 {name} 已结束，无法写入标准输入"));
    }
    let mut bytes = input.as_bytes().to_vec();
    if !args.raw && !input.ends_with('\n') {
        bytes.push(b'\n');
    }
    let written = bytes.len();
    session.send_input(bytes)?;
    Ok(format!("已向会话 {name} 写入 {written} 字节"))
}

async fn kill(
    service: &Service,
    state: &Arc<TenantState>,
    args: &ShellArgs,
) -> Result<String, String> {
    let name = session_name(args)?;
    let session = state
        .sessions
        .get(&name)
        .ok_or_else(|| format!("没有名为 {name} 的会话"))?;
    let was_running = session.is_running();
    service
        .backend()
        .kill_process_group(&session.container, &session.pid_file)
        .await
        .map_err(|error| format!("结束会话 {name} 失败: {error}"))?;
    state.sessions.remove(&name);
    if was_running {
        Ok(format!("已结束会话 {name}"))
    } else {
        Ok(format!("会话 {name} 此前已结束，已从会话表移除"))
    }
}

fn list(state: &Arc<TenantState>) -> Result<String, String> {
    let sessions = state.sessions.list();
    if sessions.is_empty() {
        return Ok("没有会话".to_string());
    }
    let mut text = String::new();
    for session in sessions {
        let status = match session.status() {
            SessionStatus::Running => "running".to_string(),
            SessionStatus::Exited(Some(code)) => format!("exited({code})"),
            SessionStatus::Exited(None) => "exited".to_string(),
        };
        text.push_str(&format!("{}\tbackground\t{status}\n", session.name));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::backend::ContainerBackend;
    use crate::backend::mock::{MockBackend, MockPlan};
    use crate::service::Service;
    use crate::test_util::{TempDir, test_config};

    async fn setup() -> (TempDir, Arc<MockBackend>, Service, Arc<TenantState>) {
        let dir = TempDir::new("shell");
        let backend = Arc::new(MockBackend::new());
        let service = Service::new(test_config(&dir), backend.clone()).unwrap();
        let state = service.ensure_ready("alice").await.unwrap();
        (dir, backend, service, state)
    }

    fn args(action: ShellAction) -> ShellArgs {
        ShellArgs {
            action,
            command: None,
            mode: ShellMode::Background,
            session: None,
            timeout_secs: None,
            input: None,
            raw: false,
            lines: None,
        }
    }

    async fn wait_until(mut check: impl FnMut() -> bool) {
        for _ in 0..200 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("等待条件超时");
    }

    async fn wait_output(
        service: &Service,
        state: &Arc<TenantState>,
        session: &str,
        needle: &str,
    ) -> String {
        let mut last = String::new();
        for _ in 0..200 {
            let mut request = args(ShellAction::Output);
            request.session = Some(session.to_string());
            request.lines = Some(500);
            last = execute(service, state, request).await.unwrap();
            if last.contains(needle) {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        last
    }

    #[tokio::test]
    async fn 参数校验报清晰错误() {
        let (_dir, _backend, service, state) = setup().await;

        let request = args(ShellAction::Run);
        let error = execute(&service, &state, request).await.unwrap_err();
        assert!(error.contains("command"), "实际: {error}");

        let mut request = args(ShellAction::Run);
        request.command = Some("   ".to_string());
        assert!(execute(&service, &state, request).await.is_err());

        let request = args(ShellAction::Output);
        let error = execute(&service, &state, request).await.unwrap_err();
        assert!(error.contains("没有名为 default"), "实际: {error}");

        let request = args(ShellAction::Send);
        let error = execute(&service, &state, request).await.unwrap_err();
        assert!(error.contains("input"), "实际: {error}");

        let request = args(ShellAction::Kill);
        let error = execute(&service, &state, request).await.unwrap_err();
        assert!(error.contains("没有名为 default"), "实际: {error}");

        let mut request = args(ShellAction::Run);
        request.command = Some("echo x".to_string());
        request.session = Some("bad/name".to_string());
        let error = execute(&service, &state, request).await.unwrap_err();
        assert!(error.contains("会话名"), "实际: {error}");

        let request = args(ShellAction::List);
        assert_eq!(
            execute(&service, &state, request).await.unwrap(),
            "没有会话"
        );
    }

    #[tokio::test]
    async fn 会话名校验() {
        assert_eq!(validate_session_name("").unwrap(), "default");
        assert_eq!(validate_session_name(" s1 ").unwrap(), "s1");
        assert_eq!(validate_session_name("a_b-c.1").unwrap(), "a_b-c.1");
        assert!(validate_session_name("a/b").is_err());
    }

    #[test]
    fn 默认模式是后台且拒绝未知字段() {
        let args: ShellArgs =
            serde_json::from_value(serde_json::json!({"action": "run", "command": "echo hi"}))
                .unwrap();
        assert_eq!(args.mode, ShellMode::Background);
        assert!(
            serde_json::from_value::<ShellArgs>(serde_json::json!({
                "action": "run",
                "command": "echo hi",
                "tenant": "bob"
            }))
            .is_err()
        );
    }

    #[tokio::test]
    async fn 前台命令报告退出码与输出() {
        let (_dir, backend, service, state) = setup().await;
        backend.add_plan("echo hi", MockPlan::outputs("hi\n", "err\n", 3));

        let mut request = args(ShellAction::Run);
        request.command = Some("echo hi".to_string());
        request.mode = ShellMode::Foreground;
        let text = execute(&service, &state, request).await.unwrap();
        assert!(text.contains("退出码: 3"), "实际: {text}");
        assert!(text.contains("标准输出:\nhi"), "实际: {text}");
        assert!(text.contains("标准错误:\nerr"), "实际: {text}");
        assert!(backend.kill_calls().is_empty());

        let mut request = args(ShellAction::Run);
        request.command = Some("true".to_string());
        request.mode = ShellMode::Foreground;
        let text = execute(&service, &state, request).await.unwrap();
        assert!(text.contains("退出码: 0"), "实际: {text}");
        assert!(text.contains("没有输出"), "实际: {text}");
    }

    #[tokio::test]
    async fn 前台超时为_0_表示不限() {
        let (_dir, backend, service, state) = setup().await;
        backend.add_plan("echo slow", MockPlan::outputs("ok\n", "", 0));

        let mut request = args(ShellAction::Run);
        request.command = Some("echo slow".to_string());
        request.mode = ShellMode::Foreground;
        request.timeout_secs = Some(0);
        let text = execute(&service, &state, request).await.unwrap();
        assert!(text.contains("退出码: 0"), "实际: {text}");
        assert!(backend.kill_calls().is_empty());
    }

    #[tokio::test]
    async fn 前台超时会杀掉容器内进程组() {
        let (_dir, backend, service, state) = setup().await;
        backend.add_plan("sleep 100", MockPlan::hang());

        let mut request = args(ShellAction::Run);
        request.command = Some("sleep 100".to_string());
        request.mode = ShellMode::Foreground;
        request.timeout_secs = Some(1);
        let text = execute(&service, &state, request).await.unwrap();
        assert!(text.contains("超过 1 秒"), "实际: {text}");
        let kills = backend.kill_calls();
        assert_eq!(kills.len(), 1);
        assert_eq!(kills[0].0, "boxes-alice");
        assert!(kills[0].1.starts_with("/tmp/boxes-") && kills[0].1.ends_with("/pid"));
        assert_eq!(backend.running_execs(), 0);
    }

    #[tokio::test]
    async fn 取消前台命令会杀掉容器内进程组() {
        let (_dir, backend, service, state) = setup().await;
        backend.add_plan("sleep 100", MockPlan::hang());

        let mut request = args(ShellAction::Run);
        request.command = Some("sleep 100".to_string());
        request.mode = ShellMode::Foreground;
        let cancel = core::Cancel::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let started = std::time::Instant::now();
        let error = execute_cancellable(&service, &state, request, &cancel)
            .await
            .unwrap_err();
        assert!(error.contains("取消"), "实际: {error}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "取消应尽快返回，耗时 {:?}",
            started.elapsed()
        );
        let kills = backend.kill_calls();
        assert_eq!(kills.len(), 1);
        assert_eq!(kills[0].0, "boxes-alice");
        assert_eq!(backend.running_execs(), 0);
    }

    #[tokio::test]
    async fn 后台会话可读可写可杀() {
        let (_dir, backend, service, state) = setup().await;
        backend.add_plan("cat", MockPlan::hang());

        let mut start = args(ShellAction::Run);
        start.command = Some("cat".to_string());
        start.session = Some("s1".to_string());
        let reply = execute(&service, &state, start.clone()).await.unwrap();
        assert!(reply.contains("会话 s1"), "实际: {reply}");
        let exec_id = backend.last_exec_id().unwrap();
        assert_eq!(backend.running_execs(), 1);

        assert!(backend.push_output(
            &exec_id,
            LogOutput::StdOut {
                message: b"one\ntwo\n".to_vec().into()
            }
        ));
        let out = wait_output(&service, &state, "s1", "two").await;
        assert!(out.contains("one"), "实际: {out}");
        assert!(out.contains("two"), "实际: {out}");

        let mut short = args(ShellAction::Output);
        short.session = Some("s1".to_string());
        short.lines = Some(1);
        assert_eq!(execute(&service, &state, short).await.unwrap(), "two");

        let mut send = args(ShellAction::Send);
        send.session = Some("s1".to_string());
        send.input = Some("abc".to_string());
        let reply = execute(&service, &state, send).await.unwrap();
        assert!(reply.contains("写入"), "实际: {reply}");
        wait_until(|| backend.stdin_bytes(&exec_id) == b"abc\n").await;

        let mut raw = args(ShellAction::Send);
        raw.session = Some("s1".to_string());
        raw.input = Some("x".to_string());
        raw.raw = true;
        execute(&service, &state, raw).await.unwrap();
        wait_until(|| backend.stdin_bytes(&exec_id).ends_with(b"abc\nx")).await;

        let list = execute(&service, &state, args(ShellAction::List))
            .await
            .unwrap();
        assert!(list.contains("s1\tbackground\trunning"), "实际: {list}");

        let error = execute(&service, &state, start).await.unwrap_err();
        assert!(error.contains("正在运行"), "实际: {error}");

        let mut kill = args(ShellAction::Kill);
        kill.session = Some("s1".to_string());
        let reply = execute(&service, &state, kill).await.unwrap();
        assert!(reply.contains("已结束会话 s1"), "实际: {reply}");
        assert_eq!(backend.kill_calls().len(), 1);
        assert_eq!(backend.running_execs(), 0);
        assert_eq!(
            execute(&service, &state, args(ShellAction::List))
                .await
                .unwrap(),
            "没有会话"
        );
    }

    #[tokio::test]
    async fn 后台会话结束后可读退出码并可同名重启() {
        let (_dir, backend, service, state) = setup().await;
        backend.add_plan("worker", MockPlan::hang());

        let mut start = args(ShellAction::Run);
        start.command = Some("worker".to_string());
        start.session = Some("job".to_string());
        execute(&service, &state, start.clone()).await.unwrap();
        let exec_id = backend.last_exec_id().unwrap();
        assert!(backend.push_output(
            &exec_id,
            LogOutput::StdOut {
                message: b"done\n".to_vec().into()
            }
        ));
        backend.finish_exec(&exec_id, 7);

        let out = wait_output(&service, &state, "job", "退出码 7").await;
        assert!(out.contains("done"), "实际: {out}");
        assert!(out.contains("[会话已结束，退出码 7]"), "实际: {out}");
        let list = execute(&service, &state, args(ShellAction::List))
            .await
            .unwrap();
        assert!(list.contains("exited(7)"), "实际: {list}");

        // 同名重启：结束的会话允许被替换。
        let mut again = args(ShellAction::Run);
        again.command = Some("worker".to_string());
        again.session = Some("job".to_string());
        execute(&service, &state, again).await.unwrap();
        assert_eq!(backend.running_execs(), 1);
    }

    #[test]
    fn 输出取尾部若干行() {
        assert_eq!(render_tail(b"a\nb\nc\nd\n", Some(2)), "c\nd");
        assert_eq!(
            render_tail(b"0123456789abcdefghij", Some(10)),
            "0123456789abcdefghij"
        );
        assert_eq!(render_tail(b"", Some(5)), "");
        // 不给行数就返回全部，不做人为截断。
        let many: String = (0..300).map(|index| format!("line-{index}\n")).collect();
        let all = render_tail(many.as_bytes(), None);
        assert_eq!(all.lines().count(), 300);
        assert!(all.ends_with("line-299"));
    }

    #[test]
    fn 输出缓冲有界只保留尾部() {
        let mut buffer = BoundedOutput::new();
        buffer.push(&vec![b'a'; OUTPUT_MEMORY_LIMIT_BYTES]);
        assert_eq!(buffer.dropped(), 0);
        buffer.push(b"TAIL");
        let kept = buffer.snapshot();
        assert_eq!(kept.len(), OUTPUT_MEMORY_LIMIT_BYTES);
        assert_eq!(buffer.dropped(), 4);
        assert!(kept.ends_with(b"TAIL"));
        // 一次塞入超过上限的数据，也只保留尾部。
        let mut buffer = BoundedOutput::new();
        let mut big = vec![b'x'; OUTPUT_MEMORY_LIMIT_BYTES + 10];
        big[OUTPUT_MEMORY_LIMIT_BYTES..].copy_from_slice(b"0123456789");
        buffer.push(&big);
        assert_eq!(buffer.dropped(), 10);
        let kept = buffer.snapshot();
        assert_eq!(kept.len(), OUTPUT_MEMORY_LIMIT_BYTES);
        assert!(kept.ends_with(b"0123456789"));
    }

    #[tokio::test]
    async fn 后台输出超过内存上限时只保留尾部并标注丢弃() {
        let (_dir, backend, service, state) = setup().await;
        backend.add_plan("noisy", MockPlan::hang());
        let mut start = args(ShellAction::Run);
        start.command = Some("noisy".to_string());
        start.session = Some("big".to_string());
        execute(&service, &state, start).await.unwrap();
        let exec_id = backend.last_exec_id().unwrap();
        assert!(backend.push_output(
            &exec_id,
            LogOutput::StdOut {
                message: vec![b'a'; OUTPUT_MEMORY_LIMIT_BYTES + 10].into()
            }
        ));
        assert!(backend.push_output(
            &exec_id,
            LogOutput::StdOut {
                message: b"TAIL-END".to_vec().into()
            }
        ));
        let mut request = args(ShellAction::Output);
        request.session = Some("big".to_string());
        let out = wait_output(&service, &state, "big", "TAIL-END").await;
        assert!(out.contains("内存上限"), "实际: {out}");
        assert!(out.ends_with("TAIL-END"), "实际: {out}");
    }

    #[tokio::test]
    async fn 检退出码轮询响应取消() {
        let (_dir, backend, _service, _state) = setup().await;
        backend.add_plan("sleep 100", MockPlan::hang());
        let handle = backend
            .start_exec(
                "boxes-alice",
                exec_request(vec!["sleep 100".to_string()], false),
            )
            .await
            .unwrap();
        let cancel = core::Cancel::new();
        cancel.cancel();
        let started = std::time::Instant::now();
        let error = tokio::time::timeout(
            Duration::from_secs(1),
            inspect_exit(backend.as_ref(), &handle.exec_id, Some(&cancel)),
        )
        .await
        .expect("取消后 inspect_exit 应尽快返回")
        .unwrap_err();
        assert!(error.to_string().contains("取消"), "实际: {error}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn 取消落在_start_exec_期间也会杀进程组() {
        for mode in [ShellMode::Foreground, ShellMode::Background] {
            let (_dir, backend, service, state) = setup().await;
            backend.add_plan("slow-start", MockPlan::start_hang());
            let mut request = args(ShellAction::Run);
            request.command = Some("slow-start".to_string());
            request.mode = mode;
            let cancel = core::Cancel::new();
            let trigger = cancel.clone();
            let watch = Arc::clone(&backend);
            tokio::spawn(async move {
                for _ in 0..200 {
                    if watch.start_attempts() >= 1 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                trigger.cancel();
            });
            let error = execute_cancellable(&service, &state, request, &cancel)
                .await
                .unwrap_err();
            assert!(error.contains("取消"), "模式 {mode:?}: {error}");
            wait_until(|| !backend.kill_calls().is_empty()).await;
            assert_eq!(backend.kill_calls().len(), 1);
            assert_eq!(backend.running_execs(), 0);
        }
    }

    #[tokio::test]
    async fn 容器消失时_exec_重试一次_ensure_ready() {
        let (_dir, backend, service, state) = setup().await;
        backend.add_plan("echo retry", MockPlan::stdout("ok\n", 0));
        backend.add_plan("worker", MockPlan::hang());

        // 竞态：ensure_ready 快路径刚确认容器运行，容器就被外部删除。
        backend.remove_container("boxes-alice").await.unwrap();
        let mut request = args(ShellAction::Run);
        request.command = Some("echo retry".to_string());
        request.mode = ShellMode::Foreground;
        let text = execute(&service, &state, request).await.unwrap();
        assert!(text.contains("退出码: 0"), "实际: {text}");
        assert!(text.contains("ok"), "实际: {text}");
        assert_eq!(backend.creates(), 2);

        backend.remove_container("boxes-alice").await.unwrap();
        let mut start = args(ShellAction::Run);
        start.command = Some("worker".to_string());
        start.session = Some("job".to_string());
        let reply = execute(&service, &state, start).await.unwrap();
        assert!(reply.contains("会话 job"), "实际: {reply}");
        assert_eq!(backend.creates(), 3);
        assert_eq!(backend.running_execs(), 1);
    }

    #[tokio::test]
    async fn 取消时_kill_guard_会尽力清理进程组() {
        let (_dir, backend, _service, _state) = setup().await;
        let dyn_backend: Arc<dyn ContainerBackend> = backend.clone();
        let guard = KillGuard {
            backend: dyn_backend,
            container: "boxes-alice".to_string(),
            pid_file: "/tmp/boxes-x/pid".to_string(),
            armed: true,
        };
        drop(guard);
        wait_until(|| backend.kill_calls().len() == 1).await;
        assert_eq!(backend.kill_calls()[0].1, "/tmp/boxes-x/pid");
    }
}
