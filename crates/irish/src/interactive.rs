//! 交互壳：brush 的交互循环加 reedline 行编辑，AI 行拦下来走 A2A 聊天。
//!
//! 行编辑、历史、补全、多行续行、Ctrl-C 清行都是 brush 的 `InteractiveShell`
//! 与 reedline 后端现成的；irish 只在它们上面加一层输入路由：普通行原样
//! 交回给 shell，`:` / `::` 开头的行走 A2A。提示符就是 shell 的 PS1，不加装饰。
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
struct IrisInput {
    base: ReedlineInputBackend,
    chat: Arc<Mutex<Chat>>,
    shell: ShellRef,
    config: Config,
    /// 本机 shell MCP，第一次 `::` 才启动。
    host: Option<HostMcp>,
    /// 模型顺序输出与工具输出共用的行状态。
    line: LineWriter,
}

impl IrisInput {
    /// 用交互壳的 shell 引用建行编辑后端；同时记下配置与 shell 句柄。
    fn new(shell: &ShellRef, config: &Config) -> Result<Self, ShellError> {
        let base = ReedlineInputBackend::new(&UIOptions::default(), shell)?;
        Ok(Self {
            base,
            chat: Arc::new(Mutex::new(Chat::new(config.a2a.clone()))),
            shell: Arc::clone(shell),
            config: config.clone(),
            host: None,
            line: LineWriter::stdout(),
        })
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

impl InputBackend for IrisInput {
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
        loop {
            // 提示符就用 shell 自己的，不加任何装饰或引导符说明。
            let shown = InteractivePrompt {
                prompt: prompt.clone(),
                alt_side_prompt: alt_side_prompt.clone(),
                continuation_prompt: continuation_prompt.clone(),
            };
            let line = match self.base.read_line(shell, shown).await? {
                ReadResult::Input(line) => line,
                // Ctrl-C、Ctrl-D、键绑定命令原样交回交互循环。
                other => return Ok(other),
            };
            match route(&line) {
                // 空行：重新显示提示符，不进历史（shell 本身也会忽略空行）。
                Route::Empty => continue,
                Route::Shell(line) => return Ok(ReadResult::Input(line)),
                Route::Chat { guide, text } => {
                    Self::remember(shell, &line).await;
                    self.chat_turn(guide, text).await;
                    continue;
                }
            }
        }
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
