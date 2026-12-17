//! 交互壳：brush 的交互循环加 reedline 行编辑，AI 行拦下来走 A2A 聊天。
//!
//! 行编辑、历史、补全、多行续行、Ctrl-C 清行都是 brush 的 `InteractiveShell`
//! 与 reedline 后端现成的；irish 只在它们上面加一层输入路由：普通行原样
//! 交回给 shell，`:` / `::` 开头的行走 A2A。提示符就是 shell 的 PS1，不加装饰。
//!
//! 输入路由的判定拆成纯函数 [`dispatch`]：空行重读、普通行交回 shell、AI 行
//! 记历史后跑一轮再重读，Ctrl-C/Ctrl-D/键绑定命令原样交给交互循环。
//!
//! `:` 走沙盒智能体，并把 boxes MCP 配置带给 infer；`::` 走本机智能体，先把
//! 当前交互 shell 包装成本机 MCP（懒启动），再用不使用 raw mode 的顺序流式输出
//! 把模型文字、工具命令与命令输出按发生顺序写到同一个终端。
//!
//! 启动不读模型配置、不连 infer：连不上 infer 只影响 AI 行。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use brush_interactive::ReedlineInputBackend;
use brush_interactive::{
    InputBackend, InteractiveOptions, InteractivePrompt, InteractiveShell, ReadResult, ShellError,
    ShellRef, UIOptions,
};
use core::Cancel;
use core::tool::McpConfig;
use tokio::sync::{Mutex, mpsc};

use crate::chat::{self, Chat, ChatError};
use crate::config::Config;
use crate::host_mcp::HostMcp;
use crate::route::{Guide, Route, route};
use crate::shell::{self, Settings};
use crate::stream::{LineWriter, SequentialPrinter};
use crate::tui;

/// 输入层：先走 brush 的 reedline 读一行，AI 行拦下来自己处理，其余交回 shell。
///
/// 行编辑后端是泛型：生产用 reedline，测试用脚本化的 [`InputBackend`] 驱动
/// 同一个分发循环（不依赖真实终端）。
struct IrisInput<B: InputBackend> {
    base: B,
    chat: Arc<Mutex<Chat>>,
    shell: ShellRef,
    config: Config,
    /// 本机 shell MCP，第一次 `::` 才启动。
    host: Option<HostMcp>,
    /// 模型顺序输出与工具输出共用的行状态。
    line: LineWriter,
}

impl IrisInput<ReedlineInputBackend> {
    /// 用交互壳的 shell 引用建行编辑后端；同时记下配置与 shell 句柄。
    fn new(shell: &ShellRef, config: &Config) -> Result<Self, ShellError> {
        let base = ReedlineInputBackend::new(&UIOptions::default(), shell)?;
        Ok(Self::with_base(
            base,
            Arc::clone(shell),
            config.clone(),
            LineWriter::stdout(),
        ))
    }
}

impl<B: InputBackend> IrisInput<B> {
    /// 用现成的输入后端建输入层（测试注入脚本后端用）。
    fn with_base(base: B, shell: ShellRef, config: Config, line: LineWriter) -> Self {
        Self {
            base,
            chat: Arc::new(Mutex::new(Chat::new(config.a2a.clone()))),
            shell,
            config,
            host: None,
            line,
        }
    }

    /// 把拦截下来的行记进 shell 历史，Up 能翻到。
    async fn remember<SE: brush_core::ShellExtensions>(shell: &ShellRef<SE>, line: &str) {
        let _ = shell.lock().await.add_to_history(line);
    }

