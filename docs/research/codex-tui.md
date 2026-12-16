# openai/codex TUI 终端界面源码调研

> 历史调研：本书记录当时的调研结论；当前实现与决策以代码和 [`overview.md`](overview.md) 为准。

状态：已完成。日期：2026-04-18。作者：subpi 会话 subpi-mxn2ef8q-6。

源码位置：`/tmp/research/codex`。命令：

```
mkdir -p /tmp/research && cd /tmp/research && \
  git -c http.proxy=http://127.0.0.1:7890 clone --depth 1 https://github.com/openai/codex.git
```

克隆成功。HEAD 提交 `4a0dc51`（"Show the selected model next to `/model` in the TUI slash menu (#67878)"）。
代码根目录是 `codex-rs/tui/`。下文路径都相对 `codex-rs/tui/`，除非另注。

## 0. 结论先行

codex 的 TUI 不是"全屏画一整个界面"。它是**内联视口（inline viewport）加终端原生回滚区**。
已定稿的对话内容用转义序列写进终端自己的 scrollback。视口只保留输入框、状态行和正在流式的尾部。

三条最重要的结论：

1. 历史行不是 ratatui 画的。它们由 `insert_history.rs` 直接向终端写转义序列。
   写入时用 DEC 滚动区（`CSI top;bottom r`）保护视口，写完后视口下移。
2. 视口高度等于"当前活动部件的高度"。输入框变高，视口就长高。超出屏幕底部时先滚动历史腾位置。
3. 流式文本分两段。已跨过换行的行进"稳定区"，随后排进队列按 tick 插入回滚区。
   最后一行留在"尾部"，每帧重画。

本版本与旧版差异：任务书假设的 `Viewport::` 枚举**在本版本不存在**。
`grep -rn "Viewport::" src/` 只命中 `OptionViewport::default()` 与 `status_view::Viewport`，二者都无关。
等价职能由 `insert_history::InsertHistoryMode` 与 `terminal_capabilities::ScrollbackStrategy` 承担。

---

## 1. 视口与回滚区

### 1.1 codex 的做法

模块头就说明了设计取舍。`src/insert_history.rs:1-5`：

```rust
//! Inserts finalized history rows into terminal scrollback.
//!
//! Codex uses the terminal scrollback itself for finalized chat history, so inserting a history
//! cell is an escape-sequence operation rather than a normal ratatui render. Untrusted content
//! follows ratatui’s control-character filtering before semantic hyperlinks add trusted escapes.
```

**写入是延后的、可合并的。** 部件调用 `Tui::insert_history_lines`，只是把行塞进待写队列。
`src/tui.rs:1430-1450`：

```rust
    pub(crate) fn insert_history_hyperlink_lines_with_wrap_policy(
        &mut self, lines: Vec<HyperlinkLine>, wrap_policy: HistoryLineWrapPolicy,
    ) {
        if lines.is_empty() {
            return;
        }
        if let Some(last) = self.pending_history_lines.last_mut()
            && last.wrap_policy == wrap_policy
        {
            last.lines.extend(lines);
        } else {
            self.pending_history_lines.push(PendingHistoryLines { lines, wrap_policy, .. });
        }
        self.frame_requester().schedule_frame();
    }
```

同一 wrap 策略的相邻批次会合并成一批。这样可以连续写入上千行回放，而不产生上千次系统调用。

**真正写入发生在下一帧绘制之前。** 顺序是：先算视口区域，再写历史，最后 `terminal.draw`。
`src/tui.rs:1710-1765`（有删节，`...` 是我省略的行）：

```rust
            let mut area = terminal.viewport_area;
            area.height = height.min(screen_size.height);
            area.width = screen_size.width;
            // If the viewport has expanded, scroll everything else up to make room.
            if area.bottom() > screen_size.height {
                self.scrollback.grow_viewport(
                    terminal, area.top(), screen_size, area.bottom() - screen_size.height,
                )?;
                area.y = screen_size.height - area.height;
            }
            ...
            Self::flush_pending_history_lines(terminal, &mut self.pending_history_lines, ...)?;
            ...
            terminal.draw_with_size(screen_size, &mut self.retained_images, |frame| { ... })
```

**历史行怎么写进回滚区。** 核心手法是滚动区加换行。`src/insert_history.rs:206-240`：

```rust
            // Limit the scroll region to the lines from the top of the screen to the
            // top of the viewport. With this in place, when we add lines inside this
            // area, only the lines in this area will be scrolled. We place the cursor
            // at the end of the scroll region, and add lines starting there.
            queue!(writer, SetScrollRegion(1..area.top()))?;
            queue!(writer, MoveTo(/*x*/ 0, cursor_top))?;

            write_buffered(writer, |writer| {
                for line in &wrapped {
                    queue!(writer, Print("\r\n"))?;
                    write_history_line(writer, line, wrap_width)?;
                }
                queue!(writer, ResetScrollRegion,
                       MoveTo(last_cursor_pos.x, last_cursor_pos.y))?;
            })?;
```

写完还要更新簿记。`src/insert_history.rs:237-242`：

```rust
    if should_update_area {
        terminal.set_viewport_area(area);
    }
    if wrapped_lines > 0 {
        terminal.note_history_rows_inserted(wrapped_lines);
    }
```

三个要点：

1. 先 `SetScrollRegion(1..area.top())`，把滚动限制在"屏幕顶到视口顶"这条带子里。
   视口以下的输入框不会被卷走。
2. 光标移到带子最后一行，每行先 `Print("\r\n")` 再写内容。新行因此从底部推入，旧行被顶进 scrollback。
3. 收尾时恢复滚动区与光标位置。`insert_history_lines` 对光标是"中性"的，不改变终端缓存的坐标。

**视口比屏幕高时先滚。** `src/tui/scrollback.rs:47-62` 的 `grow_viewport` 分两条路：

```rust
        match self {
            Self::Standard if viewport_top > 1 => {
                // CSI S can discard departing rows in QTermWidget and xterm.js. Newlines at the
                // bottom of the history region preserve native scrollback while protecting the
                // composer. Restore the cursor without changing the renderer's cached position.
                let cursor = terminal.last_known_cursor_pos;
                let writer = terminal.backend_mut();
                queue!(writer, SetScrollRegion(1..viewport_top),
                       MoveTo(/*x*/ 0, viewport_top - 1))?;
                for _ in 0..scroll_by {
                    queue!(writer, Print("\r\n"))?;
                }
                queue!(writer, ResetScrollRegion, MoveTo(cursor.x, cursor.y))?;
                Ok(())
            }
```

注释写明了原因：`CSI S`（滚动整屏）在 QTermWidget 与 xterm.js 里会丢掉被卷走的行，不进 scrollback。
所以 codex 用换行来代替 `CSI S`。

**两种插入模式。** `src/insert_history.rs:55-64`：

```rust
pub(crate) enum InsertHistoryMode {
    Standard,
    FullScreen,
}
```

`FullScreen` 模式先把视口清空，再整屏写，然后把视口挪到内容下方。
`src/tui/scrollback.rs:19-31` 决定用哪种：

```rust
    pub(super) fn history_insertion_mode(
        self,
        wrap_policy: HistoryLineWrapPolicy,
    ) -> InsertHistoryMode {
        match self {
            Self::FullScreen => InsertHistoryMode::FullScreen,
            Self::ScrollRegionUp if wrap_policy == HistoryLineWrapPolicy::Terminal => {
                InsertHistoryMode::FullScreen
            }
            Self::Standard | Self::ScrollRegionUp => InsertHistoryMode::Standard,
        }
    }
```

**视口状态存在哪里。** `src/custom_terminal.rs:163-171` 的 `Terminal` 自带四个字段：

```rust
    /// Area of the viewport
    pub viewport_area: Rect,
    /// Last known size of the terminal. Used to detect if the internal buffers have to be resized.
    pub last_known_screen_size: Size,
    /// Last known position of the cursor. Used to find the new area when the viewport is inlined
    /// and the terminal resized.
    pub last_known_cursor_pos: Position,
    /// Count of visible history rows rendered above the viewport in inline mode.
    visible_history_rows: u16,
```

`set_viewport_area` 同时调整两帧差分缓冲区的大小，并让渲染器认为光标状态失效。
`src/custom_terminal.rs:348-357`：

```rust
    pub fn set_viewport_area(&mut self, area: Rect) {
        if self.viewport_area != area {
            self.invalidate_cursor_state();
        }
        self.current_buffer_mut().resize(area);
        self.previous_buffer_mut().resize(area);
        self.viewport_area = area;
        self.visible_history_rows = self.visible_history_rows.min(area.top());
    }
```

**高度怎么变。** 高度由调用方给的 `height` 决定，`height` 来自部件的 `desired_height`。
`src/app.rs:1840-1860` 把 `chat_widget.desired_height(viewport_width)` 交给渲染函数。
输入框的 `desired_height` 就是换行后的行数。`src/bottom_pane/textarea.rs:588-597`：

