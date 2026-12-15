//! 终端界面：像 shell 提示符一样提问，回答按 markdown 流式长出来。
//!
//! 已定稿的内容用 `Terminal::insert_before` 写进终端自己的滚动历史，
//! 视口只保留状态行、正在流的尾部与提示符。翻页、滚轮、复制都用终端原生的。

mod markdown;

use std::io::{self, Stdout};
use std::time::{Duration, Instant};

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

/// 视口最小高度：尾部 + 提示符。
const MIN_HEIGHT: u16 = 6;
/// 等待动画的帧。
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// 每帧的时长。渲染帧率比这个高，动画自己按节奏走。
const SPINNER_FRAME: Duration = Duration::from_millis(100);
/// 一轮推理跑完带回来的东西。
type Finished = (Context<FileStore>, Result<Run, String>);

/// 重试策略：最多几次，首次等多久。之后每次翻倍，封顶一分钟。
#[derive(Clone, Copy, Debug)]
pub struct Retry {
    /// 最多重试几次。0 表示不重试。
    pub attempts: usize,
    /// 第一次重试的等待时间。
    pub backoff: Duration,
}

impl Retry {
    /// 第 `attempt` 次重试要等多久，从 1 起算。
    pub fn wait(&self, attempt: usize) -> Duration {
        const CAP: Duration = Duration::from_secs(60);
        let factor = 1u32 << attempt.saturating_sub(1).min(6);
        (self.backoff * factor).min(CAP)
    }
}

/// 起一次推理任务。
fn run_task(inference: Inference<FileStore>) -> Pending {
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
    Pending { task, events }
}

/// 失败写进历史的一行红字。
fn error_line(text: &str) -> Line<'static> {
    Line::from(Span::styled(
        format!("✗ {text}"),
        Style::default().fg(Color::Red),
    ))
}

/// 后台推理任务与它的事件流。
struct Pending {
    task: JoinHandle<Finished>,
    events: UnboundedReceiver<Item<StreamEvent>>,
}

/// 一轮输出里的一个块。按到达顺序排列，文本与工具调用交错。
#[derive(Debug)]
enum Chunk {
    /// 模型文本，流式累积到同一个块里。
    Text(String),
    /// 一次工具调用，参数在结束帧定稿。
    Call { name: String, arguments: String },
}

/// 界面状态。
struct App {
    /// 模型名，提示符用它。
    model: String,
    /// 正在输入的一行，按字符存，光标也是字符下标。
    input: Vec<char>,
    cursor: usize,
    /// 这一轮的输出块，按到达顺序：文本与工具调用交错。
    chunks: Vec<Chunk>,
    /// 正在收的参数片段，只用于显示。
    arguments: String,
    busy: bool,
    tick: usize,
    /// 上一次请求的输入 token 数。
    tokens: u64,
    /// 模型上下文窗口。
    window: u64,
    /// 是否已经按过一次 Ctrl-C。再按一次就退出。
    armed: bool,
    dirty: bool,
}

impl App {
    fn new(model: &str, window: u64) -> Self {
        Self {
            model: model.to_string(),
            input: Vec::new(),
            cursor: 0,
            chunks: Vec::new(),
            arguments: String::new(),
            busy: false,
            tick: 0,
            tokens: 0,
            window: window.max(1),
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
            StreamEvent::Text { text, .. } => match self.chunks.last_mut() {
                Some(Chunk::Text(buffer)) => buffer.push_str(&text),
                _ => self.chunks.push(Chunk::Text(text)),
            },
            StreamEvent::Start {
                kind: PartKind::ToolCall,
                name,
                ..
            } => {
                if let Some(name) = name {
                    self.chunks.push(Chunk::Call {
                        name: name.to_string(),
                        arguments: String::new(),
                    });
                }
                self.arguments.clear();
            }
            StreamEvent::Arguments { json, .. } => self.arguments.push_str(&json),
            StreamEvent::End {
                content: rig_core::completion::AssistantContent::ToolCall(call),
                ..
            } => {
                let arguments = call.function.arguments_value().to_string();
                if let Some(Chunk::Call {
                    arguments: stored, ..
                }) = self.chunks.last_mut()
                {
                    *stored = arguments;
                }
                self.arguments.clear();
            }
            _ => {}
        }
    }

    /// 把这一轮的文本与工具调用按到达顺序拼成待插入历史的行。
    ///
    /// 一次回答里模型可能先说话、再调工具、拿到结果后接着说，
    /// 所以块不能按类型分组，只能照顺序输出。
    fn take_block(&mut self, results: &[String]) -> Vec<Line<'static>> {
        let chunks = std::mem::take(&mut self.chunks);
        self.arguments.clear();
        let mut block = Vec::new();
        let mut result = 0;