    /// 准备本轮要交给 infer 的 MCP 配置，以及需要告诉用户的话。
    ///
    /// 本机 MCP 退回私有目录时套接字只有当前 uid 能连（跨 UID 的 infer 连不上），
    /// 这句要直接给用户看，不能只写 stderr。
    async fn prepare_mcp(
        &mut self,
        guide: Guide,
    ) -> Result<(Vec<McpConfig>, Option<String>), String> {
        match guide {
            Guide::Sandbox => chat::sandbox_mcp(&self.config.boxes)
                .map(|mcp| (vec![mcp], None))
                .map_err(|error| error.to_string()),
            Guide::Local => {
                if self.host.is_none() {
                    let host = HostMcp::start(
                        Arc::clone(&self.shell),
                        &self.config.host,
                        self.line.clone(),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                    self.host = Some(host);
                }
                let host = self.host.as_ref().expect("刚确认本机 MCP 已启动");
                let note = host.note().map(str::to_string);
                let socket = host.socket_path().to_path_buf();
                chat::local_mcp(&socket)
                    .map(|mcp| (vec![mcp], note))
                    .map_err(|error| error.to_string())
            }
        }
    }

    /// 跑一轮 AI 聊天：界面画在终端上，结束回到提示符。
    async fn chat_turn(&mut self, guide: Guide, text: String) {
        if text.is_empty() {
            eprintln!("✗ 需要问题：`{} 问题`", guide.glyph());
            return;
        }
        // 缺配置先报，不为一个配置错误闪一下界面。
        if let Err(error) = self.chat.lock().await.check(guide) {
            eprintln!("✗ {error}");
            return;
        }
        let (mcps, note) = match self.prepare_mcp(guide).await {
            Ok(prepared) => prepared,
            Err(error) => {
                eprintln!("✗ {error}");
                return;
            }
        };
        match guide {
            Guide::Sandbox => self.chat_sandbox(text, mcps).await,
            Guide::Local => self.chat_local(text, mcps, note).await,
        }
    }

    /// 单冒号沙盒：继续用现有 tui 界面。
    async fn chat_sandbox(&self, text: String, mcps: Vec<McpConfig>) {
        let cancel = Cancel::new();
        let (sender, updates) = mpsc::unbounded_channel();
        let chat = Arc::clone(&self.chat);
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            let mut chat = chat.lock().await;
            chat.ask_with_mcp(Guide::Sandbox, &text, &mcps, &task_cancel, move |update| {
                let _ = sender.send(update);
            })
            .await
        });
        // 结果已经画在终端历史里，这里不需要再用。
        let _ = tui::run(
            Guide::Sandbox.label(),
            tui::Pending {
                task,
                updates,
                cancel,
            },
        )
        .await;
    }

    /// 双冒号本机：不进 raw mode，顺序流式输出，工具输出与模型文字自然交错。
    async fn chat_local(&self, text: String, mcps: Vec<McpConfig>, note: Option<String>) {
        let cancel = Cancel::new();
        let guard = match CtrlCGuard::install() {
            Ok(guard) => Some(guard),
            Err(error) => {
                eprintln!("警告：监听 Ctrl-C 失败：{error}");
                None
            }
        };
        let watcher = guard.as_ref().map(|_| {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                loop {
                    if CtrlCGuard::interrupted() {
                        cancel.cancel();
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
        });

        let mut printer = SequentialPrinter::new(self.line.clone());
        // 本机 MCP 退回私有目录时把原因先说给用户（不只写到 stderr）。
        if let Some(note) = note {
            printer.notice(&note);
        }
        let result = {
            let mut chat = self.chat.lock().await;
            chat.ask_with_mcp(Guide::Local, &text, &mcps, &cancel, |update| {
                printer.apply(update)
            })
            .await
        };
        if let Some(watcher) = watcher {
            watcher.abort();
        }
        drop(guard);

        match result {
            Ok(turn) => {
                printer.settle(&turn.text);
                printer.ensure_newline();
                if !turn.completed()
                    && let Some(state) = turn.state.as_ref()
                {
                    eprintln!("这一轮没有正常结束：{}", core::a2a::state_name(state));
                }
            }
            Err(ChatError::Cancelled) => {
                printer.ensure_newline();
                eprintln!("已中断，本轮内容已保留");
            }
            Err(error) => {
                printer.ensure_newline();
                eprintln!("✗ {error}");
            }
        }
    }
}

impl<B: InputBackend> InputBackend for IrisInput<B> {
    async fn read_line(
        &mut self,
        shell: &ShellRef<impl brush_core::ShellExtensions>,
        prompt: InteractivePrompt,
    ) -> Result<ReadResult, ShellError> {
        let InteractivePrompt {
            prompt,
            alt_side_prompt,
            continuation_prompt,
        } = prompt;
        let mut current = InteractivePrompt {
            prompt,
            alt_side_prompt,
            continuation_prompt,
        };
        loop {
            // 提示符就用 shell 自己的，不加任何装饰或引导符说明。
            let shown = InteractivePrompt {
                prompt: current.prompt.clone(),
                alt_side_prompt: current.alt_side_prompt.clone(),
                continuation_prompt: current.continuation_prompt.clone(),
            };
            let line = self.base.read_line(shell, shown).await?;
            match dispatch(line) {
                // Ctrl-C、Ctrl-D、键绑定命令原样交回交互循环。
                Dispatch::Pass(result) => return Ok(result),
                // 空行：重新显示提示符，不进历史（shell 本身也会忽略空行）。
                Dispatch::Empty => continue,
                Dispatch::Shell(line) => return Ok(ReadResult::Input(line)),
                Dispatch::Chat { line, guide, text } => {
                    Self::remember(shell, &line).await;
                    self.chat_turn(guide, text).await;
                    // `::` 的本机 shell 工具可能改了目录、环境变量或 PS1：下一
                    // 轮的提示符从 shell 重新取，不沿用回合开始前那份。
                    current = refresh_prompt(shell, &current).await;
                    continue;
                }
            }
        }
    }
}

/// 从 shell 重新取一次提示符；取失败时沿用上一份，不让聊天把提示符打没。
async fn refresh_prompt<SE: brush_core::ShellExtensions>(
    shell: &ShellRef<SE>,
    previous: &InteractivePrompt,
) -> InteractivePrompt {
    let mut shell = shell.lock().await;
    let prompt = shell.compose_prompt().await.ok();
    let alt_side_prompt = shell.compose_alt_side_prompt().await.ok();
    let continuation_prompt = shell.compose_continuation_prompt().await.ok();
    InteractivePrompt {
        prompt: prompt.unwrap_or_else(|| previous.prompt.clone()),
        alt_side_prompt: alt_side_prompt.unwrap_or_else(|| previous.alt_side_prompt.clone()),
        continuation_prompt: continuation_prompt
            .unwrap_or_else(|| previous.continuation_prompt.clone()),
    }
}

/// 一次读入结果的分发去向。
enum Dispatch {
    /// 原样交回交互循环（Ctrl-C、Ctrl-D、键绑定命令）。
    Pass(ReadResult),
    /// 空行：重新显示提示符，不进历史也不交给 shell。
    Empty,
    /// 普通命令：交回给 shell 执行。
    Shell(String),
    /// AI 行：记历史并跑一轮聊天，然后重新读。
    Chat {
        line: String,
        guide: Guide,
        text: String,
    },
}

/// 把一次读入映射成分发动作。
///
/// 纯函数：只判断去向，不碰终端、不跑聊天；引导符解析复用 [`route`]。
fn dispatch(input: ReadResult) -> Dispatch {
    match input {
        ReadResult::Input(line) => match route(&line) {
            Route::Empty => Dispatch::Empty,
            Route::Shell(line) => Dispatch::Shell(line),
            Route::Chat { guide, text } => Dispatch::Chat { line, guide, text },
        },
        other => Dispatch::Pass(other),
    }
}

/// 跑交互壳：brush 的交互循环 + irish 的输入路由。返回进程退出码。
pub async fn run(login: bool, name: String) -> i32 {
    // 普通 shell 启动不该被配置读失败挡住：读不到就按默认配置跑，只提示一次。
    let config = match Config::load() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("警告：{error}；AI 按默认配置走");
            Config::default()
        }
    };

    let mut settings = Settings::new(login, name, Vec::new());
    settings.interactive = true;
    let shell = match shell::build(settings, false).await {
        Ok(shell) => shell,
        Err(error) => {
            eprintln!("irish: 启动交互 shell 失败：{error}");
            return 1;
        }
    };
    let shell: ShellRef = Arc::new(Mutex::new(shell));

    let mut input = match IrisInput::new(&shell, &config) {
        Ok(input) => input,
        Err(error) => {
            eprintln!("irish: 启动行编辑失败：{error}");
            return 1;
        }
    };
    let mut interactive =
        match InteractiveShell::new(&shell, &mut input, &InteractiveOptions::default()) {
            Ok(interactive) => interactive,
            Err(error) => {
                eprintln!("irish: 启动交互界面失败（需要一个终端）：{error}");
                return 1;
            }
        };
    match interactive.run_interactively().await {
        Ok(()) => {}
        Err(error) => {
            eprintln!("irish: 交互会话异常结束：{error}");
            return 1;
        }
    }
    drop(interactive);
    let code = shell.lock().await.last_exit_status();
    drop(input);
    i32::from(code)
}

