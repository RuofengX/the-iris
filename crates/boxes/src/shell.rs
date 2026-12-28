//! 沙箱 `shell` 工具：在目标环境内通过连接前缀子进程执行命令并管理会话。

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

use crate::channel::{kill_local_child, run_capture, spawn_process};
use crate::probe::{DialectFamily, ProbeCache, build_shell_argv};
use crate::service::SandboxInstance;

/// `shell` 动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShellAction {
    Run,
    Output,
    Send,
    Kill,
    List,
}

/// 运行模式：默认后台立即返回会话名。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShellMode {
    #[default]
    Background,
    Foreground,
}

/// `shell` 工具参数（契约保持不变）。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellArgs {
    /// 动作
    pub action: ShellAction,
    /// action=run 时要执行的命令（语法须匹配目标沙箱的 shell 类型）
    #[serde(default)]
    pub command: Option<String>,
    /// 运行模式，默认 background（立即返回）
    #[serde(default)]
    pub mode: ShellMode,
    /// 后台会话名，默认 default；只允许字母、数字、下划线、连字符和点
    #[serde(default)]
    pub session: Option<String>,
    /// foreground 等待上限秒数；0 或不给表示不限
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

const OUTPUT_MEMORY_LIMIT_BYTES: usize = 1024 * 1024;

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
        self.data.iter().copied().collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    Running,
    Exited(Option<i32>),
}

struct Session {
    name: String,
    output: Mutex<BoundedOutput>,
    status: Mutex<SessionStatus>,
    stdin_tx: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    kill_tx: watch::Sender<bool>,
    pid_dir: String,
}

impl Session {
    fn status(&self) -> SessionStatus {
        *self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_running(&self) -> bool {
        matches!(self.status(), SessionStatus::Running)
    }

    fn set_status(&self, s: SessionStatus) {
        if let Ok(mut g) = self.status.lock() {
            *g = s;
        }
    }
}

pub(crate) struct ShellSessions {
    inner: Mutex<HashMap<String, Arc<Session>>>,
}

impl ShellSessions {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    pub fn count(&self) -> usize {
        self.inner.lock().map(|m| m.len()).unwrap_or(0)
    }

    fn get(&self, name: &str) -> Option<Arc<Session>> {
        self.inner.lock().ok()?.get(name).cloned()
    }

