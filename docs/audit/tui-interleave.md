# 文本输出与工具调用的顺序审计

> 历史审计（2026-12-15，基线 `421c849`，对象是当时的 `src/tui/mod.rs` 与 `src/infer.rs`）。之后 TUI 与推理代码已重构到 `crates/irish` 与 `crates/core`/`crates/infer`，文中行号与结论不再对应当前代码。

- 审计对象：`/var/home/ruofeng/Coding/the-iris`，`src/tui/mod.rs`（1018 行）与 `src/infer.rs`（926 行）。
- 审计时间：2026-12-15 10:20 CST。HEAD 为 `421c849`。工作树有未提交改动，只有 `src/tui/mod.rs`（把 `draw` 的闭包体抽成 `render_frame`，加测试），本文行号按磁盘版本。
- 上游依据：`rig-core 0.46.0`，源码在 `~/.cargo/registry/src/rsproxy.cn-e3de039b2554c837/rig-core-0.46.0/`。
- 只读审计。未改源码，未跑 cargo，未改 git 状态。

## 一、结论摘要

### 确认正确的点

1. **步与步之间不会串位**。`chunks` 只在一轮开始（`src/tui/mod.rs:356`）、重试（`:415`）与中止（`:431`）时清空，步界不清空。整轮输出只在跑完后 `take_block` 一次（`:394`）。所以第二步的文本一定排在第一步的工具调用块之后。
2. **同一步多个调用的结果下标一致**。`src/infer.rs:341-345` 对每个 call 都产一条 `ToolResult`，工具不存在（`:380`）与参数非法（`:375`）也产结果。调用数与结果数相等。
3. **「先调 A、再调 B」的顺序正确**。`run.steps` 按步追加，`steps[*].tools` 按调用顺序，`tool_texts` 展平（`src/tui/mod.rs:735-748`）。块的顺序也来自同一批事件。两份顺序同源。
4. **重试不产生重复行**。失败那轮从未 `insert` 进历史，只清尾部预览（`src/tui/mod.rs:414-417`）。历史里只多一条「重试 n/m」。
5. **Ctrl-C 不会把半截回答当完整回答插入**。中止走 `JoinError` 分支（`src/tui/mod.rs:428`），那里只清块、不 `take_block`。代价见 P1。
6. **正常情况下参数预览到定稿的切换是连贯的**。同一个 `Chunk::Call` 先显示 `app.arguments`，`End` 后显示定稿（`:601-605`）。差异只在异常参数上，见 P5。

### 确实存在的问题

编号与第三节的各条对应。末尾的修复清单按风险排序，与本表的编号顺序不同。

1. **P1 中止后上下文丢失，会话变成哑的**。`context.take()` 之后只在两个 `Ok` 分支放回（`src/tui/mod.rs:355`、`:389`、`:399`），`Err` 分支不放回（`:428-438`）。之后所有输入被静默丢弃。
2. **P2 收尾竞态会丢最后一段输出**。通道只在循环开头排空（`:341-345`），`is_finished` 判定在 `:380`。任务结束前最后几项若落进这段窗口，就永久丢失。概率低。
3. **P3 `run.end` 完全不看**。`End::Failed`（截断、内容过滤、取消）与 `End::UnresolvedToolCalls` 都被渲染成正常回答（`:385-396`）。
4. **P4 忙时打字回车，输入被吞**。`queued.take()` 在条件判定之前执行（`:348`）。
5. **P5 参数定稿与流式预览不一致**。定稿用 `arguments_value().to_string()`（`:161`），非法参数变成 `{}`。
6. **P6 结果归属只靠位置**。`End` 盲改 `chunks.last_mut()`（`:162-167`），`app.arguments` 是单一缓冲（`:156`）。并行参数流与「调用后又出文本」时归属会错。
7. **P7 工具结果的两种内容形态被丢掉**。`tool_texts` 只取 `as_text()`（`:743`），`Json` 与 `Image` 结果在界面上完全不可见。
8. **P8 工具执行期间没有独立状态**。spinner 条件是 `app.busy && index == last`（`:607-608`）。长文本把提示符行挤出可视区时，界面上没有任何活动指示。

