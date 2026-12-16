//! 终端界面：把一轮 AI 聊天的回答流式长出来，结束后落进终端历史。
//!
//! 输入不在这里：提示符与行编辑由 shell 那一层（reedline）负责，界面只画回答
//! 与进度。所以每一轮都是一个临时内联视口：画完把整段回答写进终端滚动历史，
//! 把光标放回视口起点、还原终端，下一个提示符由 shell 接着画。
//! 交互命令（`vim`、`ssh` 之类）根本不经过这里，终端一直是 cooked 的。

mod markdown;

use std::io::{self, Stdout};
use std::time::{Duration, Instant};

use ::a2a::TaskState;
use core::Cancel;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use ratatui::backend::CrosstermBackend;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Paragraph, Widget, Wrap};
use ratatui::{Terminal, TerminalOptions, Viewport};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinHandle;

use crate::chat::{ChatError, Turn, Update};

/// 视口最小高度：尾部 + 进度行。
const MIN_HEIGHT: u16 = 6;
/// 等待动画的帧。
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// 每帧的时长。渲染帧率比这个高，动画自己按节奏走。
const SPINNER_FRAME: Duration = Duration::from_millis(100);

/// 一轮聊天的结果类型。
pub type Outcome = Result<Turn, ChatError>;

/// 后台聊天任务与它回来的更新流。
pub struct Pending {
    /// 后台聊天任务。
    pub task: JoinHandle<Outcome>,
    /// 它发回的增量。
    pub updates: UnboundedReceiver<Update>,
    /// 取消标记：Ctrl-C 与 Esc 只置位它，不杀任务。
    pub cancel: Cancel,
}

/// 失败写进历史的一行红字。
fn error_line(text: &str) -> Line<'static> {
    Line::from(Span::styled(
        format!("✗ {text}"),
        Style::default().fg(Color::Red),
    ))
}

/// 被中断时写进历史的一行灰字。
fn interrupted_line() -> Line<'static> {
    Line::styled(
        "已中断，本轮内容已保留".to_string(),
        Style::default().fg(Color::DarkGray),
    )
}

/// 非正常结束时的说明行。正常完成（或直接回 `Message`）不画。
fn end_line(state: Option<&TaskState>) -> Option<Line<'static>> {
    let text = match state? {
        TaskState::Completed => return None,
        TaskState::Canceled => "已中断，本轮内容已保留",
        TaskState::Failed => "这一轮没有正常结束：TASK_STATE_FAILED",
        TaskState::Rejected => "远端拒绝了这一轮：TASK_STATE_REJECTED",
        TaskState::InputRequired => "远端还需要更多信息：TASK_STATE_INPUT_REQUIRED",
        TaskState::AuthRequired => "远端需要鉴权：TASK_STATE_AUTH_REQUIRED",
        TaskState::Working | TaskState::Submitted | TaskState::Unspecified => return None,
    };
    Some(Line::styled(
        text.to_string(),
        Style::default().fg(Color::DarkGray),
    ))
}

/// 界面同一时刻只有一个活跃块。块被换下时整块落进终端历史。
#[derive(Debug, Default, PartialEq)]
#[allow(clippy::large_enum_variant, reason = "文本块只有一个变体带数据")]
enum Live {
    /// 没有活跃块。忙时画等待行，闲时什么都不画。
    #[default]
    Idle,
    /// 正在生成的回答文本。
    Text(String),
}

/// 界面状态。
struct App {
    /// 引导符标签：沙盒或本机。回答的提示符用它。
    label: String,
    /// 当前活跃块。只有它在画布上。
    live: Live,
    /// 服务端正在干活的状态说明。
    progress: Option<String>,
    /// 服务端正在输出的思考文本（与回答分开，不拼进答案）。
    reasoning: String,
    /// 已定稿、等待写进终端历史的块，按落定顺序。
    flushed: Vec<Vec<Line<'static>>>,
    busy: bool,
    tick: usize,
    /// 已发出取消请求，正在等任务收手。
    stopping: bool,
    dirty: bool,
}