```rust
    pub fn desired_height(&self, width: u16) -> u16 {
        u16::try_from(self.row_count(width)).unwrap_or(u16::MAX)
    }

    pub(super) fn row_count(&self, width: u16) -> usize {
        if self.single_line {
            return 1;
        }
        self.wrapped_lines(width).len()
    }
```

所以输入框没有固定高度，也没有固定上限。它随内容行数增长，视口跟着增长，历史行被顶上去。

**宽变窄时重排。** `src/app/resize_reflow.rs:94-118` 决定每格插多少行。
`has_emitted_history_lines` 控制首行是否加前置空行：

```rust
        let mut display = cell.scrollback_lines(width, self.chat_widget.history_render_mode());
        if !display.is_empty() && !cell.is_stream_continuation() {
            if self.has_emitted_history_lines {
                display.insert(/*index*/ 0, HyperlinkLine::new(Line::from("")));
            } else {
                self.has_emitted_history_lines = true;
            }
        }
        display
```

resize 时整段历史重新渲染再重插，不做字节级重映射。代价是重排一次要重写全部回放行。

**退出怎么收尾。** 分三层。

1. `Terminal` 的 `Drop` 兜底：复位光标样式，显示光标。`src/custom_terminal.rs:176-198`。
2. `restore_common` 按顺序做：恢复备用屏，关 bracketed paste，关切焦事件，恢复键盘增强，
   恢复控制台输入模式，光标复位，显示光标。`src/tui.rs:348-406`。
3. 调用方用 `TerminalRestoreGuard` 保证只执行一次，且 `Drop` 时也执行。`src/lib.rs:2553-2586`。

未发送的草稿在退出后打到 stderr，不进 UI。`src/startup_recovery.rs:171-175`：

```rust
pub(crate) fn print_unsent_draft() {
    if let Some(text) = take_unsent_text() {
        let _ = writeln!(std::io::stderr().lock(), "\nUnsent draft:\n{text}\n");
    }
}
```

**未找到**：退出前把光标移到视口下方的处理。`grep -rn "MoveDown(1)"` 只在 `insert_history.rs:351` 命中，
与退出无关。所以内联模式下最后停的是输入框光标位置，shell 提示符从这里继续。

### 1.2 可直接照抄的部分

1. 整帧流程：`算视口 -> 必要时滚历史 -> 写待定历史 -> terminal.draw`。顺序不能换。
2. 历史写入用"滚动区 + 换行"，不要用 `CSI S`。注释里的原因（QTermWidget、xterm.js 丢行）成立。
3. 历史写入包一层 `BufWriter`，合并 `\r\n`。`src/insert_history.rs:246-260` 的 `write_buffered` 可直接用。
4. 待写队列按 wrap 策略合并。这一条让回放上万行也只触发一次写入。
5. 写完历史后 `set_viewport_area` 加 `note_history_rows_inserted`，让渲染器知道上方多了几行。
6. 光标位置在写历史前后保存与恢复，让插入对光标"中性"。
7. 退出用 RAII guard。panic hook 里也要恢复终端。`src/lib.rs:1310-1316` 是范例。

### 1.3 需要改造的部分

1. the-iris 现在用 `ratatui::init()`（备用屏）加固定布局。
   `src/bin/iris.rs:435-440` 是 `Layout::vertical([Min(3), Length(1), Length(3)])`。
   要拿到 scrollback 的好处，必须放弃备用屏，改成内联视口加历史插入。
   这是本项移植里改动最大的一处。
2. 对话区现在是一个带边框的 `Block` 加 `.scroll((scroll, 0))`。
   改成历史插入后，对话区不再需要 `.scroll()`，也不再需要 `resolve_scroll` 算滚动位置。
   回滚由终端负责，用户用终端自己的快捷键翻。
3. 输入框现在是固定 `Length(3)` 的带边框盒。改成无边框单色前缀加自增长度。
   否则每帧都在改视口高度，历史会被反复顶动。
4. `App` 需要区分"已定稿行"与"活动尾部行"。现在 `app.lines` 是单一列表。
   至少要拆成 `history_lines: Vec<Line>` 与 `tail_cell: Option<...>`。
5. 终端能力探测要加。滚动区不可靠的终端（Windows Terminal 旧版、Zellij）要走 `FullScreen` 路径。
   参考 `terminal_capabilities` 与 `ScrollbackStrategy` 的取值。
6. `visible_history_rows` 这类簿记可以第一版不做。它只用于某些清屏与重放场景。

---

## 2. 输入行

### 2.1 codex 的做法

输入区是自研的 `TextArea`，不是第三方 crate。`Cargo.toml` 里没有 `tui-textarea`。
`src/bottom_pane/textarea.rs` 有 5019 行，字段清单见 `150-177`：

```rust
pub(crate) struct TextArea {
    paste_anchor: Option<paste_anchor::PasteAnchor>,
    ...
    text: String,
    single_line: bool,
    cursor_pos: usize,
    mouse_selection: Option<mouse::MouseSelection>,
    wrap_cache: RefCell<Option<WrapCache>>,
    preferred_col: Option<usize>,
    elements: Vec<TextElement>,
    kill_buffer: String,
    kill_buffer_kind: KillBufferKind,
    vim_enabled: bool,
    vim_mode: VimMode,
}
```

功能面很宽：换行缓存、首选列、元素占位符（图片与粘贴块）、kill buffer、Vim 五种模式、鼠标选区。

**提示符形状。** 一个字符 `›`。颜色随状态变。`src/bottom_pane/chat_composer.rs:4920-4938`：

```rust
            let prompt = if self.draft.input_enabled {
                if self.draft.is_bash_mode {
                    Span::from("!").light_red().bold()
                } else if self.luna_reserve_active {
                    "›".fg(crate::terminal_palette::best_color((246, 197, 67))).bold()
                } else if let Some(tier) = self.effort_tier {
                    ...
                } else {
                    "›".bold()
                }
            } else {
                "›".dim()
            };
```

- 普通：`›` 加粗。
- bash 模式：`!` 亮红加粗。
- 禁用输入：`›` 变暗。

用户消息行也用 `›`，加粗变暗。语音输入时用红色。`src/history_cell/messages.rs:238-241`：

```rust
                let marker = if self.is_spoken() {
                    "› ".red().bold()
                } else {
                    "› ".bold().dim()
                };
```

**光标。** 光标位置每帧算好交给 `Frame`。`src/app.rs:1797-1800`：

```rust
                if let Some((x, y)) = chat_widget.cursor_pos(widget_area) {
                    frame.set_cursor_style(chat_widget.cursor_style(widget_area));
                    frame.set_cursor_position((x, y));
                }
```

光标形状只在 Vim 插入模式下改。`src/bottom_pane/chat_composer.rs:4656-4662`：

```rust
    fn cursor_style(&self, _area: Rect) -> crossterm::cursor::SetCursorStyle {
        if self.draft.textarea.uses_vim_insert_cursor() {
            crossterm::cursor::SetCursorStyle::SteadyBar
        } else {
            crossterm::cursor::SetCursorStyle::DefaultUserShape
        }
    }
```

默认"用户自己的形状"，不自作主张。这一点很关键：不覆盖用户终端设置。

**粘贴。** 两条路。

路一：终端支持 bracketed paste 时，走 `Event::Paste`。`src/tui.rs:263-266`：

```rust
fn set_modes() -> Result<terminal_capabilities::SessionCapabilities> {
    ensure_virtual_terminal_processing()?;
    execute!(stdout(), EnableBracketedPaste)?;
```

路二：大段粘贴转成占位符，正文留在内存。阈值 1000 字符。`src/bottom_pane/chat_composer.rs:512`：

```rust
const LARGE_PASTE_CHAR_THRESHOLD: usize = 1000;
```

占位符规则写在模块头 `src/bottom_pane/chat_composer.rs:258-266`：

```rust
//! - First paste of a given size uses `[Pasted Content N chars]`.
//! - Additional pending pastes of the same size add a numeric suffix (`#2`, `#3`, ...), where the
//!   next suffix is computed from the placeholders that still exist in `pending_pastes`.
//! - When all placeholders for a size are cleared or deleted, the next paste of that size reuses
//!   the base label without a suffix.
```

第三路：不支持 bracketed paste 的终端把粘贴拆成大量 `KeyCode::Char` 事件。
codex 用 `PasteBurst` 状态机把这些按键重新识别成一次粘贴，避免每个字符都触发快捷键 UI。
说明见 `src/bottom_pane/chat_composer.rs:295-311`。

**Ctrl-C。** 分层消费，见 `src/bottom_pane/mod.rs:12-18`：

```rust
//! Input routing is layered: `BottomPane` decides which local surface receives a key (view vs
//! composer), while higher-level intent such as "interrupt" or "quit" is decided by the parent
//! widget (`ChatWidget`). This split matters for Ctrl+C/Ctrl+D: the bottom pane gives the active
//! view the first chance to consume Ctrl+C (typically to dismiss itself), then lets an active
//! composer history search consume Ctrl+C as cancellation, and `ChatWidget` may treat an unhandled
//! Ctrl+C as an interrupt or as the first press of a double-press quit shortcut.
```

顺序是：当前弹层先吃，历史搜索再吃，最后才当"中断"或"连按两次退出"。
双击退出的窗口是 1 秒，但该功能当前关闭。`src/bottom_pane/mod.rs:260` 与 `271`：

```rust
pub(crate) const QUIT_SHORTCUT_TIMEOUT: Duration = Duration::from_secs(1);
pub(crate) const DOUBLE_PRESS_QUIT_SHORTCUT_ENABLED: bool = false;
```

提示文案在 `src/bottom_pane/footer.rs:925-928`：

```rust
fn quit_shortcut_reminder_line(key: KeyBinding) -> Line<'static> {
    let mut line = Line::from(key.spans());
    line.push_span(" again to quit".set_style(secondary_text_style()));
    line
}
```

注意：**中断一轮对话的默认键是 Esc，不是 Ctrl-C**。`src/keymap.rs:2094`：

```rust
                interrupt_turn: default_bindings![plain(KeyCode::Esc)],