## 二、逐题回答

### 1. 多步推理时，第二步的文本会不会排到第一步的工具调用前面

不会。

- `chunks` 是「按到达顺序」追加的向量（`src/tui/mod.rs:139-155`）。文本追加到末尾的 `Chunk::Text`，否则新起一块。
- 步与步之间没有清空点。清空只发生在 `:356`（新提问）、`:415`（重试）、`:431`（中止）。
- 一轮只渲染一次，位置在 `:393-395`。

一个附带事实：两个 `Chunk::Text` 只有在中间没有 `Chunk::Call` 时才会合并（`:139-142`）。由于 `run_streaming` 只要有工具调用就会继续下一步，实际不会出现「两个步的文本粘成一块」。这一点只是碰巧成立，代码里没有守护。

会错的场合：没有。除非 P2 的竞态丢了尾帧。

### 2. 同一步多调用时，`results` 的下标与 `Chunk::Call` 的顺序是否严格一致

一致，但只是靠位置对齐，没有 id 校验。

- 调用侧：`src/infer.rs:341-345` 逐个 `call.answer(&outcome)`，顺序就是 `tool_calls(reply)` 的顺序。
- 界面侧：`Chunk::Call` 在 `StreamEvent::Start{kind: ToolCall}` 时追加（`src/tui/mod.rs:143-153`）。rig 的事件顺序是同一份 `choice` 顺序。
- 所以「工具不存在」「参数非法」都不会少一项。它们走 `run_tool` 的早退，仍返回 `DispatchResult::failed`（`src/infer.rs:375-384`）。

为什么「Start 缺 `name` 就不追加块」不会造成缺项：上游只在工具名解析成功后才发 `Start{ToolCall, name: Some}`（`rig-core/.../operation/completion.rs:472-500`）。名字无效的调用在关闭时被丢弃（同文件 `:792-799` 返回 `Ok(None)`），既不进 `reply`，也不执行。两边的过滤规则一致。

会错的场合：

- **P6**：`End` 写的是 `chunks.last_mut()`。若某个调用关闭前又来了文本增量，`last` 是 `Text` 块，这个调用的参数永远空着。若两个调用的参数交错，写的是后一块。
- 一旦将来上游多产一条没有 `Start` 的调用，`results` 会多一项，`take_block` 的 `result` 计数就从那一点起整段错位。当前不会，但没有断言拦住（`:193` 越界只返回空串，不报错）。

### 3. 「A 调完再调 B」两轮 `results` 的合并顺序

正确。

`tool_texts` 是 `run.steps.iter().flat_map(|step| step.tools.iter())`（`src/tui/mod.rs:736-738`）。`Step` 按发生顺序入 `run.steps`（`src/infer.rs:349-353`）。`take_block` 的 `result` 计数从 0 起，按块顺序递增（`:182-194`）。三处顺序同源，与 `chunks` 里 Call 的先后一致。

会错的场合：没有。同上，`End::UnresolvedToolCalls` 与 `End::Failed` 会让某个 Call 块没有结果，但那种情况下该 Call 一定在最后，前面的下标不受影响。

### 4. 重试路径清空 `chunks` 后，已显示的行会不会重复或丢失

不会重复，会丢内容，而且没有任何交代。

- 重试前没有 `insert`。整轮输出只在 `:394` 落进历史。尾部视口里的内容不是历史行，清掉就没了（`:415`）。
- 历史里只多一条「重试 1/3，5 秒后」（`:403-413`）。用户看到的是：一部分流式文本消失，一行灰字，然后重新开始。

会错的场合：用户以为模型重来了，其实上一轮的部分输出没有被记录。诊断价值丢失。若失败发生在多步推理的第二步，第一步已执行的工具结果文本也一起消失（它们同样只存在 `Run` 的返回值里，`results_text` 在失败分支被 `std::mem::take`）。

### 5. Ctrl-C 中断时，部分回答会不会被当作完整回答插入

不会。但中断路径有两个更严重的问题。