impl App {
    fn new(label: &str) -> Self {
        Self {
            label: label.to_string(),
            live: Live::Idle,
            progress: None,
            reasoning: String::new(),
            flushed: Vec::new(),
            busy: false,
            tick: 0,
            stopping: false,
            dirty: true,
        }
    }

    /// 收一条聊天更新。
    fn apply(&mut self, update: Update) {
        self.dirty = true;
        match update {
            Update::Text(delta) => match &mut self.live {
                Live::Text(buffer) => buffer.push_str(&delta),
                _ => self.live = Live::Text(delta),
            },
            Update::Replace(text) => self.live = Live::Text(text),
            Update::Reasoning(text) => self.reasoning = text,
            Update::Progress(text) => self.progress = Some(text),
        }
    }

    /// 把当前块的定稿行推入待写历史的队列，切回空闲。
    ///
    /// 队列由主循环取出写进终端，测试则直接看 `flushed`。
    fn flush(&mut self) {
        let block = match std::mem::take(&mut self.live) {
            Live::Idle => return,
            Live::Text(text) => {
                if text.trim().is_empty() {
                    Vec::new()
                } else {
                    self.with_marker(markdown::render(&text), None)
                }
            }
        };
        if !block.is_empty() {
            self.flushed.push(block);
        }
        self.dirty = true;
    }

    /// 单独的一行说明（结束状态、错误）直接进历史队列。
    fn push(&mut self, line: Line<'static>) {
        self.flushed.push(vec![line]);
        self.dirty = true;
    }

    /// 取走待写历史的块，按落定顺序。
    fn take_flushed(&mut self) -> Vec<Vec<Line<'static>>> {
        std::mem::take(&mut self.flushed)
    }

    /// 一轮结束：落掉剩下的活跃块。
    fn finish_turn(&mut self) {
        self.flush();
        self.reasoning.clear();
        self.busy = false;
        self.dirty = true;
    }

    /// 助手提示符：品红加粗的「沙盒>」或「本机>」，忙时补一帧。
    fn marker(&self, spinner: Option<&str>) -> Vec<Span<'static>> {
        let style = Style::default()
            .fg(Color::Magenta)
            .add_modifier(Modifier::BOLD);
        let mut spans = vec![Span::styled(format!("{}> ", self.label), style)];
        if let Some(frame) = spinner {
            spans.push(Span::styled(format!("{frame} "), style));
        }
        spans
    }

    /// 把提示符接到回答的第一行前面。
    fn with_marker(
        &self,
        mut lines: Vec<Line<'static>>,
        spinner: Option<&str>,
    ) -> Vec<Line<'static>> {
        match lines.first_mut() {
            Some(first) => {
                let mut spans = self.marker(spinner);
                spans.append(&mut first.spans);
                first.spans = spans;
            }
            None => lines.push(Line::from(self.marker(spinner))),
        }
        lines
    }

    /// 当前帧的动画。
    fn spinner(&self) -> &'static str {
        SPINNER[self.tick % SPINNER.len()]
    }

    /// 画布只画活跃块与进度。
    fn canvas(&self) -> Vec<Line<'static>> {
        let mut lines = match &self.live {
            Live::Idle if self.busy => vec![self.waiting_line()],
            Live::Idle => Vec::new(),
            Live::Text(text) => {
                let frame = self.busy.then(|| self.spinner());
                if text.trim().is_empty() {
                    vec![Line::from(self.marker(frame))]
                } else {
                    self.with_marker(markdown::render(text), frame)
                }
            }
        };
        if self.busy && !matches!(self.live, Live::Idle) {
            // 取消已请求、任务还没收手时，给出一行可见状态。
            if self.stopping {
                lines.push(self.stopping_line());
            } else if let Some(progress) = &self.progress {
                lines.push(progress_line(progress, self.spinner()));
            }
        }
        lines
    }

    /// 等远端回答的那一行。有进度就显示进度，有思考就显示思考末行，取消已请求时改成中断提示。
    fn waiting_line(&self) -> Line<'static> {
        if self.stopping {
            return self.stopping_line();
        }
        let text = match &self.progress {
            Some(progress) => format!("{} {progress}", self.spinner()),
            None => match tail_line(&self.reasoning) {
                Some(line) => format!("{} 思考：{line}", self.spinner()),
                None => format!("{} 等待{}回答", self.spinner(), self.label),
            },
        };
        Line::from(Span::styled(text, Style::default().fg(Color::DarkGray)))
    }

    /// 已发出中断、还没收手的一行。
    fn stopping_line(&self) -> Line<'static> {
        Line::from(Span::styled(
            format!("{} 正在中断", self.spinner()),
            Style::default().fg(Color::DarkGray),
        ))
    }
}

