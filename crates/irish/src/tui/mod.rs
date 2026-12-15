//! 终端界面：像 shell 提示符一样提问，回答按 markdown 流式长出来。
//!
//! 已定稿的内容用 `Terminal::insert_before` 写进终端自己的滚动历史，
//! 视口只保留提示符与一个活跃块。翻页、滚轮、复制都用终端原生的。
//!
//! # 活跃块状态机
//!
//! 界面同一时刻只有一个活跃块，`Live` 就是它。文本与工具不能同时活跃：
//!
//! 1. 收到文本时，若工具块还活着，先把工具块整块落历史。
//! 2. 收到工具调用开始时，若文本还活着，先把文本块整块落历史。
//! 3. 一批工具的结果到齐后，整块落历史，切回空闲。
//! 4. 一轮结束或中断，把剩下的活跃块落历史。
//!
//! 工具结果不等整轮推理返回。推理侧在每一步的工具写回上下文后立刻回调，
//! 界面因此能在下一段文本到达前把它画进历史。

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
use rig_core::completion::message::ToolResult;
use rig_core::streaming::{Item, PartKind, StreamEvent};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::task::JoinHandle;

use iris_core::Context;
use iris_core::infer::{Cancel, End, Inference, Run};
use iris_core::store::SessionStore;

/// 视口最小高度：尾部 + 提示符。
const MIN_HEIGHT: u16 = 6;
/// 等待动画的帧。
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// 每帧的时长。渲染帧率比这个高，动画自己按节奏走。
const SPINNER_FRAME: Duration = Duration::from_millis(100);
/// 一轮推理跑完带回来的东西。
type Finished = (Context, Result<Run, String>);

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

/// 推理任务送回界面的东西。两类共用一个通道，到达顺序才不会乱。
enum Update {
    /// 流里的一个项。
    Event(Item<StreamEvent>),
    /// 一条工具结果。
    Tool(ToolResult),
}

/// 起一次推理任务。
///
/// 任务与界面共用同一个取消标记。界面不再硬杀任务，而是置位标记，
/// 任务自己在检查点收手，正常返回上下文。
fn run_task(inference: Inference) -> Pending {
    let cancel = Cancel::new();
    let inference = inference.with_cancel(cancel.clone());
    let (sender, updates) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let mut inference = inference;
        let events = sender.clone();
        let tools = sender;
        let result = inference
            .run_streaming_with_tools(
                move |item| {
                    let _ = events.send(Update::Event(item));
                },
                move |result| {
                    let _ = tools.send(Update::Tool(result.clone()));
                },
            )
            .await
            .map_err(|error| error.to_string());
        (inference.into_context(), result)
    });
    Pending {
        task,
        updates,
        cancel,
    }
}

/// 失败写进历史的一行红字。
fn error_line(text: &str) -> Line<'static> {
    Line::from(Span::styled(
        format!("✗ {text}"),
        Style::default().fg(Color::Red),
    ))
}

/// 后台推理任务与它回来的更新流。
struct Pending {
    task: JoinHandle<Finished>,
    updates: UnboundedReceiver<Update>,
    /// 协作式取消的标记。Ctrl-C 与 Esc 只用它，不杀任务。
    cancel: Cancel,
}

/// 界面同一时刻只有一个活跃块。块被换下时整块落进终端历史。
#[derive(Debug, Default, PartialEq)]
enum Live {
    /// 没有活跃块。忙时画等模型，闲时什么都不画。
    #[default]
    Idle,
    /// 正在生成的回答文本。
    Text(String),
    /// 一批工具调用。全部拿到结果后立刻整块落历史。
    Tool {
        /// 这一批的调用，按到达顺序。
        calls: Vec<Call>,
        /// 还有调用没拿到结果。
        running: bool,
    },
}

/// 一次工具调用：名字、定稿参数、执行结果。
#[derive(Debug, Clone, PartialEq)]
struct Call {
    /// 流里的位置，用来把分片参数与定稿对回同一个调用。
    part: usize,
    name: String,
    arguments: String,
    result: Option<String>,
}

