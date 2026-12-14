//! 终端界面：像 bash 一样的提示符，不是一块固定窗口。
//!
//! 已定稿的内容通过 `Terminal::insert_before` 写进终端自己的滚动历史，
//! 视口只保留状态行、正在流的尾部与输入行。这样鼠标滚轮、翻页键、
//! 复制粘贴都用终端原生的，不用我们实现。

mod markdown;

use std::io::{self, Stdout};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Paragraph, Widget, Wrap};
use ratatui::{Terminal, TerminalOptions, Viewport};
use rig_core::completion::Message;
use rig_core::streaming::{Item, PartKind, StreamEvent};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::task::JoinHandle;

use crate::Context;
use crate::infer::{Inference, Run};
use crate::store::FileStore;

/// 视口高度：状态行 + 尾部 + 输入行。
const VIEW_HEIGHT: u16 = 10;
/// 等待动画的帧。
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// 一轮推理跑完带回来的东西。
type Finished = (Context<FileStore>, Result<Run, String>);

/// 后台推理任务与它的事件流。
struct Pending {
    task: JoinHandle<Finished>,
    events: UnboundedReceiver<Item<StreamEvent>>,
}

/// 界面状态。
#[derive(Default)]
struct App {
    input: String,
    /// 当前回答的原文，流式累积。
    answer: String,
    /// 当前回答里已经出现的工具调用行。
    tools: Vec<Line<'static>>,
    /// 正在收的参数片段，只用于显示。
    arguments: String,
    /// 是否有一轮推理在跑。
    busy: bool,
    /// 动画帧号。
    tick: usize,
    /// 状态行右侧的文字。
    status: String,
    /// 上下文用量。
    messages: usize,
    chars: usize,
    /// 需要重画。
    dirty: bool,
}

/// 持有终端，离开作用域就还原。
struct Screen;

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = crossterm::execute!(io::stdout(), crossterm::cursor::Show);
    }
}

/// 开一个内联视口的终端。
///
/// 不进备用屏，所以之前打印的内容都留在终端历史里。
fn setup() -> io::Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let backend = CrosstermBackend::new(io::stdout());
    let options = TerminalOptions {
        viewport: Viewport::Inline(VIEW_HEIGHT),
    };
    Terminal::with_options(backend, options)
}

impl App {
    fn apply(&mut self, item: Item<StreamEvent>) {
        // 只认事件；未知项与其余种类不影响界面。
        let Item::Event(event) = item else {
            return;
        };
        self.dirty = true;
        match event {
            StreamEvent::Text { text, .. } => self.answer.push_str(&text),
            StreamEvent::Reasoning { text, .. } => {
                // 思考单独一行灰字，只保留最新一行，避免占满视口。
                self.status = format!("思考 {}", clip(&text, 40));
            }
            StreamEvent::Start {
                kind: PartKind::ToolCall,
                name,
                ..
            } => {
                if let Some(name) = name {
                    self.tools.push(Line::from(vec![
                        Span::styled("⏺ ", Style::default().fg(Color::Cyan)),
                        Span::styled(
                            name.to_string(),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                    ]));
                }
                self.arguments.clear();
            }
            StreamEvent::Arguments { json, .. } => self.arguments.push_str(&json),
            StreamEvent::End {
                content: rig_core::completion::AssistantContent::ToolCall(call),
                ..
            } => {
                let arguments = call.function.arguments_value().to_string();
                self.tools.push(Line::from(vec![
                    Span::raw("  ⎿ "),
                    Span::styled(clip(&arguments, 100), Style::default().fg(Color::DarkGray)),
                ]));
                self.arguments.clear();
            }
            _ => {}
        }
    }

    /// 把跑完的回答与工具行拼成一块待插入历史的行。
    fn take_block(&mut self) -> Vec<Line<'static>> {
        let mut block = std::mem::take(&mut self.tools);
        if !self.answer.trim().is_empty() {
            block.extend(markdown::render(&self.answer));
        }
        self.answer.clear();
        block
    }
}

