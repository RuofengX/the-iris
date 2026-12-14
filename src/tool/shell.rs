//! shell 工具：调用系统自带的外壳。
//!
//! 自动探测默认外壳：Unix 先看 `$SHELL`，再退到 bash / zsh / sh；
//! Windows 先看 `pwsh`，再退到 `powershell` 与 `cmd`。
//!
//! 三种运行方式：
//! - `foreground`：等命令结束，取回退出码与输出，带超时。
//! - `background`：命令在后台跑，输出写进日志文件，可读可写可杀。
//! - `terminal`：命令跑在自带的 PTY 会话里，支持交互（发输入、抓屏）。
//!
//! 一个工具多个动作：`run` / `output` / `send` / `kill` / `list`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use rig_core::completion::message::ToolName;
use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use rig_core::wasm_compat::WasmBoxedFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex;

use super::terminal::Terminal;

/// 工具名。
pub const NAME: &str = "shell";

/// 前台等待的默认上限。
const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// 一次返回的文本上限，超出就截断。
const MAX_OUTPUT_BYTES: usize = 32 * 1024;

/// 一次调用要做的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// 等命令结束。
    #[default]
    Foreground,
    /// 后台运行，输出写日志文件。
    Background,
    /// 在自带终端会话里运行，可交互。
    Terminal,
}

/// 工具参数。
#[derive(Debug, Deserialize)]
struct Args {
    action: Action,
    /// `run` 必填。
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    mode: Mode,
    /// 会话名，`background` 与 `terminal` 用，默认 `default`。
    #[serde(default)]
    session: Option<String>,
    /// 前台等待上限，秒。
    #[serde(default)]
    timeout_secs: Option<u64>,
    /// `send` 要写入的内容。
    #[serde(default)]
    input: Option<String>,
    /// `send` 时按原样写入，不补回车。控制字符走这里。
    #[serde(default)]
    raw: bool,
    /// `output` 取最后多少行，默认 200。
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

    /// 按这段脚本建一个待执行的命令。
    pub fn command(&self, script: &str) -> Command {
        let mut command = Command::new(self.path());
        command.args(self.flags()).arg(script);
        command.kill_on_drop(true);
        command
    }
}

/// 一个会话。
enum Session {
    /// 后台进程。
    Background(Box<Background>),
    /// 自带终端会话。
    Terminal(Box<Terminal>),
}

/// 后台进程的句柄。
struct Background {
    child: Child,
    stdin: Option<ChildStdin>,
    log: PathBuf,
}

/// shell 工具本体。会话表在多个调用之间共享。
pub struct ShellTool {
    shell: Shell,
    sessions: Mutex<HashMap<String, Session>>,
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

    /// 正在用的外壳。
    pub fn shell(&self) -> &Shell {
        &self.shell
    }