```

### 2.2 可直接照抄的部分

1. 提示符用单字符 `›` 加空格，不要边框盒。省两行高度，也让视口高度稳定。
   前缀占 2 列，后续行用 2 空格对齐。`prefix_hyperlink_lines(body, marker, "  ".into())`。
2. 光标样式默认 `DefaultUserShape`，只在特殊模式（Vim 插入）改成 `SteadyBar`。
3. 大粘贴阈值与占位符格式（`[Pasted Content N chars]`）。这是用户已经熟悉的心智模型。
4. 开 bracketed paste，并在退出时关掉。忘关会让用户 shell 收到转义字符。
5. Ctrl-C 分层消费：弹层先吃，再考虑中断，最后才退出。
6. 中断键用 Esc，退出用 Ctrl-C 两次。两者分开，误触代价低。

### 2.3 需要改造的部分

1. the-iris 现在的输入行是 `Paragraph::new(app.input.as_str())` 加边框。光标不可见。
   `src/bin/iris.rs:470-472`。至少要加光标定位，否则用户不知道自己插在哪。
2. 现在的 `app.input` 是单一 `String`，光标恒在末尾。要支持左右移动与中间插入，
   需要 `cursor_pos: usize` 加按 char 边界的编辑函数。codex 的 `TextArea` 太大，不必整抄。
   第一版建议实现：左右移动、Home/End、Backspace/Delete、Ctrl-A/E/K/U/W。
3. Vim 模式、鼠标选区、kill ring、图片占位符都超出当前需求，建议不做。
4. 行数增长要有上限，否则输入框吃掉整个屏幕。
   codex 的 `TextArea` 本身不限高，限制在上层。the-iris 应显式设一个上限，例如 12 行，
   超过后输入框内部滚动。
5. 粘贴要显式处理。crossterm 0.29 支持 `EnableBracketedPaste`，但默认没开。
   现在的代码只处理 `Event::Key`，粘贴会退化成逐字符 `Char` 事件。

---

## 3. 流式渲染

### 3.1 codex 的做法

**核心结构是两段式。** `src/streaming/controller.rs:1-13`：

```rust
//! Two-region streaming controllers for agent messages and proposed plans.
//!
//! Each stream partitions rendered markdown into a *stable region* (committed
//! to scrollback via the animation queue in `StreamState`) and a *tail region*
//! (mutable, displayed in the active-cell slot as a transient stream-tail cell).
//!
//! `StreamCore` owns the shared bookkeeping: source accumulation, re-rendering,
//! stable/tail partitioning, commit-animation queue management, and terminal
//! resize handling.  `StreamController` and `PlanStreamController` are thin
//! wrappers that add only their `emit()` styling and finalize return types.
```

- 稳定区：已经跨过换行的完整行。它们排队等 tick，然后被写进回滚区。
- 尾部区：最后一个未完成的行。它在视口里每帧重画。

**换行是提交边界。** `src/markdown_stream.rs:1-10`：

```rust
//! Collects markdown stream source at newline boundaries.
//!
//! `MarkdownStreamCollector` buffers incoming token deltas and exposes a commit boundary at each
//! newline. The stream controllers (`streaming/controller.rs`) call `commit_complete_source()`
//! after each newline-bearing delta to obtain the completed prefix for re-rendering, leaving the
//! trailing incomplete line in the buffer for the next delta.
//!
//! On finalization, `finalize_and_take_source()` transfers the complete source buffer to the
//! controller (including a final line that may lack a trailing newline).
```

`MarkdownStreamCollector` 只记录源码边界，不解析 Markdown。
宽度变化时从累积源码整体重渲染，不做字节级增量。

**多久刷一帧。** 两个时钟。

时钟一：提交动画 tick，8.33 毫秒。`src/app.rs:518`：

```rust
const COMMIT_ANIMATION_TICK: Duration = tui::TARGET_FRAME_INTERVAL;
```

`src/tui.rs:112` 与 `src/tui/frame_rate_limiter.rs:14-15`：

```rust
pub(crate) const TARGET_FRAME_INTERVAL: Duration = frame_rate_limiter::MIN_FRAME_INTERVAL;
...
/// A 120 FPS minimum frame interval (≈8.33ms).
pub(super) const MIN_FRAME_INTERVAL: Duration = Duration::from_nanos(8_333_334);
```

tick 用 tokio 定时器，行为设为 `Delay`，落后时不补发一串 tick。`src/app/event_dispatch.rs:1333-1341`：

```rust
            AppEvent::StartCommitAnimation => {
                self.commit_animation.get_or_insert_with(|| {
                    let mut interval = tokio::time::interval_at(
                        tokio::time::Instant::now() + COMMIT_ANIMATION_TICK,
                        COMMIT_ANIMATION_TICK,
                    );
                    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    interval
                });
            }
```

时钟二：帧请求调度器。它把多个 `schedule_frame` 合并成一次重画，并夹到 120 fps 上限。
`src/tui/frame_requester.rs:110-124`：

```rust
                draw_at = self.receiver.recv() => {
                    let Some(draw_at) = draw_at else {
                        // All senders dropped; exit the scheduler.
                        break
                    };
                    let draw_at = self.rate_limiter.clamp_deadline(draw_at);
                    next_deadline = Some(next_deadline.map_or(draw_at, |cur| cur.min(draw_at)));
                    // Do not send a draw immediately here. By continuing the loop,
                    // we recompute the sleep target so the draw fires once via the
                    // sleep branch, coalescing multiple requests into a single draw.
                    continue;
                }
```

**每次 tick 排多少行。** 两档，带迟滞。`src/streaming/chunking.rs:3-7`：

```rust
//! In [`ChunkingMode::Smooth`], one queued line is drained per
//! baseline commit tick. When queue pressure rises, it switches to
//! [`ChunkingMode::CatchUp`] and drains queued backlog immediately so display
//! lag converges as quickly as possible.
```

阈值在 `src/streaming/chunking.rs:85-116`：

```rust
const ENTER_QUEUE_DEPTH_LINES: usize = 8;
const ENTER_OLDEST_AGE: Duration = Duration::from_millis(120);
const EXIT_QUEUE_DEPTH_LINES: usize = 2;
const EXIT_OLDEST_AGE: Duration = Duration::from_millis(40);
const EXIT_HOLD: Duration = Duration::from_millis(250);
const REENTER_CATCH_UP_HOLD: Duration = Duration::from_millis(250);
const SEVERE_QUEUE_DEPTH_LINES: usize = 64;
const SEVERE_OLDEST_AGE: Duration = Duration::from_millis(300);
```

效果：队列有 8 行以上，或最老的行等了 120 毫秒，就切到"追平"档，一次排空。
队列降到 2 行以下且持续 250 毫秒才回"平滑"档。250 毫秒内不立刻再切回去，避免抖动。

**上游增量还会合并。** `src/app/thread_event_buffer.rs:9-10`：

```rust
const MAX_COALESCED_AGENT_MESSAGE_DELTA_BYTES: usize = 4 * 1024;
const MAX_BUFFERED_AGENT_MESSAGE_DELTA_BYTES: usize = 256 * 1024;
```

同一 item 的相邻 delta 会拼成一条，单条上限 4 KiB。这减少了事件处理次数。

**表格要压住。** 表格不是增量安全的：加一行会改变所有列宽。
所以表格从表头开始被压回"尾部"，等整个块稳定后才提交。
说明见 `src/streaming/controller.rs:14-21`。

### 3.2 可直接照抄的部分

1. 两段式：稳定行进历史，最后一行留视口。这是唯一能同时做到"不闪"和"不重画整段历史"的结构。
2. 以换行为提交边界。不要按字符提交，否则每帧都要重排整段 Markdown。
3. 累积源码，需要时整体重渲染。不要做行级增量 diff，Markdown 的块级语义会破坏增量结果。
4. tick 用 `MissedTickBehavior::Delay`。落后时不能补发，补发会造成瞬间大段跳动。
5. 帧调度器合并请求并夹到上限。这个模式与动画、状态行刷新共用，收益很大。
6. 两档 chunking 加迟滞。参数（8 行 / 120 毫秒 / 250 毫秒保持）可以直接用。
7. 表格压回尾部。如果 the-iris 支持 Markdown 表格，这一条必须有。

### 3.3 需要改造的部分

1. the-iris 现在每次收到 delta 就 `app.push_block` 或改字符串，然后靠 50 毫秒轮询重画。
   `src/bin/iris.rs:427-431` 有 `tokio::time::sleep(50ms)` 的循环。
   要改成"事件驱动加帧请求"，把 50 毫秒轮询去掉。
2. 需要引入"稳定区 / 尾部"两段模型。现在 `app.lines` 是单一列表，无法表达"最后一行可变"。
3. 需要 tick 队列。没有队列时，网络快而终端慢会导致帧率不受控。
4. 代码块围栏未闭合时的渲染要特别处理。codex 有 `streaming/code_fence.rs` 专门处理。
   第一版可以简化：未闭合围栏按普通文本渲染，闭合后再整体重渲染。
5. the-iris 目前没有"提交动画"概念，流式文本一次到位。若不想要逐行打字机效果，
   可以省掉 chunking，但仍建议保留 tick 队列与帧上限。

---

## 4. Markdown

### 4.1 codex 的做法

依赖只有三个，都在 `Cargo.toml` 里：

- `pulldown-cmark`（`Cargo.toml:103`，workspace 版本 `0.10`，`Cargo.toml:478`），开 `html` 特性。
- `syntect` 5，只开 `parsing`、`plist-load`、`regex-onig`（`Cargo.toml:139`）。
- `two-face` 0.5，开 `syntect-onig`（`Cargo.toml:140`）。它提供语法与主题包。

没有 `comrak`，没有 `termimad`，没有 `bat` 二进制依赖。

**启用的解析选项。** `src/markdown_render.rs:503-511`：

```rust
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.set(Options::ENABLE_TASKLISTS, preferences::current().lists);
    let math = math::MathMarkdown::new(input, options, width);
    let parser = DecodedTextMerge::new(source_tables::preserve(
        input,
        math.events(Parser::new_ext(&math.markdown, options).into_offset_iter()),
    ));
