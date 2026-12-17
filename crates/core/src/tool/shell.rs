//! shell 工具：调用系统自带的外壳。
//!
//! 自动探测默认外壳：Unix 先看 `$SHELL`，再退到 bash / zsh / sh；
//! Windows 先看 `pwsh`，再退到 `powershell` 与 `cmd`。
//!
//! 默认后台运行：`mode=background` 启动后立刻返回，输出写进日志文件，
//! 之后可以读输出、写输入、结束会话。需要等待命令结果的调用方显式指定
//! `mode=foreground`；可以用 `timeout_secs` 指定等待上限，不填或填 `0` 都
//! 表示一直等。
//!
//! 后台会话日志按当前用户 uid 隔离在 `the-iris-shell-<uid>` 目录（只给当前
//! 用户，日志文件 `O_NOFOLLOW` 打开），不共享别的用户的临时目录。每个 shell
//! 在独立进程组里启动，kill 与前台超时杀整个进程组，不把孙进程留成孤儿。
//! 已经退出的后台会话条目在下一次访问会话表时回收；`output` 仍先取到日志
//! 路径再回收，所以那次调用依旧返回输出。
//!
//! 一个工具多个动作：`run` / `output` / `send` / `kill` / `list`。

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use rig_core::completion::message::ToolName;
use rig_core::schemars::JsonSchema;
use rig_core::tool::args_schema;
use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use rig_core::wasm_compat::WasmBoxedFuture;
use rustix::fs::OFlags;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex;

/// 工具名。
pub const NAME: &str = "shell";

/// 一次调用要做的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// 执行命令。
    Run,
    /// 读取会话输出。
    Output,
    /// 往会话写一行。
    Send,
    /// 结束会话。
    Kill,
    /// 列出会话。
    List,
}

/// 命令怎么跑。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// 后台运行，启动后立刻返回，输出写日志文件。这是默认方式。
    #[default]
    Background,
    /// 等命令结束，取回退出码与输出。只有调用方明确要求时才用。
    Foreground,
}

/// 工具参数。
#[derive(Debug, Deserialize, JsonSchema)]
struct Args {
    /// 要做的事。
    action: Action,
    /// 要执行的命令，action=run 时必填。
    #[serde(default)]
    command: Option<String>,
    /// 命令怎么跑，默认 background（启动后立刻返回）。
    #[serde(default)]
    mode: Mode,
    /// 后台会话名，默认 default。
    #[serde(default)]
    session: Option<String>,
    /// mode=foreground 时的等待上限，秒；不填或填 0 都表示一直等。
    #[serde(default)]
    timeout_secs: Option<u64>,
    /// action=send 要写入的内容。
    #[serde(default)]
    input: Option<String>,
    /// action=output 取最后多少行；不填返回全部。
    #[serde(default)]
    lines: Option<usize>,
}

/// 探测到的外壳。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shell {
    /// bash。
    Bash(PathBuf),
    /// zsh。
    Zsh(PathBuf),
    /// 其它 POSIX shell。
    Sh(PathBuf),
    /// PowerShell（pwsh 或 powershell）。
    PowerShell(PathBuf),
    /// cmd.exe。
    Cmd(PathBuf),
}

impl Shell {
    /// 探测系统默认外壳。
    pub fn detect() -> Self {
        #[cfg(windows)]
        {
            if let Some(path) = find(&["pwsh.exe", "pwsh"]) {
                return Self::PowerShell(path);
            }
            if let Some(path) = find(&["powershell.exe", "powershell"]) {
                return Self::PowerShell(path);
            }
            return Self::Cmd(PathBuf::from("cmd.exe"));
        }

        #[cfg(not(windows))]
        {
            if let Some(shell) = std::env::var_os("SHELL") {
                let path = PathBuf::from(shell);
                if path.is_file() {
                    return Self::from_path(path);
                }
            }
            for candidate in [
                "/bin/bash",
                "/usr/bin/bash",
                "/bin/zsh",
                "/usr/bin/zsh",
                "/bin/sh",
            ] {
                let path = PathBuf::from(candidate);
                if path.is_file() {
                    return Self::from_path(path);
                }
            }
            Self::Sh(PathBuf::from("/bin/sh"))
        }
    }