        for chunk in chunks {
            match chunk {
                Chunk::Text(text) => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    block.extend(self.with_marker(markdown::render(&text)));
                }
                Chunk::Call { name, arguments } => {
                    let output = results.get(result).map_or("", String::as_str);
                    result += 1;
                    block.extend(call_tree(&name, &arguments, output));
                }
            }
        }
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
    /// 助手回复的提示符：模型名与上下文占用。忙时补一帧动画。
    /// 助手提示符：`模型[tokens/窗口]>`，接在回答前面。忙时补一帧。
    fn marker(&self) -> Vec<Span<'static>> {
        let dim = Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD);
        let mut spans = vec![Span::styled(
            format!(
                "{}[{:.1}k/{:.0}k]> ",
                self.model,
                self.tokens as f64 / 1000.0,
                self.window as f64 / 1000.0
            ),
            dim,
        )];
        if self.busy {
            let frame = SPINNER[self.tick % SPINNER.len()];
            spans.push(Span::styled(format!("{frame} "), dim));
        }
        spans
    }

    /// 把提示符接到回答的第一行前面。
    fn with_marker(&self, mut lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
        match lines.first_mut() {
            Some(first) => {
                let mut spans = self.marker();
                spans.append(&mut first.spans);
                first.spans = spans;
            }
            None => lines.push(Line::from(self.marker())),
        }
        lines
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
    // 视口占满终端，留一行给退出后的 shell 提示符。
    let rows = crossterm::terminal::size()
        .map(|(_, rows)| rows)
        .unwrap_or(24);
    let options = TerminalOptions {
        viewport: Viewport::Inline(rows.saturating_sub(1).max(MIN_HEIGHT)),
    };
    Terminal::with_options(backend, options)
}