    fn insert_if_idle(&self, name: String, session: Arc<Session>) -> Result<(), String> {
        let mut map = self.inner.lock().map_err(|e| e.to_string())?;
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

    fn remove(&self, name: &str) {
        if let Ok(mut map) = self.inner.lock() {
            map.remove(name);
        }
    }

    fn list(&self) -> Vec<Arc<Session>> {
        let map = match self.inner.lock() {
            Ok(m) => m,
            Err(_) => return Vec::new(),
        };
        let mut list: Vec<_> = map.values().cloned().collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    pub async fn kill_all(&self) {
        let list = self.list();
        for s in list {
            let _ = s.kill_tx.send(true);
        }
    }
}

fn quote_posix(s: &str) -> String {
    shell_escape::unix::escape(std::borrow::Cow::Borrowed(s)).into_owned()
}

fn quote_ps(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

static PID_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn make_pid_dir(cache: &ProbeCache) -> String {
    let id = PID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let base = cache.temp_dir.trim_end_matches(['/', '\\']);
    #[cfg(windows)]
    let sep = "\\";
    #[cfg(not(windows))]
    let sep = "/";
    if cache.family == DialectFamily::PowerShell && base.contains(':') {
        format!("{base}\\iris-boxes-{}-{id}", std::process::id())
    } else {
        let _ = sep;
        format!("{base}/iris-boxes-{}-{id}", std::process::id())
    }
}

fn session_wrapper_script(
    cache: &ProbeCache,
    cwd: Option<&str>,
    pid_dir: &str,
    user_script: &str,
) -> String {
    match cache.family {
        DialectFamily::Posix => {
            let mut s = format!(
                "mkdir -p {qd} 2>/dev/null || true; printf '%s\\n' \"$$\" > {qp} 2>/dev/null || true\n",
                qd = quote_posix(pid_dir),
                qp = quote_posix(&format!("{pid_dir}/pid"))
            );
            if let Some(c) = cwd.filter(|c| !c.trim().is_empty()) {
                s.push_str(&format!("cd {} || exit 125\n", quote_posix(c)));
            }
            s.push_str(user_script);
            s
        }
        DialectFamily::Fish => {
            let mut s = format!(
                "mkdir -p {} >/dev/null 2>&1\nprintf '%s\\n' $fish_pid > {}\n",
                quote_posix(pid_dir),
                quote_posix(&format!("{pid_dir}/pid"))
            );
            if let Some(c) = cwd.filter(|c| !c.trim().is_empty()) {
                s.push_str(&format!("cd {} ; or exit 125\n", quote_posix(c)));
            }
            s.push_str(user_script);
            s.push_str("\nexit $status\n");
            s
        }
        DialectFamily::PowerShell => {
            let mut s = format!(
                "$pidFile = {}; $pidDir = [IO.Path]::GetDirectoryName($pidFile); if ($pidDir) {{ New-Item -ItemType Directory -Force -Path $pidDir | Out-Null }}; [IO.File]::WriteAllText($pidFile, [string]$PID);\n",
                quote_ps(&format!("{pid_dir}\\pid"))
            );
            if let Some(c) = cwd.filter(|c| !c.trim().is_empty()) {
                s.push_str(&format!("Set-Location -LiteralPath {}\n", quote_ps(c)));
            }
            s.push_str(&format!("& {{ {user_script} }}\nif ($null -ne $LASTEXITCODE) {{ exit $LASTEXITCODE }} elseif ($?) {{ exit 0 }} else {{ exit 1 }}\n"));
            s
        }
        DialectFamily::Cmd => format!("{user_script}\r\nexit /b %ERRORLEVEL%\r\n"),
    }
}

async fn best_effort_remote_kill(cache: &ProbeCache, pid_dir: &str) {
    let timeout = Duration::from_secs(5);
    match cache.family {
        DialectFamily::PowerShell => {
            let pid_path = format!("{pid_dir}\\pid");
            let script = format!(
                "$f = {}; if (Test-Path -LiteralPath $f) {{ $p = [int](Get-Content -LiteralPath $f -Raw).Trim(); if ($p -gt 0) {{ & taskkill /PID $p /T /F 2>$null | Out-Null }} }}",
                quote_ps(&pid_path)
            );
            let argv = build_shell_argv(
                &cache.base,
                DialectFamily::PowerShell,
                &cache.shell_bin,
                &script,
                false,
            );
            let _ = run_capture(argv, None, timeout).await;
        }
        _ => {
            let pid_path = quote_posix(&format!("{pid_dir}/pid"));
            let body = format!(
                "p=$(cat {pid_path} 2>/dev/null || true); case \"$p\" in ''|*[!0-9]*) exit 0;; esac; kill -TERM \"-$p\" 2>/dev/null || kill -TERM \"$p\" 2>/dev/null || true; sleep 0.3; kill -KILL \"-$p\" 2>/dev/null || kill -KILL \"$p\" 2>/dev/null || true"
            );
            let argv = crate::channel::meta_script_argv(cache, &body);
            let _ = run_capture(argv, None, timeout).await;
        }
    }
}

async fn kill_local_pid_group(pid: Option<u32>) {
    if let Some(pid) = pid {
        #[cfg(unix)]
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
        #[cfg(windows)]
        {
            let _ = core::process::silent_tokio_command("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await;
        }
    }
}

fn drop_note(dropped: u64) -> Option<String> {
    if dropped == 0 {
        None
    } else {
        Some(format!(
            "[输出超过内存上限 {OUTPUT_MEMORY_LIMIT_BYTES} 字节，已丢弃最早的 {dropped} 字节，只保留尾部]"
        ))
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
    code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
    dropped: (u64, u64),
) -> String {
    let mut text = match code {
        Some(c) => format!("退出码: {c}\n"),
        None => "退出码: 未知\n".to_string(),
    };
    if let Some(n) = drop_note(dropped.0) {
        text.push_str(&n);
        text.push('\n');
    }
    if let Some(n) = drop_note(dropped.1) {
        text.push_str(&n);
        text.push('\n');
    }
    if stdout.is_empty() && stderr.is_empty() {
        text.push_str("没有输出\n");
    } else {
        append_stream_sections(&mut text, stdout, stderr);
    }
    text
}

fn format_timeout(timeout_secs: u64, stdout: &[u8], stderr: &[u8]) -> String {
    let mut text =
        format!("命令超过 {timeout_secs} 秒未结束，已终止。可以改用 mode=background。\n");
    if stdout.is_empty() && stderr.is_empty() {
        return text;
    }
    append_stream_sections(&mut text, stdout, stderr);
    text
}

fn validate_session_name(name: &str) -> Result<String, String> {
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

/// 执行 shell 工具调用（取消令牌置位时尽快结束正在等的前台命令）。
pub async fn execute_cancellable(
    instance: &Arc<SandboxInstance>,
    cache: &Arc<ProbeCache>,
    default_timeout: u64,
    args: ShellArgs,
    cancel: &core::Cancel,
) -> Result<String, String> {
    instance.touch();
    if cancel.is_cancelled() {
        return Err("命令已取消".to_string());
    }
    match args.action {
        ShellAction::Run => match args.mode {
            ShellMode::Background => run_background(instance, cache, args).await,
            ShellMode::Foreground => {
                run_foreground(instance, cache, default_timeout, args, cancel).await
            }
        },
        ShellAction::Output => output(instance, &args),
        ShellAction::Send => send(instance, &args),
        ShellAction::Kill => kill(instance, cache, &args).await,
        ShellAction::List => Ok(list(instance)),
    }
}

async fn run_foreground(
    instance: &Arc<SandboxInstance>,
    cache: &Arc<ProbeCache>,
    default_timeout: u64,
    args: ShellArgs,
    cancel: &core::Cancel,
) -> Result<String, String> {
    let script = args
        .command
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or("action=run 需要非空的 command")?;
    let timeout_secs = args.timeout_secs.unwrap_or(default_timeout);
    let pid_dir = make_pid_dir(cache);
    let wrapper = session_wrapper_script(cache, instance.profile.cwd.as_deref(), &pid_dir, script);
    let argv = build_shell_argv(
        &cache.base,
        cache.family,
        &cache.shell_bin,
        &wrapper,
        cache.join_escape,
    );
    let mut child = spawn_process(argv, false)?;
    let child_pid = child.id();
    let _active = instance.begin_exec();

    let mut stdout = child.stdout.take().ok_or("缺少 stdout")?;
    let mut stderr = child.stderr.take().ok_or("缺少 stderr")?;
    let out_arc = Arc::new(Mutex::new(BoundedOutput::new()));
    let err_arc = Arc::new(Mutex::new(BoundedOutput::new()));
    let out_c = out_arc.clone();
    let err_c = err_arc.clone();

    let work = async move {
        let t1 = tokio::spawn(async move {
            let mut b = [0u8; 16384];
            loop {
                match stdout.read(&mut b).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => out_c.lock().unwrap().push(&b[..n]),
                }
            }
        });
        let t2 = tokio::spawn(async move {
            let mut b = [0u8; 16384];
            loop {
                match stderr.read(&mut b).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => err_c.lock().unwrap().push(&b[..n]),
                }
            }
        });
        let status = child.wait().await.ok();
        let _ = t1.await;
        let _ = t2.await;
        status.and_then(|s| s.code())
    };

    enum Stop {
        Done(Option<i32>),
        Timeout,
        Cancelled,
    }

    let stop = if timeout_secs == 0 {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Stop::Cancelled,
            code = work => Stop::Done(code),
        }
    } else {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Stop::Cancelled,
            res = tokio::time::timeout(Duration::from_secs(timeout_secs), work) => match res {
                Ok(code) => Stop::Done(code),
                Err(_) => Stop::Timeout,
            },
        }
    };

    match stop {
        Stop::Done(code) => {
            let o = out_arc.lock().unwrap();
            let e = err_arc.lock().unwrap();
            Ok(report_foreground(
                code,
                &o.snapshot(),
                &e.snapshot(),
                (o.dropped, e.dropped),
            ))
        }
        Stop::Timeout => {
            kill_local_pid_group(child_pid).await;
            best_effort_remote_kill(cache, &pid_dir).await;
            let o = out_arc.lock().unwrap();
            let e = err_arc.lock().unwrap();
            Ok(format_timeout(timeout_secs, &o.snapshot(), &e.snapshot()))
        }
        Stop::Cancelled => {
            kill_local_pid_group(child_pid).await;
            best_effort_remote_kill(cache, &pid_dir).await;
            Err("命令已取消".to_string())
        }
    }
}

async fn run_background(
    instance: &Arc<SandboxInstance>,
    cache: &Arc<ProbeCache>,
    args: ShellArgs,
) -> Result<String, String> {
    let script = args
        .command
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or("action=run 需要非空的 command")?;
    let name = session_name(&args)?;
    let pid_dir = make_pid_dir(cache);
    let wrapper = session_wrapper_script(cache, instance.profile.cwd.as_deref(), &pid_dir, script);
    let argv = build_shell_argv(
        &cache.base,
        cache.family,
        &cache.shell_bin,
        &wrapper,
        cache.join_escape,
    );
    let mut child = spawn_process(argv, true)?;
    let child_pid = child.id();
    let active = instance.begin_exec();

    let mut child_stdin = child.stdin.take().ok_or("后台子进程缺少 stdin")?;
    let mut stdout = child.stdout.take().ok_or("后台子进程缺少 stdout")?;
    let mut stderr = child.stderr.take().ok_or("后台子进程缺少 stderr")?;

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (finished_tx, mut finished_rx) = watch::channel(false);
    let (kill_tx, mut kill_rx) = watch::channel(false);

    let session = Arc::new(Session {
        name: name.clone(),
        output: Mutex::new(BoundedOutput::new()),
        status: Mutex::new(SessionStatus::Running),
        stdin_tx: Mutex::new(Some(stdin_tx)),
        kill_tx,
        pid_dir: pid_dir.clone(),
    });
    instance
        .sessions
        .insert_if_idle(name.clone(), session.clone())?;

    tokio::spawn(async move {
        loop {
            tokio::select! {
                msg = stdin_rx.recv() => match msg {
                    Some(bytes) => {
                        if child_stdin.write_all(&bytes).await.is_err() { break; }
                        if child_stdin.flush().await.is_err() { break; }
                    }
                    None => break,
                },
                _ = finished_rx.changed() => break,
            }
        }
        let _ = child_stdin.shutdown().await;
    });

    let out_session = session.clone();
    let out_task = tokio::spawn(async move {
        let mut b = [0u8; 16384];
        loop {
            match stdout.read(&mut b).await {
                Ok(0) | Err(_) => break,
                Ok(n) => out_session.output.lock().unwrap().push(&b[..n]),
            }
        }
    });
    let err_session = session.clone();
    let err_task = tokio::spawn(async move {
        let mut b = [0u8; 16384];
        loop {
            match stderr.read(&mut b).await {
                Ok(0) | Err(_) => break,
                Ok(n) => err_session.output.lock().unwrap().push(&b[..n]),
            }
        }
    });

    let mon_cache = cache.clone();
    tokio::spawn(async move {
        let _active = active;
        let code = tokio::select! {
            _ = kill_rx.changed() => {
                best_effort_remote_kill(&mon_cache, &pid_dir).await;
                kill_local_pid_group(child_pid).await;
                let mut c = child;
                kill_local_child(&mut c).await;
                None
            }
            status = child.wait() => status.ok().and_then(|s| s.code()),
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), out_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), err_task).await;
        session.set_status(SessionStatus::Exited(code));
        let _ = finished_tx.send(true);
    });