    /// 按可执行文件名归类。
    pub fn from_path(path: PathBuf) -> Self {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        match name.as_str() {
            "bash" | "bash.exe" => Self::Bash(path),
            "zsh" | "zsh.exe" => Self::Zsh(path),
            "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" => Self::PowerShell(path),
            "cmd" | "cmd.exe" => Self::Cmd(path),
            _ => Self::Sh(path),
        }
    }

    /// 外壳名字，给人看。
    pub fn name(&self) -> &'static str {
        match self {
            Self::Bash(_) => "bash",
            Self::Zsh(_) => "zsh",
            Self::Sh(_) => "sh",
            Self::PowerShell(_) => "powershell",
            Self::Cmd(_) => "cmd",
        }
    }

    /// 可执行文件路径。
    pub fn path(&self) -> &Path {
        match self {
            Self::Bash(path)
            | Self::Zsh(path)
            | Self::Sh(path)
            | Self::PowerShell(path)
            | Self::Cmd(path) => path,
        }
    }

    /// 执行一段脚本要带的参数，脚本本身接在最后。
    pub fn flags(&self) -> &'static [&'static str] {
        match self {
            Self::Bash(_) | Self::Zsh(_) | Self::Sh(_) => &["-lc"],
            Self::PowerShell(_) => &["-NoLogo", "-NoProfile", "-Command"],
            Self::Cmd(_) => &["/C"],
        }
    }

    /// 把这段脚本建一个待执行的命令。
    pub fn command(&self, script: &str) -> Command {
        let mut command = Command::new(self.path());
        command.args(self.flags()).arg(script);
        command.kill_on_drop(true);
        // 每个 shell 进自己的进程组（pgid = 子进程 pid）：kill 与超时能
        // 杀整个组，孙进程不会孤儿化继续跑。
        #[cfg(unix)]
        command.process_group(0);
        command
    }
}

/// 后台进程的句柄。
struct Background {
    child: Child,
    /// 每个会话自己的 stdin 锁：写管道可能阻塞（子进程不读 stdin），
    /// 不能在全局会话表的锁里等。
    stdin: Option<Arc<Mutex<ChildStdin>>>,
    log: PathBuf,
}

impl Drop for Background {
    fn drop(&mut self) {
        // 会话从表里移除（工具被丢弃等）且子进程还在跑时，杀掉整个进程组，
        // 不只杀直接子进程，避免孙进程成孤儿。
        if matches!(self.child.try_wait(), Ok(None)) {
            kill_group_of(&self.child);
        }
    }
}

/// 前台命令的进程组守卫：工具 future 被 drop（例如推理取消）时也杀整个进程组。
struct ProcessGroupGuard(Option<u32>);

impl ProcessGroupGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        kill_pid_group(self.0);
    }
}

/// shell 工具本体。会话表在多个调用之间共享。
pub struct ShellTool {
    shell: Shell,
    sessions: Mutex<HashMap<String, Background>>,
}

impl ShellTool {
    /// 用探测到的默认外壳。
    pub fn new() -> Arc<Self> {
        Self::with_shell(Shell::detect())
    }

    /// 用指定外壳。
    pub fn with_shell(shell: Shell) -> Arc<Self> {
        Arc::new(Self {
            shell,
            sessions: Mutex::new(HashMap::new()),
        })
    }

    /// 包成 rig 的工具。
    pub fn tool(self: &Arc<Self>) -> DynamicTool {
        let inner = Arc::clone(self);
        DynamicTool::new(
            ToolName::new(NAME).unwrap_or_else(|_| unreachable!("工具名不为空")),
            DESCRIPTION,
            args_schema::<Args>(),
            move |arguments: Value| -> WasmBoxedFuture<
                'static,
                Result<ToolOutput, ToolExecutionError>,
            > {
                let inner = Arc::clone(&inner);
                Box::pin(async move {
                    let args: Args = serde_json::from_value(arguments).map_err(|error| {
                        ToolExecutionError::other(format!("参数不合法: {error}"))
                    })?;
                    inner
                        .execute(args)
                        .await
                        .map(ToolOutput::text)
                })
            },
        )
    }

    // -- 动作 --------------------------------------------------------------

