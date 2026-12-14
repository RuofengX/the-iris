//! iris：终端里的编码助手。
//!
//! 用法：
//! - `iris` 进交互界面。
//! - `iris 查看下磁盘用量` 直接跑一遍，把回答打到标准输出。
//! - 默认不给模型系统外壳。要执行命令就加 `--allow-shell`。
//!
//! 配置在 `~/.config/iris/config.toml`，缺了会按默认值生成。
//! 对话文件写在 `~/.agents/chats/` 下，一条消息一行 JSON。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use rig_core::DynModel;
use rig_core::completion::Message;
use rig_core::operation::Completion;
use rig_core::providers::openai::OpenAIConfig;
use rig_core::tool::DynamicTool;
use the_iris::config::{Config, expand_home};
use the_iris::prompt::build_prompt;
use the_iris::store::FileStore;
use the_iris::tool::{McpServer, Toolbox};
use the_iris::{Context, Inference};
use tokio::task::JoinHandle;

/// 后台推理任务：跑完把上下文与结果一起交回。
type PendingRun = JoinHandle<(Context<FileStore>, Result<String, String>)>;

/// 命令行参数。
struct Args {
    allow_shell: bool,
    prompt: String,
}

/// 交互界面与一次性执行共用的模型句柄。
struct Session {
    model: DynModel<Completion>,
    /// 工具只建一次，多次推理共用同一批，外壳的会话表也随之保留。
    tools: Vec<DynamicTool>,
    system_prompt: String,
    max_steps: usize,
    temperature: Option<f64>,
    model_name: String,
}

/// 进交互界面后，离开作用域就还原终端。
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args();

    let config_path = config_path();
    let (config, created) = Config::load_or_create(&config_path)?;
    if created {
        eprintln!("已生成配置：{}", config_path.display());
    }

    let tools = build_tools(&config, args.allow_shell).await;
    let session = Session::build(&config, tools)?;

    let chats = config.chats_dir();
    std::fs::create_dir_all(&chats)?;
    let context = open_chat(&chats, &session.system_prompt).await?;

    if args.prompt.trim().is_empty() {
        interactive(context, session).await
    } else {
        one_shot(args.prompt, context, session).await
    }
}