```

只开三项：删除线、表格、任务列表。任务列表还受配置开关控制。
数学公式另有前置处理器（`math::MathMarkdown`）把它转成事件。

**支持的元素**。从 `start_tag` / `end_tag` 的分支可以直接列出（`src/markdown_render.rs:749-880`）：

| 元素 | 渲染方式 | 位置 |
| --- | --- | --- |
| 段落 | 自动换行，段间空行 | `start_paragraph` |
| 标题 h1-h6 | 按 syntect 作用域取色；h1 加粗下划线，h2 加粗，h3 加粗斜体，h4-h6 斜体 | `185-205` |
| 引用 | 前缀 `> `，绿色系 | `978-982` |
| 代码块（围栏 / 缩进） | syntect 高亮，无行号无边框 | `767-780`, `1288-1337` |
| 行内代码 | 取 `INLINE_CODE_SCOPES` 颜色，取不到用强调色 | `206-208` |
| 有序列表 | `N. ` 蓝色，缩进 4 列一档 | `1217-1232` |
| 无序列表 | `• `（配置开任务列表时）或 `- ` | `1217-1232` |
| 链接 | 强调色加下划线，可 OSC 8 超链接 | `216-219` |
| 强调 / 加粗 / 删除线 | italic / bold / crossed_out | `209-214` |
| 表格 | 自建 `TableState`，按对齐算列宽 | `851-854`, `348` |
| 任务列表 | `- [ ]` / `- [x]` | `task_lists.rs` |
| 图片 | 提取为占位与预览，不内联位图 | `image_depth`、`MarkdownImage` |
| HTML 块 / 脚注 / 元数据 | 忽略 | `855` |

样式表定义在 `src/markdown_render.rs:161-176`：

```rust
struct MarkdownStyles {
    h1: Style,  h2: Style,  h3: Style,
    h4: Style,  h5: Style,  h6: Style,
    code: Style,
    emphasis: Style,
    strong: Style,
    strikethrough: Style,
    ordered_list_marker: Style,
    unordered_list_marker: Style,
    link: Style,
    blockquote: Style,
}
```

颜色不硬编码，全部从当前高亮主题按作用域查。`src/markdown_render.rs:185-192`：

```rust
    fn for_theme(theme: &syntect::highlighting::Theme) -> Self {
        let highlighter = syntect::highlighting::Highlighter::new(theme);
        let color = |scopes: &[&str]| foreground_color_for_scopes(&highlighter, scopes);
        let foreground = |scopes: &[&str]| Style {
            fg: color(scopes).map(|c| crate::style::readable_color_on(c, /*background*/ None)),
            ..Style::default()
        };
```

好处是切换主题时全部元素一起变，不需要为每个元素维护两套色。

**代码块高亮。** 语法集来自 `two-face`，惰性初始化一次。`src/render/highlight.rs:84-86`：

```rust
fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(two_face::syntax::extra_newlines)
}
```

`two-face` 的额外语法集比 syntect 默认多了很多语言（含 TOML、Nix、Kotlin 等）。
主题同样来自 `two-face` 的内嵌主题（`EmbeddedThemeName`），并且按 ANSI 能力降级。
`src/render/highlight.rs:78-82` 说明了这个约定：

```rust
// Syntect/bat encode ANSI palette semantics in alpha:
// `a=0` => indexed ANSI palette via RGB payload, `a=1` => terminal default.
const ANSI_ALPHA_INDEX: u8 = 0x00;
const ANSI_ALPHA_DEFAULT: u8 = 0x01;
const OPAQUE_ALPHA: u8 = 0xFF;
```

意思是：主题里 alpha 通道 0 表示"用 ANSI 索引色"，1 表示"用终端默认色"。
这样 `ansi` 系列主题在 16 色终端上不会退化成 256 色。

**代码块的输出形状。** 无行号，无边框，无语言标签头。`src/markdown_render.rs:1314-1335`：

```rust
                let highlighted = match diagram {
                    Some(diagram) => diagram,
                    None => highlight_code_to_lines(&code, &lang),
                };
                ...
                for hl_line in highlighted {
                    self.push_line(Line::default());
                    self.copy_line.code_source = Some(std::sync::Arc::clone(&source));
                    self.copy_line.code_language = code_language.clone();
                    for span in hl_line.spans {
                        self.push_span(span);
                    }
                }
```

代码块本身不带缩进。列表内的代码块靠 `indent_stack` 加前缀。
额外能力：Mermaid 围栏会渲染成图（`mermaid::render`），前提是配置允许且能闭合。

**复制语义单独跟踪。** 渲染时同时构建 `markdown_copy::CopyLine` 与 `SourceBlock`，
让"复制这段"拿到原始 Markdown 而不是带样式的终端文本。
相关字段：`Writer` 里的 `copy_inline`、`blocks`、`copy_line`、`code_sources`（`src/markdown_render.rs:556-570`）。

### 4.2 可直接照抄的部分

1. 解析选项只开 `ENABLE_STRIKETHROUGH | ENABLE_TABLES | ENABLE_TASKLISTS`。
   开太多（脚注、元数据、GFM 扩展）会带来未处理的边界。
2. 用 `pulldown-cmark` 的 `into_offset_iter`。有了字节偏移才能做超链接范围映射与复制。
3. 样式表按"元素名到 Style"组织，颜色从语法主题的作用域查。换主题时零成本。
4. 代码高亮用 `syntect` 加 `two-face`。`two_face::syntax::extra_newlines` 一行拿到完整语法集。
5. `SyntaxSet` 用 `OnceLock` 只建一次。构建成本高，不能每帧建。
6. 标题按 h1-h6 分级样式：h1 加粗下划线，h2 加粗，h3 加粗斜体，h4-h6 斜体。
7. 列表标记：无序 `• `，有序 `N. `。缩进 4 列一档（`depth * 4 - 3`）。
8. 表格渲染成对齐的文本列，不做边框。这是终端里最易读的方案。
9. 代码块不加行号不加边框。抄走代码时不会带进垃圾字符。
10. 保留原始 Markdown 副本，供复制与后续重渲染。宽度变化时要用它。

### 4.3 需要改造的部分

1. the-iris 现在没有 Markdown 渲染，只有 `Span::styled` 手拼。要先定"渲染入口"契约：
   输入 `&str` 加宽度，输出 `Vec<Line<'static>>`。
2. `pulldown-cmark 0.10` 是旧版。当前主线是 0.12 及以上。API 差异主要在 `TagEnd` 与
   `Options` 常量。若只按 codex 的用法（`Event`、`Tag`、`TagEnd`、`Options`），
   0.12 也能编译，但要核对枚举变体名。
3. `syntect` 用 `regex-onig` 需要 C 依赖（onig）。若希望纯 Rust，可换 `regex-fancy` 特性，
   但要确认 `two-face` 对应特性存在。