    async fn execute(&self, args: Args) -> Result<String, ToolExecutionError> {
        match args.action {
            Action::Run => self.run(&args).await,
            Action::Output => self.output(&args).await,
            Action::Send => self.send(&args).await,
            Action::Kill => self.kill(&args).await,
            Action::List => self.list().await,
        }
    }

    async fn run(&self, args: &Args) -> Result<String, ToolExecutionError> {
        let script = args
            .command
            .as_deref()
            .ok_or_else(|| failure("action=run 需要 command"))?;
        let session = session_name(args)?;
        let timeout = normalize_timeout(args.timeout_secs);

        match args.mode {
            Mode::Foreground => self.run_foreground(script, timeout).await,
            Mode::Background => {
                // 先查同名会话：同名且旧会话还在跑就拒绝，不静默顶掉旧句柄；
                // 旧会话已结束才能用同一个名字重开。
                // 锁一直握在手里，避免两个 run 同时看到同一个空名字。
                let mut sessions = self.sessions.lock().await;
                reap_ended(&mut sessions);
                if let Some(existing) = sessions.get_mut(&session)
                    && running(existing)
                {
                    return Err(failure(format!(
                        "会话 {session} 还在运行；先 action=kill 结束它，或换一个会话名"
                    )));
                }
                let (child, stdin, log) = self.spawn_background(script, &session).await?;
                sessions.insert(session.clone(), Background { child, stdin, log });
                Ok(format!(
                    "已在后台启动，会话 {session}。用 action=output 读输出，action=send 写输入，action=kill 结束。"
                ))
            }
        }
    }

    async fn output(&self, args: &Args) -> Result<String, ToolExecutionError> {
        let session = session_name(args)?;

        // 锁内只取日志路径并顺手回收已结束条目；整读日志在锁外。
        let log = {
            let mut sessions = self.sessions.lock().await;
            let log = match sessions.get(&session) {
                Some(background) => background.log.clone(),
                None => return Err(failure(format!("没有名为 {session} 的会话"))),
            };
            reap_ended(&mut sessions);
            log
        };
        let text = match tokio::fs::read_to_string(&log).await {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(failure(format!("读日志失败: {error}"))),
        };
        Ok(tail(&text, args.lines))
    }

    async fn send(&self, args: &Args) -> Result<String, ToolExecutionError> {
        let session = session_name(args)?;
        let input = args
            .input
            .as_deref()
            .ok_or_else(|| failure("action=send 需要 input"))?;

        // 会话表的锁只用来取该会话的 stdin 句柄；写管道在锁外，子进程不读
        // stdin 时阻塞在这里也不会卡住整个工具或其他会话。
        let stdin = {
            let mut sessions = self.sessions.lock().await;
            reap_ended(&mut sessions);
            match sessions.get(&session) {
                Some(background) => background.stdin.clone(),
                None => return Err(failure(format!("没有名为 {session} 的会话"))),
            }
        };
        let Some(stdin) = stdin else {
            return Err(failure("这个后台会话没有标准输入"));
        };
        let mut stdin = stdin.lock().await;
        stdin
            .write_all(input.as_bytes())
            .await
            .map_err(|error| failure(format!("写标准输入失败: {error}")))?;
        if !input.ends_with('\n') {
            stdin
                .write_all(b"\n")
                .await
                .map_err(|error| failure(format!("写标准输入失败: {error}")))?;
        }
        Ok(format!("已向会话 {session} 写入 {input}"))
    }

    async fn kill(&self, args: &Args) -> Result<String, ToolExecutionError> {
        let session = session_name(args)?;
        let Some(mut background) = self.sessions.lock().await.remove(&session) else {
            return Err(failure(format!("没有名为 {session} 的会话")));
        };

        kill_group_of(&background.child);
        let status = background.child.wait().await;
        Ok(match status {
            Ok(status) => format!("已结束后台会话 {session}，{status}"),
            Err(error) => format!("已发出结束信号，等待失败: {error}"),
        })
    }

    async fn list(&self) -> Result<String, ToolExecutionError> {
        let mut sessions = self.sessions.lock().await;
        reap_ended(&mut sessions);
        if sessions.is_empty() {
            return Ok("没有会话".to_string());
        }

        let mut entries: Vec<(&String, &mut Background)> = sessions.iter_mut().collect();
        entries.sort_by(|left, right| left.0.cmp(right.0));

        let mut text = String::new();
        for (name, background) in entries {
            let state = match background.child.try_wait() {
                Ok(None) => "running",
                _ => "ended",
            };
            text.push_str(&format!("{name}\tbackground\t{state}\n"));
        }
        Ok(text)
    }

