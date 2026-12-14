//! iris：终端里的编码助手。
//!
//! 用法：
//! - `iris` 进交互界面。
//! - `iris 查看下磁盘用量` 直接跑一遍，把回答打到标准输出。
//!
//! 配置在 `~/.config/iris/config.toml`，缺了会按默认值生成。
//! 对话文件写在 `~/.agents/chats/` 下，一条消息一行 JSON。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use rig_core::DynModel;
use rig_core::completion::Message;
use rig_core::operation::Completion;
use rig_core::providers::openai::OpenAIConfig;
use the_iris::config::{Config, expand_home};
use the_iris::store::FileStore;
use the_iris::{Context, Inference};
use tokio::task::JoinHandle;

/// 后台推理任务：跑完把上下文与结果一起交回。
type PendingRun = JoinHandle<(Context<FileStore>, Result<String, String>)>;

/// 交互界面与一次性执行共用的模型句柄。
struct Session {
    model: DynModel<Completion>,
    /// 外壳工具只建一次，多次推理共用它的会话表。
    shell: std::sync::Arc<the_iris::tool::ShellTool>,
    max_steps: usize,
    temperature: Option<f64>,
    model_name: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config_path = config_path();
    let (config, created) = Config::load_or_create(&config_path)?;
    if created {
        eprintln!("已生成配置：{}", config_path.display());
    }

    let session = Session::build(&config)?;
    let chats = config.chats_dir();
    std::fs::create_dir_all(&chats)?;

    let prompt = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let context = open_chat(&chats, &config).await?;

    if prompt.trim().is_empty() {
        interactive(context, session, &config).await
    } else {
        one_shot(prompt, context, session).await
    }
}

impl Session {
    fn build(config: &Config) -> Result<Self, Box<dyn std::error::Error>> {
        if config.provider.model.trim().is_empty() {
            return Err(format!(
                "配置里没有模型名。请编辑 {} 的 provider.model。",
                config_path().display()
            )
            .into());
        }

        let key = config
            .api_key()
            .ok_or_else(|| format!("缺少密钥。请设置环境变量 {}。", config.provider.api_key_env))?;

        let mut openai = OpenAIConfig::new(key);
        if let Some(base_url) = config.provider.base_url.as_deref() {
            openai = openai.with_base_url(base_url.to_string());
        }
        let provider = openai.client();
        let model: DynModel<Completion> =
            provider.completion(config.provider.model.clone()).erase();

        Ok(Self {
            model,
            shell: the_iris::tool::ShellTool::new(),
            max_steps: config.agent.max_steps.max(1),
            temperature: config.agent.temperature,
            model_name: config.provider.model.clone(),
        })
    }

    fn inference(&self, context: Context<FileStore>) -> Inference<FileStore> {
        let mut inference = Inference::new(self.model.clone(), context)
            .with_tools([self.shell.tool()])
            .with_max_steps(self.max_steps);
        if let Some(temperature) = self.temperature {
            inference = inference.with_temperature(temperature);
        }
        inference
    }
}

/// 配置路径。遵循 XDG，缺省 `~/.config/iris/config.toml`。
fn config_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(dir).join("iris").join("config.toml");
    }
    expand_home("~/.config/iris/config.toml")
}

/// 新开一个对话文件，并写入系统提示词。
async fn open_chat(
    chats: &Path,
    config: &Config,
) -> Result<Context<FileStore>, Box<dyn std::error::Error>> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default();
    let path = chats.join(format!("chat-{stamp}.jsonl"));

    let mut context = Context::<FileStore>::open(&path).await?;
    if context.is_empty() {
        context
            .push(Message::system(config.system_prompt().to_string()))
            .await;
    }
    Ok(context)
}

/// 一次性执行：跑完把回答打出来。
async fn one_shot(
    prompt: String,
    context: Context<FileStore>,
    session: Session,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut inference = session.inference(context);
    inference.context_mut().push(Message::user(prompt)).await;

    let run = inference.run().await?;
    match run.answer() {
        Some(answer) => println!("{answer}"),
        None => eprintln!("这次推理没有给出回答：{:?}", run.end),
    }
    Ok(())
}

// -- 交互界面 --------------------------------------------------------------

/// 界面状态。对话文本单独存一份，推理期间上下文由后台任务持有。
struct App {
    lines: Vec<Line<'static>>,
    input: String,
    scroll: u16,
    state: String,
    /// 上下文里的消息条数。
    messages: usize,
    /// 上下文文本的字符数。
    chars: usize,
}