    /// 包成 rig 的工具。
    pub fn tool(self: &Arc<Self>) -> DynamicTool {
        let inner = Arc::clone(self);
        DynamicTool::new(
            ToolName::new(NAME).unwrap_or_else(|_| unreachable!("工具名不为空")),
            DESCRIPTION,
            schema(),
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
                        .map_err(ToolExecutionError::other)
                })
            },
        )
    }

    // -- 动作 --------------------------------------------------------------

    async fn execute(&self, args: Args) -> Result<String, String> {
        match args.action {
            Action::Run => self.run(&args).await,
            Action::Output => self.output(&args).await,
            Action::Send => self.send(&args).await,
            Action::Kill => self.kill(&args).await,
            Action::List => self.list().await,
        }
    }

    async fn run(&self, args: &Args) -> Result<String, String> {
        let script = args
            .command
            .as_deref()
            .ok_or_else(|| "action=run 需要 command".to_string())?;
        let session = session_name(args);

        match args.mode {
            Mode::Foreground => {
                let timeout =
                    Duration::from_secs(args.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS));
                Ok(self.run_foreground(script, timeout).await)
            }
            Mode::Background => {
                let (child, stdin, log) = self.spawn_background(script, &session).await?;
                self.sessions.lock().await.insert(
                    session.clone(),
                    Session::Background(Box::new(Background { child, stdin, log })),
                );
                Ok(format!(
                    "已在后台启动，会话 {session}。用 action=output 读输出，action=send 写输入，action=kill 结束。"
                ))
            }
            Mode::Terminal => {
                let terminal = self.spawn_terminal(script)?;
                self.sessions
                    .lock()
                    .await
                    .insert(session.clone(), Session::Terminal(Box::new(terminal)));
                Ok(format!(
                    "已在终端会话 {session} 里启动。用 action=output 抓屏，action=send 发输入（raw=true 时按原样写，可送控制字符），action=kill 结束。"
                ))
            }
        }
    }

    async fn output(&self, args: &Args) -> Result<String, String> {
        let session = session_name(args);
        let lines = args.lines.unwrap_or(200);

        let mut sessions = self.sessions.lock().await;
        match sessions.get_mut(&session) {
            Some(Session::Background(background)) => {
                let log = background.log.clone();
                let text = match tokio::fs::read_to_string(&log).await {
                    Ok(text) => text,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                    Err(error) => return Err(format!("读日志失败: {error}")),
                };
                Ok(tail(&text, lines))
            }
            Some(Session::Terminal(terminal)) => Ok(tail(&terminal.screen(), lines)),
            None => Err(format!("没有名为 {session} 的会话")),
        }
    }

    async fn send(&self, args: &Args) -> Result<String, String> {
        let session = session_name(args);
        let input = args
            .input
            .as_deref()
            .ok_or_else(|| "action=send 需要 input".to_string())?;

        let mut sessions = self.sessions.lock().await;
        match sessions.get_mut(&session) {
            Some(Session::Background(background)) => {
                let Some(stdin) = background.stdin.as_mut() else {
                    return Err("这个后台会话没有标准输入".to_string());
                };
                stdin
                    .write_all(input.as_bytes())
                    .await
                    .map_err(|error| format!("写标准输入失败: {error}"))?;
                if !input.ends_with('\n') {
                    stdin
                        .write_all(b"\n")
                        .await
                        .map_err(|error| format!("写标准输入失败: {error}"))?;
                }
                Ok(format!("已向会话 {session} 写入 {input}"))
            }
            Some(Session::Terminal(terminal)) => {
                let result = if args.raw {
                    terminal.send_raw(input.as_bytes()).await
                } else {
                    terminal.send(input).await
                };
                result.map_err(|error| format!("写终端失败: {error}"))?;
                Ok(format!("已向会话 {session} 发送 {input}"))
            }
            None => Err(format!("没有名为 {session} 的会话")),
        }
    }

    async fn kill(&self, args: &Args) -> Result<String, String> {
        let session = session_name(args);
        let Some(entry) = self.sessions.lock().await.remove(&session) else {
            return Err(format!("没有名为 {session} 的会话"));
        };

        match entry {
            Session::Background(background) => {
                let mut child = background.child;
                let _ = child.start_kill();
                let status = child.wait().await;
                Ok(match status {
                    Ok(status) => format!("已结束后台会话 {session}，{status}"),
                    Err(error) => format!("已发出结束信号，等待失败: {error}"),
                })
            }
            Session::Terminal(mut terminal) => {
                terminal
                    .kill()
                    .await
                    .map_err(|error| format!("结束终端失败: {error}"))?;
                Ok(format!("已结束终端会话 {session}"))
            }
        }
    }

    async fn list(&self) -> Result<String, String> {
        let mut sessions = self.sessions.lock().await;
        if sessions.is_empty() {
            return Ok("没有会话".to_string());
        }

        let mut entries: Vec<(&String, &mut Session)> = sessions.iter_mut().collect();
        entries.sort_by(|left, right| left.0.cmp(right.0));

        let mut text = String::new();
        for (name, session) in entries {
            let (kind, state) = match session {
                Session::Background(background) => (
                    "background",
                    match background.child.try_wait() {
                        Ok(None) => "running",
                        _ => "ended",
                    },
                ),
                Session::Terminal(terminal) => (
                    "terminal",
                    if terminal.is_running() {
                        "running"
                    } else {
                        "ended"
                    },
                ),
            };
            text.push_str(&format!("{name}\t{kind}\t{state}\n"));
        }
        Ok(text)
    }

    // -- 运行方式 ----------------------------------------------------------

    async fn run_foreground(&self, script: &str, timeout: Duration) -> String {
        let mut command = self.shell.command(script);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        match tokio::time::timeout(timeout, command.output()).await {
            Ok(Ok(output)) => report(
                output.status.code(),
                &String::from_utf8_lossy(&output.stdout),
                &String::from_utf8_lossy(&output.stderr),
            ),
            Ok(Err(error)) => format!("命令启动失败: {error}"),
            Err(_) => format!(
                "命令超过 {} 秒未结束，已终止。可以改用 mode=background 或 mode=terminal。",
                timeout.as_secs()
            ),
        }
    }

    async fn spawn_background(
        &self,
        script: &str,
        session: &str,
    ) -> Result<(Child, Option<ChildStdin>, PathBuf), String> {
        let dir = std::env::temp_dir().join("the-iris-shell");
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|error| format!("建日志目录失败: {error}"))?;
        let log = dir.join(format!("{session}.log"));

        let stdout = std::fs::File::create(&log).map_err(|error| format!("建日志失败: {error}"))?;
        let stderr = stdout
            .try_clone()
            .map_err(|error| format!("复制日志句柄失败: {error}"))?;

        let mut command = self.shell.command(script);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));

        let mut child = command
            .spawn()
            .map_err(|error| format!("启动失败: {error}"))?;
        let stdin = child.stdin.take();
        Ok((child, stdin, log))
    }

    fn spawn_terminal(&self, script: &str) -> Result<Terminal, String> {
        let mut command = pty_process::Command::new(self.shell.path());
        command = command.args(self.shell.flags()).arg(script);
        Terminal::spawn(command).map_err(|error| format!("启动终端失败: {error}"))
    }
}

