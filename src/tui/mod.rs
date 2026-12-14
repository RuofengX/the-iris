//! 终端界面：像 shell 提示符一样提问，回答按 markdown 流式长出来。
//!
//! 已定稿的内容用 `Terminal::insert_before` 写进终端自己的滚动历史，
//! 视口只保留状态行、正在流的尾部与提示符。翻页、滚轮、复制都用终端原生的。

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

/// 视口高度：状态行 + 尾部 + 提示符。
const VIEW_HEIGHT: u16 = 8;
/// 等待动画的帧。转得快一点。
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// 一轮推理跑完带回来的东西。
type Finished = (Context<FileStore>, Result<Run, String>);

/// 后台推理任务与它的事件流。
struct Pending {
    task: JoinHandle<Finished>,
    events: UnboundedReceiver<Item<StreamEvent>>,
}

/// 界面状态。
struct App {
    /// 正在输入的一行，按字符存，光标也是字符下标。
    input: Vec<char>,
    cursor: usize,
    /// 当前回答的原文，流式累积。
    answer: String,
    /// 正在收的参数片段，只用于显示。
    arguments: String,
    /// 这一轮里的工具调用，按出现顺序：名字与参数。
    calls: Vec<(String, String)>,
    busy: bool,
    tick: usize,
    /// 上一次请求的输入 token 数。
    tokens: u64,
    /// 模型上下文窗口。
    window: u64,
    /// 提示符前缀，例如 `ruofeng@toolbx the-iris`。
    prompt_prefix: String,
    /// 是否已经按过一次 Ctrl-C。再按一次就退出。
    armed: bool,
    dirty: bool,
}

impl App {
    fn new(prompt_prefix: String, window: u64) -> Self {
        Self {
            input: Vec::new(),
            cursor: 0,
            answer: String::new(),
            arguments: String::new(),
            calls: Vec::new(),
            busy: false,
            tick: 0,
            tokens: 0,
            window: window.max(1),
            prompt_prefix,
            armed: false,
            dirty: true,
        }
    }

    fn apply(&mut self, item: Item<StreamEvent>) {
        let Item::Event(event) = item else {
            return;
        };
        self.dirty = true;
        match event {
            StreamEvent::Text { text, .. } => self.answer.push_str(&text),
            StreamEvent::Start {
                kind: PartKind::ToolCall,
                name,
                ..
            } => {
                if let Some(name) = name {
                    self.calls.push((name.to_string(), String::new()));
                }
                self.arguments.clear();
            }
            StreamEvent::Arguments { json, .. } => self.arguments.push_str(&json),
            StreamEvent::End {
                content: rig_core::completion::AssistantContent::ToolCall(call),
                ..
            } => {
                let arguments = call.function.arguments_value().to_string();
                if let Some(last) = self.calls.last_mut() {
                    last.1 = arguments;
                }
                self.arguments.clear();
            }
            _ => {}
        }
    }

    /// 把跑完的工具调用、结果与回答拼成一块待插入历史的行。
    fn take_block(&mut self, results: &[String]) -> Vec<Line<'static>> {
        let mut block = Vec::new();
        let calls = std::mem::take(&mut self.calls);

        for (index, (name, arguments)) in calls.iter().enumerate() {
            let result = results.get(index).map_or("", String::as_str);
            block.extend(call_tree(name, arguments, result));
        }