/// 服务端工作进度的一行。
fn progress_line(progress: &str, spinner: &str) -> Line<'static> {
    let single: String = progress.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = single.chars().take(120).collect();
    Line::from(Span::styled(
        format!("{spinner} {clipped}"),
        Style::default().fg(Color::DarkGray),
    ))
}

/// 多行文本的最后一行（压掉空白，最多 120 字符），用作思考的预览。
fn tail_line(text: &str) -> Option<String> {
    let line = text
        .lines()
        .rev()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|line| !line.is_empty())?;
    Some(line.chars().take(120).collect())
}

/// 持有终端原始模式，离开作用域就还原。
///
/// 每一轮 AI 回答开始前 `enter`（resume），结束后 `leave`（suspend）；
/// 中途出错或 panic 也能靠 Drop 还原，不会把 shell 的终端留在原始模式。
struct Screen;

impl Screen {
    /// 进入原始模式。
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        Ok(Self)
    }

    /// 还原终端。
    fn leave(self) {}
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = crossterm::execute!(io::stdout(), crossterm::cursor::Show);
    }
}

/// 开一个内联视口的终端。不进备用屏，之前打印的内容都留在历史里。
///
/// 视口高度按光标下方剩余行数取，避免每轮都把屏幕滚一下；
/// 剩余行数不够最小高度时宁可直接占满一行，不把提示符顶到屏幕外。
fn setup() -> io::Result<(Screen, Terminal<CrosstermBackend<Stdout>>)> {
    let screen = Screen::enter()?;
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    // 读不到尺寸的终端（比如没设窗口大小的 pty）不去猜，交给纯文本退路。
    if cols == 0 || rows == 0 {
        return Err(io::Error::other("终端尺寸为 0，没法开内联视口"));
    }
    let cursor_row = crossterm::cursor::position()
        .map(|(_, row)| row)
        .unwrap_or(rows.saturating_sub(1));
    let max_height = rows.saturating_sub(1).max(MIN_HEIGHT);
    let height = rows
        .saturating_sub(cursor_row)
        .clamp(MIN_HEIGHT, max_height);
    let backend = CrosstermBackend::new(io::stdout());
    let options = TerminalOptions {
        viewport: Viewport::Inline(height),
    };
    let terminal = Terminal::with_options(backend, options)?;
    Ok((screen, terminal))
}

/// 跑一轮 AI 聊天：把回答流式画到终端，结束时把整段写进终端历史。
///
/// `label` 是回答提示符上的引导符标签（沙盒或本机）。
/// Ctrl-C 与 Esc 只置位取消标记；任务自己收手后返回的文本照样落历史。
pub async fn run(label: &str, pending: Pending) -> Outcome {
    let Pending {
        task,
        mut updates,
        cancel,
    } = pending;
    let mut app = App::new(label);
    app.busy = true;
    // 终端不支持内联视口（读不到光标位置）时不画界面，直接等结果。
    let Ok((screen, mut terminal)) = setup() else {
        return plain(task, updates).await;
    };
    let outcome = drive(&mut app, &mut terminal, task, &mut updates, &cancel).await;
    screen.leave();
    outcome
}