/// 跑交互界面。
pub async fn run<F>(
    context: Context<FileStore>,
    model: &str,
    window: u64,
    retry: Retry,
    initial: Option<String>,
    make: F,
) -> Result<(), Box<dyn std::error::Error>>
where
    F: Fn(Context<FileStore>) -> Inference<FileStore>,
{
    let _screen = Screen;
    let mut app = App::new(model, window);
    let mut terminal = setup().map_err(|error| {
        format!("这个终端不支持内联视口（读不到光标位置）：{error}。请在真实终端里运行。")
    })?;

    // 先画一帧，视口有了确定位置，再往里插历史行。
    draw(&mut terminal, &app)?;

    let mut pending: Option<Pending> = None;
    let mut context = Some(context);
    // 本轮工具结果的文本，跑完一起渲染。
    let mut results_text: Vec<String> = Vec::new();
    // 退避计时与本轮已重试的次数。
    let mut retry_at: Option<Instant> = None;
    let mut attempt = 0usize;
    // 任务是被我们自己中止的，不再报错。
    let mut aborted = false;
    // 下一帧的时间点。
    let mut spin_at = Instant::now();
    // 待提交的一行。启动参数与回车都从这里进。
    let mut queued: Option<String> = initial.filter(|text| !text.trim().is_empty());

    loop {
        if let Some(current) = &mut pending {
            while let Ok(item) = current.events.try_recv() {
                app.apply(item);
            }
        }

        // 有新的一行就开跑。
        if let Some(prompt) = queued.take()
            && pending.is_none()
            && retry_at.is_none()
        {
            if matches!(prompt.as_str(), "exit" | "quit") {
                return Ok(());
            }
            if let Some(mut current) = context.take() {
                app.chunks.clear();
                app.arguments.clear();
                app.busy = true;
                attempt = 0;
                app.dirty = true;

                insert(&mut terminal, vec![user_line(&prompt)])?;

                current.push(Message::user(prompt)).await;
                pending = Some(run_task(make(current)));
            }
        }

        // 退避到点就重发同一轮。
        if pending.is_none()
            && let Some(deadline) = retry_at
            && Instant::now() >= deadline
        {
            retry_at = None;
            if let Some(current) = context.take() {
                pending = Some(run_task(make(current)));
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
                    context = Some(returned);
                    results_text = tool_texts(&run);
                    attempt = 0;
                    app.busy = false;
                    let results = std::mem::take(&mut results_text);
                    let block = app.take_block(&results);
                    insert(&mut terminal, block)?;
                    app.dirty = true;
                }
                Ok((returned, Err(error))) => {
                    context = Some(returned);
                    if attempt < retry.attempts {
                        attempt += 1;
                        let wait = retry.wait(attempt);
                        insert(
                            &mut terminal,
                            vec![Line::styled(
                                format!(
                                    "重试 {attempt}/{}，{} 秒后",
                                    retry.attempts,
                                    wait.as_secs()
                                ),
                                Style::default().fg(Color::DarkGray),
                            )],
                        )?;
                        // 失败那轮的东西不能留到下一轮。
                        app.chunks.clear();
                        app.arguments.clear();
                        retry_at = Some(Instant::now() + wait);
                    } else {
                        attempt = 0;
                        app.busy = false;
                        let results = std::mem::take(&mut results_text);
                        let block = app.take_block(&results);
                        insert(&mut terminal, block)?;
                        insert(&mut terminal, vec![error_line(&error)])?;
                    }
                    app.dirty = true;
                }
                Err(error) => {
                    attempt = 0;
                    app.busy = false;
                    app.chunks.clear();
                    app.arguments.clear();
                    if !aborted {
                        insert(&mut terminal, vec![error_line(&error.to_string())])?;
                    }
                    aborted = false;
                    app.dirty = true;
                }
            }
        }

        // 动画与渲染解耦：渲染再快，帧也按固定节奏换。
        if app.busy && Instant::now() >= spin_at {
            app.tick += 1;
            spin_at = Instant::now() + SPINNER_FRAME;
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
                        aborted = true;
                    }
                    if retry_at.take().is_some() {
                        app.busy = false;
                    }
                    app.input.clear();
                    app.cursor = 0;
                    app.armed = true;
                    app.dirty = true;
                }
                KeyCode::Esc => {
                    if let Some(current) = &pending {
                        current.task.abort();
                        aborted = true;
                    } else if retry_at.take().is_some() {
                        app.busy = false;
                        app.dirty = true;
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
                    if !prompt.is_empty() {
                        queued = Some(prompt);
                    }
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
        let [tail_area, prompt_area] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(frame.area());

        // 尾部：按到达顺序的文本与工具块，末尾是当前回答的最后几行。
        let mut tail = Vec::new();
        let last = app.chunks.len().saturating_sub(1);
        for (index, chunk) in app.chunks.iter().enumerate() {
            match chunk {
                Chunk::Text(text) => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    tail.extend(app.with_marker(markdown::render(text)));
                }
                Chunk::Call { name, arguments } => {
                    // 参数还在流时先挂到调用头上，等定稿再换成解析后的参数。
                    let pending = if index == last && !app.arguments.is_empty() {
                        app.arguments.as_str()
                    } else {
                        arguments.as_str()
                    };
                    // 最后一块是工具时，它要么正在收参数，要么在后台执行。
                    let spinner =
                        (app.busy && index == last).then(|| SPINNER[app.tick % SPINNER.len()]);
                    tail.push(call_head(name, pending, spinner));
                }
            }
        }
        // 还没收到任何块时也要给提示符留位置，否则看不出在等。
        if app.busy && tail.is_empty() {
            tail.extend(app.with_marker(Vec::new()));
        }
        let visible = tail_area.height as usize;
        if tail.len() > visible {
            tail.drain(..tail.len() - visible);
        } else {
            // 内容不够高时从上往下垫空行，让内容贴着提示符。
            let pad = visible - tail.len();
            let mut padded = vec![Line::default(); pad];
            padded.extend(tail);
            tail = padded;
        }
        frame.render_widget(
            Paragraph::new(Text::from(tail)).wrap(Wrap { trim: false }),
            tail_area,
        );

        // 输入行：蓝色的 `>`，光标跟在输入后面。
        let before: String = app.input[..app.cursor].iter().collect();
        let after: String = app.input[app.cursor..].iter().collect();
        let prompt = user_line(&format!("{before}{after}"));
        let offset = 2 + Line::from(before.as_str()).width() as u16;
        frame.render_widget(Paragraph::new(prompt), prompt_area);
        frame.set_cursor_position((prompt_area.x + offset, prompt_area.y));
    })?;
    Ok(())
}

/// 用户那一行：蓝色的 `>` 加粗体输入。
fn user_line(text: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled("> ", Style::default().fg(Color::Blue)),
        Span::styled(
            text.to_string(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ])
}

/// 树线前缀：`depth` 层缩进加一个分支字符。`last` 为真时收口。
fn branch(depth: usize, last: bool) -> String {
    let glyph = if last { '└' } else { '├' };
    format!("{}{glyph} ", "  ".repeat(depth))
}

/// 调用头：`名字> 参数`，提示符就是工具名字。等待时在参数前补一帧动画。
fn call_head(name: &str, arguments: &str, spinner: Option<&str>) -> Line<'static> {
    let mut spans = vec![Span::styled(
        format!("{name}> "),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(frame) = spinner {
        spans.push(Span::styled(
            format!("{frame} "),
            Style::default().fg(Color::DarkGray),
        ));
    }
    if !arguments.is_empty() {
        spans.push(Span::styled(
            clip(arguments, 120),
            Style::default().fg(Color::DarkGray),
        ));
    }
    Line::from(spans)
}

/// 一行树节点。`depth` 从 1 起算，与提示符列对齐。
fn node_line(depth: usize, last: bool, text: &str, color: Color) -> Line<'static> {
    Line::from(Span::styled(
        format!("{}{text}", branch(depth, last)),
        Style::default().fg(color),
    ))
}