- 中止走 `finished.task.await` 的 `Err(JoinError)` 分支（`src/tui/mod.rs:428`）。该分支清块、清参数、`busy = false`，不调 `take_block`。所以历史里没有半截回答。
- 已在视口里流出来的文本被清掉。若 `aborted` 为真，连错误行都不写（`:433-435`）。用户看到的是文字凭空消失。

**P1（高）**：`Err` 分支不把 `context` 放回。`context` 在 `:355` 被 `take()` 成 `None`，只在 `:389` 与 `:399` 放回。中止之后 `context` 永远是 `None`，`:355` 的 `if let Some(mut current)` 不再成立。此后每次回车都走「取走 prompt，条件不成立，丢弃」的路径。会话不死不活，界面上也没有任何说明。

同一族问题还有 `End::Failed`（P3）：模型被截断时返回的是 `Ok(Run)`，`chunks` 里的半截文本会被 `take_block` 当完整回答插入。

### 6. 流式期间 `app.arguments` 与 `Chunk::Call.arguments` 的切换

正常情况下连贯，两处会不一致。

- 预览：`index == last && !app.arguments.is_empty()` 时用 `app.arguments`（`src/tui/mod.rs:601-603`）。
- 定稿：`End` 时写 `call.function.arguments_value().to_string()`（`:161`），同时清 `app.arguments`（`:168`）。下一帧起显示定稿。所以切换点本身没错，错的是两份文本不相同。
- **P5**：`arguments_value()` 是 `serde_json::Value::Object(...)`（`rig-core/.../completion/message.rs:698-700`）。`.to_string()` 输出紧凑 JSON。流里看到的是原样分片（可能带空格与换行）。参数非法时，上游把原文放在 `invalid_arguments`，`arguments` 退回空对象（同文件 `:674-695`），于是定稿显示 `{}`，流里看到的真实参数消失。上游为此提供了 `raw_arguments()`（同文件 `:710-714`）。
- **P6**：`app.arguments` 是不分调用的单一缓冲，`Arguments` 事件里的 `part` 被忽略（`:156`）。两个调用的参数交错到达时，预览是两个调用的 JSON 拼接。

### 7. 工具执行期间是否有明确的「正在执行」指示

没有独立指示。只有 spinner，而且有条件。

现有条件三处：

- `marker()`：`app.busy` 时在助手提示符后加一帧（`:260-263`）。提示符挂在每个 `Chunk::Text` 的第一行（`:268-277`）。
- `render_frame`：`app.busy && index == last` 时在调用头前加一帧（`:607-608`）。
- `tail.is_empty()` 且 `app.busy` 时补一个空提示符（`:614-616`）。

不显示的场合：

- **长文本**。`tail` 超出可视高度时从头裁掉（`:617-619`）。文本块第一行的提示符连同 spinner 一起滚出视口。此时若最后一块是文本，整屏没有任何动画。
- **非末尾的调用**。同一步有多个调用时，只有最后一个块有 spinner（`:607`）。先执行的调用没有。
- **P8**：工具执行与「还在收参数」共用同一个 spinner。`src/infer.rs:269-272` 明确写了流里没有工具开始与结束的标记。界面无法区分「模型在想」「参数在流」「工具在跑」这三种状态。
- **P7（可见性）**：工具结果文本在整轮结束前不进界面。第一步调用 `shell` 拿到结果后，模型开始第二步，界面上那个调用头仍然光秃秃。用户要看结果必须等整轮跑完。

## 三、问题详述

### P1 中止后上下文丢失，会话静默失效

现象：按 Ctrl-C 中断一次生成后，再输入任何问题并按回车，什么都不发生。没有回答，没有错误，光标照常。

根因（`src/tui/mod.rs:355`、`:428-438`）：

```rust
if let Some(mut current) = context.take() {
    ...
    pending = Some(run_task(make(current)));
}
...
Err(error) => {
    attempt = 0;
    app.busy = false;
    app.chunks.clear();
    app.arguments.clear();
    if !aborted { insert(&mut terminal, vec![error_line(&error.to_string())])?; }
    aborted = false;
    app.dirty = true;
}
```

`run_task` 把 `Context` 移进任务，只有任务正常返回才通过 `Finished` 带回（`:389`、`:399`）。`abort()` 之后任务被丢弃，`Inference` 与它持有的 `Context` 一起消失。`Err` 分支没有、也拿不回上下文。