        if !self.answer.trim().is_empty() {
            block.extend(assistant_block(&self.answer));
        }
        self.answer.clear();
        block
    }

    /// 输入行按字符插入。
    fn insert_char(&mut self, character: char) {
        self.input.insert(self.cursor, character);
        self.cursor += 1;
        self.dirty = true;
    }

    fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.input.remove(self.cursor);
            self.dirty = true;
        }
    }

    fn delete(&mut self) {
        if self.cursor < self.input.len() {
            self.input.remove(self.cursor);
            self.dirty = true;
        }
    }

    /// 取走输入行，返回去空白后的提示词。
    fn take_input(&mut self) -> String {
        let text: String = self.input.drain(..).collect();
        self.cursor = 0;
        self.dirty = true;
        text.trim().to_string()
    }

    fn kill_word(&mut self) {
        while self.cursor > 0 && self.input[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
            self.input.remove(self.cursor);
        }
        while self.cursor > 0 && !self.input[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
            self.input.remove(self.cursor);
        }
        self.dirty = true;
    }

    /// 状态行：动画、用量、阶段。
    fn status(&self) -> Line<'static> {
        let percent = self.tokens as f64 / self.window as f64 * 100.0;
        let state = if self.armed {
            "再按一次 Ctrl-C 退出"
        } else if self.busy {
            "思考中"
        } else {
            "就绪"
        };
        let dim = Style::default().fg(Color::DarkGray);
        let mut spans = vec![Span::styled("[ ", dim)];
        // 忙时用动画表示在跑。闲时不加点，状态由括号里的字说。
        if self.busy {
            let frame = SPINNER[self.tick % SPINNER.len()];
            spans.push(Span::styled(
                format!("{frame} "),
                Style::default().fg(Color::Cyan),
            ));
        }
        spans.push(Span::styled(state.to_string(), dim));
        spans.push(Span::styled(
            format!(
                "  ·  上下文 {:.1}k / {:.0}k  ·  {:.1}%",
                self.tokens as f64 / 1000.0,
                self.window as f64 / 1000.0,
                percent
            ),
            dim,
        ));
        spans.push(Span::styled(" ]", dim));
        Line::from(spans)
    }
}

/// 持有终端，离开作用域就还原。
struct Screen;

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = crossterm::execute!(io::stdout(), crossterm::cursor::Show);
    }
}

/// 开一个内联视口的终端。不进备用屏，之前打印的内容都留在历史里。
fn setup() -> io::Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let backend = CrosstermBackend::new(io::stdout());
    let options = TerminalOptions {
        viewport: Viewport::Inline(VIEW_HEIGHT),
    };
    Terminal::with_options(backend, options)
}