4. 表格渲染需要两趟：先算列宽，再输出。宽度未知时（流式中）要压回尾部，不能边流边排版。
5. 中文与 emoji 的宽度必须用 `unicode-width`。`pulldown-cmark` 给的是字节偏移，
   切片要按 char 边界，不能按字节。
6. 超链接（OSC 8）第一版可以不做。做了要注意：不可信文本里的转义序列必须过滤，
   否则模型输出能注入终端控制码。codex 在 `insert_history.rs:4` 明确提到这一点。

---

## 5. 工具调用渲染

### 5.1 codex 的做法

**标题行形状**：`圆点 + 空格 + 动词 + 空格 + 命令`。动词随状态变。
`src/exec_cell/render.rs:509-537`：

```rust
    fn command_display(&self, width: u16, running_title: &'static str) -> CommandDisplay {
        let [call] = &self.group.calls.as_slice() else { ... };
        let success = call.duration
            .and_then(|_| call.output.as_ref().map(|o| o.exit_code == 0));
        let bullet = match success {
            Some(true) => "•".green().bold(),
            Some(false) => "•".red().bold(),
            None => activity_marker(call.start_time, self.animations_enabled()),
        };
        let is_interaction = call.is_unified_exec_interaction();
        let title = if is_interaction {
            ""
        } else if self.is_active() {
            running_title
        } else if call.is_user_shell_command() { "You ran" } else { "Ran" };
```

状态符号只有三种：绿点成功、红点失败、动图进行中。没有勾号叉号。

**动词是中文界面里最值得抄的部分。** 它按解析出的命令类型换词。
`src/exec_cell/render.rs:305-345`（有删节）：

```rust
                let (running, finished, target) = match call.parsed.as_slice() {
                    ...
                    [
                        ParsedCommand::Search { path: Some(path), .. },
                    ] => ("Searching files in", "Searched files in", path.clone()),
                    [ParsedCommand::ListFiles { path, .. }] => (
                        "Listing files in", "Listed files in",
                        path.as_deref().unwrap_or(".").to_owned(),
                    ),
                    _ => ("Running", "Ran", strip_bash_lc_and_escape(&call.command)),
                };
                let verb = if active { running } else { finished };
                let mut label = format!("{verb} {target}");
```


- 进行中：`Searching for X`。完成：`Searched for X`。动词时态变化。
- 非零退出码直接追加 `(exit N)`，不用独立一行。
- `bash -lc "..."` 的外壳会被剥掉，只显示内层命令（`strip_bash_lc_and_escape`）。

**参数与输出用层级前缀。** 三个前缀常量。`src/exec_cell/render.rs:887-891`：

```rust
const EXEC_DISPLAY_LAYOUT: ExecDisplayLayout = ExecDisplayLayout::new(
    PrefixedBlock::new("  │ ", "  │ "),
    /*command_continuation_max_lines*/ 2,
    PrefixedBlock::new("  └ ", "    "),
);
```

- 命令续行：`  │ `。只给两行，超出用省略。
- 输出块首行：`  └ `。后续行：四个空格，与首行内容对齐。

这样视觉上形成"标题 → 命令 → 输出"三级，靠缩进与前缀区分，不用颜色也不用边框。

快照可以直接看到成品。`src/exec_cell/snapshots/codex_tui__exec_cell__render__tests__truncated_live_output_preview_and_transcript.snap`：

```text
• Running echo output
  └ head error that wraps onto the next row... 1189804 bytes
    omitted ...tail output that also wraps
• Exited (status 1) echo output
```

**截断规则。** 预览最多 5 行，用户自己执行的 shell 最多 50 行。
`src/exec_cell/render.rs:44-46`：

```rust
pub(crate) const TOOL_CALL_MAX_LINES: usize = 5;
const USER_SHELL_TOOL_CALL_MAX_LINES: usize = 50;
const MAX_INTERACTION_PREVIEW_CHARS: usize = 80;
```

截断提示带可操作指引。`src/exec_cell/render.rs:363-372`：

```rust
    fn output_ellipsis_text(omitted: usize) -> String {
        let noun = if omitted == 1 { "line" } else { "lines" };
        format!("… +{omitted} {noun} ({})", transcript_hint())
    }
```

`transcript_hint()` 是当前配置里打开完整记录的按键提示。
用户在预览里就看到了"怎么看到全部"。

**失败行单独聚合。** 一组命令里有非零退出时，标题加计数。
`src/exec_cell/render.rs:254-264`：

```rust
            if nonzero_exits > 0
                && let Some(header) = lines.first_mut()
            {
                let exit_label = if nonzero_exits == 1 {
                    "nonzero exit"
                } else {
                    "nonzero exits"
                };
                header
                    .line
                    .push_span(format!(" · {nonzero_exits} {exit_label}").bold());
            }
```

**MCP 工具调用用同一套视觉。** `src/history_cell/mcp.rs:155-176`：

```rust
        let bullet = match status {
            Some(true) => "•".green().bold(),
            Some(false) => "•".red().bold(),
            None => activity_indicator(...).unwrap_or_else(|| "•".dim()),
        };
        let header_text = if status.is_some() { "Called" } else { "Calling" };
```

参数打印成 `server.tool(json)`，`server.tool` 用强调色，参数变暗。
`src/history_cell/mcp.rs:681-688`：

```rust
    let mut invocation_spans = vec![
        invocation.server.as_str().fg(accent_color()),
        ".".into(),
        invocation.tool.as_str().fg(accent_color()),
        "(".into(),
        args_str.dim(),
        ")".into(),
    ];
```

命令本身还做 bash 语法高亮（`highlight_bash_to_lines`，`src/exec_cell/render.rs:546`）。

### 5.2 可直接照抄的部分

1. 三种状态符号：绿点、红点、动图。不要勾号叉号，终端里点更稳。
2. 动词按工具类型与时态变化。这是最能提升可读性的一条。
3. 非零退出码写在标题行末尾的 `(exit N)`，不单开一行。
4. 三级前缀：续行 `  │ `，输出首行 `  └ `，输出后续 `    `。靠缩进表达层级。
5. 预览行数上限（5 行），超出用 `… +N lines (按键提示)`。
6. 剥离 `bash -lc` 外壳再显示。
7. 标题行末尾用 ` · ` 追加聚合信息（比如失败计数）。
8. MCP 与 shell 命令共用同一套视觉语言。用户不需要学两套。

### 5.3 需要改造的部分

1. the-iris 现在把工具调用当普通文本行 push。`src/bin/iris.rs` 的 `push_block` 只接受
   `(标签, 颜色, 文本)`。要拆出独立的 cell 类型，带 `title`、`params`、`status`、`output`。
2. 需要"活动 cell"概念：同一工具调用进行中要能原地更新，而不是新插一行。
3. 输出截断要保留头尾，不能只留头。codex 留头两行加尾一行（见快照）。
4. 命令解析要自己做一层。codex 用 `ParsedCommand` 枚举识别搜索、列目录、读文件。
   the-iris 的工具是 MCP 与 shell 两类，先按 `tool_name` 分动词就够。
5. 中文动词要重写。`Running` / `Ran` 的时态差异在中文里用"正在运行 / 已运行"，
   句子会变长。建议用"运行中 / 已运行"，或者干脆统一"运行"加状态色。

---

## 6. 等待动画

### 6.1 codex 的做法

**两种动画，两个用途。**

动画一：旋转点（braille spinner），10 帧，100 毫秒一帧。`src/motion.rs:44-72`：

```rust
pub(crate) const LOADING_FRAME_INTERVAL: Duration = Duration::from_millis(100);
pub(crate) fn loading_glyph_with_delay(
    started_at: Instant, delay: Duration, mode: MotionMode, requester: &FrameRequester,
) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    if mode == MotionMode::Reduced { return "◌"; }
    let elapsed = started_at.elapsed();
    if elapsed < delay {
        requester.schedule_frame_in(delay - elapsed);
        return "";
    }
    requester.schedule_frame_in(LOADING_FRAME_INTERVAL);
    FRAMES[(elapsed.as_millis() / 100) as usize % FRAMES.len()]
}
```

字符集：`⠋ ⠙ ⠹ ⠸ ⠼ ⠴ ⠦ ⠧ ⠇ ⠏`。间隔 100 毫秒。一轮 1 秒。
减少动效时用静态 `◌`。每次调用自己排下一帧，不靠全局定时器。

动画二：活动指示点。真彩色终端用扫光，否则 600 毫秒明暗切换。
`src/motion.rs:105-118`：

```rust
fn animated_activity_indicator(start_time: Option<Instant>) -> Span<'static> {
    let elapsed = start_time.map(|st| st.elapsed()).unwrap_or_default();
    if stdout_color_level() == StdoutColorLevel::TrueColor {
        shimmer_spans("•")
            .into_iter()
            .next()
            .unwrap_or_else(|| "•".into())
    } else {
        let blink_on = (elapsed.as_millis() / 600).is_multiple_of(2);
        if blink_on { "•".into() } else { "◦".dim() }
    }
}
```