/// 一个工具调用的树：`⏺ 名字 参数`，结果挂成下一层的节点。
///
/// 结果只当文本处理，不看工具类型，所以 MCP 工具的输出同样成树。
fn call_tree(name: &str, arguments: &str, result: &str) -> Vec<Line<'static>> {
    let mut lines = vec![call_head(name, arguments, None)];
    lines.extend(result_nodes(result, 1));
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
                "shell> {\"action\":\"run\"}",
                "  ├ 退出码: 0",
                "  ├ 标准输出:",
                "  └ 磁盘",
            ]
        );

        // 没有结果就只剩调用头。
        assert_eq!(
            render(&call_tree("shell", "{\"action\":\"list\"}", "")),
            ["shell> {\"action\":\"list\"}"]
        );
        assert_eq!(render(&call_tree("✗ 出错", "", "")), ["✗ 出错> "]);
        assert!(result_nodes("  \n\n", 1).is_empty());
    }

    #[test]
    fn 结果按上限折叠() {
        assert_eq!(
            render(&result_nodes("退出码: 0\n磁盘\n", 1)),
            ["  ├ 退出码: 0", "  └ 磁盘"]
        );

        let text: String = (1..=24).fold(String::new(), |mut text, index| {
            text.push_str(&format!("行{index}\n"));
            text
        });
        let lines = render(&result_nodes(&text, 1));
        assert_eq!(lines.len(), 10, "实际: {lines:?}");
        assert_eq!(lines[0], "  ├ 行1");
        assert_eq!(lines[4], "  ├ 行5");
        assert_eq!(lines[5], "  ├ … 省略 15 行 …");
        assert_eq!(lines[9], "  └ 行24");

        // 行内空白保留，表格的列不挪位。
        assert_eq!(
            render(&result_nodes("/dev/sda1   416G   100G   26%   /\n", 1)),
            ["  └ /dev/sda1   416G   100G   26%   /"]
        );
    }

    #[test]
    fn 输入行编辑() {
        let mut app = App::new("deepseek-chat", 128_000);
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
    fn 重试等待按次翻倍() {
        let retry = Retry {
            attempts: 3,
            backoff: Duration::from_secs(5),
        };
        assert_eq!(retry.wait(1), Duration::from_secs(5));
        assert_eq!(retry.wait(2), Duration::from_secs(10));
        assert_eq!(retry.wait(3), Duration::from_secs(20));
        assert_eq!(retry.wait(9), Duration::from_secs(60), "封顶一分钟");
    }

    /// 助手提示符拼回纯文本。
    fn marker_text(app: &App) -> String {
        app.marker()
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn 助手提示符在回答前() {
        let mut app = App::new("deepseek-chat", 128_000);
        app.tokens = 12_400;
        assert_eq!(marker_text(&app), "deepseek-chat[12.4k/128k]> ");

        app.chunks.push(Chunk::Text("答".to_string()));
        assert_eq!(
            render(&app.take_block(&[])),
            ["deepseek-chat[12.4k/128k]> 答"]
        );
        assert!(
            app.marker()[0].style.add_modifier.contains(Modifier::BOLD),
            "提示符要加粗"
        );
    }

    #[test]
    fn 工具提示符是工具名并带等待帧() {
        let line = call_head("shell", "", None);
        assert!(
            line.spans[0].style.add_modifier.contains(Modifier::BOLD),
            "提示符要加粗"
        );
        assert_eq!(render(&[line])[0], "shell> ");

        let waiting = call_head("shell", "", Some("⠋"));
        assert_eq!(render(&[waiting])[0], "shell> ⠋ ");
    }

    #[test]
    fn 文本与工具按到达顺序穿插() {
        let mut app = App::new("deepseek-chat", 128_000);
        app.chunks.push(Chunk::Text("先看磁盘。".to_string()));
        app.chunks.push(Chunk::Call {
            name: "shell".to_string(),
            arguments: "{}".to_string(),
        });
        app.chunks.push(Chunk::Text("磁盘够用。".to_string()));

        let lines = render(&app.take_block(&["退出码: 0".to_string()]));
        assert_eq!(
            lines,
            [
                "deepseek-chat[0.0k/128k]> 先看磁盘。",
                "shell> {}",
                "  └ 退出码: 0",
                "deepseek-chat[0.0k/128k]> 磁盘够用。",
            ]
        );
    }
}