/// 跑交互界面。
pub async fn run<F>(
    context: Context<FileStore>,
    greeting: &str,
    window: u64,
    make: F,
) -> Result<(), Box<dyn std::error::Error>>
where
    F: Fn(Context<FileStore>) -> Inference<FileStore>,
{
    let _screen = Screen;
    let prompt_prefix = prompt_prefix();
    let mut app = App::new(prompt_prefix, window);
    let mut terminal = setup().map_err(|error| {
        format!("这个终端不支持内联视口（读不到光标位置）：{error}。请在真实终端里运行。")
    })?;

    // 先画一帧，视口有了确定位置，再往里插历史行。
    draw(&mut terminal, &app)?;
    insert(
        &mut terminal,
        vec![Line::styled(
            greeting.to_string(),
            Style::default().fg(Color::DarkGray),
        )],
    )?;

    let mut pending: Option<Pending> = None;
    let mut context = Some(context);
    // 本轮工具结果的文本，跑完一起渲染。
    let mut results_text: Vec<String> = Vec::new();

    loop {
        if let Some(current) = &mut pending {
            while let Ok(item) = current.events.try_recv() {
                app.apply(item);
            }
        }

        if let Some(current) = &mut pending
            && current.task.is_finished()
        {
            let finished = pending.take().expect("刚判断过");
            match finished.task.await {
                Ok((returned, Ok(run))) => {
                    if let Some(tokens) = run.usage.input_tokens {
                        app.tokens = tokens;
                    }
                    results_text = tool_texts(&run);
                    context = Some(returned);
                }
                Ok((returned, Err(error))) => {
                    context = Some(returned);
                    app.calls.push((format!("✗ {error}"), String::new()));
                }
                Err(error) => {
                    app.calls.push((format!("✗ {error}"), String::new()));
                }
            }
            app.busy = false;
            let results = std::mem::take(&mut results_text);
            let block = app.take_block(&results);
            insert(&mut terminal, block)?;
            app.dirty = true;
        }

        if app.dirty || app.busy {
            draw(&mut terminal, &app)?;
            app.dirty = false;
        }

        if event::poll(Duration::from_millis(8))? {
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            let control = key.modifiers.contains(KeyModifiers::CONTROL);
            if !matches!(key.code, KeyCode::Char('c') if control) {
                app.armed = false;
            }

            match key.code {
                KeyCode::Char('d') if control => return Ok(()),
                KeyCode::Char('c') if control => {
                    if app.armed {
                        return Ok(());
                    }
                    if let Some(current) = &pending {
                        current.task.abort();
                    }
                    app.input.clear();
                    app.cursor = 0;
                    app.armed = true;
                    app.dirty = true;
                }
                KeyCode::Esc => {
                    if let Some(current) = &pending {
                        current.task.abort();
                    } else {
                        return Ok(());
                    }
                }
                KeyCode::Char('a') if control => {
                    app.cursor = 0;
                    app.dirty = true;
                }
                KeyCode::Char('e') if control => {
                    app.cursor = app.input.len();
                    app.dirty = true;
                }
                KeyCode::Char('u') if control => {
                    app.input.drain(..app.cursor);
                    app.cursor = 0;
                    app.dirty = true;
                }
                KeyCode::Char('w') if control => app.kill_word(),
                KeyCode::Enter => {
                    let prompt = app.take_input();
                    if prompt.is_empty() || pending.is_some() {
                        continue;
                    }
                    if matches!(prompt.as_str(), "exit" | "quit") {
                        return Ok(());
                    }
                    let Some(mut current) = context.take() else {
                        continue;
                    };

                    app.answer.clear();
                    app.busy = true;
                    app.dirty = true;

                    insert(
                        &mut terminal,
                        vec![Line::from(vec![
                            Span::styled(
                                format!("{} ", app.prompt_prefix),
                                Style::default().fg(Color::DarkGray),
                            ),
                            Span::styled("❯ ", Style::default().fg(Color::Cyan)),
                            Span::raw(prompt.clone()),
                        ])],
                    )?;

                    current.push(Message::user(prompt)).await;
                    let inference = make(current);
                    let (sender, events) = mpsc::unbounded_channel();
                    let task = tokio::spawn(async move {
                        let mut inference = inference;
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
                KeyCode::Backspace => app.backspace(),
                KeyCode::Delete => app.delete(),
                KeyCode::Left => {
                    app.cursor = app.cursor.saturating_sub(1);
                    app.dirty = true;
                }
                KeyCode::Right => {
                    app.cursor = (app.cursor + 1).min(app.input.len());
                    app.dirty = true;
                }
                KeyCode::Home => {
                    app.cursor = 0;
                    app.dirty = true;
                }
                KeyCode::End => {
                    app.cursor = app.input.len();
                    app.dirty = true;
                }
                KeyCode::Char(character) if !control => app.insert_char(character),
                _ => {}
            }
        }

        if app.busy {
            app.tick = app.tick.wrapping_add(1);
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

/// 画一帧：状态行、尾部、提示符。
fn draw(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &App) -> io::Result<()> {
    terminal.draw(|frame| {
        let [status_area, tail_area, prompt_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        frame.render_widget(Paragraph::new(app.status()), status_area);

        // 尾部：工具行 + 当前回答的最后几行。
        let mut tail = Vec::new();
        for (name, arguments) in &app.calls {
            tail.push(call_head(name));
            if !arguments.is_empty() {
                tail.push(node_line(
                    1,
                    false,
                    &format!("参数 {}", clip(arguments, 80)),
                    Color::DarkGray,
                ));
            }
        }
        tail.extend(assistant_block(&app.answer));
        if !app.arguments.is_empty() {
            // 参数还在流，结果未到，先用 T 字挂上，收口留给结果。
            tail.push(node_line(
                1,
                false,
                &format!("参数 {}", clip(&app.arguments, 80)),
                Color::DarkGray,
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

        // 提示符：`user@host dir ❯ `，光标跟在输入后面。
        let before: String = app.input[..app.cursor].iter().collect();
        let after: String = app.input[app.cursor..].iter().collect();
        let prompt = Line::from(vec![
            Span::styled(
                format!("{} ", app.prompt_prefix),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled("❯ ", Style::default().fg(Color::Cyan)),
            Span::raw(before.clone()),
            Span::raw(after),
        ]);
        let offset = Line::from(format!("{} ❯ {before}", app.prompt_prefix)).width() as u16;
        frame.render_widget(Paragraph::new(prompt), prompt_area);
        frame.set_cursor_position((prompt_area.x + offset, prompt_area.y));
    })?;
    Ok(())
}

/// 提示符前缀：`用户@主机 目录`。
fn prompt_prefix() -> String {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "user".to_string());
    let host = std::env::var("HOSTNAME")
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|name| name.trim().to_string())
        })
        .unwrap_or_else(|| "localhost".to_string());
    let directory = std::env::current_dir()
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .or_else(|| Some(path.to_string_lossy().into_owned()))
        })
        .unwrap_or_else(|| "~".to_string());
    format!("{user}@{host} {directory}")
}

/// 树线前缀：`depth` 层缩进加一个分支字符。`last` 为真时收口。
fn branch(depth: usize, last: bool) -> String {
    let glyph = if last { '└' } else { '├' };
    format!("{}{glyph} ", "  ".repeat(depth))
}

/// 调用头：`⏺ 名字`。
fn call_head(name: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled("⏺ ", Style::default().fg(Color::Cyan)),
        Span::styled(
            name.to_string(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ])
}

/// 一行树节点。`depth` 从 1 起算，与提示符列对齐。
fn node_line(depth: usize, last: bool, text: &str, color: Color) -> Line<'static> {
    Line::from(Span::styled(
        format!("{}{text}", branch(depth, last)),
        Style::default().fg(color),
    ))
}

/// 一个工具调用的树：`⏺ 名字`，下面挂参数与结果两个节点。
///
/// 两种节点都只当文本处理，不看工具类型，所以 MCP 工具的输出同样成树。
fn call_tree(name: &str, arguments: &str, result: &str) -> Vec<Line<'static>> {
    let mut lines = vec![call_head(name)];
    let result = result.trim_end();
    let has_result = !result.is_empty();
    if arguments.is_empty() && !has_result {
        return lines;
    }
    if !arguments.is_empty() {
        // 后面还有结果时用 T 字，否则自己收口。
        let last = !has_result;
        lines.push(node_line(
            1,
            last,
            &format!("参数 {}", clip(arguments, 120)),
            Color::DarkGray,
        ));
    }
    if has_result {
        lines.push(node_line(1, true, "结果", Color::Gray));
        lines.extend(result_nodes(result, 2));
    }
    lines
}

/// 结果正文挂成子节点。行数超上限时保留头尾，中间折成一行。
///
/// 只留头部会丢掉命令真正的结果：`df -h` 的前六行全是伪文件系统，
/// 表头与真磁盘都在尾部。
fn result_nodes(text: &str, depth: usize) -> Vec<Line<'static>> {
    /// 显示上限，含折叠那一行。
    const LIMIT: usize = 10;
    /// 折叠时尾部保留的行数，头部拿剩下的。
    const TAIL: usize = 4;
    if text.trim().is_empty() {
        return Vec::new();
    }
    let all: Vec<&str> = text.lines().collect();
    let (head, tail, hidden) = if all.len() <= LIMIT {
        (all.as_slice(), &all[all.len()..], 0)
    } else {
        let head = &all[..LIMIT - TAIL - 1];
        let tail = &all[all.len() - TAIL..];
        (head, tail, all.len() - head.len() - tail.len())
    };
    let mut items: Vec<(String, bool)> = head.iter().map(|line| (cut(line, 200), false)).collect();
    if hidden > 0 {
        items.push((format!("… 省略 {hidden} 行 …"), true));
    }
    items.extend(tail.iter().map(|line| (cut(line, 200), false)));
    let last = items.len().saturating_sub(1);
    items
        .into_iter()
        .enumerate()
        .map(|(index, (text, folded))| {
            let color = if folded { Color::DarkGray } else { Color::Gray };
            node_line(depth, index == last, &text, color)
        })
        .collect()
}

/// 助手回答：首行带标识，后续行缩进对齐。
fn assistant_block(answer: &str) -> Vec<Line<'static>> {
    let mut lines = markdown::render(answer);
    if lines.is_empty() {
        return lines;
    }
    let first = lines.remove(0);
    let mut spans = vec![Span::styled("◆ ", Style::default().fg(Color::Green))];
    spans.extend(first.spans);
    lines.insert(0, Line::from(spans));
    lines
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            if index == 0 {
                return line;
            }
            // 模型输出只缩进，不加沟槽。
            let mut spans = vec![Span::raw("  ")];
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect()
}

/// 从一次推理里取出工具结果文本，顺序与调用一致。
fn tool_texts(run: &Run) -> Vec<String> {
    run.steps
        .iter()
        .flat_map(|step| step.tools.iter())
        .map(|result| {
            result
                .content
                .iter()
                .filter_map(|block| block.as_text())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect()
}

/// 截到指定字符数，超出补省略号。
fn clip(text: &str, limit: usize) -> String {
    let single: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    cut(&single, limit)
}

/// 截到指定字符数，超出补省略号。保留行内空白，表格的列不会挪位。
fn cut(text: &str, limit: usize) -> String {
    let single = text.trim_end();
    let mut clipped: String = single.chars().take(limit).collect();
    if clipped.chars().count() < single.chars().count() {
        clipped.push('…');
    }
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 把带树线的行拼回纯文本，便于按内容断言。
    fn render(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    /// 状态行拼回纯文本。
    fn status_text(app: &App) -> String {
        app.status()
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn 工具块成树() {
        let lines = render(&call_tree(
            "shell",
            "{\"action\":\"run\"}",
            "退出码: 0\n标准输出:\n磁盘\n",
        ));
        assert_eq!(
            lines,
            [
                "⏺ shell",
                "  ├ 参数 {\"action\":\"run\"}",
                "  └ 结果",
                "    ├ 退出码: 0",
                "    ├ 标准输出:",
                "    └ 磁盘",
            ]
        );

        // 没有结果时参数自己收口，两样都没有就只剩调用头。
        assert_eq!(
            render(&call_tree("shell", "{\"action\":\"list\"}", "")),
            ["⏺ shell", "  └ 参数 {\"action\":\"list\"}"]
        );
        assert_eq!(render(&call_tree("✗ 出错", "", "")), ["⏺ ✗ 出错"]);
        assert!(result_nodes("  \n\n", 2).is_empty());
    }

    #[test]
    fn 结果按上限折叠() {
        assert_eq!(
            render(&result_nodes("退出码: 0\n磁盘\n", 2)),
            ["    ├ 退出码: 0", "    └ 磁盘"]
        );

        let text: String = (1..=24).fold(String::new(), |mut text, index| {
            text.push_str(&format!("行{index}\n"));
            text
        });
        let lines = render(&result_nodes(&text, 2));
        assert_eq!(lines.len(), 10, "实际: {lines:?}");
        assert_eq!(lines[0], "    ├ 行1");
        assert_eq!(lines[4], "    ├ 行5");
        assert_eq!(lines[5], "    ├ … 省略 15 行 …");
        assert_eq!(lines[9], "    └ 行24");

        // 行内空白保留，表格的列不挪位。
        assert_eq!(
            render(&result_nodes("/dev/sda1   416G   100G   26%   /\n", 2)),
            ["    └ /dev/sda1   416G   100G   26%   /"]
        );
    }

    #[test]
    fn 输入行编辑() {
        let mut app = App::new("u@h d".to_string(), 128_000);
        app.insert_char('a');
        app.insert_char('c');
        app.cursor = 1;
        app.insert_char('b');
        assert_eq!(app.input, vec!['a', 'b', 'c']);

        app.backspace();
        assert_eq!(app.input, vec!['a', 'c']);
        app.delete();
        assert_eq!(app.input, vec!['a']);
        assert_eq!(app.take_input(), "a");

        for character in "看下 磁盘 用量".chars() {
            app.insert_char(character);
        }
        app.kill_word();
        assert_eq!(app.input.iter().collect::<String>(), "看下 磁盘 ");
    }

    #[test]
    fn 状态行带括号与用量() {
        let mut app = App::new("u@h d".to_string(), 128_000);
        let text = status_text(&app);
        assert!(text.starts_with("[ "), "实际: {text}");
        assert!(text.ends_with(" ]"), "实际: {text}");
        assert!(text.contains("就绪"), "实际: {text}");
        assert!(!text.contains('●'), "闲时不画圆点: {text}");

        app.tokens = 12_400;
        let text = status_text(&app);
        assert!(text.contains("12.4k"), "实际: {text}");
        assert!(text.contains("9.7%"), "实际: {text}");
        assert!(!text.contains('字'), "实际: {text}");
    }
}
