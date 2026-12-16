//! 交互壳：brush 的交互循环加 reedline 行编辑，AI 行拦下来走 A2A 聊天。
//!
//! 行编辑、历史、补全、多行续行、Ctrl-C 清行都是 brush 的 `InteractiveShell`
//! 与 reedline 后端现成的；irish 只在它们上面加一层输入路由：普通行原样
//! 交回给 shell，`! ` / `^ ` 开头的行走 A2A，`?` 切换默认模式。
//!
//! 启动不读模型配置、不连 infer：配置只用于默认模式与 A2A 地址，读失败就按
//! 默认模式跑；连不上 infer 只影响 AI 行。

use std::sync::Arc;

use brush_interactive::ReedlineInputBackend;
use brush_interactive::{
    InputBackend, InteractiveOptions, InteractivePrompt, InteractiveShell, ReadResult, ShellError,
    ShellRef, UIOptions,
};
use core::Cancel;
use tokio::sync::{Mutex, mpsc};

use crate::chat::Chat;
use crate::config::Config;
use crate::route::{Guide, Route, Router, prompt_prefix};
use crate::shell::{self, Settings};
use crate::tui;

/// 输入层：先走 brush 的 reedline 读一行，AI 行拦下来自己处理，其余交回 shell。
struct IrisInput {
    base: ReedlineInputBackend,
    router: Router,
    chat: Arc<Mutex<Chat>>,
}

impl IrisInput {
    /// 用交互壳的 shell 引用建行编辑后端；同时记下默认模式与 A2A 配置。
    fn new(shell: &ShellRef, config: &Config) -> Result<Self, ShellError> {
        let base = ReedlineInputBackend::new(&UIOptions::default(), shell)?;
        Ok(Self {
            base,
            router: Router::new(config.a2a.default_mode),
            chat: Arc::new(Mutex::new(Chat::new(config.a2a.clone()))),
        })
    }

    /// 把拦截下来的行记进 shell 历史，Up 能翻到。
    async fn remember<SE: brush_core::ShellExtensions>(shell: &ShellRef<SE>, line: &str) {
        let _ = shell.lock().await.add_to_history(line);
    }

    /// 跑一轮 AI 聊天：界面画在终端上，结束回到提示符。
    async fn chat_turn(&self, guide: Guide, text: String) {
        if text.is_empty() {
            eprintln!("✗ 需要问题：`{} 问题`", guide.glyph());
            return;
        }
        // 缺配置先报，不为一个配置错误闪一下界面。
        if let Err(error) = self.chat.lock().await.check(guide) {
            eprintln!("✗ {error}");
            return;
        }
        let cancel = Cancel::new();
        let (sender, updates) = mpsc::unbounded_channel();
        let chat = Arc::clone(&self.chat);
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            let mut chat = chat.lock().await;
            chat.ask(guide, &text, &task_cancel, move |update| {
                let _ = sender.send(update);
            })
            .await
        });
        // 结果已经画在终端历史里，这里不需要再用。
        let _ = tui::run(
            guide.label(),
            tui::Pending {
                task,
                updates,
                cancel,
            },
        )
        .await;
    }
}

impl InputBackend for IrisInput {
    async fn read_line(
        &mut self,
        shell: &ShellRef<impl brush_core::ShellExtensions>,
        prompt: InteractivePrompt,
    ) -> Result<ReadResult, ShellError> {
        let InteractivePrompt {
            prompt: base,
            alt_side_prompt,
            continuation_prompt,
        } = prompt;
        loop {
            let shown = InteractivePrompt {
                prompt: format!("{} │ {base}", prompt_prefix(self.router.mode())),
                alt_side_prompt: alt_side_prompt.clone(),
                continuation_prompt: continuation_prompt.clone(),
            };
            let line = match self.base.read_line(shell, shown).await? {
                ReadResult::Input(line) => line,
                // Ctrl-C、Ctrl-D、键绑定命令原样交回交互循环。
                other => return Ok(other),
            };
            match self.router.route(&line) {
                // 空行：重新显示提示符，不进历史（shell 本身也会忽略空行）。
                Route::Empty => continue,
                Route::Shell(line) => return Ok(ReadResult::Input(line)),
                Route::Toggled(_) => {
                    Self::remember(shell, &line).await;
                    continue;
                }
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
    // 普通 shell 启动不该被配置读失败挡住：读不到就按默认模式跑，只提示一次。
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
    i32::from(code)
}