    // -- 运行方式 ----------------------------------------------------------

    async fn run_foreground(
        &self,
        script: &str,
        timeout: Option<Duration>,
    ) -> Result<String, ToolExecutionError> {
        let mut command = self.shell.command(script);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = command
            .spawn()
            .map_err(|error| failure(format!("命令启动失败: {error}")))?;
        let pid = child.id();
        let mut group_guard = ProcessGroupGuard(pid);
        let mut waiting = Box::pin(child.wait_with_output());
        let report_output = |output: std::io::Result<std::process::Output>| match output {
            Ok(output) => Ok(report(
                output.status.code(),
                &String::from_utf8_lossy(&output.stdout),
                &String::from_utf8_lossy(&output.stderr),
            )),
            Err(error) => Err(failure(format!("命令启动失败: {error}"))),
        };
        match timeout {
            Some(limit) => match tokio::time::timeout(limit, waiting.as_mut()).await {
                Ok(output) => {
                    group_guard.disarm();
                    report_output(output)
                }
                Err(_) => {
                    kill_pid_group(pid);
                    group_guard.disarm();
                    // 给回收留一点宽限（只是清理，不是任务预算），不让清理
                    // 本身把调用方卡死。
                    let _ = tokio::time::timeout(Duration::from_secs(2), waiting.as_mut()).await;
                    Err(ToolExecutionError::timeout(format!(
                        "命令超过 {} 秒未结束，已终止。可以改用默认的后台模式，再用 action=output、action=send、action=kill 管理会话。",
                        limit.as_secs()
                    )))
                }
            },
            None => {
                let output = waiting.await;
                group_guard.disarm();
                report_output(output)
            }
        }
    }

    async fn spawn_background(
        &self,
        script: &str,
        session: &str,
    ) -> Result<(Child, Option<Arc<Mutex<ChildStdin>>>, PathBuf), ToolExecutionError> {
        let (dir, dir_path) = session_dir().await?;
        let log = dir_path.join(format!("{session}.log"));
        let stdout = open_log_file(&dir, session)?;
        let stderr = stdout
            .try_clone()
            .map_err(|error| failure(format!("复制日志句柄失败: {error}")))?;

        let mut command = self.shell.command(script);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));

        let mut child = command
            .spawn()
            .map_err(|error| failure(format!("启动失败: {error}")))?;
        let stdin = child.stdin.take().map(|stdin| Arc::new(Mutex::new(stdin)));
        Ok((child, stdin, log))
    }
}

/// 后台会话是否还在跑。`try_wait` 只是非阻塞探测，`Ok(None)` 表示还没退出。
fn running(background: &mut Background) -> bool {
    matches!(background.child.try_wait(), Ok(None))
}

/// 回收已经退出的会话条目，后台会话表不无限增长。
fn reap_ended(sessions: &mut HashMap<String, Background>) {
    sessions.retain(|_, background| running(background));
}

/// 统一的工具错误构造。
fn failure(message: impl Into<String>) -> ToolExecutionError {
    ToolExecutionError::other(message)
}

/// 超时秒数归一化：不填与 `0` 同义，都表示不设上限。
fn normalize_timeout(secs: Option<u64>) -> Option<Duration> {
    secs.filter(|secs| *secs > 0).map(Duration::from_secs)
}

/// 杀掉 shell 所在的进程组（子进程用 `process_group(0)` 启动，pgid 等于 pid）。
fn kill_pid_group(pid: Option<u32>) {
    let Some(pid) = pid.and_then(|pid| i32::try_from(pid).ok()) else {
        return;
    };
    let Some(pid) = rustix::process::Pid::from_raw(pid) else {
        return;
    };
    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
}

fn kill_group_of(child: &Child) {
    kill_pid_group(child.id());
}

/// 会话日志目录名：按当前用户 uid 隔离。
fn session_dir_name() -> String {
    format!("the-iris-shell-{}", rustix::process::getuid().as_raw())
}