impl Call {
    fn new(part: usize, name: impl Into<String>) -> Self {
        Self {
            part,
            name: name.into(),
            arguments: String::new(),
            result: None,
        }
    }
}

/// 界面状态。
struct App {
    /// 模型名，提示符用它。
    model: String,
    /// 正在输入的一行，按字符存，光标也是字符下标。
    input: Vec<char>,
    cursor: usize,
    /// 当前活跃块。只有它在画布上。
    live: Live,
    /// 已定稿、等待写进终端历史的块，按落定顺序。
    flushed: Vec<Vec<Line<'static>>>,
    busy: bool,
    tick: usize,
    /// 上一次请求的输入 token 数。
    tokens: u64,
    /// 模型上下文窗口。
    window: u64,
    /// 是否已经按过一次 Ctrl-C。再按一次就退出。
    armed: bool,
    /// 已发出取消请求，正在等任务收手。
    stopping: bool,
    dirty: bool,
}

impl App {
    fn new(model: &str, window: u64) -> Self {
        Self {
            model: model.to_string(),
            input: Vec::new(),
            cursor: 0,
            live: Live::Idle,
            flushed: Vec::new(),
            busy: false,
            tick: 0,
            tokens: 0,
            window,
            armed: false,
            stopping: false,
            dirty: true,
        }
    }

    /// 收一个流项。规则按活跃块切换写死，不靠下标猜顺序。
    fn apply(&mut self, item: Item<StreamEvent>) {
        let Item::Event(event) = item else {
            return;
        };
        self.dirty = true;
        match event {
            StreamEvent::Text { text, .. } => {
                // 文本开始，说明工具批结束。
                if matches!(self.live, Live::Tool { .. }) {
                    self.flush();
                }
                match &mut self.live {
                    Live::Text(buffer) => buffer.push_str(&text),
                    _ => self.live = Live::Text(text),
                }
            }
            StreamEvent::Start {
                part,
                kind: PartKind::ToolCall,
                name: Some(name),
            } => {
                // 工具开始，说明文本段结束。
                if matches!(self.live, Live::Text(_)) {
                    self.flush();
                }
                let call = Call::new(part.index(), name.as_str());
                match &mut self.live {
                    Live::Tool { calls, running } => {
                        calls.push(call);
                        *running = true;
                    }
                    _ => {
                        self.live = Live::Tool {
                            calls: vec![call],
                            running: true,
                        }
                    }
                }
            }
            StreamEvent::Arguments { part, json } => {
                if let Live::Tool { calls, .. } = &mut self.live
                    && let Some(call) = calls.iter_mut().find(|call| call.part == part.index())
                {
                    call.arguments.push_str(&json);
                }
            }
            StreamEvent::End {
                part,
                content: rig_core::completion::AssistantContent::ToolCall(call),
            } => {
                if let Live::Tool { calls, .. } = &mut self.live
                    && let Some(found) = calls.iter_mut().find(|call| call.part == part.index())
                {
                    // 分片只是预览，定稿取流里已解析的调用。
                    // 参数非法时 raw_arguments 保留原文，不显示成空对象。
                    found.name = call.function.name.to_string();
                    found.arguments = call.function.raw_arguments();
                }
            }
            _ => {}
        }
    }

    /// 收一条工具结果。最后一条到了就整块落历史。
    fn tool_result(&mut self, result: &ToolResult) {
        let complete = match &mut self.live {
            Live::Tool { calls, running } => {
                match calls.iter_mut().find(|call| call.result.is_none()) {
                    Some(call) => call.result = Some(result_text(result)),
                    None => return,
                }
                if calls.iter().all(|call| call.result.is_some()) {
                    *running = false;
                    true
                } else {
                    false
                }
            }
            _ => return,
        };
        if complete {
            self.flush();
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
            Live::Tool { calls, .. } => tool_block(&calls),
        };
        if !block.is_empty() {
            self.flushed.push(block);
        }
        self.dirty = true;
    }