扫光的具体参数在 `src/shimmer.rs:29-37`：

```rust
    let padding = 10usize;
    let period = chars.len() + padding * 2;
    let sweep_seconds = 2.0f32;
    let pos_f =
        (elapsed_since_start().as_secs_f32() % sweep_seconds) / sweep_seconds * (period as f32);
    let pos = pos_f as usize;
    let has_true_color = stdout_color_level() == StdoutColorLevel::TrueColor;
    let band_half_width = 5.0;
```

扫光周期 2 秒，带宽半宽 5 个字符，亮度用余弦曲线，在终端前景色与背景色之间混合。

**状态行文案。** 一行，括号内是计时与中断提示。快照在
`src/status_indicator_widget.rs:558`：

```rust
        insta::assert_snapshot!(line.trim_end(), @"Working (1s • esc to interrupt)");
```

形如 `Working (12s • esc to interrupt)`。
推理阶段的标题每 3.5 秒换一次（`HEADING_INTERVAL`，`src/status_indicator_widget.rs:51`）：

```rust
const HEADING_INTERVAL: Duration = Duration::from_millis(/*millis*/ 3500);
```

状态行默认文案构造在 `src/status_indicator_widget.rs:114`：

```rust
            header: String::from("Working").into(),
```

推理中改成 `Thinking`（`src/chatwidget/status_state.rs:186`）。

### 6.2 可直接照抄的部分

1. braille 10 帧字符集与 100 毫秒间隔。这是终端里观感最好的 spinner，且等宽。
2. 由调用方排下一帧（`schedule_frame_in`），不用全局定时器。谁在动谁负责。
3. 减少动效开关：静态 `◌` 或静态 `•`。必须提供，否则无障碍与录屏场景没法用。
4. 状态行格式 `动词 (Ns • 中断键提示)`。信息密度高，只占一行。
5. 计时从 `start_time` 算，不做自增计数器。掉帧时显示仍然正确。
6. 非真彩色降级成明暗交替，不要指望 16 色能表现扫光。

### 6.3 需要改造的部分

1. the-iris 现在只有静态 `"思考中…"` 文本（`src/bin/iris.rs:452-456`）。
   至少要换成 braille spinner，否则长任务看起来像卡死。
2. 需要"活动起始时刻"。现在 `busy: bool` 没有时间信息，无法显示计时。
   改成 `busy_since: Option<Instant>`。
3. 中文文案：`思考中 (12s · Esc 中断)`。注意中文全角括号会占两列，宽度计算要用 `unicode-width`。
4. 状态行刷新频率要和帧上限协调。100 毫秒一帧 spinner 只有 10 fps，不需要 120 fps 上限。
   但同一个循环里可能有流式文本刷新，取较快的那个。
5. 终端不支持 braille 字符时要有回退（部分等宽字体缺 glyph）。
   回退到 `|/-\` 或 `◌`。

---

## 7. 配色

### 7.1 codex 的做法

**强调色只有两个来源，按背景明暗切换。** `src/style.rs:22-30`：

```rust
const LIGHT_BG_ACCENT_RGB: (u8, u8, u8) = (28, 100, 200);

/// ChatGPT Blue 100 (#A4CDFB), used for selection fills on light backgrounds.
pub(crate) const CHATGPT_BLUE_100: (u8, u8, u8) = (164, 205, 251);

/// ChatGPT Blue 200 (#63A8F8).
pub(crate) const CHATGPT_BLUE_200: (u8, u8, u8) = (99, 168, 248);

/// Shared accent for picker selection backgrounds and transcript foreground emphasis.
pub(crate) const UI_ACCENT: (u8, u8, u8) = CHATGPT_BLUE_200;
```

深色背景用 `#63A8F8`，浅色背景用更深的 `#1C64C8`（对比度需要）。
`src/style.rs:351-358`：

```rust
fn accent_color_for(terminal_bg: Option<(u8, u8, u8)>) -> Color {
    let preferred = if terminal_bg.is_some_and(is_light) {
        LIGHT_BG_ACCENT_RGB
    } else {
        UI_ACCENT
    };
    contrast::foreground(preferred, terminal_bg, effective_stdout_color_level())
}
```

选定后还要过一道对比度闸门（`contrast::foreground`），保证在未知背景上也可读。

**语义色三种：成功、注意、失败。** `src/style.rs:54-80`：

```rust
pub(crate) enum StatusTone { Success, Attention, Failure }

fn status_style_for(
    tone: StatusTone, terminal_bg: Option<(u8, u8, u8)>, color_level: StdoutColorLevel,
) -> Style {
    let light = terminal_bg.is_some_and(is_light);
    let color = match (tone, color_level) {
        (_, StdoutColorLevel::Unknown) => Color::Reset,
        (StatusTone::Success, _) => Color::Green,
        (StatusTone::Failure, _) => Color::Red,
        (StatusTone::Attention, _) if light || terminal_bg.is_none() => Color::Reset,
        (StatusTone::Attention, _) => Color::Yellow,
    };
    Style::default().fg(color).bold()
}
```

关键取舍：**不自己定义红色和绿色**，用终端的 `Color::Green` / `Color::Red`。
理由是用户已经调好了自己终端的色板，覆盖会破坏一致性。
黄色在浅色背景上不可读，所以浅色背景直接退回默认前景色。
颜色层级统一加 `bold`，不只靠色相区分。

**符号层级。** 全部靠前缀符号加亮度，颜色只做加强：

| 层级 | 符号 | 样式 | 位置 |
| --- | --- | --- | --- |
| 用户消息 | `› ` | bold + dim | `history_cell/messages.rs:238` |
| 助手消息 | `• ` | dim | `history_cell/messages.rs:495` |
| 工具调用标题 | `• ` | 绿 / 红 / 动图 | `exec_cell/render.rs:517-521` |
| 工具输出首行 | `  └ ` | dim | `exec_cell/render.rs:890` |
| 工具输出后续 | `    ` | 无 | 同上 |
| 命令续行 | `  │ ` | dim | `exec_cell/render.rs:888` |
| 引用块 | `> ` | 绿系 | `markdown_render.rs:979` |
| 列表项 | `• ` / `N. ` | 蓝 / 主题色 | `markdown_render.rs:1217-1232` |
| 状态行细节 | `  └ ` | dim | `status_indicator_widget.rs:50` |

`DETAILS_PREFIX` 与输出前缀同一个形状，全应用一致。

**背景填充不用纯色。** 用户消息底色是前景色与终端背景按 alpha 混合。
`src/style.rs:111-121`：

```rust
    let (foreground, alpha) = if is_light(background) {
        ((0, 0, 0), 0.02)
    } else {
        ((255, 255, 255), 0.16)
    };
```

浅色背景加深 2%，深色背景提亮 16%。这样在任何主题下都不会出现突兀色块。

**色彩能力分四级降级。** `src/terminal_palette.rs:36-52`：

```rust
fn best_color_for_color_level(target: (u8, u8, u8), color_level: StdoutColorLevel) -> Color {
    match color_level {
        StdoutColorLevel::TrueColor => rgb_color(target),
        StdoutColorLevel::Ansi256 => xterm_fixed_colors()
            .min_by(|(_, a), (_, b)| {
                perceptual_distance(*a, target)
                    .partial_cmp(&perceptual_distance(*b, target))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map_or_else(Color::default, |(i, _)| indexed_color(i as u8)),
        StdoutColorLevel::Ansi16 | StdoutColorLevel::Unknown => Color::default(),
    }
}
```

真彩色直用，256 色找最近的索引色（用 CIE76 感知距离），16 色退回默认前景。
背景色用 OSC 10/11 查询终端实际值（`src/terminal_palette.rs:57`）：

```rust
pub(crate) const DEFAULT_COLOR_QUERY: &[u8] = b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\";
```

查询失败时用兜底，不阻塞启动。`Terminal::with_options` 里对 CPR 也是同样的容错
（`src/custom_terminal.rs:206-214`）。

辅助线用混合色，不用固定灰。`src/style.rs:82-83`：

```rust
// Decorative table rules should remain visible without competing with cell content.
const TABLE_SEPARATOR_FG_ALPHA: f32 = 0.20;
```

### 7.2 可直接照抄的部分

1. 只用两种强调色，按背景明暗切换。深色 `#63A8F8`，浅色 `#1C64C8`。
2. 语义色用终端的 `Green` / `Red` / `Yellow`，不要自定义 RGB 绿和红。
3. 浅色背景上禁用黄色，退回默认前景。
4. 颜色永远配 `bold` 或前缀符号。不能只靠颜色区分状态（色盲与单色终端）。
5. 前景色混合背景色得到辅助线颜色（alpha 0.20）。不写死灰色。
6. 分四级降级：真彩色 / 256 色 / 16 色 / 未知。未知时全部退回默认前景。
7. OSC 10/11 查询终端默认前景与背景，失败也能跑。
8. 用户消息底色用前景色按 alpha 混合到背景（深色 16%，浅色 2%）。

### 7.3 需要改造的部分