/// 工具描述。
const DESCRIPTION: &str = "\
在系统外壳里执行命令、或者管理后台与终端会话。\
action=run 执行命令，mode=foreground 等它结束，mode=background 放后台跑，\
mode=terminal 放进自带终端会话以便交互。\
action=output 读会话输出，action=send 写输入，action=kill 结束会话，action=list 列出会话。";

/// 参数模式。
fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["run", "output", "send", "kill", "list"],
                "description": "要做的事"
            },
            "command": {
                "type": "string",
                "description": "要执行的命令，action=run 时必填"
            },
            "mode": {
                "type": "string",
                "enum": ["foreground", "background", "terminal"],
                "description": "命令怎么跑，默认 foreground"
            },
            "session": {
                "type": "string",
                "description": "会话名，后台与终端用，默认 default"
            },
            "timeout_secs": {
                "type": "integer",
                "description": "前台等待上限，秒，默认 120"
            },
            "input": {
                "type": "string",
                "description": "action=send 要写入的内容"
            },
            "raw": {
                "type": "boolean",
                "description": "action=send 时按原样写入，不补回车"
            },
            "lines": {
                "type": "integer",
                "description": "action=output 取最后多少行，默认 200"
            }
        },
        "required": ["action"]
    })
}

fn session_name(args: &Args) -> String {
    args.session
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("default")
        .to_string()
}