/// 主循环：收更新、画帧、听取消键，直到后台任务结束。
async fn drive(
    app: &mut App,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    task: JoinHandle<Outcome>,
    updates: &mut UnboundedReceiver<Update>,
    cancel: &Cancel,
) -> Outcome {
    let mut spin_at = Instant::now();
    let outcome = 'frames: {
        loop {
            while let Ok(update) = updates.try_recv() {
                app.apply(update);
            }

            if task.is_finished() {
                // 收尾窗口里的更新也要收，否则最后几个字会丢。
                while let Ok(update) = updates.try_recv() {
                    app.apply(update);
                }
                let result = join(task).await;
                finish(app, &result);
                break 'frames result;
            }

            // 动画与渲染解耦：渲染再快，帧也按固定节奏换。
            if Instant::now() >= spin_at {
                app.tick += 1;
                spin_at = Instant::now() + SPINNER_FRAME;
                app.dirty = true;
            }

            if render(app, terminal).is_err() {
                // 画不下去了（比如终端被关）：不再画，等任务自己收手。
                return join(task).await;
            }

            if poll_cancel_event() {
                cancel.cancel();
                app.stopping = true;
                app.dirty = true;
            }
        }
    };

    // 收尾一帧：空画布把视口抹掉，光标放回视口起点，下一个提示符紧接在回答下面。
    let _ = render(app, terminal);
    outcome
}

/// 等后台任务；任务 panic 了也变成一条错误，不让界面崩。
async fn join(task: JoinHandle<Outcome>) -> Outcome {
    task.await
        .unwrap_or_else(|error| Err(ChatError::Remote(format!("聊天任务异常结束：{error}"))))
}

/// 一轮结束：把剩下的活跃块落历史，再按结果补一行说明。
fn finish(app: &mut App, result: &Outcome) {
    app.stopping = false;
    app.finish_turn();
    match result {
        Ok(turn) => {
            if let Some(line) = end_line(turn.state.as_ref()) {
                app.push(line);
            }
        }
        Err(ChatError::Cancelled) => app.push(interrupted_line()),
        Err(error) => app.push(error_line(&error.to_string())),
    }
}

/// 终端画不了时的退路：不画界面，等结果并把回答写到标准输出。
async fn plain(task: JoinHandle<Outcome>, mut updates: UnboundedReceiver<Update>) -> Outcome {
    let result = join(task).await;
    while updates.try_recv().is_ok() {}
    match &result {
        Ok(turn) => println!("{}", turn.text),
        Err(ChatError::Cancelled) => eprintln!("已中断"),
        Err(error) => eprintln!("✗ {error}"),
    }
    result
}

/// 读一个按键；Ctrl-C 或 Esc 返回 true（请求取消）。
fn poll_cancel_event() -> bool {
    loop {
        match event::poll(Duration::from_millis(8)) {
            Ok(false) => return false,
            Ok(true) => {
                let Ok(Event::Key(key)) = event::read() else {
                    continue;
                };
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                let interrupt = key.code == KeyCode::Esc
                    || matches!(key.code, KeyCode::Char('c' | 'C') if control);
                if interrupt {
                    return true;
                }
            }
            Err(_) => return false,
        }
    }
}