/// 跑交互界面。
pub async fn run<F>(
    context: Context<FileStore>,
    banner: &str,
    make: F,
) -> Result<(), Box<dyn std::error::Error>>
where
    F: Fn(Context<FileStore>) -> Inference<FileStore>,
{
    let _screen = Screen;
    // 内联视口要读终端光标位置。管道或哑终端读不到，直接说明白。
    let mut terminal = setup().map_err(|error| {
        format!("这个终端不支持内联视口（读不到光标位置）：{error}。请在真实终端里运行。")
    })?;
    let mut app = App {
        messages: context.len(),
        chars: context.text().chars().count(),
        status: banner.to_string(),
        ..App::default()
    };

    insert(
        &mut terminal,
        vec![Line::styled(
            banner.to_string(),
            Style::default().fg(Color::DarkGray),
        )],
    )?;

    let mut pending: Option<Pending> = None;
    let mut context = Some(context);

    loop {
        // 1. 收流式事件。
        if let Some(current) = &mut pending {
            while let Ok(item) = current.events.try_recv() {
                app.apply(item);
            }
        }

        // 2. 收推理结果。
        if let Some(current) = &mut pending
            && current.task.is_finished()
        {
            let finished = pending.take().expect("刚判断过");
            match finished.task.await {
                Ok((returned, Ok(run))) => {
                    app.messages = returned.len();
                    app.chars = returned.text().chars().count();
                    context = Some(returned);
                    app.status = status_line(&run);
                }
                Ok((returned, Err(error))) => {
                    app.messages = returned.len();
                    app.chars = returned.text().chars().count();
                    context = Some(returned);
                    app.tools.push(Line::styled(
                        format!("✗ {error}"),
                        Style::default().fg(Color::Red),
                    ));
                    app.status = "出错".to_string();
                }
                Err(error) => {
                    app.tools.push(Line::styled(
                        format!("✗ {error}"),
                        Style::default().fg(Color::Red),
                    ));
                    app.status = "出错".to_string();
                }
            }

            app.busy = false;
            let block = app.take_block();
            insert(&mut terminal, block)?;
            app.dirty = true;
        }

        // 3. 画。
        if app.dirty || app.busy {
            draw(&mut terminal, &app)?;
            app.dirty = false;
        }

        // 4. 收键盘。
        if event::poll(Duration::from_millis(16))? {
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }

            match key.code {
                KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(());
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(current) = &pending {
                        current.task.abort();
                    }
                    app.input.clear();
                    app.dirty = true;
                }
                KeyCode::Esc => {
                    if let Some(current) = &pending {
                        current.task.abort();
                    } else {
                        return Ok(());
                    }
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
                    app.answer.clear();
                    app.status = "思考中".to_string();
                    app.busy = true;
                    app.dirty = true;

                    insert(
                        &mut terminal,
                        vec![Line::from(vec![
                            Span::styled("❯ ", Style::default().fg(Color::Cyan)),
                            Span::raw(prompt.clone()),
                        ])],
                    )?;

                    current.push(Message::user(prompt)).await;
                    let mut inference = make(current);
                    let (sender, events) = mpsc::unbounded_channel();
                    let task = tokio::spawn(async move {
                        let result = inference
                            .run_streaming(move |item| {
                                let _ = sender.send(item);
                            })
                            .await
                            .map_err(|error| error.to_string());
                        (inference.into_context(), result)
                    });
                    pending = Some(Pending { task, events });
                }
                KeyCode::Backspace => {
                    app.input.pop();
                    app.dirty = true;
                }
                KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    app.input.push(character);
                    app.dirty = true;
                }
                _ => {}
            }
        }

        // 忙时也要歇一下，否则整机空转。
        if app.busy {
            app.tick = app.tick.wrapping_add(1);
            tokio::time::sleep(Duration::from_millis(16)).await;
        } else {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
}