impl App {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            input: String::new(),
            scroll: u16::MAX,
            state: "就绪".to_string(),
            messages: 0,
            chars: 0,
        }
    }

    fn push_block(&mut self, title: &str, color: Color, body: &str) {
        let mut lines = Vec::new();
        for (index, line) in body.lines().enumerate() {
            let style = if index == 0 {
                Style::default().fg(color).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let text = if index == 0 {
                format!("{title} {line}")
            } else {
                format!("   {line}")
            };
            lines.push(Line::styled(text, style));
        }
        if body.trim().is_empty() {
            lines.push(Line::styled(title.to_string(), Style::default().fg(color)));
        }
        self.lines.extend(lines);
        self.lines.push(Line::default());
        self.scroll = u16::MAX;
    }
}

async fn interactive(
    context: Context<FileStore>,
    session: Session,
    config: &Config,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut app = App::new();
    let mut context = Some(context);
    let mut pending: Option<PendingRun> = None;
    let mut terminal = ratatui::init();

    // 打开时把已有消息画出来（新对话里只有系统提示词）。
    if let Some(current) = &context {
        app.messages = current.len();
        app.chars = current.text().chars().count();
        app.push_block("系统", Color::DarkGray, config.system_prompt());
    }

    loop {
        draw(&mut terminal, &app, &session, pending.is_some())?;

        while event::poll(Duration::ZERO)? {
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }

            match key.code {
                KeyCode::Esc => {
                    ratatui::restore();
                    return Ok(());
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    ratatui::restore();
                    return Ok(());
                }
                KeyCode::Enter => {
                    let prompt = app.input.trim().to_string();
                    if prompt.is_empty() || pending.is_some() {
                        continue;
                    }
                    let Some(mut current) = context.take() else {
                        continue;
                    };
                    app.input.clear();
                    app.push_block("你", Color::Cyan, &prompt);
                    app.state = "思考中".to_string();

                    current.push(Message::user(prompt)).await;
                    app.messages = current.len();
                    app.chars = current.text().chars().count();
                    let inference = session.inference(current);
                    pending = Some(tokio::spawn(async move {
                        let mut inference = inference;
                        let outcome = inference.run().await;
                        let context = inference.into_context();
                        let text = match outcome {
                            Ok(run) => match run.answer() {
                                Some(answer) => Ok(answer),
                                None => Ok(format!("（没有回答，结束原因：{:?}）", run.end)),
                            },
                            Err(error) => Err(error.to_string()),
                        };
                        (context, text)
                    }));
                }
                KeyCode::Backspace => {
                    app.input.pop();
                }
                KeyCode::Char(character) => {
                    if !key.modifiers.contains(KeyModifiers::CONTROL) {
                        app.input.push(character);
                    }
                }
                KeyCode::Up => app.scroll = app.scroll.saturating_sub(3),
                KeyCode::Down => app.scroll = app.scroll.saturating_add(3),
                KeyCode::PageUp => app.scroll = app.scroll.saturating_sub(20),
                KeyCode::PageDown => app.scroll = app.scroll.saturating_add(20),
                _ => {}
            }
        }

        if let Some(handle) = &pending
            && handle.is_finished()
        {
            let handle = pending.take().expect("刚判断过");
            match handle.await {
                Ok((returned, Ok(answer))) => {
                    app.messages = returned.len();
                    app.chars = returned.text().chars().count();
                    context = Some(returned);
                    app.push_block("助手", Color::Green, &answer);
                    app.state = "就绪".to_string();
                }
                Ok((returned, Err(error))) => {
                    app.messages = returned.len();
                    app.chars = returned.text().chars().count();
                    context = Some(returned);
                    app.push_block("错误", Color::Red, &error);
                    app.state = "出错".to_string();
                }
                Err(error) => {
                    app.push_block("错误", Color::Red, &error.to_string());
                    app.state = "出错".to_string();
                }
            }
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn draw(
    terminal: &mut ratatui::DefaultTerminal,
    app: &App,
    session: &Session,
    busy: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    terminal.draw(|frame| {
        let [conversation, status, input] = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(3),
        ])
        .areas(frame.area());

        let body = Text::from(app.lines.clone());
        let paragraph = Paragraph::new(body)
            .wrap(Wrap { trim: false })
            .scroll((app.scroll, 0))
            .block(Block::default().borders(Borders::ALL).title(" 对话 "));
        frame.render_widget(paragraph, conversation);

        let state = if busy {
            "思考中…"
        } else {
            app.state.as_str()
        };
        let status_line = Line::from(vec![
            ratatui::text::Span::styled(
                format!(" {} ", session.model_name),
                Style::default().fg(Color::Black).bg(Color::Cyan),
            ),
            ratatui::text::Span::raw(format!(
                " {} 条消息 · 上下文 {} 字",
                app.messages, app.chars
            )),
            ratatui::text::Span::raw(format!(" · {state}")),
            ratatui::text::Span::raw(" · Esc 退出"),
        ]);
        frame.render_widget(Paragraph::new(status_line), status);

        let input_box = Paragraph::new(app.input.as_str())
            .block(Block::default().borders(Borders::ALL).title(" 输入 "));
        frame.render_widget(input_box, input);
    })?;
    Ok(())
}