/// 会话日志目录：返回已校验的目录 FD 与路径。
async fn session_dir() -> Result<(OwnedFd, PathBuf), ToolExecutionError> {
    tokio::task::spawn_blocking(|| prepare_session_dir_under(&std::env::temp_dir()))
        .await
        .map_err(|error| failure(format!("准备日志目录失败: {error}")))?
        .map_err(failure)
}

/// 建好并校验当前用户的日志目录，返回目录 FD 与路径。
///
/// 目录名按 uid 隔开；不存在时按 0700 创建，用 `O_NOFOLLOW | O_DIRECTORY`
/// 打开并 `fstat` 校验确实是目录、属主是当前用户，再收到 0700。不沿用
/// 别人占位的目录或符号链接。
fn prepare_session_dir_under(base: &Path) -> Result<(OwnedFd, PathBuf), String> {
    let dir = base.join(session_dir_name());
    match rustix::fs::mkdir(&dir, rustix::fs::Mode::from(0o700)) {
        Ok(()) => {}
        Err(rustix::io::Errno::EXIST) => {}
        Err(errno) => return Err(format!("建日志目录失败: {}", os_error(errno))),
    }
    let fd = rustix::fs::open(
        &dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|errno| format!("打开日志目录失败: {}", os_error(errno)))?;
    let stat = rustix::fs::fstat(&fd)
        .map_err(|errno| format!("读日志目录状态失败: {}", os_error(errno)))?;
    if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::Directory {
        return Err("日志目录不是目录".to_string());
    }
    let uid = rustix::process::getuid().as_raw();
    if stat.st_uid != uid {
        return Err(format!(
            "日志目录属主不是当前用户（{} != {uid}）",
            stat.st_uid
        ));
    }
    rustix::fs::fchmod(&fd, rustix::fs::Mode::from(0o700))
        .map_err(|errno| format!("收紧日志目录权限失败: {}", os_error(errno)))?;
    Ok((fd, dir))
}

fn os_error(errno: rustix::io::Errno) -> std::io::Error {
    std::io::Error::from_raw_os_error(errno.raw_os_error())
}

/// 在已校验的日志目录内以 `O_NOFOLLOW` 打开会话日志文件（不存在则按 0600 创建）。
///
/// 日志文件被换成符号链接时拒绝，不跟随链接写到目录外。
fn open_log_file(dir: &OwnedFd, session: &str) -> Result<File, ToolExecutionError> {
    let name = format!("{session}.log");
    let fd = rustix::fs::openat(
        dir,
        name.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        rustix::fs::Mode::from(0o600),
    )
    .map_err(|errno| failure(format!("建日志失败: {}", os_error(errno))))?;
    Ok(File::from(fd))
}

/// 工具描述。
const DESCRIPTION: &str = "\
在系统外壳里执行命令、管理后台会话。\
action=run 默认在后台启动并立刻返回，用 action=output 读输出、action=send 写输入、\
action=kill 结束会话、action=list 列出会话；需要等待命令结束时可显式指定 mode=foreground（可用 timeout_secs 指定等待上限，0 或不填表示不限）。";

fn session_name(args: &Args) -> Result<String, ToolExecutionError> {
    let name = args
        .session
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("default");
    let valid = name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    if valid {
        Ok(name.to_string())
    } else {
        Err(ToolExecutionError::invalid_args(format!(
            "会话名不合法：{name}（只允许 ASCII 字母、数字、- 与 _）"
        )))
    }
}

/// 取最后若干行。
fn tail(text: &str, lines: Option<usize>) -> String {
    match lines {
        Some(lines) => text
            .lines()
            .rev()
            .take(lines)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n"),
        None => text.to_string(),
    }
}

/// 前台命令的报告。
///
/// 报告会变成树上的叶子，只留有信息量的行：成功且只有一路输出时直接给内容；
/// 只有失败才报退出码；两路都有输出才加流标签。
fn report(code: Option<i32>, stdout: &str, stderr: &str) -> String {
    let out = stdout.trim_end();
    let err = stderr.trim_end();
    let failed = code != Some(0);
    let mut text = String::new();
    if failed {
        text.push_str(&format!(
            "退出码: {}\n",
            code.map_or_else(|| "被信号终止".to_string(), |code| code.to_string())
        ));
    }
    match (out.is_empty(), err.is_empty()) {
        (true, true) => {
            if !failed {
                text.push_str("没有输出\n");
            }
        }
        (false, true) => text.push_str(&format!("{out}\n")),
        (true, false) => text.push_str(&format!("{err}\n")),
        (false, false) => text.push_str(&format!("标准输出:\n{out}\n标准错误:\n{err}\n")),
    }
    text
}