/// 把一段行插进终端历史。
fn insert(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    lines: Vec<Line<'static>>,
) -> io::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let width = terminal.size()?.width;
    let height = wrapped_height(&lines, width);
    if height == 0 {
        return Ok(());
    }
    let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    terminal.insert_before(height, |buffer| {
        let area = buffer.area;
        paragraph.render(area, buffer);
    })?;
    Ok(())
}

/// 按字符折行估算行数。`paragraph.line_count` 还是不稳定接口，只能自己算。
fn wrapped_height(lines: &[Line<'static>], width: u16) -> u16 {
    let width = width.max(1) as usize;
    lines
        .iter()
        .map(|line| {
            let line_width = line.width();
            if line_width == 0 {
                1
            } else {
                line_width.div_ceil(width)
            }
        })
        .sum::<usize>() as u16
}

/// 画一帧：状态行、尾部、输入行。
fn draw(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &App) -> io::Result<()> {
    terminal.draw(|frame| {
        let [status_area, tail_area, input_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        // 状态行：动画 + 状态 + 用量。
        let frame_text = if app.busy {
            SPINNER[app.tick / 5 % SPINNER.len()]
        } else {
            "●"
        };
        let status = Line::from(vec![
            Span::styled(frame_text, Style::default().fg(Color::Cyan)),
            Span::raw(" "),
            Span::styled(clip(&app.status, 60), Style::default().fg(Color::DarkGray)),
            Span::raw(format!("  · {} 条 · {} 字", app.messages, app.chars)),
        ]);
        frame.render_widget(Paragraph::new(status), status_area);

        // 尾部：工具行 + 当前回答的最后几行。
        let mut tail = app.tools.clone();
        tail.extend(markdown::render(&app.answer));
        if !app.arguments.is_empty() {
            tail.push(Line::styled(
                format!("  参数 {}", clip(&app.arguments, 80)),
                Style::default().fg(Color::DarkGray),
            ));
        }
        let visible = tail_area.height as usize;
        if tail.len() > visible {
            tail.drain(..tail.len() - visible);
        }
        frame.render_widget(
            Paragraph::new(Text::from(tail)).wrap(Wrap { trim: false }),
            tail_area,
        );

        // 输入行：提示符 + 内容，光标跟在内容后面。
        let prompt = Line::from(vec![
            Span::styled("❯ ", Style::default().fg(Color::Cyan)),
            Span::raw(app.input.clone()),
        ]);
        let offset = Line::from(format!("❯ {}", app.input)).width() as u16;
        frame.render_widget(Paragraph::new(prompt), input_area);
        frame.set_cursor_position((input_area.x + offset, input_area.y));
    })?;
    Ok(())
}

/// 跑完一轮后状态行显示的说明。
fn status_line(run: &Run) -> String {
    let steps = run.steps.len();
    let tools: usize = run.steps.iter().map(|step| step.tools.len()).sum();
    format!("完成 · {steps} 步 · {tools} 次工具调用")
}

/// 截到指定字符数，超出补省略号。
fn clip(text: &str, limit: usize) -> String {
    let single: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut clipped: String = single.chars().take(limit).collect();
    if clipped.chars().count() < single.chars().count() {
        clipped.push('…');
    }
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 回答按markdown出块() {
        let mut app = App {
            answer: "## 标题\n\n- 一\n- 二".to_string(),
            ..App::default()
        };
        let block = app.take_block();
        let text: String = block
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("标题"), "实际: {text}");
        assert!(text.contains('一'));
        assert!(app.answer.is_empty());
    }

    #[test]
    fn 截断保留前缀() {
        assert_eq!(clip("一二三四五", 3), "一二三…");
        assert_eq!(clip("短", 10), "短");
        assert_eq!(clip("多  空格\n换行", 40), "多 空格 换行");
    }
}