/// 读命令行。`--` 之后的全部当作提示词。
fn parse_args() -> Args {
    let mut allow_shell = false;
    let mut words: Vec<String> = Vec::new();
    let mut literal = false;

    for argument in std::env::args().skip(1) {
        if literal {
            words.push(argument);
            continue;
        }
        match argument.as_str() {
            "--" => literal = true,
            "--allow-shell" => allow_shell = true,
            "-h" | "--help" => {
                println!(
                    "iris - 终端里的编码助手\n\n\
                     用法：\n  iris [--allow-shell] [提示词...]\n\n\
                     选项：\n  \
                     --allow-shell  给模型系统外壳工具。默认不给。\n  \
                     -h, --help     显示这段帮助。\n  \
                     -V, --version  显示版本。\n\n\
                     不带提示词就进交互界面。"
                );
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("iris {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => words.push(other.to_string()),
        }
    }

    Args {
        allow_shell,
        prompt: words.join(" "),
    }
}

/// 按配置组装工具。MCP 连不上只警告，不影响启动。
async fn build_tools(config: &Config, allow_shell: bool) -> Vec<DynamicTool> {
    let mut toolbox = Toolbox::new();
    if allow_shell {
        toolbox = toolbox.shell();
    }

    for server in &config.mcp.servers {
        let name = server.name.clone();
        let prefix = server.prefix_tools;
        match McpServer::connect(server.clone()).await {
            Ok(connection) => match connection.tools(prefix).await {
                Ok(tools) => {
                    let count = tools.len();
                    toolbox = toolbox.extend(tools);
                    eprintln!("MCP {name}：接入 {count} 个工具");
                }
                Err(error) => eprintln!("警告：MCP {name} 取工具失败：{error}"),
            },
            Err(error) => eprintln!("警告：MCP {name} 连不上：{error}"),
        }
    }

    let tools = toolbox.into_tools();
    if tools.is_empty() {
        eprintln!("提示：这次没有可用工具。加 --allow-shell 可启用系统外壳。");
    }
    tools
}

impl Session {
    fn build(config: &Config, tools: Vec<DynamicTool>) -> Result<Self, Box<dyn std::error::Error>> {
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

        // 手写的提示词优先，留空就按这次真正的工具生成。
        let system_prompt = config
            .system_prompt()
            .map(str::to_string)
            .unwrap_or_else(|| build_prompt(&tools));

        Ok(Self {
            model,
            tools,
            system_prompt,
            max_steps: config.agent.max_steps.max(1),
            temperature: config.agent.temperature,
            model_name: config.provider.model.clone(),
        })
    }

    fn inference(&self, context: Context<FileStore>) -> Inference<FileStore> {
        let mut inference = Inference::new(self.model.clone(), context)
            .with_tools(self.tools.clone())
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
    system_prompt: &str,
) -> Result<Context<FileStore>, Box<dyn std::error::Error>> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default();
    let path = chats.join(format!("chat-{stamp}.jsonl"));

    let mut context = Context::<FileStore>::open(&path).await?;
    if context.is_empty() {
        context
            .push(Message::system(system_prompt.to_string()))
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
    /// 是否贴住底部。用户往上翻就关掉，回到最底再打开。
    follow: bool,
    /// 关闭贴底后的滚动位置，单位是显示行。
    offset: u16,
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
            follow: true,
            offset: 0,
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
        self.follow = true;
    }
}

async fn interactive(
    context: Context<FileStore>,
    session: Session,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut app = App::new();
    let mut context = Some(context);
    let mut pending: Option<PendingRun> = None;
    let _guard = TerminalGuard;
    let mut terminal = ratatui::init();

    if let Some(current) = &context {
        app.messages = current.len();
        app.chars = current.text().chars().count();
        app.push_block("系统", Color::DarkGray, &session.system_prompt);
    }

    loop {
        terminal.draw(|frame| {
            render(
                frame,
                &mut app,
                &session.model_name,
                session.tools.len(),
                pending.is_some(),
            )
        })?;

        while event::poll(Duration::ZERO)? {
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }

            match key.code {
                KeyCode::Esc => return Ok(()),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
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
                KeyCode::Up => {
                    app.follow = false;
                    app.offset = app.offset.saturating_sub(3);
                }
                KeyCode::Down => {
                    app.offset = app.offset.saturating_add(3);
                }
                KeyCode::PageUp => {
                    app.follow = false;
                    app.offset = app.offset.saturating_sub(20);
                }
                KeyCode::PageDown => {
                    app.offset = app.offset.saturating_add(20);
                }
                KeyCode::End => app.follow = true,
                KeyCode::Home => {
                    app.follow = false;
                    app.offset = 0;
                }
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

/// 画一帧。滚动位置在这里算，因为要拿到视口高度。
fn render(frame: &mut ratatui::Frame, app: &mut App, model_name: &str, tools: usize, busy: bool) {
    let [conversation, status, input] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(3),
    ])
    .areas(frame.area());

    let scroll = resolve_scroll(app, conversation);
    let paragraph = Paragraph::new(Text::from(app.lines.clone()))
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0))
        .block(Block::default().borders(Borders::ALL).title(" 对话 "));
    frame.render_widget(paragraph, conversation);

    let state = if busy {
        "思考中…"
    } else {
        app.state.as_str()
    };
    let status_line = Line::from(vec![
        Span::styled(
            format!(" {model_name} "),
            Style::default().fg(Color::Black).bg(Color::Cyan),
        ),
        Span::raw(format!(
            " {} 条消息 · 上下文 {} 字 · 工具 {} 个",
            app.messages, app.chars, tools
        )),
        Span::raw(format!(" · {state}")),
        Span::raw(" · Esc 退出"),
    ]);
    frame.render_widget(Paragraph::new(status_line), status);

    let input_box = Paragraph::new(app.input.as_str())
        .block(Block::default().borders(Borders::ALL).title(" 输入 "));
    frame.render_widget(input_box, input);
}

/// 算出这一帧的滚动位置，并把结果写回界面状态。
fn resolve_scroll(app: &mut App, area: Rect) -> u16 {
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
    let inner_height = area.height.saturating_sub(2);

    let total: u16 = app
        .lines
        .iter()
        .map(|line| {
            let width = line.width();
            let wrapped = width.div_ceil(inner_width);
            wrapped.max(1) as u16
        })
        .sum();

    let max_scroll = total.saturating_sub(inner_height);
    let scroll = if app.follow {
        max_scroll
    } else {
        app.offset.min(max_scroll)
    };
    app.offset = scroll;
    scroll
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;

    /// 画一帧，返回去掉空白的缓冲文本。
    fn draw(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| render(frame, app, "deepseek-chat", 0, false))
            .unwrap();
        let buffer = terminal.backend().buffer();
        buffer
            .content()
            .iter()
            .flat_map(|cell| cell.symbol().chars())
            .filter(|character| !character.is_whitespace())
            .collect()
    }

    #[test]
    fn 对话区画出内容() {
        let mut app = App::new();
        app.push_block("系统", Color::DarkGray, "你好，这是系统提示词");
        app.input.push_str("看看磁盘");

        let text = draw(&mut app);
        assert!(text.contains("系统提示词"), "实际画出的内容：{text}");
        assert!(text.contains("看看磁盘"));
        assert!(text.contains("deepseek-chat"));
    }

    #[test]
    fn 贴底时看到最后一行() {
        let mut app = App::new();
        for index in 0..100 {
            app.push_block("你", Color::Cyan, &format!("第 {index} 行"));
        }

        let text = draw(&mut app);
        assert!(text.contains("第99行"), "实际画出的内容：{text}");
        assert!(!text.contains("第0行"));
    }

    #[test]
    fn 往上翻就停在原处() {
        let mut app = App::new();
        for index in 0..100 {
            app.push_block("你", Color::Cyan, &format!("第 {index} 行"));
        }

        app.follow = false;
        app.offset = 0;
        let text = draw(&mut app);
        assert!(text.contains("第0行"), "实际画出的内容：{text}");
        assert!(!text.contains("第99行"));
    }
}