#[cfg(windows)]
fn find(names: &[&str]) -> Option<PathBuf> {
    use std::env;

    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn args(action: Action) -> Args {
        Args {
            action,
            command: None,
            mode: Mode::default(),
            session: None,
            timeout_secs: Some(15),
            input: None,
            lines: Some(50),
        }
    }

    #[test]
    fn 默认后台且描述不再提终端() {
        assert_eq!(Mode::default(), Mode::Background);
        let parameters = args_schema::<Args>();
        // 枚举取值由 schemars 生成为 oneOf 里的 const，与手写 enum 等价。
        let modes: Vec<&str> = parameters["properties"]["mode"]["oneOf"]
            .as_array()
            .expect("mode 取值")
            .iter()
            .filter_map(|item| item["const"].as_str())
            .collect();
        assert_eq!(modes, ["background", "foreground"]);
        assert_eq!(parameters["additionalProperties"], json!(false));
        assert_eq!(parameters["required"], json!(["action"]));
        assert!(!DESCRIPTION.contains("terminal"));
        assert!(!parameters.to_string().contains("terminal"));
    }

    /// 不带 mode 的 run 默认后台：启动后立刻返回，不阻塞调用方。
    #[tokio::test]
    async fn 默认_run_不阻塞() {
        let tool = ShellTool::new();
        let name = format!("iris-default-bg-{}", std::process::id());
        let mut start = args(Action::Run);
        start.command = Some("sleep 30".to_string());
        start.session = Some(name.clone());

        let started = std::time::Instant::now();
        let text = tool.execute(start).await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "默认 run 必须立刻返回，实际耗时 {:?}",
            started.elapsed()
        );
        assert!(text.contains("已在后台启动"), "实际: {text}");

        let mut stop = args(Action::Kill);
        stop.session = Some(name);
        tool.execute(stop).await.unwrap();
    }

    #[tokio::test]
    async fn 前台报告按退出码与输出分档() {
        let tool = ShellTool::new();

        // 失败且两路都有输出：退出码与两个流标签都在。
        let mut request = args(Action::Run);
        request.mode = Mode::Foreground;
        request.command = Some("echo 你好; echo 出错 >&2; exit 3".to_string());
        let text = tool.execute(request).await.unwrap();
        assert!(text.contains("退出码: 3"), "实际: {text}");
        assert!(text.contains("标准输出:"), "实际: {text}");
        assert!(text.contains("标准错误:"), "实际: {text}");
        assert!(text.contains("你好"), "实际: {text}");
        assert!(text.contains("出错"), "实际: {text}");

        // 成功且只有一路输出：不报退出码，也不加流标签。
        let mut request = args(Action::Run);
        request.mode = Mode::Foreground;
        request.command = Some("echo 甲; echo 乙".to_string());
        let text = tool.execute(request).await.unwrap();
        assert_eq!(text.trim_end(), "甲\n乙", "实际: {text}");
    }

    #[tokio::test]
    async fn 前台超时算超时错误且杀进程组() {
        let tool = ShellTool::new();
        let mut request = args(Action::Run);
        request.mode = Mode::Foreground;
        request.command = Some("tail -f /dev/null".to_string());
        request.timeout_secs = Some(1);

        let error = tool.execute(request).await.unwrap_err();

        assert_eq!(error.kind().as_str(), "timeout", "实际: {error:?}");
        assert!(error.to_string().contains("超过 1 秒"), "实际: {error}");
    }

    /// 前台超时杀掉整个进程组，孙进程不孤儿化。
    #[cfg(unix)]
    #[tokio::test]
    async fn 前台超时杀掉进程组里的孙进程() {
        let tool = ShellTool::new();
        let pid_file = std::env::temp_dir().join(format!(
            "the-iris-shell-grandchild-{}.pid",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&pid_file);

        let mut request = args(Action::Run);
        request.mode = Mode::Foreground;
        request.command = Some(format!("sleep 30 & echo $! > {}; wait", pid_file.display()));
        request.timeout_secs = Some(1);
        let error = tool.execute(request).await.unwrap_err();
        assert_eq!(error.kind().as_str(), "timeout", "实际: {error:?}");

        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let _ = std::fs::remove_file(&pid_file);
        let mut gone = false;
        for _ in 0..40 {
            if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(gone, "孙进程 {pid} 应随进程组被杀掉，而不是成了孤儿");
    }

    #[tokio::test]
    async fn 前台超时零与不填都表示不设上限() {
        let tool = ShellTool::new();
        let mut request = args(Action::Run);
        request.mode = Mode::Foreground;
        request.command = Some("echo 好".to_string());
        request.timeout_secs = Some(0);
        let text = tool.execute(request).await.unwrap();
        assert_eq!(text.trim_end(), "好");

        assert_eq!(normalize_timeout(None), None);
        assert_eq!(normalize_timeout(Some(0)), None);
        assert_eq!(normalize_timeout(Some(3)), Some(Duration::from_secs(3)));
    }

    /// 子进程不读 stdin 时，写管道会阻塞；不能因此卡住整个会话表。
    #[tokio::test]
    async fn 写输入阻塞时不卡住会话表() {
        let tool = ShellTool::new();
        let name = format!("iris-blocked-{}", std::process::id());
        let mut start = args(Action::Run);
        start.command = Some("sleep 30".to_string());
        start.session = Some(name.clone());
        tool.execute(start).await.unwrap();

        let sender_tool = Arc::clone(&tool);
        let sender_name = name.clone();
        let sender = tokio::spawn(async move {
            let mut send = args(Action::Send);
            send.session = Some(sender_name);
            // 1 MiB 超过管道缓冲，子进程不读就写不动。
            send.input = Some("x".repeat(1 << 20));
            sender_tool.execute(send).await
        });

        let list = tokio::time::timeout(Duration::from_secs(2), async {
            let mut list = args(Action::List);
            list.action = Action::List;
            tool.execute(list).await
        })
        .await
        .expect("会话表不应被写输入的 await 锁住")
        .unwrap();
        assert!(list.contains(&name), "实际: {list}");

        // 结束会话释放管道，发送任务随之收手。
        let mut stop = args(Action::Kill);
        stop.session = Some(name);
        tool.execute(stop).await.unwrap();
        sender.abort();
    }

    /// 已结束的后台会话条目在访问会话表时被回收。
    #[tokio::test]
    async fn 已结束的后台会话会被回收() {
        let tool = ShellTool::new();
        let name = format!("iris-reap-bg-{}", std::process::id());
        let mut start = args(Action::Run);
        start.command = Some("echo 完了".to_string());
        start.session = Some(name.clone());
        tool.execute(start).await.unwrap();

        let text = wait_for(&tool, &name, "完了").await;
        assert!(text.contains("完了"), "实际: {text}");

        let mut gone = false;
        for _ in 0..40 {
            let mut list = args(Action::List);
            list.action = Action::List;
            if tool.execute(list).await.unwrap().trim() == "没有会话" {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(gone, "结束的会话应从会话表里回收");
    }

    #[tokio::test]
    async fn 后台会话可读可写可杀() {
        let tool = ShellTool::new();
        let name = format!("iris-test-bg-{}", std::process::id());
        let mut start = args(Action::Run);
        start.command = Some("cat".to_string());
        start.session = Some(name.clone());
        let started = tool.execute(start).await.unwrap();
        assert!(started.contains("已在后台启动"), "实际: {started}");

        let mut send = args(Action::Send);
        send.session = Some(name.clone());
        send.input = Some("喂".to_string());
        tool.execute(send).await.unwrap();
        let text = wait_for(&tool, &name, "喂").await;
        assert!(text.contains("喂"), "实际: {text}");

        let mut list = args(Action::List);
        list.action = Action::List;
        assert!(tool.execute(list).await.unwrap().contains(&name));

        let mut stop = args(Action::Kill);
        stop.session = Some(name);
        tool.execute(stop).await.unwrap();

        let mut list = args(Action::List);
        list.action = Action::List;
        assert_eq!(tool.execute(list).await.unwrap().trim(), "没有会话");
    }

    /// 同名会话还在跑时拒绝，不静默顶掉旧句柄；先 kill 才能重开。
    #[tokio::test]
    async fn 同名会话在跑就拒绝() {
        let tool = ShellTool::new();
        let name = format!("iris-dup-bg-{}", std::process::id());

        let mut first = args(Action::Run);
        first.command = Some("sleep 30".to_string());
        first.session = Some(name.clone());
        tool.execute(first).await.unwrap();

        let mut second = args(Action::Run);
        second.command = Some("sleep 30".to_string());
        second.session = Some(name.clone());
        let error = tool.execute(second).await.unwrap_err();
        assert!(error.to_string().contains("还在运行"), "实际: {error}");

        // 旧会话的句柄没被顶掉，还能正常 kill。
        let mut stop = args(Action::Kill);
        stop.session = Some(name.clone());
        tool.execute(stop).await.unwrap();

        // 旧会话结束后，同一个名字可以重开。
        let mut again = args(Action::Run);
        again.command = Some("sleep 30".to_string());
        again.session = Some(name.clone());
        assert!(tool.execute(again).await.unwrap().contains("已在后台启动"));

        let mut stop = args(Action::Kill);
        stop.session = Some(name);
        tool.execute(stop).await.unwrap();
    }

    /// 会话日志目录只给当前用户。
    #[cfg(unix)]
    #[tokio::test]
    async fn 日志目录权限是_0700() {
        use std::os::unix::fs::PermissionsExt;

        let tool = ShellTool::new();
        let name = format!("iris-perm-bg-{}", std::process::id());
        let mut start = args(Action::Run);
        start.command = Some("sleep 30".to_string());
        start.session = Some(name.clone());
        tool.execute(start).await.unwrap();

        let dir = std::env::temp_dir().join(session_dir_name());
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "目录权限应为 0700，实际 {mode:o}");

        let mut stop = args(Action::Kill);
        stop.session = Some(name);
        tool.execute(stop).await.unwrap();
    }

    /// 日志目录按 uid 隔离，并拒绝符号链接 / 非目录 / 别人的目录。
    #[cfg(unix)]
    #[test]
    fn 日志目录校验目录类型属主且拒绝符号链接() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base =
            std::env::temp_dir().join(format!("the-iris-shell-dir-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // 正常：新建目录 0700，属主是当前用户。
        let (fd, dir) = prepare_session_dir_under(&base).unwrap();
        assert_eq!(dir, base.join(session_dir_name()));
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        // 日志文件 O_NOFOLLOW：符号链接被拒绝，不跟到目录外。
        let outside = base.join("outside.txt");
        std::fs::write(&outside, "x").unwrap();
        symlink(&outside, dir.join("evil.log")).unwrap();
        let error = open_log_file(&fd, "evil").unwrap_err();
        assert!(error.to_string().contains("建日志失败"), "实际: {error}");
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "x",
            "不能跟随符号链接写到外面"
        );
        drop(fd);

        // 目录路径是符号链接：拒绝。
        let linked = base.join("linked");
        std::fs::create_dir_all(linked.join("target")).unwrap();
        symlink(linked.join("target"), linked.join(session_dir_name())).unwrap();
        assert!(prepare_session_dir_under(&linked).is_err());

        // 目录路径是普通文件：拒绝。
        let plain = base.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join(session_dir_name()), "file").unwrap();
        assert!(prepare_session_dir_under(&plain).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn 会话不存在时报错() {
        let tool = ShellTool::new();
        let mut request = args(Action::Output);
        request.session = Some("不存在的会话".to_string());
        assert!(tool.execute(request).await.is_err());
    }

    /// 等会话里出现 `needle`，最多等三秒。
    async fn wait_for(tool: &ShellTool, session: &str, needle: &str) -> String {
        let mut last = String::new();
        for _ in 0..30 {
            let mut request = args(Action::Output);
            request.session = Some(session.to_string());
            request.lines = Some(50);
            last = tool.execute(request).await.unwrap();
            if last.contains(needle) {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        last
    }

    #[test]
    fn output_按行数取尾部() {
        let text = (0..1000)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let cut = tail(&text, Some(10));
        assert_eq!(cut.lines().count(), 10);
        assert!(cut.starts_with("990"));
        assert_eq!(tail(&text, None), text);
    }
}