/// 取最后若干行，并按字节上限截断。
fn tail(text: &str, lines: usize) -> String {
    let mut selected: Vec<&str> = text.lines().rev().take(lines).collect();
    selected.reverse();
    let mut joined = selected.join("\n");
    if joined.len() > MAX_OUTPUT_BYTES {
        let start = joined.len() - MAX_OUTPUT_BYTES;
        let start = joined.floor_char_boundary(start);
        joined = format!("…（前面还有内容，已截断）\n{}", &joined[start..]);
    }
    joined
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
        (false, true) => text.push_str(&format!("{}\n", tail(out, 500))),
        (true, false) => text.push_str(&format!("{}\n", tail(err, 500))),
        (false, false) => text.push_str(&format!(
            "标准输出:\n{}\n标准错误:\n{}\n",
            tail(out, 500),
            tail(err, 500)
        )),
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
    use super::*;

    fn args(action: Action) -> Args {
        Args {
            action,
            command: None,
            mode: Mode::Foreground,
            session: None,
            timeout_secs: Some(15),
            input: None,
            raw: false,
            lines: Some(50),
        }
    }

    #[tokio::test]
    async fn 前台报告按退出码与输出分档() {
        let tool = ShellTool::new();

        // 失败且两路都有输出：退出码与两个流标签都在。
        let mut request = args(Action::Run);
        request.command = Some("echo 你好; echo 出错 >&2; exit 3".to_string());
        let text = tool.execute(request).await.unwrap();
        assert!(text.contains("退出码: 3"), "实际: {text}");
        assert!(text.contains("标准输出:"), "实际: {text}");
        assert!(text.contains("标准错误:"), "实际: {text}");
        assert!(text.contains("你好"), "实际: {text}");
        assert!(text.contains("出错"), "实际: {text}");

        // 成功且只有一路输出：不报退出码，也不加流标签。
        let mut request = args(Action::Run);
        request.command = Some("echo 甲; echo 乙".to_string());
        let text = tool.execute(request).await.unwrap();
        assert_eq!(text.trim_end(), "甲\n乙", "实际: {text}");
    }

    #[tokio::test]
    async fn 前台超时会被终止() {
        let tool = ShellTool::new();
        let mut request = args(Action::Run);
        request.command = Some("tail -f /dev/null".to_string());
        request.timeout_secs = Some(1);

        let text = tool.execute(request).await.unwrap();

        assert!(text.contains("超过 1 秒"), "实际: {text}");
    }

    #[tokio::test]
    async fn 后台会话可读可杀() {
        let tool = ShellTool::new();
        let mut start = args(Action::Run);
        start.command = Some("printf '甲\n'; tail -f /dev/null".to_string());
        start.mode = Mode::Background;
        start.session = Some("iris-test-bg".to_string());
        tool.execute(start).await.unwrap();

        tokio::time::sleep(Duration::from_millis(300)).await;

        let mut output = args(Action::Output);
        output.session = Some("iris-test-bg".to_string());
        let text = tool.execute(output).await.unwrap();
        assert!(text.contains("甲"), "实际: {text}");

        let mut list = args(Action::List);
        list.action = Action::List;
        assert!(tool.execute(list).await.unwrap().contains("iris-test-bg"));

        let mut stop = args(Action::Kill);
        stop.session = Some("iris-test-bg".to_string());
        tool.execute(stop).await.unwrap();

        let mut list = args(Action::List);
        list.action = Action::List;
        assert_eq!(tool.execute(list).await.unwrap().trim(), "没有会话");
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

    #[tokio::test]
    async fn 终端会话可交互() {
        let name = format!("iris-pty-{}", std::process::id());
        let tool = ShellTool::new();

        let mut start = args(Action::Run);
        start.command = Some("cat".to_string());
        start.mode = Mode::Terminal;
        start.session = Some(name.clone());
        tool.execute(start).await.unwrap();

        let mut send = args(Action::Send);
        send.session = Some(name.clone());
        send.input = Some("喂".to_string());
        tool.execute(send).await.unwrap();

        let text = wait_for(&tool, &name, "喂").await;
        assert!(text.contains("喂"), "实际: {text}");

        let mut stop = args(Action::Kill);
        stop.session = Some(name);
        tool.execute(stop).await.unwrap();
    }

    #[test]
    fn 输出截断只留尾部() {
        let text = (0..1000)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let cut = tail(&text, 10);
        assert_eq!(cut.lines().count(), 10);
        assert!(cut.starts_with("990"));
    }
}