/// 交互会话的 Ctrl-C 状态。
static CTRL_C_PRESSED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_ctrl_c(_signal: libc::c_int) {
    CTRL_C_PRESSED.store(true, Ordering::SeqCst);
}

/// 临时安装 SIGINT 处理器，离开作用域时恢复旧的处理器。
///
/// 不长期占用 tokio 的全局信号处理：交互 shell 持久运行，普通命令仍需要
/// Ctrl-C 的默认语义。
struct CtrlCGuard {
    previous: libc::sigaction,
}

impl CtrlCGuard {
    fn install() -> std::io::Result<Self> {
        CTRL_C_PRESSED.store(false, Ordering::SeqCst);
        // SAFETY: 读取并临时替换本进程的 SIGINT 处理器，previous 在 Drop 中恢复。
        unsafe {
            let mut previous: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGINT, std::ptr::null(), &mut previous) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_ctrl_c as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self { previous })
        }
    }

    fn interrupted() -> bool {
        CTRL_C_PRESSED.load(Ordering::SeqCst)
    }
}

impl Drop for CtrlCGuard {
    fn drop(&mut self) {
        // SAFETY: previous 是安装前保存的 sigaction。
        unsafe {
            libc::sigaction(libc::SIGINT, &self.previous, std::ptr::null_mut());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::AtomicUsize;

    use brush_core::ShellVariable;
    use brush_core::openfiles::{OpenFile, OpenFiles};

    use super::*;
    use crate::chat::tests::{MockExecutor, spawn_uds_server_in};

    fn chat_of(input: ReadResult) -> Option<(String, Guide, String)> {
        match dispatch(input) {
            Dispatch::Chat { line, guide, text } => Some((line, guide, text)),
            _ => None,
        }
    }

    fn shell_of(line: &str) -> Option<String> {
        match dispatch(ReadResult::Input(line.to_string())) {
            Dispatch::Shell(line) => Some(line),
            _ => None,
        }
    }

    fn is_empty(line: &str) -> bool {
        matches!(
            dispatch(ReadResult::Input(line.to_string())),
            Dispatch::Empty
        )
    }

    #[test]
    fn 引导符把_ai_行与普通命令分开() {
        assert_eq!(
            chat_of(ReadResult::Input(":问题".into())),
            Some((":问题".into(), Guide::Sandbox, "问题".into()))
        );
        assert_eq!(
            chat_of(ReadResult::Input("::问题".into())),
            Some(("::问题".into(), Guide::Local, "问题".into()))
        );
        // 只输引导符时正文为空，由聊天层提示用法。
        assert_eq!(
            chat_of(ReadResult::Input("::   ".into())),
            Some(("::   ".into(), Guide::Local, String::new()))
        );
        assert_eq!(shell_of("ls -la"), Some("ls -la".to_string()));
        // `?` 目前没有特殊含义，仍是普通 shell 行。
        assert_eq!(shell_of("?"), Some("?".to_string()));
        assert_eq!(shell_of(" : 不是行首"), Some(" : 不是行首".to_string()));
        assert!(is_empty(""));
        assert!(is_empty("   \t "));
    }

    #[test]
    fn 取消与键绑定命令原样透传回交互循环() {
        assert!(matches!(
            dispatch(ReadResult::Interrupted),
            Dispatch::Pass(ReadResult::Interrupted)
        ));
        assert!(matches!(
            dispatch(ReadResult::Eof),
            Dispatch::Pass(ReadResult::Eof)
        ));
        assert!(matches!(
            dispatch(ReadResult::BoundCommand("cmd".into())),
            Dispatch::Pass(ReadResult::BoundCommand(name)) if name == "cmd"
        ));
    }

    #[test]
    fn 空行与_ai_行之后继续读到普通命令() {
        let inputs = ["", ": 先看看", ":: 本机看看", "::", "echo ok"];
        let mut chats = Vec::new();
        let mut shell = None;
        for line in inputs {
            match dispatch(ReadResult::Input(line.to_string())) {
                Dispatch::Empty => continue,
                Dispatch::Shell(line) => {
                    shell = Some(line);
                    break;
                }
                Dispatch::Chat { guide, text, .. } => chats.push((guide, text)),
                Dispatch::Pass(_) => panic!("普通输入不该透传：{line}"),
            }
        }
        assert_eq!(
            chats,
            vec![
                (Guide::Sandbox, "先看看".to_string()),
                (Guide::Local, "本机看看".to_string()),
                (Guide::Local, String::new()),
            ]
        );
        assert_eq!(shell.as_deref(), Some("echo ok"));
    }

    static NEXT_SESSION: AtomicUsize = AtomicUsize::new(0);

    /// 会安装/还原进程级 SIGINT 处理器的用例串行跑，避免互相踩。
    static SIGINT_LOCK: Mutex<()> = Mutex::const_new(());

    /// 短的临时目录（Unix 套接字路径有长度上限）。
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let index = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from("/tmp")
                .join(format!("irish-it-{}-{index}-{label}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 按脚本交付行输入的后端：替代 reedline，驱动同一套输入路由循环。
    struct ScriptedInput {
        lines: VecDeque<ReadResult>,
        prompts: Vec<String>,
    }

    impl ScriptedInput {
        fn new(lines: impl IntoIterator<Item = ReadResult>) -> Self {
            Self {
                lines: lines.into_iter().collect(),
                prompts: Vec::new(),
            }
        }
    }

    impl InputBackend for ScriptedInput {
        async fn read_line(
            &mut self,
            _shell: &ShellRef<impl brush_core::ShellExtensions>,
            prompt: InteractivePrompt,
        ) -> Result<ReadResult, ShellError> {
            self.prompts.push(prompt.prompt);
            Ok(self.lines.pop_front().unwrap_or(ReadResult::Eof))
        }
    }

    /// 隔离的交互 shell：不读宿主 rc/profile，不写宿主历史。
    async fn interactive_shell(ps1: &str) -> ShellRef {
        let mut settings = Settings::new(false, "irish-test", Vec::new());
        settings.interactive = true;
        let mut shell = crate::shell::build_isolated(settings)
            .await
            .expect("建 shell");
        shell
            .set_env_global("HISTFILE", ShellVariable::new(""))
            .unwrap();
        shell
            .set_env_global("PS1", ShellVariable::new(ps1))
            .unwrap();
        Arc::new(Mutex::new(shell))
    }

    /// 把 shell 的 stdout/stderr 接到文件，便于断言普通命令的输出。
    async fn capture_shell(shell: &ShellRef, out: &Path, err: &Path) {
        let create = |path: &Path| OpenFile::from(std::fs::File::create(path).unwrap());
        let mut shell = shell.lock().await;
        shell
            .open_files_mut()
            .set_fd(OpenFiles::STDOUT_FD, create(out));
        shell
            .open_files_mut()
            .set_fd(OpenFiles::STDERR_FD, create(err));
    }

    /// 捕获行输出器（模型文字与本机工具输出共用的终端行）。
    fn capture_line() -> (LineWriter, Arc<StdMutex<Vec<u8>>>) {
        let buffer = Arc::new(StdMutex::new(Vec::new()));
        let sink = Arc::clone(&buffer);
        let line = LineWriter::with_sink(move |bytes| {
            sink.lock()
                .unwrap_or_else(|error| error.into_inner())
                .extend_from_slice(bytes);
        });
        (line, buffer)
    }

    fn captured_text(buffer: &Arc<StdMutex<Vec<u8>>>) -> String {
        String::from_utf8(
            buffer
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone(),
        )
        .expect("终端捕获应为 UTF-8")
    }

    fn test_config(a2a: &Path, boxes: &Path, host_dir: &Path) -> Config {
        Config {
            a2a: crate::config::A2a {
                socket: a2a.to_string_lossy().into_owned(),
            },
            boxes: crate::config::Boxes {
                socket: boxes.to_string_lossy().into_owned(),
                tenant: "iris".into(),
            },
            host: crate::config::Host {
                socket_dir: host_dir.to_string_lossy().into_owned(),
            },
        }
    }

    /// 一次交互会话的产物。
    struct SessionResult {
        status: u8,
        prompts: Vec<String>,
        output: String,
        errors: String,
        line: String,
        history: Vec<String>,
    }

    /// 用脚本输入跑一遍真实交互循环（`InteractiveShell::run_interactively`）。
    async fn run_session(config: Config, lines: Vec<ReadResult>) -> SessionResult {
        run_session_with_ps1(config, lines, "irish-test> ").await
    }

    async fn run_session_with_ps1(
        config: Config,
        lines: Vec<ReadResult>,
        ps1: &str,
    ) -> SessionResult {
        let dir = TestDir::new("session");
        let shell = interactive_shell(ps1).await;
        let out = dir.path().join("out.txt");
        let err = dir.path().join("err.txt");
        capture_shell(&shell, &out, &err).await;
        let (line, line_buffer) = capture_line();
        let mut input =
            IrisInput::with_base(ScriptedInput::new(lines), Arc::clone(&shell), config, line);
        let mut interactive =
            InteractiveShell::new(&shell, &mut input, &InteractiveOptions::default()).unwrap();
        interactive
            .run_interactively()
            .await
            .expect("交互循环应正常结束");
        drop(interactive);
        let shell_guard = shell.lock().await;
        let status = shell_guard.last_exit_status();
        let history = shell_guard
            .history()
            .map(|history| {
                history
                    .iter()
                    .map(|item| item.command_line.clone())
                    .collect()
            })
            .unwrap_or_default();
        drop(shell_guard);
        SessionResult {
            status,
            prompts: input.base.prompts.clone(),
            output: std::fs::read_to_string(&out).unwrap_or_default(),
            errors: std::fs::read_to_string(&err).unwrap_or_default(),
            line: captured_text(&line_buffer),
            history,
        }
    }

    /// 从假 infer 记下的某次请求 metadata 里取 `iris.mcp`。
    fn request_mcps(
        requests: &[Option<std::collections::HashMap<String, serde_json::Value>>],
        index: usize,
    ) -> Vec<core::tool::McpConfig> {
        let metadata = requests[index].as_ref().expect("请求应带顶层 metadata");
        let value = metadata
            .get(core::protocol::META_MCP)
            .expect("请求应带 iris.mcp");
        serde_json::from_value(value.clone()).expect("iris.mcp 应是 McpConfig 列表")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 交互循环执行普通命令并带出退出码() {
        let result = run_session(
            Config::default(),
            vec![
                ReadResult::Input("echo 你好".into()),
                ReadResult::Input("exit 7".into()),
            ],
        )
        .await;
        assert_eq!(result.status, 7, "交互壳应带出 exit 的退出码");
        assert!(
            result.output.contains("你好\n"),
            "普通命令输出应写到终端：{:?}",
            result.output
        );
        // 提示符用 shell 自己的 PS1，每轮读输入前都画。
        assert!(
            result.prompts.iter().all(|prompt| prompt == "irish-test> "),
            "提示符应原样透传：{:?}",
            result.prompts
        );
        // 交互壳结束时按 bash 习惯把 exit 写出来。
        assert!(
            result.errors.contains("exit"),
            "stderr 应有 exit 提示：{:?}",
            result.errors
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 交互循环跳过空行并执行多行命令到_eof() {
        let multiline = "for i in 1 2; do\necho 行-$i\ndone";
        let result = run_session(
            Config::default(),
            vec![
                ReadResult::Input(String::new()),
                ReadResult::Input("   \t ".into()),
                ReadResult::Input(multiline.into()),
            ],
        )
        .await;
        assert_eq!(result.status, 0);
        assert_eq!(result.output, "行-1\n行-2\n");
        // 空行不进历史，多行命令存成一条。
        assert_eq!(result.history, [multiline]);
        // 第一次空行、第二次空行、多行命令、最后的 EOF 各读一次。
        assert_eq!(result.prompts.len(), 4);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 提示符上的_ctrl_c_透传且会话继续() {
        let result = run_session(
            Config::default(),
            vec![
                ReadResult::Interrupted,
                ReadResult::Input("echo 继续".into()),
                ReadResult::Input("exit 0".into()),
            ],
        )
        .await;
        assert_eq!(result.status, 0);
        assert!(
            result.output.contains("继续\n"),
            "取消后可继续执行下一条命令：{:?}",
            result.output
        );
        assert!(
            result.history.iter().all(|line| !line.trim().is_empty()),
            "取消不应往历史里塞空行：{:?}",
            result.history
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 提示符上的_ctrl_c_后_eof_的退出码是_130() {
        let result = run_session(Config::default(), vec![ReadResult::Interrupted]).await;
        assert_eq!(result.status, 130);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 单冒号路由到沙盒并带_boxes_mcp() {
        // AI 回合会装/恢复进程范围的 SIGINT 处理器，所有这类测试串行化，
        // 以免与 SIGINT 测试互换处理器导致偶发失败。
        let _sigint = SIGINT_LOCK.lock().await;
        let dir = TestDir::new("sandbox");
        let infer_dir = dir.path().join("infer");
        std::fs::create_dir_all(&infer_dir).unwrap();
        // 沙盒侧只检查 boxes 套接字存在；假 infer 不真连它。
        let boxes = dir.path().join("boxes.sock");
        std::fs::write(&boxes, b"").unwrap();
        let host_dir = dir.path().join("sockets");
        std::fs::create_dir_all(&host_dir).unwrap();
        let (infer_socket, state, handle) =
            spawn_uds_server_in(&infer_dir, MockExecutor::new(), true).await;
        let config = test_config(&infer_socket, &boxes, &host_dir);

        let result = run_session(
            config,
            vec![
                ReadResult::Input(": 看看磁盘".into()),
                ReadResult::Input("echo 命令行".into()),
            ],
        )
        .await;
        handle.abort();

        assert_eq!(result.status, 0);
        assert!(
            result.output.contains("命令行\n"),
            "普通命令仍交给 shell：{:?}",
            result.output
        );
        assert!(
            !result.output.contains("看看磁盘"),
            "AI 问题不该当 shell 命令：{:?}",
            result.output
        );
        assert_eq!(result.history, [": 看看磁盘", "echo 命令行"]);

        let received = state.received.lock().unwrap().clone();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].2, "看看磁盘");
        assert!(
            state.message_metadata.lock().unwrap()[0].is_none(),
            "iris.mcp 只放请求顶层 metadata"
        );
        let requests = state.request_metadata.lock().unwrap().clone();
        let mcps = request_mcps(&requests, 0);
        assert_eq!(mcps.len(), 1);
        assert_eq!(mcps[0].name, "boxes");
        assert_eq!(
            mcps[0].url.as_deref(),
            Some("http://localhost/tenants/iris/mcp")
        );
        assert_eq!(
            mcps[0].socket.as_deref(),
            Some(boxes.to_string_lossy().as_ref())
        );
        assert!(
            state.tool_outputs.lock().unwrap().is_empty(),
            "单冒号不应调 irish 本机 MCP"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 双冒号启动本机_mcp_调用_shell_并复用同一套接字() {
        let _sigint = SIGINT_LOCK.lock().await;
        let dir = TestDir::new("local");
        let infer_dir = dir.path().join("infer");
        std::fs::create_dir_all(&infer_dir).unwrap();
        let host_dir = dir.path().join("sockets");
        std::fs::create_dir_all(&host_dir).unwrap();
        let (infer_socket, state, handle) =
            spawn_uds_server_in(&infer_dir, MockExecutor::new(), true).await;
        let config = test_config(&infer_socket, &dir.path().join("boxes.sock"), &host_dir);

        let result = run_session(
            config,
            vec![
                ReadResult::Input(":: 调本机工具打印".into()),
                ReadResult::Input(":: 再问一句".into()),
                ReadResult::Input("echo 结束".into()),
            ],
        )
        .await;
        handle.abort();

        assert_eq!(result.status, 0);
        let received = state.received.lock().unwrap().clone();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].2, "调本机工具打印");
        assert_eq!(received[1].2, "再问一句");
        assert_eq!(
            received[0].0, received[1].0,
            "同一交互会话的两次 :: 应复用同一 A2A 上下文"
        );

        // 假 infer 经 iris.mcp 调到真实的交互 shell 工具。
        let tool_outputs = state.tool_outputs.lock().unwrap().clone();
        assert_eq!(tool_outputs.len(), 1);
        assert!(
            tool_outputs[0].contains("本机输出-标记"),
            "{}",
            tool_outputs[0]
        );
        assert!(tool_outputs[0].contains("退出码: 0"), "{}", tool_outputs[0]);

        let requests = state.request_metadata.lock().unwrap().clone();
        let first = request_mcps(&requests, 0);
        let second = request_mcps(&requests, 1);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].name, "irish");
        assert_eq!(first[0].url.as_deref(), Some("http://localhost/mcp"));
        assert_eq!(
            first[0].socket, second[0].socket,
            "本机 MCP 懒启动一次后整会话复用"
        );
        let socket = first[0].socket.as_deref().expect("应有套接字路径");
        assert!(
            socket.starts_with(&host_dir.to_string_lossy().to_string()),
            "套接字应在配置的目录里：{socket}"
        );

        // 命令回显、命令输出与模型文字写进同一个行输出器，按发生顺序排列。
        let echo_at = result
            .line
            .find("printf 本机输出-%s 标记")
            .expect("应回显命令");
        let mark_at = result.line.find("本机输出-标记").expect("应输出命令结果");
        let answer_at = result.line.find("本机工具完成。").expect("应输出模型回答");
        assert!(
            echo_at < mark_at && mark_at < answer_at,
            "实际：{:?}",
            result.line
        );
        assert!(
            result.line.contains("回声：再问一句"),
            "实际：{:?}",
            result.line
        );

        // 会话结束（IrisInput 落下）后本机 MCP 的随机专用目录应被清理。
        assert!(
            std::fs::read_dir(&host_dir).unwrap().next().is_none(),
            "HostMcp drop 后不该留下专用目录"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 双冒号本机工具改了目录后下一个提示符跟着变() {
        let _sigint = SIGINT_LOCK.lock().await;
        let dir = TestDir::new("prompt");
        let infer_dir = dir.path().join("infer");
        std::fs::create_dir_all(&infer_dir).unwrap();
        let host_dir = dir.path().join("sockets");
        std::fs::create_dir_all(&host_dir).unwrap();
        let (infer_socket, _state, handle) =
            spawn_uds_server_in(&infer_dir, MockExecutor::new(), true).await;
        let config = test_config(&infer_socket, &dir.path().join("boxes.sock"), &host_dir);

        let result = run_session_with_ps1(
            config,
            vec![
                ReadResult::Input(":: 调本机工具切目录".into()),
                ReadResult::Input("echo 当前".into()),
            ],
            r"[\W]> ",
        )
        .await;
        handle.abort();

        assert_eq!(result.status, 0);
        assert!(
            !result.prompts[0].contains("tmp"),
            "初始提示符不该已经在 /tmp：{:?}",
            result.prompts
        );
        assert_eq!(
            result.prompts[1], "[tmp]> ",
            "本机工具 cd 后下一轮提示符应重新取 PS1：{:?}",
            result.prompts
        );
        assert_eq!(result.prompts[2], "[tmp]> ");
    }

    static PROBE_SIGNALS: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn probe_sigint(_signal: libc::c_int) {
        PROBE_SIGNALS.fetch_add(1, Ordering::SeqCst);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 双冒号收到_sigint_时取消远端任务并恢复信号处理器() {
        let _sigint = SIGINT_LOCK.lock().await;
        // 先装一个探针处理器：CtrlCGuard 安装时应替换它，Drop 时要还原回它。
        // SAFETY: 测试自己管理本进程的 SIGINT 处理器并在结束时恢复。
        let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut probe: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe {
            probe.sa_sigaction = probe_sigint as *const () as libc::sighandler_t;
            probe.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut probe.sa_mask);
            assert_eq!(
                libc::sigaction(libc::SIGINT, &probe, &mut previous),
                0,
                "装探针信号处理器失败"
            );
        }
        PROBE_SIGNALS.store(0, Ordering::SeqCst);

        let dir = TestDir::new("cancel");
        let infer_dir = dir.path().join("infer");
        std::fs::create_dir_all(&infer_dir).unwrap();
        let host_dir = dir.path().join("sockets");
        std::fs::create_dir_all(&host_dir).unwrap();
        let (infer_socket, state, handle) =
            spawn_uds_server_in(&infer_dir, MockExecutor::new(), true).await;
        let config = test_config(&infer_socket, &dir.path().join("boxes.sock"), &host_dir);

        let shell = interactive_shell("irish-test> ").await;
        let out = dir.path().join("out.txt");
        let err = dir.path().join("err.txt");
        capture_shell(&shell, &out, &err).await;
        let (line, _line_buffer) = capture_line();
        let mut input = IrisInput::with_base(
            ScriptedInput::new(vec![
                ReadResult::Input(":: 慢一点".into()),
                ReadResult::Input("echo 回来".into()),
                ReadResult::Input("exit 0".into()),
            ]),
            Arc::clone(&shell),
            config,
            line,
        );
        let shell_for_task = Arc::clone(&shell);
        let session = tokio::spawn(async move {
            let mut interactive =
                InteractiveShell::new(&shell_for_task, &mut input, &InteractiveOptions::default())
                    .unwrap();
            interactive
                .run_interactively()
                .await
                .expect("交互循环应正常结束");
        });

        // 等假 infer 真的开始慢回合（此时 CtrlCGuard 已安装）再发 SIGINT。
        state.started.notified().await;
        // SAFETY: 只向本线程发 SIGINT；探针/CtrlCGuard 处理器已在进程范围安装。
        unsafe {
            assert_eq!(libc::raise(libc::SIGINT), 0, "发 SIGINT 失败");
        }
        session.await.expect("交互会话任务不应 panic");
        handle.abort();

        let status = shell.lock().await.last_exit_status();
        let output = std::fs::read_to_string(&out).unwrap_or_default();
        assert_eq!(status, 0);
        assert!(
            output.contains("回来\n"),
            "取消后应回到提示符并执行下一条命令：{output:?}"
        );
        assert!(
            state.cancel_calls.load(Ordering::SeqCst) >= 1,
            "Ctrl-C 应触发 CancelTask"
        );
        assert_eq!(
            PROBE_SIGNALS.load(Ordering::SeqCst),
            0,
            "CtrlCGuard 应吞掉这一轮里的 SIGINT"
        );

        // CtrlCGuard 的 Drop 应把原先的（探针）处理器还原回来。
        let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: 读取当前 SIGINT 处理器并恢复测试前保存的处理器。
        unsafe {
            libc::sigaction(libc::SIGINT, std::ptr::null(), &mut current);
            assert_eq!(
                current.sa_sigaction, probe.sa_sigaction,
                "CtrlCGuard Drop 后应还原原来的信号处理器"
            );
            libc::sigaction(libc::SIGINT, &previous, std::ptr::null_mut());
        }
    }
}