1. the-iris 现在直接写 `Color::Cyan`、`Color::DarkGray`（`src/bin/iris.rs:452-465`）。
   这些在浅色终端上不可读。要改成"语义色加降级"。
2. 需要引入 `StdoutColorLevel` 探测。crossterm 只能给 `NO_COLOR` 与 `TERM`，
   真彩色通常看 `COLORTERM=truecolor`。codex 在 `terminal_capabilities` 里集中处理。
3. 中文界面里符号层级仍然有效，但要注意 `›` 与 `•` 在部分中文字体里是双宽或不居中。
   建议保留 `›` `•` `└` `│`，这些都是常见 CJK 字体含的字符。
4. 需要"主题"概念。第一版可以不支持用户自定义，但代码里颜色必须集中在一处常量或函数，
   不能散落在渲染函数里。现在 `src/bin/iris.rs:435-480` 是散落的。

---

## 8. 按键

### 8.1 codex 的做法

按键不是硬编码的 `match KeyCode`。它们是**可配置的 keymap**：`KeyChord` 字符串解析成
`Vec<KeyBinding>`，再按上下文（`KeymapContext`）分发。上下文有 13 种：
`Global`、`Chat`、`Voice`、`Composer`、`Editor`、`VimNormal`、`VimOperator`、`VimSearch`、
`VimTextObject`、`Pager`、`List`、`Agents`、`Approval`（`src/keymap/bindings.rs:13-26`）。

默认绑定集中在 `src/keymap.rs:2067-2200`。下面按上下文列出实际默认值。

**全局（`AppKeymap`）**

| 动作 | 默认键 | 行号 |
| --- | --- | --- |
| 打开 transcript 分页器 | `Ctrl-T` | 2073 |
| 在 transcript 里查找 | `F3` | 2074 |
| 焦点到活动区 | `F4` | 2076 |
| 打开警告 | `F2` | 2077 |
| 外部编辑器 | `Ctrl-G` | 2078 |
| 复制 | `Ctrl-O` | 2079 |
| 清屏 | `Ctrl-L` | 2080 |
| 切换原始输出 | `Alt-R` | 2083 |
| 侧对话 | `Ctrl-/` | 2084 |

**聊天（`ChatKeymap`）**

| 动作 | 默认键 | 行号 |
| --- | --- | --- |
| 语音 | `F8` | 2091 |
| 静音 | `F9` | 2092 |
| 中断本轮 | `Esc` | 2094 |
| 降低推理强度 | `Alt-,`、`Shift-Down` | 2095-2098 |
| 提高推理强度 | `Alt-.`、`Shift-Up` | 2099-2102 |
| 编辑排队消息 | `Shift-Left`、`Alt-Up` | 2105 |
| 回退提示栈 | `Shift-Right`、`Alt-Down` | 2106 |
| 跳过提问 | `Ctrl-]` | 2107 |

**输入框（`ComposerKeymap`）**

| 动作 | 默认键 | 行号 |
| --- | --- | --- |
| 提交 | `Enter` | 2110 |
| 排队（不打断当前轮） | `Tab` | 2111 |
| 显示快捷键面板 | `?`、`Shift-?` | 2112-2115 |
| 历史搜索上一条 | `Ctrl-R` | 2116 |
| 历史搜索下一条 | `Ctrl-S` | 2117 |
| 撤销 | `Ctrl-Z`（macOS 也支持 `Cmd-Z`）、`F7` | 2040-2044 |
| 重做 | 撤销键加 `Shift` | 2045-2051 |

**编辑器（`EditorKeymap`，`src/keymap.rs:2121-2192`）**

| 动作 | 默认键 |
| --- | --- |
| 插入换行 | `Ctrl-J`、`Ctrl-M`、`Enter`、`Shift-Enter`、`Alt-Enter` |
| 左/右移 | 方向键，`Ctrl-B` / `Ctrl-F` |
| 上/下移 | 方向键，`Ctrl-P` / `Ctrl-N` |
| 按词左/右移 | `Alt-B` / `Alt-F`，`Alt-Left` / `Alt-Right`，`Ctrl-Left` / `Ctrl-Right` |
| 行首 / 行尾 | `Home` / `End`，`Ctrl-A` / `Ctrl-E`，`Cmd-Left` / `Cmd-Right` |
| 退格 / 删除 | `Backspace` / `Delete`，`Shift-*`，`Ctrl-H` / `Ctrl-D` |
| 删前一个词 | `Alt-Backspace`、`Ctrl-Backspace`、`Ctrl-W`、`Ctrl-Alt-H` |
| 删后一个词 | `Alt-Delete`、`Ctrl-Delete`、`Alt-D` |
| 删到行首 | `Ctrl-U`、`Cmd-Backspace` |
| 删到行尾 | `Ctrl-K` |
| 粘贴 kill buffer | `Ctrl-Y` |

注意 `Enter` 同时出现在"提交"与"插入换行"里。优先级由 `Composer` 上下文先于 `Editor` 决定。
带修饰键的 `Enter` 才是换行，这让"回车发送"与"多行输入"共存。

**分页器与列表（`Pager` / `List`）**

`PageUp` / `PageDown` / `Home` / `End` / `Up` / `Down` / `Left` / `Right` / `Tab` / `BackTab` /
`Enter` / `Esc` / `q`。具体绑定在 `src/keymap/navigation.rs` 与各列表视图里。

**实际使用的 `KeyCode` 变体（按出现频次）**

`grep -rhno "KeyCode::[A-Za-z]*" src/ | sort | uniq -c | sort -rn` 的结果（已排除测试）：

```text
   2808 Char        1285 Enter       809 Esc         341 Down
    305 Tab          291 Up          279 F           199 Right
    199 Left         129 Backspace    87 Home         86 End
     74 PageDown      66 BackTab      57 PageUp       42 Delete
     20 Insert        12 Null          9 Modifier
```

`Char` 占绝大多数，说明大部分行为是字符级的（Vim 模式、`?`、`q` 等）。
`F(n)` 用作"不与终端冲突"的功能键（F2/F3/F4/F7/F8/F9）。

**按键提示是渲染出来的，不是拼字符串。** `key_hint::ctrl(KeyCode::Char('c'))` 生成带样式的
`Span`，并且知道平台差异（macOS 显示 `⌃C` 还是 `Ctrl+C`）。
`src/bottom_pane/footer.rs:925-928` 直接把它拼进句子。

### 8.2 可直接照抄的部分

1. 按键表集中在一处数据结构，渲染时只查表。不要散落 `match key.code`。
2. `Enter` 提交、`Shift-Enter` / `Alt-Enter` 换行。这是最不容易出错的组合。
3. `Tab` 用于"排队"而非补全。补全用 `Tab` 会与列表导航冲突。
4. 中断用 `Esc`，退出用 `Ctrl-C`。分开两个键，误触代价低。
5. 编辑键用 readline 惯例：`Ctrl-A/E/B/F/P/N/K/U/W/Y`。终端用户肌肉记忆直接可用。
6. `?` 打开快捷键面板。不需要记全部键。
7. 平台差异交给 `key_hint` 一层处理，渲染时不用到处写 `cfg`。
8. 多字符组合键（chord，如 `Ctrl-X Ctrl-T`）由解析器支持，默认绑定里可以先不用。

### 8.3 需要改造的部分

1. the-iris 现在只有一个 `Event::Key` 分支，`Esc` 退出（`src/bin/iris.rs:452-465`）。
   先定最小键集：提交、换行、中断、退出、历史搜索、上翻。
2. 需要区分"按下"与"释放"。crossterm 在 Windows 上会同时发 Press 与 Release。
   codex 用 `key_event.kind == KeyEventKind::Press` 过滤（`src/app/input.rs:625`）。
   不加这个过滤，Windows 上每个键会被处理两次。
3. 需要键盘增强（kitty keyboard protocol）才能拿到 `Shift-Enter` 与 `Ctrl-Enter` 的区分。
   codex 用 `keyboard_modes::enable_keyboard_enhancement` 并容错（`src/tui.rs:270-278`）。
   不支持的终端要退回 `Ctrl-J` 换行。
4. Vim 模式不要一开始就做。它带来五种上下文与 30 多个动作，成本远大于收益。
5. 中文输入法下 `Enter` 与 `Esc` 的行为要测。IME 组合中的 `Esc` 通常应先取消组合。

---

## 9. 移植清单

### 9.1 需要新增的依赖

版本取自 `codex-rs/Cargo.toml`（workspace）与 `codex-rs/tui/Cargo.toml`。
the-iris 已有 `ratatui = "0.30"` 与 `crossterm = "0.29"`，两者版本正好对齐，无需改动。