复现条件：任一次生成途中按 Ctrl-C，然后输入任意问题。

最小修复：不要在任务里独占上下文。两种改法取一。

- 甲：`run_task` 的返回改为带回 `Option<Context>`，`Err` 分支若带回则 `context = Some(...)`。但 `abort` 会丢掉任务内的值，拿不到。
- 乙（推荐）：中止时用 `Err` 分支里的兜底副本重建。最简单可行的是在起任务前克隆一份上下文句柄。若 `Context` 不宜克隆，则把「中止」改为协作式取消：任务收到取消信号后正常返回 `Ok((context, Err(...)))`，让 `Ok(Err)` 分支（`:398`）把上下文放回。后者不改数据所有权，改动集中在一个 `AbortHandle` 与 `run_streaming` 的取消检查。

无论哪种，`Err` 分支至少要写一行可见的错误，例如「已中断，本轮未保存」。

### P2 完成前不再排空通道，最后的事件被丢

现象：偶发。插入历史的回答比屏幕上刚看到的少最后几个字，或最后一个工具调用块整个不见。

根因（`src/tui/mod.rs:341-345` 与 `:380-395`）：

```rust
if let Some(current) = &mut pending {
    while let Ok(item) = current.events.try_recv() {
        app.apply(item);
    }
}
...
if let Some(current) = &mut pending
    && current.task.is_finished()
{
    let finished = pending.take().expect("刚判断过");
    match finished.task.await {
        Ok((returned, Ok(run))) => {
```

排空在 `:341`，判定在 `:380`。两次之间任务可能又发了若干项并结束。这些项留在通道里，随后随 `finished` 一起被丢弃。`mpsc` 无界通道在发送端丢弃后仍保留未取走的消息，所以 `task.await` 返回后一定还能取到。这里没有取。

复现条件：窄。每个循环里排空在 `:341`，判定在 `:380`，两者之间没有 await。只有「最后一次发送加发送端丢弃」恰好落进这同一段微秒窗口时才丢。
概率低，后果不可恢复：那几个事件随 `finished` 一起被丢弃，历史里永久缺少它们。
若发送发生在本次排空之后、任务尚未结束，下一次循环的排空会收到，不丢。

最小修复（`:383` 处）：

```rust
let Pending { task, mut events } = finished;
let outcome = task.await;
while let Ok(item) = events.try_recv() {
    app.apply(item);
}
match outcome { ... }
```

`task.await` 之后排空是安全的：发送端已经在任务内丢弃，不会再有新消息。

### P3 `run.end` 没有任何用处，失败的回答冒充完整回答

现象：模型因长度上限被截断（`StopReason::Length`）、被内容策略拦截、或调用被取消时，界面上得到一段看起来正常的回答，末尾没有任何提示。模型要求调工具但没注册工具时，也只看到孤零零的调用头。

根因（`src/tui/mod.rs:385-396`）：成功分支只取 `run.usage.input_tokens` 与 `tool_texts(&run)`，从不读 `run.end`。`src/infer.rs:321-339` 定义了 `End::Failed` 与 `End::UnresolvedToolCalls`，界面一处都没用。

复现条件：把 `max_tokens` 设得很小，或换一个会触发内容过滤的提示词。模型回一半就停，界面照样插入。

最小修复：成功分支在插入正文后，按 `run.end` 追加一行灰字。`End::Answer` 不写，其余写一句话。`End::Failed(stop)` 可写「这一轮没有正常结束：{stop:?}」。这是纯增量改动，不动顺序。

### P4 忙时回车，输入被静默吞掉

现象：生成过程中输入下一句并按回车，那句话消失。输入行被清空，没有任何回显。

根因（`src/tui/mod.rs:348-351`）：

```rust
if let Some(prompt) = queued.take()
    && pending.is_none()
    && retry_at.is_none()
{
```

let 链的求值顺序是先 `queued.take()`，再判后两个条件。条件不成立时 `prompt` 被丢弃，值回不到 `queued`。