/// 提交已定稿的块并画一帧。
fn render(app: &mut App, terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> io::Result<()> {
    commit(terminal, app)?;
    if app.dirty || app.busy {
        terminal.draw(|frame| render_frame(frame, app))?;
        app.dirty = false;
    }
    Ok(())
}

/// 画一帧：画布占满视口。抽出来便于用 TestBackend 断言。
fn render_frame(frame: &mut ratatui::Frame, app: &App) {
    let area = frame.area();
    // 画布只画活跃块：等远端一行、正在生成的文本、或服务端进度。
    let mut tail = app.canvas();
    let visible = area.height as usize;
    if tail.len() > visible {
        tail.drain(..tail.len() - visible);
    } else {
        // 内容不够高时从上往下垫空行，让内容贴着底部。
        let pad = visible - tail.len();
        let mut padded = vec![Line::default(); pad];
        padded.extend(tail);
        tail = padded;
    }
    frame.render_widget(
        Paragraph::new(Text::from(tail)).wrap(Wrap { trim: false }),
        area,
    );
    // 忙的时候不显示光标；收尾那一帧把光标留在视口起点。
    if !app.busy {
        frame.set_cursor_position((area.x, area.y));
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

/// 把已定稿的块按顺序写进终端历史。
fn commit(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> io::Result<()> {
    for block in app.take_flushed() {
        insert(terminal, block)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;

    /// 画一帧，返回去掉空白的缓冲文本。
    fn draw_text(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        terminal.draw(|frame| render_frame(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();
        buffer
            .content()
            .iter()
            .flat_map(|cell| cell.symbol().chars())
            .filter(|character| !character.is_whitespace())
            .collect()
    }

    /// 把行拼回纯文本，便于按内容断言。
    fn plain(lines: &[Line<'static>]) -> Vec<String> {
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

    /// 已落定的块，逐块逐行拼回纯文本，顺序就是历史顺序。
    fn history(app: &App) -> Vec<Vec<String>> {
        app.flushed.iter().map(|block| plain(block)).collect()
    }

    /// 一个正在等回答的界面状态。
    fn busy_app(label: &str) -> App {
        let mut app = App::new(label);
        app.busy = true;
        app
    }

    #[test]
    fn 文本进行中画布有文本与动画() {
        let mut app = busy_app("沙盒");
        app.apply(Update::Text("磁盘够用".into()));
        app.tick = 0;

        let canvas = draw_text(&app);
        assert!(canvas.contains("磁盘够用"), "实际: {canvas}");
        assert!(canvas.contains('⠋'), "实际: {canvas}");

        app.tick = 1;
        let next = draw_text(&app);
        assert!(next.contains('⠙'), "实际: {next}");
    }

    #[test]
    fn 文本增量累积_替换则整段换掉() {
        let mut app = busy_app("本机");
        app.apply(Update::Text("先看".into()));
        app.apply(Update::Text("磁盘".into()));
        assert_eq!(app.live, Live::Text("先看磁盘".into()));

        app.apply(Update::Replace("换了一段".into()));
        assert_eq!(app.live, Live::Text("换了一段".into()));
        let canvas = draw_text(&app);
        assert!(canvas.contains("换了一段"), "实际: {canvas}");
        assert!(!canvas.contains("磁盘"), "实际: {canvas}");
    }

    #[test]
    fn 等待时只有一行() {
        let mut app = busy_app("沙盒");
        app.tick = 0;
        let canvas = draw_text(&app);
        assert!(canvas.contains("⠋等待沙盒回答"), "实际: {canvas}");

        app.busy = false;
        assert!(app.canvas().is_empty(), "闲时画布为空");
    }

    #[test]
    fn 思考显示在等待行不拼进回答() {
        let mut app = busy_app("沙盒");
        app.tick = 0;
        app.apply(Update::Reasoning("先看磁盘\n再算空间".into()));
        let canvas = draw_text(&app);
        assert!(canvas.contains("思考：再算空间"), "实际: {canvas}");

        // 回答开始后，思考不掺进回答文本。
        app.apply(Update::Text("磁盘够用".into()));
        assert_eq!(app.live, Live::Text("磁盘够用".into()));
        let lines = plain(&app.canvas());
        assert!(lines[0].contains("磁盘够用"), "实际: {lines:?}");
        assert!(!lines.concat().contains("思考"), "实际: {lines:?}");

        // 收尾后清掉思考预览。
        app.finish_turn();
        assert!(app.reasoning.is_empty());
    }

    #[test]
    fn 服务端进度显示成一行() {
        let mut app = busy_app("沙盒");
        app.tick = 0;
        app.apply(Update::Progress("正在跑 shell".into()));
        let canvas = draw_text(&app);
        assert!(canvas.contains("正在跑shell"), "实际: {canvas}");

        // 有回答文本时，进度另起一行，不挤掉正文。
        app.apply(Update::Text("磁盘够用".into()));
        let lines = plain(&app.canvas());
        assert!(lines[0].contains("磁盘够用"), "实际: {lines:?}");
        assert!(lines[1].contains("正在跑 shell"), "实际: {lines:?}");
    }

    #[test]
    fn 中断保留已收到的文本() {
        let mut app = busy_app("沙盒");
        app.apply(Update::Text("说到一半".into()));

        // Ctrl-C 走的就是这条路：请求取消，任务收手后落历史。
        app.stopping = true;
        assert!(
            draw_text(&app).contains("正在中断"),
            "等待收手时要有可见状态：{}",
            draw_text(&app)
        );
        app.finish_turn();

        let blocks = history(&app);
        assert_eq!(blocks.len(), 1, "实际: {blocks:?}");
        assert!(blocks[0][0].contains("说到一半"), "实际: {:?}", blocks[0]);
        assert_eq!(app.live, Live::Idle);
        assert!(!app.busy);
    }

    #[test]
    fn 中断的说明行是灰字() {
        let line = interrupted_line();
        assert_eq!(
            plain(std::slice::from_ref(&line))[0],
            "已中断，本轮内容已保留"
        );
        assert_eq!(line.style.fg, Some(Color::DarkGray), "说明行要灰字");
        assert_eq!(
            plain(&[end_line(Some(&TaskState::Canceled)).unwrap()]),
            ["已中断，本轮内容已保留"]
        );
    }

    #[test]
    fn 结束状态各有说明_正常完成不补行() {
        assert!(end_line(None).is_none(), "直接回 Message 不补行");
        assert!(end_line(Some(&TaskState::Completed)).is_none());

        let failed = plain(&[end_line(Some(&TaskState::Failed)).unwrap()]);
        assert!(failed[0].contains("TASK_STATE_FAILED"), "实际: {failed:?}");
        let needing = plain(&[end_line(Some(&TaskState::InputRequired)).unwrap()]);
        assert!(
            needing[0].contains("TASK_STATE_INPUT_REQUIRED"),
            "实际: {needing:?}"
        );
        let rejected = plain(&[end_line(Some(&TaskState::Rejected)).unwrap()]);
        assert!(
            rejected[0].contains("TASK_STATE_REJECTED"),
            "实际: {rejected:?}"
        );
    }

    #[test]
    fn 失败与取消写进历史的是不同颜色() {
        let mut app = busy_app("沙盒");
        app.apply(Update::Text("说到一半".into()));
        let cancelled: Outcome = Err(ChatError::Cancelled);
        finish(&mut app, &cancelled);
        let blocks = history(&app);
        assert_eq!(blocks.len(), 2, "回答一块，说明一行：{blocks:?}");
        assert!(blocks[0][0].contains("说到一半"), "实际: {blocks:?}");
        assert_eq!(blocks[1][0], "已中断，本轮内容已保留");

        let mut app = busy_app("沙盒");
        let failed: Outcome = Err(ChatError::Remote("连不上".into()));
        finish(&mut app, &failed);
        let blocks = history(&app);
        assert_eq!(blocks.len(), 1, "实际: {blocks:?}");
        assert_eq!(blocks[0][0], "✗ A2A 请求失败：连不上");
        assert_eq!(
            app.flushed[0][0].spans[0].style.fg,
            Some(Color::Red),
            "错误要红字"
        );
    }

    #[test]
    fn 正常完成把回答落历史() {
        let mut app = busy_app("本机");
        app.apply(Update::Text("好了".into()));
        let turn = Turn {
            text: "好了".into(),
            reasoning: String::new(),
            state: Some(TaskState::Completed),
            context_id: Some("ctx".into()),
            task_id: Some("task".into()),
        };
        finish(&mut app, &Ok(turn));
        let blocks = history(&app);
        assert_eq!(blocks, [vec!["本机> 好了".to_string()]]);
        assert!(!app.busy);
    }

    /// 助手提示符拼回纯文本。
    fn marker_text(app: &App) -> String {
        app.marker(None)
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn 助手提示符是品红加粗() {
        let mut app = App::new("沙盒");
        assert_eq!(marker_text(&app), "沙盒> ");

        let marker = app.marker(None);
        assert_eq!(marker[0].style.fg, Some(Color::Magenta), "提示符要品红");
        assert!(
            marker[0].style.add_modifier.contains(Modifier::BOLD),
            "提示符要加粗"
        );

        // 忙时在提示符后面补一帧。
        let waiting = app.marker(Some("⠋"));
        assert_eq!(
            waiting
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            "沙盒> ⠋ "
        );

        // 落进历史的文本块带着提示符，不带动画。
        app.busy = true;
        app.apply(Update::Text("答".into()));
        app.finish_turn();
        assert_eq!(history(&app), [vec!["沙盒> 答".to_string()]]);
    }

    #[test]
    fn 本机引导符用本机标签() {
        let app = App::new("本机");
        assert_eq!(marker_text(&app), "本机> ");
    }
}