| crate | 版本 | 特性 | 用途 | 必要性 |
| --- | --- | --- | --- | --- |
| `pulldown-cmark` | `0.10`（codex 用的） | `default-features = false, features = ["html"]` | Markdown 解析 | 必须 |
| `syntect` | `5` | `default-features = false, features = ["parsing", "plist-load", "regex-onig"]` | 代码高亮 | 可选 |
| `two-face` | `0.5` | `default-features = false, features = ["syntect-onig"]` | 语法与主题包 | 跟 syntect 一起 |
| `unicode-width` | `0.2` | 默认 | 全角与 emoji 宽度 | 必须 |
| `unicode-segmentation` | `1.12.0` | 默认 | 光标按字形簇移动 | 建议 |
| `textwrap` | `0.16.2` | 默认 | 换行与缩进策略 | 建议 |
| `shlex` | `1.3.0` | 默认 | 拆分 shell 命令做动词识别 | 可选 |
| `itertools` | `0.14.0` | 默认 | 迭代器便利方法 | 可选 |
| `diffy` | `0.4.2` | 默认 | 补丁与 diff 渲染 | 只在做补丁单元时 |

说明几条：

1. `ratatui` 在 codex 里启用的特性是 `["scrolling-regions", "unstable-backend-writer",
   "unstable-rendered-line-info", "unstable-widget-ref"]`（`codex-rs/tui/Cargo.toml:105-110`）。
   `unstable-backend-writer` 是必须的，历史插入要直接写 backend。
   但 codex 用自研 `custom_terminal::Terminal` 代替了 `ratatui::Terminal`，
   所以这些特性并非全部必需。第一版可以只加 `unstable-backend-writer`。
2. codex 的 `crossterm` 是 fork（`[patch.crates-io]` 指向 `openai-oss-forks/crossterm`，
   rev `dba8a0c`，见 `codex-rs/Cargo.toml:709`），为 Windows 控制台与键盘增强打了补丁。
   the-iris 用官方 0.29。**不要移植这个 patch**，代价大于收益。
3. `pulldown-cmark` 0.10 偏旧。若选择较新的 0.12 及以上，需要核对 `TagEnd` 变体名
   与 `Options` 常量名。codex 用到的只有 `ENABLE_TABLES`、`ENABLE_STRIKETHROUGH`、
   `ENABLE_TASKLISTS`、`Tag::CodeBlock`、`TagEnd::CodeBlock`、`Tag::Table`，差异面很小。
4. `syntect` 的 `regex-onig` 会引入 C 依赖（oniguruma）。若 the-iris 要保持纯 Rust 构建，
   改用 `regex-fancy` 并核对 `two-face` 是否有对应特性。这一点**未验证**，需实测。

### 9.2 模块划分建议

参照 codex 的切分，但按 the-iris 的规模压缩。建议在 `src/tui/` 下新增：

```text
src/tui/
  mod.rs            视口与帧循环入口。对应 codex 的 tui.rs，但要小得多。
  terminal.rs       自研 Terminal：viewport_area、last_known_screen_size、
                    last_known_cursor_pos，以及双缓冲差分绘制。
                    codex 的 custom_terminal.rs 有 1724 行，第一版 300 行内够用。
  insert_history.rs 历史行写入。滚动区、换行、光标保存恢复、BufWriter 合并。
                    这一块几乎可以照抄，是收益最高的部分。
  scrollback.rs     策略选择：Standard / FullScreen / ScrollRegionUp，以及 grow_viewport。
  frame.rs          FrameRequester 加 FrameRateLimiter。约 120 行。
  width.rs          unicode-width 封装：物理行数、截断、按列填充。
  wrapping.rs       自适应换行：URL 不切断、CJK 不切断、缩进策略。
```

渲染层：

```text
src/tui/render/
  mod.rs            渲染入口：cells 到 lines。
  markdown.rs       pulldown-cmark 事件到 ratatui Line 的转换，加样式表。
  highlight.rs      syntect 加 two-face，OnceLock 单例，主题切换。
  table.rs          表格两趟渲染（先算列宽）。
  line_utils.rs     前缀、缩进、拼接工具。
```

内容层：

```text
src/tui/cell/
  mod.rs            HistoryCell 特征：display_lines(width)、desired_height(width)、
                    scrollback_lines(width)、is_stream_continuation()。
  message.rs        用户消息（`› ` 前缀）与助手消息（`• ` 前缀）。
  exec.rs           工具调用：标题行 + `  │ ` 续行 + `  └ ` 输出。
  reasoning.rs      推理折叠块。
  separator.rs      空行与分隔线。
```

流式层：

```text
src/tui/streaming/
  mod.rs            StreamState：稳定队列加尾部。
  collector.rs      换行门控的源码累积器。
  chunking.rs       两档节奏与迟滞参数。
  commit.rs         每个 tick 的排空逻辑。
```

输入层：

```text
src/tui/input/
  mod.rs            TextArea：text、cursor_pos、按 char 边界的编辑操作。
  editor.rs         readline 风格动作表。
  paste.rs          大粘贴占位符与 bracketed paste。
  keymap.rs         动作枚举、默认绑定表、上下文分发。
```

状态层：

```text
src/tui/status/
  mod.rs            状态行：动词、计时、中断提示。
  motion.rs         spinner 帧集与扫光，含减少动效回退。
  palette.rs        强调色、语义色、色彩能力降级、OSC 10/11 查询。
```

### 9.3 建议的落地顺序

1. **先做 terminal.rs 加 insert_history.rs。** 没有这两块，其他都没法验证。
   验收标准：向一个内联视口连续插入 1000 行，`Ctrl-?`（终端快捷键）能翻到全部内容，
   且输入框不被卷走。
2. **再做输入层最小集。** 单行加光标，`Enter` 提交，`Esc` 中断，`Ctrl-C` 退出。
   验收标准：中文输入法下光标位置正确，全角字符不与光标错位。
3. **然后是 streaming 加 markdown。** 先纯文本流，再上 Markdown。
   验收标准：200 行流式输出不掉行、不闪、不重画历史；末行随 token 更新。
4. **最后是 cell 与 status。** 工具调用层级、spinner、配色统一。
   验收标准：失败命令能一眼看出（红点加 `(exit N)`），长输出有截断提示。

### 9.4 两个主要移植坑（摘要）

**坑一：内联视口与备用屏是互斥的架构选择，不能渐进替换。**
the-iris 现在是 `ratatui::init()` 加固定 `Layout`。要拿到终端 scrollback 的好处，
必须放弃备用屏、放弃 `.scroll()`、放弃固定高度布局。
这不是"加一个功能"，而是重写渲染主循环。中途状态（一半内联一半备用屏）会同时失去
两边的优点：既没有原生回滚，也无法整屏重画。

**坑二：历史插入与流式尾部必须严格分离，否则会重复写行。**
codex 的 `StreamState` 有不变式 `emitted_stable_len <= enqueued_stable_len <= render.lines.len()`
（`src/streaming/controller.rs:38-40`）。一旦把"已写进历史"的行又留在尾部行里，
用户会看到重复内容。一旦把还在变化的行写进历史，用户会看到同一行出现多次。
第一版就必须把"稳定行集合 / 尾部行"做成两个显式字段，并在每次 tick 后断言单调性。

---

## 10. 未找到与受限说明

1. `Viewport::Inline` / `Viewport::InBand` 枚举**未找到**。本版本已重构为
   `InsertHistoryMode` 加 `ScrollbackStrategy`。
2. `with_options` 在 `custom_terminal.rs:206` 存在，但语义与旧版不同：
   旧版是"ratatui 内联视口的构造参数"，现在是"探测屏幕尺寸与光标位置后构造 Terminal"。
3. 退出前把光标移到视口下方的处理**未找到**。
4. codex 的 `crossterm` fork 具体改了什么**未查**（fork 仓库不在本仓库内）。
   `[patch.crates-io]` 的注释只提到 ratatui 与 sqlx 的调试用途，没解释 crossterm 的补丁范围。
5. `syntect` 的 `regex-fancy` 与 `two-face` 的特性对应关系**未验证**。
6. 本调研只读 `codex-rs/tui/src/`，未读 `codex-rs/core/` 与 `app-server` 的事件定义。
   文中"delta 从哪来"的说法止于 `ServerNotification::AgentMessageDelta` 一层。
7. **未覆盖**：备用屏覆盖层（`pager_overlay`、`transcript_view`、owned screen）的完整生命周期。
   只读到 `enter_alt_screen` / `leave_alt_screen_for_handoff` 两处入口，没有读全部分支。
8. **未覆盖**：行内位图（Sixel / Kitty 图形协议）、`transcript_image`、`pets`。
   这部分与 the-iris 当前需求无关，跳过。
9. **未覆盖**：`app_server_session.rs`（246 KB）与 `chatwidget.rs`（94 KB）的整体结构。
   文中涉及的片段只用于说明"历史行何时产生"，没有梳理其状态机。
10. **未覆盖**：`ui_tree`、`reactive`、`snapshots` 三个目录的用途。
    未读，无法给出判断。

### 10.1 调研边界

本次调研的时间与工具预算用在"渲染管线"上：视口、历史插入、流式、Markdown、工具调用、动画、配色、按键。
协议层、图像层、覆盖层、守护进程层只做了必要的接触，不作结论。
需要这些部分时，应另开一次调研，单独读对应目录。