    Ok(format!(
        "已在后台启动，会话 {name}。用 action=output 读输出，action=send 写输入，action=kill 结束。"
    ))
}

fn output(instance: &Arc<SandboxInstance>, args: &ShellArgs) -> Result<String, String> {
    let name = session_name(args)?;
    let session = instance
        .sessions
        .get(&name)
        .ok_or_else(|| format!("没有名为 {name} 的会话"))?;
    let status = session.status();
    let (data, dropped) = {
        let b = session.output.lock().unwrap();
        (b.snapshot(), b.dropped)
    };
    let text_all = String::from_utf8_lossy(&data);
    let all: Vec<&str> = text_all.lines().collect();
    let start = args.lines.map(|l| all.len().saturating_sub(l)).unwrap_or(0);
    let mut text = all[start..].join("\n");
    if let Some(note) = drop_note(dropped) {
        text = if text.is_empty() {
            note
        } else {
            format!("{note}\n{text}")
        };
    }
    if text.trim().is_empty() {
        text = match status {
            SessionStatus::Running => "（暂无输出，会话仍在运行）".to_string(),
            SessionStatus::Exited(Some(code)) => format!("（无输出，会话已结束，退出码 {code}）"),
            SessionStatus::Exited(None) => "（无输出，会话已结束）".to_string(),
        };
    } else if let SessionStatus::Exited(code) = status {
        text.push('\n');
        match code {
            Some(c) => text.push_str(&format!("[会话已结束，退出码 {c}]")),
            None => text.push_str("[会话已结束]"),
        }
    }
    Ok(text)
}

fn send(instance: &Arc<SandboxInstance>, args: &ShellArgs) -> Result<String, String> {
    let name = session_name(args)?;
    let input = args.input.as_deref().ok_or("action=send 需要 input")?;
    let session = instance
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
    session
        .stdin_tx
        .lock()
        .unwrap()
        .as_ref()
        .ok_or("会话标准输入已关闭")?
        .send(bytes)
        .map_err(|_| "会话标准输入已关闭")?;
    Ok(format!("已向会话 {name} 写入 {written} 字节"))
}

async fn kill(
    instance: &Arc<SandboxInstance>,
    cache: &ProbeCache,
    args: &ShellArgs,
) -> Result<String, String> {
    let name = session_name(args)?;
    let session = instance
        .sessions
        .get(&name)
        .ok_or_else(|| format!("没有名为 {name} 的会话"))?;
    let was_running = session.is_running();
    let _ = session.kill_tx.send(true);
    best_effort_remote_kill(cache, &session.pid_dir).await;
    instance.sessions.remove(&name);
    if was_running {
        Ok(format!("已结束会话 {name}"))
    } else {
        Ok(format!("会话 {name} 此前已结束，已从会话表移除"))
    }
}

fn list(instance: &Arc<SandboxInstance>) -> String {
    let sessions = instance.sessions.list();
    if sessions.is_empty() {
        return "没有会话".to_string();
    }
    let mut text = String::new();
    for s in sessions {
        let st = match s.status() {
            SessionStatus::Running => "running".to_string(),
            SessionStatus::Exited(Some(c)) => format!("exited({c})"),
            SessionStatus::Exited(None) => "exited".to_string(),
        };
        text.push_str(&format!("{}\tbackground\t{st}\n", s.name));
    }
    text
}