    /// 取走待写历史的块，按落定顺序。
    fn take_flushed(&mut self) -> Vec<Vec<Line<'static>>> {
        std::mem::take(&mut self.flushed)
    }

    /// 一轮结束：落掉剩下的活跃块。
    fn finish_turn(&mut self) {
        self.flush();
        self.busy = false;
        self.dirty = true;
    }

    /// 丢弃活跃块。重试前用，半截输出不能进历史。
    fn discard(&mut self) {
        self.live = Live::Idle;
        self.dirty = true;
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

    /// 助手提示符：`模型[tokens/窗口]>`，接在回答前面。忙时补一帧。
    ///
    /// `spinner` 给出帧时接在提示符后面。历史里的块不带帧，只有画布带。
    fn marker(&self, spinner: Option<&str>) -> Vec<Span<'static>> {
        let style = Style::default()
            .fg(Color::Magenta)
            .add_modifier(Modifier::BOLD);
        let label = if self.window == 0 {
            format!("{}[{:.1}k]> ", self.model, self.tokens as f64 / 1000.0)
        } else {
            format!(
                "{}[{:.1}k/{:.0}k]> ",
                self.model,
                self.tokens as f64 / 1000.0,
                self.window as f64 / 1000.0
            )
        };
        let mut spans = vec![Span::styled(label, style)];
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

    /// 画布只画活跃块。
    fn canvas(&self) -> Vec<Line<'static>> {
        let mut lines = match &self.live {
            Live::Idle => {
                if self.busy {
                    vec![self.waiting_line()]
                } else {
                    Vec::new()
                }
            }
            Live::Text(text) => {
                let frame = self.busy.then(|| self.spinner());
                if text.trim().is_empty() {
                    vec![Line::from(self.marker(frame))]
                } else {
                    self.with_marker(markdown::render(text), frame)
                }
            }
            Live::Tool { calls, running } => {
                let mut lines = Vec::new();
                let last = calls.len().saturating_sub(1);
                for (index, call) in calls.iter().enumerate() {
                    // 动画只挂在最后一行的头上，它才是正在动的那个。
                    let frame = (*running && index == last).then(|| self.spinner());
                    lines.push(call_head(&call.name, &call.arguments, frame));
                    lines.extend(result_nodes(call.result.as_deref().unwrap_or(""), 1));
                }
                lines
            }
        };
        // 取消已请求、任务还没收手时，给出一行可见状态。
        if self.stopping && self.busy && !matches!(self.live, Live::Idle) {
            lines.push(self.stopping_line());
        }
        lines
    }

    /// 等模型的那一行。取消已请求时改成中断提示。
    fn waiting_line(&self) -> Line<'static> {
        if self.stopping {
            return self.stopping_line();
        }
        Line::from(Span::styled(
            format!("{} 等待模型", self.spinner()),
            Style::default().fg(Color::DarkGray),
        ))
    }

    /// 已发出中断、还没收手的一行。
    fn stopping_line(&self) -> Line<'static> {
        Line::from(Span::styled(
            format!("{} 正在中断", self.spinner()),
            Style::default().fg(Color::DarkGray),
        ))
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
    context: Context,
    model: &str,
    window: u64,
    retry: Retry,
    initial: Option<String>,
    store: SessionStore,
    session_name: String,
    make: F,
) -> Result<(), Box<dyn std::error::Error>>
where
    F: Fn(Context) -> Inference,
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
    // 退避计时与本轮已重试的次数。
    let mut retry_at: Option<Instant> = None;
    let mut attempt = 0usize;
    // 下一帧的时间点。
    let mut spin_at = Instant::now();
    // 待提交的一行。启动参数与回车都从这里进。
    let mut queued: Option<String> = initial.filter(|text| !text.trim().is_empty());

    loop {
        if let Some(current) = &mut pending {
            while let Ok(update) = current.updates.try_recv() {
                match update {
                    Update::Event(item) => app.apply(item),
                    Update::Tool(result) => app.tool_result(&result),
                }
            }
        }

        // 有新的一行就开跑。
        if pending.is_none()
            && retry_at.is_none()
            && let Some(prompt) = queued.take()
        {
            if matches!(prompt.as_str(), "exit" | "quit") {
                return Ok(());
            }
            if let Some(mut current) = context.take() {
                app.discard();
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
            let Pending {
                task, mut updates, ..
            } = finished;
            let outcome = task.await;
            // 收尾窗口里的更新也要收，否则最后几个字会丢。
            while let Ok(update) = updates.try_recv() {
                match update {
                    Update::Event(item) => app.apply(item),
                    Update::Tool(result) => app.tool_result(&result),
                }
            }
            match outcome {
                Ok((returned, Ok(run))) => {
                    if let Some(tokens) = run.usage.input_tokens {
                        app.tokens = tokens;
                    }
                    context = Some(returned);
                    attempt = 0;
                    app.stopping = false;
                    app.finish_turn();
                    if !matches!(run.end, End::Answer) {
                        insert(&mut terminal, vec![end_line(&run.end)])?;
                    }
                }
                Ok((returned, Err(error))) => {
                    context = Some(returned);
                    app.stopping = false;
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
                        app.discard();
                        retry_at = Some(Instant::now() + wait);
                    } else {
                        attempt = 0;
                        app.finish_turn();
                        insert(&mut terminal, vec![error_line(&error)])?;
                    }
                    app.dirty = true;
                }
                Err(error) => {
                    attempt = 0;
                    app.stopping = false;
                    // 兜底：只有任务 panic 或运行时拒绝才会到这里，上下文拿不回来。
                    // 已收到的部分照样落历史，不丢。
                    app.finish_turn();
                    insert(
                        &mut terminal,
                        vec![
                            error_line(&format!("推理任务异常结束：{error}")),
                            Line::styled(
                                "本轮上下文已丢失，请重新启动会话",
                                Style::default().fg(Color::DarkGray),
                            ),
                        ],
                    )?;
                }
            }
            // 每轮结束把上下文存进 SQLite 会话存储。
            if let Some(current) = &context {
                let _ = store.save(&session_name, current).await;
            }
        }

        // 动画与渲染解耦：渲染再快，帧也按固定节奏换。
        if app.busy && Instant::now() >= spin_at {
            app.tick += 1;
            spin_at = Instant::now() + SPINNER_FRAME;
            app.dirty = true;
        }

        // 已定稿的块先进历史，画布只留给活跃块。
        commit(&mut terminal, &mut app)?;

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
                        // 不杀任务：置位取消标记，任务自己收手并把上下文带回来。
                        current.cancel.cancel();
                        app.stopping = true;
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
                        current.cancel.cancel();
                        app.stopping = true;
                        app.dirty = true;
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

/// 把已定稿的块按顺序写进终端历史。
fn commit(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> io::Result<()> {
    for block in app.take_flushed() {
        insert(terminal, block)?;
    }
    Ok(())
}

/// 画一帧：状态行、尾部、提示符。
fn draw(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &App) -> io::Result<()> {
    terminal.draw(|frame| render_frame(frame, app))?;
    Ok(())
}

/// 画一帧的内容。抽出来便于用 TestBackend 断言。
fn render_frame(frame: &mut ratatui::Frame, app: &App) {
    let [tail_area, prompt_area] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(frame.area());

    // 画布只画活跃块：等模型一行、正在生成的文本、或正在跑的工具。
    let mut tail = app.canvas();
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

/// 一个工具调用的树：`名字> 参数`，结果挂成下一层的节点。
///
/// 结果只当文本处理，不看工具类型，所以 MCP 工具的输出同样成树。
fn call_tree(call: &Call) -> Vec<Line<'static>> {
    let mut lines = vec![call_head(&call.name, &call.arguments, None)];
    lines.extend(result_nodes(call.result.as_deref().unwrap_or(""), 1));
    lines
}

/// 一个工具块：逐个调用成树，按到达顺序。
fn tool_block(calls: &[Call]) -> Vec<Line<'static>> {
    calls.iter().flat_map(call_tree).collect()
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

/// 一条工具结果的正文。只取文本块，多条之间换行。
fn result_text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 截到指定字符数，超出补省略号。
fn clip(text: &str, limit: usize) -> String {
    let single: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    cut(&single, limit)
}

/// 非正常结束时的说明行。
fn end_line(end: &End) -> Line<'static> {
    let text = match end {
        End::Answer => "回答完整".to_string(),
        End::Failed(stop) => format!("这一轮没有正常结束：{stop:?}"),
        End::UnresolvedToolCalls => "模型要调工具，但这次没有注册任何工具".to_string(),
        End::Cancelled => "已中断，本轮内容已保留".to_string(),
        End::AlreadyAnswered => "上下文末尾已是回答，没有重新请求".to_string(),
    };
    Line::styled(text, Style::default().fg(Color::DarkGray))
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
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use rig_core::completion::message::{ToolCall, ToolFunction, ToolName, ToolResultContent};
    use rig_core::streaming::Part;
    use serde_json::json;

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

    /// 造一个文本增量事件。
    fn text_event(text: &str) -> Item<StreamEvent> {
        Item::Event(StreamEvent::Text {
            part: Part::new(0),
            text: text.to_string(),
        })
    }

    /// 造一个工具调用开始事件。`part` 是流里的位置，同一批调用各不相同。
    fn call_start(part: u32, name: &str) -> Item<StreamEvent> {
        Item::Event(StreamEvent::Start {
            part: Part::new(part),
            kind: PartKind::ToolCall,
            name: Some(ToolName::new(name).unwrap()),
        })
    }

    /// 造一个工具参数增量事件。
    fn arguments_event(json: &str) -> Item<StreamEvent> {
        Item::Event(StreamEvent::Arguments {
            part: Part::new(1),
            json: json.to_string(),
        })
    }

    /// 造一个工具调用定稿事件。参数已解析成对象。
    fn call_end(part: u32, name: &str, arguments: serde_json::Value) -> Item<StreamEvent> {
        Item::Event(StreamEvent::End {
            part: Part::new(part),
            content: rig_core::completion::AssistantContent::ToolCall(call(name, arguments)),
        })
    }

    /// 一次工具调用。
    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall::from_wire(
            "call_1",
            ToolFunction::new(ToolName::new(name).unwrap(), arguments),
        )
    }

    /// 一条工具结果，正文是文本。
    fn result(name: &str, text: &str) -> ToolResult {
        call(name, json!({})).result(vec![ToolResultContent::text(text)])
    }

    #[test]
    fn 文本进行中画布有文本与动画() {
        let mut app = App::new("deepseek-chat", 1049);
        app.busy = true;
        app.apply(text_event("磁盘够用"));
        app.tick = 0;

        let canvas = draw_text(&app);
        assert!(canvas.contains("磁盘够用"), "实际: {canvas}");
        assert!(canvas.contains('⠋'), "实际: {canvas}");

        app.tick = 1;
        let next = draw_text(&app);
        assert!(next.contains('⠙'), "实际: {next}");
    }

    #[test]
    fn 工具开始时文本已落历史() {
        let mut app = App::new("deepseek-chat", 128_000);
        app.busy = true;
        app.apply(text_event("先看磁盘。"));
        // 文本还在画布上，历史里没有。
        assert!(history(&app).is_empty(), "实际: {:?}", app.flushed);

        app.apply(call_start(1, "shell"));
        app.apply(arguments_event("{\"action\":\"run\"}"));

        let blocks = history(&app);
        assert_eq!(blocks.len(), 1, "文本块该整块落历史：{blocks:?}");
        assert!(blocks[0][0].contains("先看磁盘。"), "实际: {:?}", blocks[0]);

        // 画布只剩工具块。
        let canvas = draw_text(&app);
        assert!(canvas.contains("shell>"), "实际: {canvas}");
        assert!(!canvas.contains("先看磁盘"), "文本该离开画布：{canvas}");
    }

    #[test]
    fn 工具跑完后头行不带动画() {
        let mut app = App::new("deepseek-chat", 128_000);
        app.busy = true;
        app.apply(call_start(1, "shell"));
        app.apply(call_end(1, "shell", json!({"action": "run"})));

        // 还在跑：头行带帧。
        app.live = Live::Tool {
            calls: vec![Call {
                part: 0,
                name: "shell".to_string(),
                arguments: "{\"action\":\"run\"}".to_string(),
                result: None,
            }],
            running: true,
        };
        assert!(draw_text(&app).contains('⠋'));

        // 结果到齐：整块落历史，历史里的头行不带帧。
        app.tool_result(&result("shell", "退出码: 0"));
        assert_eq!(app.live, Live::Idle);
        let blocks = history(&app);
        assert_eq!(blocks.len(), 1, "实际: {blocks:?}");
        assert_eq!(blocks[0][0], "shell> {\"action\":\"run\"}");
        assert!(!blocks[0][0].contains('⠋'), "历史里不该有动画");
    }

    #[test]
    fn 结果未到齐时仍带动画() {
        let mut app = App::new("deepseek-chat", 128_000);
        app.busy = true;
        app.apply(call_start(1, "shell"));
        app.apply(call_end(1, "shell", json!({"a": 1})));
        app.apply(call_start(2, "read"));
        app.apply(call_end(2, "read", json!({"path": "a"})));

        // 只回了一条结果，整块还在画布上。
        app.tool_result(&result("shell", "退出码: 0"));
        assert!(matches!(app.live, Live::Tool { running: true, .. }));
        assert!(history(&app).is_empty(), "没到齐不该落历史");

        let canvas = plain(&app.canvas());
        assert_eq!(canvas[0], "shell> {\"a\":1}");
        assert_eq!(canvas[1], "  └ 退出码: 0");
        assert_eq!(
            canvas[2],
            format!("read> {} {{\"path\":\"a\"}}", app.spinner()),
            "还有调用在跑，最后一行带动画"
        );
    }

    #[test]
    fn 文本工具结果再文本按序落历史() {
        let mut app = App::new("deepseek-chat", 128_000);
        app.busy = true;
        app.apply(text_event("先看磁盘。"));
        app.apply(call_start(1, "shell"));
        app.apply(arguments_event("{\"action\":"));
        app.apply(arguments_event("\"run\"}"));
        app.apply(call_end(1, "shell", json!({"action": "run"})));
        app.tool_result(&result("shell", "退出码: 0"));
        app.apply(text_event("磁盘够用。"));
        app.finish_turn();

        let blocks = history(&app);
        assert_eq!(blocks.len(), 3, "实际: {blocks:?}");
        assert!(blocks[0][0].contains("先看磁盘。"), "实际: {:?}", blocks[0]);
        assert_eq!(blocks[1], ["shell> {\"action\":\"run\"}", "  └ 退出码: 0"]);
        assert!(blocks[2][0].contains("磁盘够用。"), "实际: {:?}", blocks[2]);
        assert_eq!(app.live, Live::Idle);
        assert!(app.take_flushed().len() == 3, "队列取走后应清空");
        assert!(app.flushed.is_empty());
    }

    #[test]
    fn 中断保留已收到的文本() {
        let mut app = App::new("deepseek-chat", 128_000);
        app.busy = true;
        app.apply(text_event("说到一半"));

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
        let line = end_line(&End::Cancelled);
        assert_eq!(
            plain(std::slice::from_ref(&line))[0],
            "已中断，本轮内容已保留"
        );
        assert_eq!(line.style.fg, Some(Color::DarkGray), "说明行要灰字");
    }

    /// Ctrl-C 走协作取消：任务不 panic，正常返回上下文与中断结果。
    #[tokio::test]
    async fn 中断靠取消标记不靠杀任务() {
        use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};

        // 取消只需要上下文，不碰文件。
        let path =
            std::env::temp_dir().join(format!("the-iris-tui-cancel-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut context = Context::new();
        context.push(Message::user("问")).await;

        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("不该出现"),
            MockStreamEvent::final_response(Default::default()),
        ]]);
        let pending = run_task(Inference::new(model, context));

        // Ctrl-C 走的就是这一步。当前线程运行时，任务还没被调度，取消必定先到。
        pending.cancel.cancel();
        let (returned, result) = pending.task.await.expect("任务不该 panic");
        let run = result.expect("取消不是错误");

        assert_eq!(run.end, End::Cancelled);
        assert!(run.steps.is_empty());
        assert_eq!(returned.len(), 1, "上下文必须带回来");

        // 上下文还能继续用。
        let mut returned = returned;
        returned.push(Message::user("再问")).await;
        assert_eq!(returned.len(), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn 等待模型时只有一行() {
        let mut app = App::new("deepseek-chat", 128_000);
        app.busy = true;
        app.tick = 0;

        let canvas = draw_text(&app);
        assert!(canvas.contains("⠋等待模型"), "实际: {canvas}");

        app.busy = false;
        assert!(app.canvas().is_empty(), "闲时画布为空");
    }

    #[test]
    fn 工具块成树() {
        let calls = vec![Call {
            part: 0,
            name: "shell".to_string(),
            arguments: "{\"action\":\"run\"}".to_string(),
            result: Some("退出码: 0\n标准输出:\n磁盘\n".to_string()),
        }];
        assert_eq!(
            plain(&tool_block(&calls)),
            [
                "shell> {\"action\":\"run\"}",
                "  ├ 退出码: 0",
                "  ├ 标准输出:",
                "  └ 磁盘",
            ]
        );

        // 没有结果就只剩调用头。
        let bare = vec![Call {
            part: 0,
            name: "shell".to_string(),
            arguments: "{\"action\":\"list\"}".to_string(),
            result: None,
        }];
        assert_eq!(plain(&tool_block(&bare)), ["shell> {\"action\":\"list\"}"]);
        assert!(result_nodes("  \n\n", 1).is_empty());
    }

    #[test]
    fn 结果按上限折叠() {
        assert_eq!(
            plain(&result_nodes("退出码: 0\n磁盘\n", 1)),
            ["  ├ 退出码: 0", "  └ 磁盘"]
        );

        let text: String = (1..=24).fold(String::new(), |mut text, index| {
            text.push_str(&format!("行{index}\n"));
            text
        });
        let lines = plain(&result_nodes(&text, 1));
        assert_eq!(lines.len(), 10, "实际: {lines:?}");
        assert_eq!(lines[0], "  ├ 行1");
        assert_eq!(lines[4], "  ├ 行5");
        assert_eq!(lines[5], "  ├ … 省略 15 行 …");
        assert_eq!(lines[9], "  └ 行24");

        // 行内空白保留，表格的列不挪位。
        assert_eq!(
            plain(&result_nodes("/dev/sda1   416G   100G   26%   /\n", 1)),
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
        app.marker(None)
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn 助手提示符是品红加粗() {
        let mut app = App::new("deepseek-chat", 128_000);
        app.tokens = 12_400;
        assert_eq!(marker_text(&app), "deepseek-chat[12.4k/128k]> ");

        let marker = app.marker(None);
        assert_eq!(marker[0].style.fg, Some(Color::Magenta), "提示符要品红");
        assert!(
            marker[0].style.add_modifier.contains(Modifier::BOLD),
            "提示符要加粗"
        );

        // 落进历史的文本块带着提示符，不带动画。
        app.apply(text_event("答"));
        app.finish_turn();
        assert_eq!(
            history(&app),
            [vec!["deepseek-chat[12.4k/128k]> 答".to_string()]]
        );
    }

    #[test]
    fn 工具提示符是工具名并带等待帧() {
        let line = call_head("shell", "", None);
        assert!(
            line.spans[0].style.add_modifier.contains(Modifier::BOLD),
            "提示符要加粗"
        );
        assert_eq!(line.spans[0].style.fg, Some(Color::Cyan), "工具头要青色");
        assert_eq!(plain(&[line])[0], "shell> ");

        let waiting = call_head("shell", "", Some("⠋"));
        assert_eq!(plain(&[waiting])[0], "shell> ⠋ ");
    }

    #[test]
    fn 参数分片在定稿时换成解析后的参数() {
        let mut app = App::new("deepseek-chat", 128_000);
        app.apply(call_start(1, "shell"));
        app.apply(arguments_event("{\"action\":"));
        assert_eq!(
            app.canvas(),
            [call_head("shell", "{\"action\":", Some(app.spinner()))]
        );

        app.apply(call_end(1, "shell", json!({"action": "run"})));
        let canvas = plain(&app.canvas());
        assert_eq!(
            canvas[0],
            format!("shell> {} {{\"action\":\"run\"}}", app.spinner()),
            "定稿参数替掉分片，结果未到仍带动画"
        );
    }
}