复现条件：生成中（`pending.is_some()`）或重试等待中（`retry_at.is_some()`）按回车。P1 之后每次回车都会命中这一条，所以两个缺陷会叠加成「彻底没反应」。

最小修复：先判条件再取值。

```rust
if pending.is_none()
    && retry_at.is_none()
    && let Some(prompt) = queued.take()
{
```

若想保留「忙时不接受新输入」，就在 `KeyCode::Enter` 分支里直接拒绝并给出提示，不要在 `queued` 上静默丢弃。

### P5 参数定稿用 `arguments_value()`，与流式预览不一致

现象：参数一长或含有特殊结构，历史里的调用头与流式时看到的不是同一段文字。参数不是合法 JSON 对象时，历史里显示 `{}`，真实参数再也看不到。

根因（`src/tui/mod.rs:161`）：

```rust
let arguments = call.function.arguments_value().to_string();
```

上游 `arguments_value()` 返回 `Value::Object(self.arguments.clone())`。非法参数时 `arguments` 是空 Map，原文留在 `invalid_arguments`（`rig-core/.../completion/message.rs:674-700`）。紧凑打印还会压掉空白，键序按 `serde_json::Map` 的实现走（默认排序，若依赖未开 `preserve_order`）。

复现条件：让模型传一个不合法参数，例如 `{"path": }`，或传一个多键对象且书写顺序与字母序不同。

最小修复：改用上游现成的 `raw_arguments()`。

```rust
let arguments = call.function.raw_arguments();
```

它返回「模型原文，不是对象时就是原文」，正是预览需要的东西。

### P6 结果与参数的归属只靠位置，`End` 盲改最后一块

现象：两个调用的参数交错到达时，预览是两个 JSON 的拼接，先关闭的那个调用在历史里参数为空。某一步在调用之后又输出文本时，该调用的参数丢失或写到别的块上。

根因（`src/tui/mod.rs:156`、`:162-167`）：

```rust
StreamEvent::Arguments { json, .. } => self.arguments.push_str(&json),
...
if let Some(Chunk::Call { arguments: stored, .. }) = self.chunks.last_mut()
{
    *stored = arguments;
}
```

`Arguments` 事件带 `part`，这里不用。`End` 事件带 `part` 与 `call.id`，这里也不用。`Chunk::Call` 没有 id 字段，`take_block` 也只能按下标配结果。

复现条件：「同一 `choice` 里多个调用交错参数」是否真实发生取决于网关。OpenAI 兼容端点通常逐个调用串行发送，未验证本机端点会交错。第二条（调用后又出文本）在串行网关下同样少见。

最小修复：给 `Chunk::Call` 加一个 `id: Option<CallId>`。`Start` 时为 `None`，`End` 时从 `call.id` 填上，并按 `part` 找到对应块（`End` 事件已带 `part`）。`take_block` 改为按 `ToolResult.call` 配对，取不到 id 时退回下标。`tool_texts` 相应返回 `Vec<(CallId, String)>`。这是纯增量，不改渲染。

### P7 工具结果的内容形态被过滤掉

现象：调用了返回结构化 JSON 或图片的工具后，历史里只有调用头，下面没有结果节点。看起来像「工具没有输出」。

根因（`src/tui/mod.rs:739-746`）：

```rust
.map(|result| {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text())
        .collect::<Vec<_>>()
        .join("\n")
})
```

`ToolResultContent` 有 `Text`、`Json`、`Image` 三种（`rig-core/.../completion/message.rs:418-431`）。这里只留 `Text`。`Json` 直接消失。若工具是 MCP 且声明了 `output_schema`，`rig-rmcp` 返回的就是 `ToolOutput::json`（`rig-rmcp-0.46.0/src/native.rs:509-516`）。

复现条件：接入一个带 `output_schema` 的 MCP 工具，让它返回结构化结果。

最小修复：在 `map` 内按内容类型分别取文本。

```rust
.map(|result| {
    result.content.iter().map(|block| match block {
        ToolResultContent::Text(text) => text.text.clone(),
        ToolResultContent::Json { value } => value.to_string(),
        ToolResultContent::Image(_) => "[图片结果]".to_string(),
    }).collect::<Vec<_>>().join("\n")
})
```

