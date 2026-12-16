//! shell 工具：调用系统自带的外壳。
//!
//! 自动探测默认外壳：Unix 先看 `$SHELL`，再退到 bash / zsh / sh；
//! Windows 先看 `pwsh`，再退到 `powershell` 与 `cmd`。
//!
//! 默认后台运行：`mode=background` 启动后立刻返回，输出写进日志文件，
//! 之后可以读输出、写输入、结束会话。需要等待命令结果的调用方显式指定
//! `mode=foreground`，此时才等命令结束并带超时。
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
    /// 后台运行，启动后立刻返回，输出写日志文件。这是默认方式。
    #[default]
    Background,
    /// 等命令结束，取回退出码与输出。只有调用方明确要求时才用。
    Foreground,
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
    /// 会话名，后台会话用，默认 `default`。
    #[serde(default)]
    session: Option<String>,
    /// 前台等待上限，秒。
    #[serde(default)]
    timeout_secs: Option<u64>,
    /// `send` 要写入的内容。
    #[serde(default)]
    input: Option<String>,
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

/// 后台进程的句柄。
struct Background {
    child: Child,
    stdin: Option<ChildStdin>,
    log: PathBuf,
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
        let session = session_name(args)?;

        match args.mode {
            Mode::Foreground => {
                let timeout =
                    Duration::from_secs(args.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS));
                Ok(self.run_foreground(script, timeout).await)
            }
            Mode::Background => {
                // 先查同名会话：同名且旧会话还在跑就拒绝，不静默顶掉旧句柄；
                // 旧会话已结束才能用同一个名字重开。
                // 锁一直握在手里，避免两个 run 同时看到同一个空名字。
                let mut sessions = self.sessions.lock().await;
                if let Some(existing) = sessions.get_mut(&session)
                    && running(existing)
                {
                    return Err(format!(
                        "会话 {session} 还在运行；先 action=kill 结束它，或换一个会话名"
                    ));
                }
                let (child, stdin, log) = self.spawn_background(script, &session).await?;
                sessions.insert(session.clone(), Background { child, stdin, log });
                Ok(format!(
                    "已在后台启动，会话 {session}。用 action=output 读输出，action=send 写输入，action=kill 结束。"
                ))
            }
        }
    }

    async fn output(&self, args: &Args) -> Result<String, String> {
        let session = session_name(args)?;
        let lines = args.lines.unwrap_or(200);

        let mut sessions = self.sessions.lock().await;
        match sessions.get_mut(&session) {
            Some(background) => {
                let log = background.log.clone();
                let text = match tokio::fs::read_to_string(&log).await {
                    Ok(text) => text,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                    Err(error) => return Err(format!("读日志失败: {error}")),
                };
                Ok(tail(&text, lines))
            }
            None => Err(format!("没有名为 {session} 的会话")),
        }
    }

    async fn send(&self, args: &Args) -> Result<String, String> {
        let session = session_name(args)?;
        let input = args
            .input
            .as_deref()
            .ok_or_else(|| "action=send 需要 input".to_string())?;

        let mut sessions = self.sessions.lock().await;
        match sessions.get_mut(&session) {
            Some(background) => {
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
            None => Err(format!("没有名为 {session} 的会话")),
        }
    }

    async fn kill(&self, args: &Args) -> Result<String, String> {
        let session = session_name(args)?;
        let Some(background) = self.sessions.lock().await.remove(&session) else {
            return Err(format!("没有名为 {session} 的会话"));
        };

        let mut child = background.child;
        let _ = child.start_kill();
        let status = child.wait().await;
        Ok(match status {
            Ok(status) => format!("已结束后台会话 {session}，{status}"),
            Err(error) => format!("已发出结束信号，等待失败: {error}"),
        })
    }

    async fn list(&self) -> Result<String, String> {
        let mut sessions = self.sessions.lock().await;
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
                "命令超过 {} 秒未结束，已终止。可以改用默认的后台模式，再用 action=output、action=send、action=kill 管理会话。",
                timeout.as_secs()
            ),
        }
    }

    async fn spawn_background(
        &self,
        script: &str,
        session: &str,
    ) -> Result<(Child, Option<ChildStdin>, PathBuf), String> {
        let dir = session_dir().await?;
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
}

/// 后台会话是否还在跑。`try_wait` 只是非阻塞探测，`Ok(None)` 表示还没退出。
fn running(background: &mut Background) -> bool {
    matches!(background.child.try_wait(), Ok(None))
}

/// 会话日志目录。
///
/// 日志里有命令输出，只给当前用户读写执行：每次建完都把权限收紧到 0700，
/// 连之前没收紧过的旧目录也一起补上。
async fn session_dir() -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join("the-iris-shell");
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|error| format!("建日志目录失败: {error}"))?;
    tighten(&dir).map_err(|error| format!("收紧日志目录权限失败: {error}"))?;
    Ok(dir)
}

/// 把目录权限收到 0700。非 Unix 平台没有这个机制，不做任何事。
#[cfg(unix)]
fn tighten(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn tighten(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// 工具描述。
const DESCRIPTION: &str = "\
在系统外壳里执行命令、管理后台会话。\
action=run 默认在后台启动并立刻返回，用 action=output 读输出、action=send 写输入、\
action=kill 结束会话、action=list 列出会话；需要等待命令结束时可显式指定 mode=foreground（带 timeout_secs）。";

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
                "enum": ["background", "foreground"],
                "description": "命令怎么跑，默认 background（启动后立刻返回）"
            },
            "session": {
                "type": "string",
                "description": "后台会话名，默认 default"
            },
            "timeout_secs": {
                "type": "integer",
                "description": "mode=foreground 时的等待上限，秒，默认 120"
            },
            "input": {
                "type": "string",
                "description": "action=send 要写入的内容"
            },
            "lines": {
                "type": "integer",
                "description": "action=output 取最后多少行，默认 200"
            }
        },
        "required": ["action"]
    })
}

fn session_name(args: &Args) -> Result<String, String> {
    let name = args
        .session
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("default");
    let valid = name.len() <= 64
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    if valid {
        Ok(name.to_string())
    } else {
        Err(format!(
            "会话名不合法：{name}（只允许 ASCII 字母、数字、- 与 _，最多 64 字符）"
        ))
    }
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
        let parameters = schema();
        let modes = parameters["properties"]["mode"]["enum"]
            .as_array()
            .expect("mode 枚举");
        assert_eq!(modes, &[json!("background"), json!("foreground")]);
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
    async fn 前台超时会被终止() {
        let tool = ShellTool::new();
        let mut request = args(Action::Run);
        request.mode = Mode::Foreground;
        request.command = Some("tail -f /dev/null".to_string());
        request.timeout_secs = Some(1);

        let text = tool.execute(request).await.unwrap();

        assert!(text.contains("超过 1 秒"), "实际: {text}");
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
        assert!(error.contains("还在运行"), "实际: {error}");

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

        let dir = std::env::temp_dir().join("the-iris-shell");
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "目录权限应为 0700，实际 {mode:o}");

        let mut stop = args(Action::Kill);
        stop.session = Some(name);
        tool.execute(stop).await.unwrap();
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