同时把 `is_error` 一并带出来，错误结果在调用头上标一个记号。当前 `is_error` 也被丢掉，失败与成功在界面上没有区别。

### P8 工具执行期间没有独立状态，spinner 可能整体不可见

现象：工具跑十几秒，界面静止。长回答流式输出时，整屏也看不到任何动画。用户无法判断是卡住还是在跑。

根因（`src/tui/mod.rs:601-619`）：

```rust
let pending = if index == last && !app.arguments.is_empty() {
    app.arguments.as_str()
} else {
    arguments.as_str()
};
let spinner = (app.busy && index == last).then(|| SPINNER[app.tick % SPINNER.len()]);
```

```rust
if tail.len() > visible {
    tail.drain(..tail.len() - visible);
}
```

三条限制：只有最后一块有 spinner；spinner 挂在块的第一个提示符行上，那行会随长文本被裁出视口；工具执行与收参数共用同一种动画。

复现条件：让工具跑 10 秒以上，或让回答的长度超过视口高度。

最小修复（两小步，都不动布局）：

- 把 spinner 从「最后一块」放宽到「最后一个调用块」。即找 `chunks` 中最后一个 `Chunk::Call` 的下标，`busy` 时给它加帧。这样调用之后又来文本也不会失去指示。
- 在视图底部固定一行状态（`prompt_area` 上方加一行 `Constraint::Length(1)`），写 `busy` 时的阶段文字。阶段可由既有信息推出：最后一块是 `Text` 且 `busy` 为「模型输出中」，最后一块是 `Call` 且 `busy` 为「工具执行或等待」。精确区分需要工具开始标记，`src/infer.rs:269-272` 已说明事件里没有，因此这两态合并显示即可。

## 四、按风险排序的修复清单

排序依据是「发生概率 × 后果」。编号仍按第三节，不重新编号。

1. **P1 恢复上下文，并让中止可见**。`src/tui/mod.rs:428-438`。每次 Ctrl-C 必现，后果是会话永久失效且无提示。首选协作式取消：任务正常返回上下文与中断原因，由 `Ok(Err)` 分支放回。次选是至少在 `Err` 分支写一行「已中断，本轮未保存」，让失效可见。
2. **P4 调整 `queued` 的取出顺序**。`src/tui/mod.rs:348-351`。每次在忙时打字回车必现。先判 `pending` 与 `retry_at`，再 `take`。它与 P1 叠加后，中断过的会话表现为「彻底没反应」。
3. **P7 结果内容保真**。`src/tui/mod.rs:735-748`。接一个带 `output_schema` 的 MCP 工具就必现，结果完全不可见。`Json` 与 `Image` 不再被过滤，`is_error` 在调用头上标出。
4. **P3 显示结束原因**。`src/tui/mod.rs:385-396`。截断或内容过滤时必现，半截回答冒充完整回答。`End::Answer` 之外的结束方式各插一行灰字。
5. **P2 完成前再排空一次通道**。`src/tui/mod.rs:383-395`。概率低，后果是永久丢帧。`task.await` 之后 `while let Ok(item) = events.try_recv()` 再 `apply`，然后才 `take_block`。三行改动。

未进清单的次优先项：P5（改成 `raw_arguments()`，一行，必现）、P6（`Chunk::Call` 加 `call.id` 并按 `part` 定位，触发条件是网关交错送参数）、P8（状态行与放宽 spinner，纯显示）。P6 与 P5 建议和 P7 一起做，一次改完 `take_block` 的配对入口。

## 五、未验证与边界

- 「多个工具调用的参数事件是否交错」取决于具体网关，未验证。P6 的两条触发路径都属此类，代码位置确定，发生概率不确定。
- `serde_json::Map` 的键序行为取决于 `preserve_order` 特性是否被依赖树打开，未验证。即使不开，P5 的非法参数丢失问题也独立成立。
- 中止可能落在 `FileStore` 的写盘途中，是否会在对话文件里留下半行或重复行，未验证，不在本次范围。
- 本次未跑 cargo，未跑测试。结论全部来自源码阅读与上游 0.46.0 实现。
