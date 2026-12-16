# rig-core 0.46 流式补全 API 调研

> 历史调研：本书记录当时的调研结论；当前实现与决策以代码和 [`overview.md`](overview.md) 为准。

状态：已完成。日期：2026-02-13。作者：subpi 会话 subpi-mxn2eiiz-7。

源码：`/tmp/rig-core-0.46.0/`（crate 名 `rig-core`，版本 `0.46.0`，`Cargo.toml:15-20`，
`rust-version = "1.97.1"`，`edition = "2024"`）。

结论先行：0.46 的流式 API 与 0.45 及更早版本完全不同。任务书里假设的
`CompletionModel` 特征、`StreamedAssistantContent`、`RawStreamingChoice`、
`ToolCallDelta` 在本版本里**全部不存在**。0.46 用 `Model` 加 `Wire` 加 `Transport`
三层装配，流式入口是 `Model::stream` 与 `DynModel::stream`，
返回统一的 `Streamed<Op>` 流，事件是 `rig_core::streaming::StreamEvent`。

本项目的 `DynModel<Completion>` 可以流式调用，无需更换模型句柄类型。

---

## 1. API 事实

### 1.1 没有 `CompletionModel` 特征

命令与输出：

```
$ grep -rn "trait CompletionModel" /tmp/rig-core-0.46.0/src
（无输出）

$ grep -rn "StreamedAssistantContent" /tmp/rig-core-0.46.0/src
（无输出）

$ grep -rn "RawStreamingChoice" /tmp/rig-core-0.46.0/src
（无输出）

$ grep -rn "ToolCallDelta" /tmp/rig-core-0.46.0/src
（无输出）
```

替代物是 `wire::Operation` 特征（`src/wire.rs:176`）。`Completion` 实现它一次，
所有厂商的补全模型在它之下互换。

`src/wire.rs:176-192`：

```rust
pub trait Operation: Sized + 'static {
    /// The normalized request this operation accepts.
    type Request: WasmCompatSend + 'static;
    /// One decoded step of a reply.
    type Event: WasmCompatSend + 'static;
    /// What the provider sends when it ends the reply. A fold needs one to
    /// produce a response, so a reply that stopped early has none.
    type End: WasmCompatSend + 'static;
    /// The normalized response the events and the end fold into.
    type Response: WasmCompatSend + 'static;
    ...
    type Fold: Fold<Self> + WasmCompatSend + 'static;
    ...
    type Emit: Emit<Self>;
```

（两个 `...` 是我省略的注释行。全文在 176 至 210 行。）

`src/operation/completion.rs:37-45` 给出 `Completion` 的绑定：

```rust
pub struct Completion;

impl Operation for Completion {
    type Request = CompletionRequest;
    type Event = StreamEvent;
    type End = Finish;
    type Response = CompletionResponse;
    type Fold = ReplyFold;
    type Emit = Assembled;
```

### 1.2 `stream` 方法与返回类型

`DynModel` 上的签名，`src/driver/dyn_model.rs:179-182`：

```rust
    /// Open a streamed reply; [`Model::stream`] with the model erased.
    pub fn stream(&self, request: impl Into<Op::Request>) -> Result<Streamed<Op>, ProviderError> {
        self.opened(request.into(), Sending::default())
    }
```

展开后，本项目拿到的确切类型是：

```rust
DynModel<Completion>::stream(
    &self,
    request: impl Into<CompletionRequest>,
) -> Result<Streamed<Completion>, ProviderError>
```

`Streamed<Completion>` 有别名 `CompletionStream`（`src/streaming/mod.rs:103`）。

具体模型上的签名，`src/driver.rs:427-433`：

```rust
    /// Open a streamed reply. Encoding errors return here; every later
    /// failure arrives in-band, as the stream's last item. Nothing is sent
    /// until the stream is first polled.
    pub fn stream(&self, request: impl Into<Request<W>>) -> Result<Streamed<W::Op>, ProviderError> {
        self.open(request.into(), Mode::Streaming, Sending::default())
    }
```

要点三条：

1. 错误分两段。编码错误在 `stream()` 当场返回。传输错误与厂商错误随后作为流的最后一项出现。
2. 第一次 poll 之前不发请求。这与 `call` 的惰性一致（`src/driver/dyn_model.rs:169-177`）。
3. 流式与一次性走同一条驱动，只是 `Mode` 不同（`src/wire.rs:164-169`）。

### 1.3 `Streamed` 是 `futures::Stream`

`src/streaming/mod.rs:299-305`：

```rust
impl<Op: Operation> Stream for Streamed<Op> {
    type Item = Result<Item<Op::Event>, ProviderError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().poll_item(cx)
    }
}
```

元素类型对补全是 `Result<Item<StreamEvent>, ProviderError>`。

`Item` 有两个变体（`src/streaming/event.rs:153-160`）：

```rust
pub enum Item<E> {
    /// An event of the operation.
    Event(E),
    /// A payload the decoder does not model.
    Unknown(UnknownPayload),
}
```

`Item::Unknown` 一定会到达消费者。消费方必须显式忽略它，不能当成文本。

`Streamed` 的两个收尾方法：

- `pub async fn finish(self) -> Result<Op::Response, ProviderError>`（`src/streaming/mod.rs:161`）。
  读完剩余事件，再折成响应。与 `call` 返回同一个类型。
- `pub fn partial(&self) -> CompletionResponse`（`src/streaming/mod.rs:286`）。
  返回此刻已经到达的内容，流失败后仍可用，调用方停止读取后仍可用。

`Streamed` 是 `Send`，不是 `Sync`（`src/lib.rs:128-140` 的静态断言）。所以它能移进
`tokio::spawn`，不能多任务共享。

### 1.4 事件枚举 `StreamEvent`

`src/streaming/event.rs:79-124`，五个变体：

| 变体 | 携带数据 |
| --- | --- |
| `Start { part, kind, name }` | `Part` 位置、`PartKind` 种类、工具调用开时的工具名 `Option<ToolName>` |
| `Text { part, text }` | `Part` 位置、文本增量 `String` |
| `Reasoning { part, text }` | `Part` 位置、思考增量 `String` |
| `Arguments { part, json }` | `Part` 位置、原始参数 JSON 的**片段** `String` |
| `End { part, content }` | `Part` 位置、定稿内容 `AssistantContent` |

`PartKind` 五个值（`src/streaming/event.rs:63-74`）：`Text`、`Reasoning`、`ToolCall`、
`Image`、`Opaque`。

`Part` 是对响应 `choice` 的位置编号，不是顺序计数器（`src/streaming/event.rs:44-58`）。
位置按提供商条目开的先后编号，丢项会留空洞。

顺序约束：每个 part 先 `Start`，再若干增量，最后 `End`。检查器是
`StreamRecord::parse`（`src/streaming/event.rs:212`）。

`src/streaming/event.rs:83-93` 摘录：

```rust
    Start {
        /// The part.
        part: Part,
        /// What it holds.
        kind: PartKind,
        /// The tool a [`PartKind::ToolCall`] names as it opens; `None` for
        /// every other kind. The call's end states the name it settled on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<ToolName>,
    },
```

### 1.5 工具调用在流里的表示

参数是**分片累积**，不是一次给全。片段是原始 JSON 文本，直接拼接即完整参数 JSON。
`src/streaming/event.rs:108-116`：

```rust
    /// A tool call's arguments grew. The fragments of one call, joined,
    /// are the argument JSON the provider sent; read an incomplete prefix
    /// with [`parse_partial_arguments`](super::parse_partial_arguments).
    Arguments {
        /// The part.
        part: Part,
        /// The fragment of raw argument JSON.
        json: String,
    },
```

怎么判断结束：收到同一个 `part` 的 `StreamEvent::End`。此时 `content` 是
`AssistantContent::ToolCall(ToolCall)`，参数已经解析成对象。
`src/operation/completion.rs:789-811` 是折叠器的收尾逻辑：

```rust
            Body::Call {
                id,
                name,
                arguments,
            } => {
                let Ok(name) = ToolName::new(name) else {
                    tracing::warn!(...);
                    return Ok(None);
                };
                let function = arguments.function(name);
                let (id, item) = self.distinct_call_id(id, item);
                // A call that streamed no text (none arrived, or only a
                // placeholder `null`) states the arguments it ends with.
                if arguments.streamed == 0 {
                    let json = serde_json::Value::Object(function.arguments.clone()).to_string();
                    emit(items, StreamEvent::Arguments { part, json });
                }
                let call = ToolCall::new(id.clone(), function);
                let content = self.with_item(AssistantContent::ToolCall(call), item);
                emit(items, StreamEvent::End { part, content });
                return Ok(Some(id));
            }
```

由此得到四条可依赖的事实：

1. 一次调用必定以 `End` 收尾。没有流式参数的调用先补一条完整 `Arguments`，再发 `End`。
2. `End` 里的 `ToolCall.function.arguments` 已是 `serde_json::Map`。参数不是 JSON 对象时，
   原文进 `invalid_arguments`（`src/completion/message.rs:638-647`）。
3. 工具名在 `Start` 时给出，`End` 时也可以不同。以 `End` 为准。
4. 从没拿到工具名的调用在收尾时被丢弃，不发任何事件（`src/operation/completion.rs:794-799`）。

只想显示半截参数时用 `parse_partial_arguments`（`src/json_utils.rs:212`，
经 `src/streaming/mod.rs:28` 重导出为 `rig_core::streaming::parse_partial_arguments`）。

### 1.6 用量

用量不在任何 `StreamEvent` 里。它在 `Op::End`，即 `Finish`。
`src/operation/completion.rs:203-215`：

```rust
/// What the provider sends when it ends a completion reply.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Finish {
    /// Token usage the provider reported. ...
    pub usage: Usage,
    /// Why the model stopped, when the provider said.
    pub reason: Option<FinishReason>,
    pub response_id: Option<String>,
    pub model: Option<String>,
    pub error: Option<String>,
}
```

取用量的两条路：

1. `stream.finish().await` 拿 `CompletionResponse`，读 `response.usage`。
   `finish` 走 `Shared::conclude`（`src/wire.rs:385-393`），把 `Finish.usage` 折进响应。
   提供商没有发结束帧时返回 `ProviderError::Truncated`（`src/wire.rs:390`）。
2. 结束帧已到但还没调 `finish` 时，用 `stream.partial().usage`。
   `partial` 在 `src/streaming/mod.rs:286-296` 里优先返回已折好的响应，否则用已有的 `end` 现折。

流式路径下用量只到达一次，就在结束时。没有逐块的用量事件。
观察层另有一套 `AdapterUsage`（`src/driver/tests.rs:74`），那是遥测，不是业务 API。

`Usage` 的字段与口径在 `src/completion/request.rs:656-720`。计数是 `Option<u64>`。

### 1.7 `DynModel` 支持流式

支持。`src/driver/dyn_model.rs:180` 就是 `DynModel<Op>::stream`。
它内部调 `self.inner.open(request, Mode::Streaming, sending)`
（`src/driver/dyn_model.rs:194-200`），走的是与被擦除前完全相同的驱动。

`DynModel` 只擦除 `Wire` 与 `Transport`，不擦除 `Mode`。
`ErasedModel` 的 `open` 收 `mode: Mode`（`src/driver/dyn_model.rs:21-26`），
所以流式与一次性共用同一条代码路径。

### 1.8 取消语义

没有为 `Streamed` 写 `Drop`：

```
$ grep -rn "impl Drop for\|fn drop" /tmp/rig-core-0.46.0/src
...
src/observe/adapter.rs:528:impl Drop for AdapterAttempt {
```

`src/streaming/mod.rs:89-91` 的文档给出契约：

```rust
/// One reply as it arrives: its events, and the fold that has seen each of
/// them. ...
/// An error is the last item: the stream ends after it. Stop polling to
/// pause; drop the stream to cancel.
```

结论四条：

1. **停止 poll 等于暂停**。请求与连接都还活着，之后再 poll 会接着拿数据。
2. **丢弃流等于取消**。`Streamed` 丢弃时，内部读取流随之丢弃，底层响应体与连接一并释放。
   观察层会把这次尝试记为 `AdapterEnding::Dropped`（`src/observe/adapter.rs:528-532`，
   用例 `src/observe/adapter/tests.rs:349`）。
3. 取消后拿不到 `finish`。想要已到达的半截内容，必须在丢弃前调 `partial()`。
   此时 `CompletionResponse.aborted` 被置为一段说明（`src/operation/completion.rs:1086-1097`），
   `response.stop()` 返回 `StopReason::Aborted(String)`（`src/completion/request.rs:480-486`）。
4. 没有独立的取消令牌或 `abort` 方法。

```
$ grep -rn "cancel\|Cancel" /tmp/rig-core-0.46.0/src --include=*.rs
（命中的是实现侧的取消状态：ErrorKind::Cancelled、AdapterEnding::Dropped、
 StopReason::Aborted、serve 层的 dispatch 取消。没有公开的流取消 API。）
```

因此取消只有一种做法：丢弃流所在的 future，或丢弃流本身。

### 1.9 未找到的符号

任务书列出的符号，在本版本里全部缺失，已逐条 grep 确认：

| 符号 | 结果 |
| --- | --- |
| `trait CompletionModel` | 未找到 |
| `StreamedAssistantContent` | 未找到 |
| `RawStreamingChoice` | 未找到 |
| `ToolCallDelta` | 未找到 |
| `StreamingCompletionResponse` | 未找到 |
| `stream_completion` | 未找到 |
| `Streamed::abort` 或取消令牌 | 未找到 |

---

## 2. 与现有代码的冲突

### 2.1 `src/infer.rs` 的调用形态

现状（`src/infer.rs:300-303`）：

```rust
        for _ in 0..self.max_steps {
            let response = self.model.call(self.request()).await?;
            run.usage += response.usage;
```

冲突点：

1. `call` 一次性拿全，界面上看不到任何中间状态。`Run` 只在全部结束时返回。
2. 用量、结束原因、内容块都从同一个 `CompletionResponse` 取。流式下它们分散在事件与结束帧，
   只有 `finish()` 之后才重新聚成同一个 `CompletionResponse`。
3. 测试用的 `MockCompletionModel::from_turns` 是非流式脚本
   （`src/test_utils/completion.rs:411-413`）。同一个模型被以 `Mode::Streaming` 打开时，
   走的是另一条分支，取 `stream_turns`，取不到就报错
   （`src/test_utils/completion.rs:521-527`）。所以改流式必须同时改测试脚本。
4. 依赖里没有 `futures`。消费 `Streamed` 需要 `futures::StreamExt`。
   锁定文件里已有 `futures 0.3.34`（传递依赖），加直接依赖不增加下载量。

### 2.2 `src/bin/iris.rs` 的整段回答

现状：

- `type PendingRun = JoinHandle<(Context<FileStore>, Result<String, String>)>;`（第 33 行）。
  推理任务只在全部结束时交回一个字符串。
- 交互界面每 50 毫秒重画一次，`pending.is_finished()` 为真才取结果并推一个整块
  （第 320 至 350 行附近）。
- 一次性模式 `one_shot` 用 `println!("{answer}")` 一次打印（第 285 至 296 行）。

冲突点：`JoinHandle` 只能交回一次结果。增量必须另开一条通道，
否则界面只能等推理全部结束。工具循环可能多轮，等待时间会更长。

### 2.3 不受影响的部分

- `Context` 的写入路径不变。`Response` 与 `finish()` 返回同一个 `CompletionResponse` 类型，
  `AssistantMessage::new(choice).with_origin(origin).with_stop(stop)` 照旧。
- 工具执行不变。工具调用只在 `End` 事件里出现，参数已解析，`run_tool` 不用改。
- 步数上限、幂等判断、`End` 枚举都不变。

---

## 3. 推荐方案

原则：最小改动，先把 `run` 变成 `run_streaming` 的空回调特例。界面与推理解耦。
不引入 rig 的 agent 运行时，保持「上下文是唯一状态」。

### 3.1 事件枚举草案

名字用 `InferEvent`，避开 `rig_core::streaming::StreamEvent` 的重名。

```rust
/// 推理过程中推给界面的事件。
#[derive(Debug, Clone, PartialEq)]
pub enum InferEvent {
    /// 一步开始。step 从 0 起。
    StepStarted { step: usize },
    /// 回答文本增量。
    Text { delta: String },
    /// 思考增量。
    Reasoning { delta: String },
    /// 工具调用开始，名字已定。
    ToolCallStarted { name: String },
    /// 工具调用参数增量，原始 JSON 片段，只用于显示。
    ToolCallArguments { delta: String },
    /// 工具调用定稿，参数已解析。
    ToolCallFinished { call: ToolCall },
    /// 一步结束。用量是这一步的。
    StepFinished {
        step: usize,
        stop: StopReason,
        usage: Usage,
    },
    /// 一个工具执行完毕，结果已写回上下文。
    ToolFinished { name: String, failed: bool },
    /// 整次推理结束。
    Finished { end: End, usage: Usage },
}
```

约束三条：

1. `PartialEq` 便于测试断言序列。
2. 不带界面类型，不带通道类型。`bin/iris.rs` 自己决定怎么用。
3. `ToolCallArguments` 只送片段，不送解析结果。解析由 rig 在 `End` 时做，避免两套解析。

### 3.2 方法签名草案

```rust
impl<S: TextStore> Inference<S> {
    /// 跑一次推理，一边跑一边把事件推给 `on_event`。
    ///
    /// 语义与 `run` 完全相同：上下文在返回前已含全部新消息。
    /// 返回过程记录。
    pub async fn run_streaming<F>(&mut self, mut on_event: F) -> Result<Run, InferError>
    where
        F: FnMut(InferEvent) + Send,
}
```

`run` 变成一行转发（`src/infer.rs:298`）：

```rust
    pub async fn run(&mut self) -> Result<Run, InferError> {
        self.run_streaming(|_| {}).await
    }
```

`run` 的既有调用点与既有测试一个字都不用改。这是最小改动方案。

`F: Send` 是必要的。`bin/iris.rs` 把 future 交给 `tokio::spawn`，要求整个 future 是 `Send`。

### 3.3 单步循环的流式写法

```rust
// 每步的开头
on_event(InferEvent::StepStarted { step });

let mut stream = self.model.stream(self.request())?;
while let Some(item) = stream.next().await {
    match item? {
        Item::Event(StreamEvent::Text { text, .. }) => {
            on_event(InferEvent::Text { delta: text });
        }
        Item::Event(StreamEvent::Reasoning { text, .. }) => {
            on_event(InferEvent::Reasoning { delta: text });
        }
        Item::Event(StreamEvent::Start { kind: PartKind::ToolCall, name: Some(name), .. }) => {
            on_event(InferEvent::ToolCallStarted { name: name.to_string() });
        }
        Item::Event(StreamEvent::Arguments { json, .. }) => {
            on_event(InferEvent::ToolCallArguments { delta: json });
        }
        Item::Event(StreamEvent::End { content: AssistantContent::ToolCall(call), .. }) => {
            on_event(InferEvent::ToolCallFinished { call });
        }
        // 其余事件，以及 Item::Unknown，不影响界面。
        _ => {}
    }
}
let response = stream.finish().await?;
```

之后整段沿用现有逻辑：`run.usage += response.usage`、`response.stop()`、
`AssistantMessage::new(response.choice).with_origin(response.origin).with_stop(stop)`、
`self.context.push(...)`。工具循环照旧，工具结果写回后再进下一轮。

`response` 与今天 `call()` 的返回值是同一个类型。所以写回上下文、判定 `End`、
执行工具这三段代码一行不改。

### 3.4 增量如何推给界面

推荐通道：

1. `Inference::run_streaming` 只调闭包。
2. `bin/iris.rs` 的闭包把事件送进 `tokio::sync::mpsc::unbounded_channel`。
   tokio 的 `sync` 特性已在依赖里。
3. 界面在现有的 50 毫秒轮询里 `try_recv` 排空通道，按事件类型改状态。

界面侧的最小实现：

- `Text { delta }`：追加到当前回答块的字符串，重画。
- `Reasoning { delta }`：另起一个思考块，灰色显示，可选。
- `ToolCallStarted` / `ToolCallFinished`：推一行「工具 add」。
- `StepFinished`：状态栏显示本步用量。
- `Finished`：状态栏回到就绪，把上下文条数与字数按交回的 `Context` 刷新。

`PendingRun` 改为携带接收端：

```rust
type PendingRun = JoinHandle<(Context<FileStore>, Result<String, String>)>;
// 变成
struct Pending {
    task: JoinHandle<(Context<FileStore>, Result<Run, String>)>,
    events: mpsc::UnboundedReceiver<InferEvent>,
}
```

一次性模式：`Text` 到达就 `print!` 加 `flush`，结束时补一个换行。
`run.answer()` 仍可用于最终文本与测试。

### 3.5 最终如何写回 Context

不变，仍是每步一次整块写入：

```rust
let assistant = AssistantMessage::new(response.choice)
    .with_origin(response.origin)
    .with_stop(stop.clone());
self.context.push(Message::Assistant(assistant)).await;
```

理由：流式只是传输形态。回复块、来源、结束原因在 `finish()` 之后齐备，
和一次性路径得到的是同一个对象。写回时机仍是「这一步结束」，不是逐块写。

可选加强（不在最小方案里）：取消时用 `stream.partial()` 拿半截响应写回，
让用户看到过的文本不会在下一轮消失。代价是半截回复的 `StopReason::Aborted`、
以及原生块被剥掉（`src/operation/completion.rs:1099-1108`）。建议二期再议。

### 3.6 工具调用如何衔接

1. 参数分片只用于显示，不参与执行。执行参数取自 `End` 事件的 `ToolCall`。
2. 一轮里可能有多个工具调用。按 `End` 到达顺序收集，与今天的 `tool_calls(&reply)`
   得到同样的顺序，因为 `reply` 的顺序就是 part 的位置顺序。
3. `ToolCallFinished` 只是通知。真正的执行仍在流结束后统一做，避免边收边跑。
   理由：一次响应内多个调用可能互相依赖，且 rig 的 `End` 之后还要 `finish()` 才拿到 `origin`。
4. 工具结果写回与下一轮请求不变。

---

## 4. 实现步骤

每步都能独立验证。建议按序做，每步跑一次 `cargo test`。

1. 在 `Cargo.toml` 加 `futures = "0.3"`。验证：`cargo build` 通过，
   `Cargo.lock` 里 `futures` 版本仍是 0.3.34，没有新增下载。
2. 在 `src/infer.rs` 定义 `InferEvent`，在 `src/lib.rs` 重导出。
   验证：`cargo build` 通过，暂时没有调用点。
3. 把 `run` 的主体搬进 `run_streaming(on_event)`，`run` 改为
   `self.run_streaming(|_| {}).await`。循环体仍是 `model.call`。
   验证：`src/infer.rs` 里现有 12 个测试全绿，行为零变化。
4. 把单步里的 `model.call` 换成 `model.stream` 加事件循环加 `finish()`。
   同步改测试脚本：`from_turns` 换成 `from_stream_turns`，
   每轮用 `MockStreamEvent::text` 或 `MockStreamEvent::tool_call`，
   并以 `MockStreamEvent::FinalResponse(Finish { reason, usage, .. })` 收尾。
   验证：全部测试仍绿。漏了 `FinalResponse` 会得到 `ProviderError::Truncated`，这条也要有专门用例。
5. 在事件循环里发 `Text` 与 `Reasoning`。加一个测试：收集全部 `Text.delta` 拼起来，
   等于 `run.answer()`。验证：增量与终稿一致。
6. 发 `ToolCallStarted`、`ToolCallArguments`、`ToolCallFinished`。
   加一个测试：用 `tool_call_name_delta` 加两段 `tool_call_arguments_delta` 加
   `tool_call_end` 组成一轮，断言只收到一个 `ToolCallFinished`，且参数已解析成对象。
7. 发 `StepFinished` 与 `Finished`。加一个测试：两步推理的事件序列里
   `StepFinished` 出现两次，`Finished` 出现一次，且 `Finished.usage` 等于 `run.usage`。
8. 加截断用例：不带 `FinalResponse` 的流，断言 `run_streaming` 返回 `InferError::Model`，
   且上下文没有新增助手消息。
9. 改 `src/bin/iris.rs` 的一次性模式：`Text` 增量打印并 `flush`，结束补换行。
   验证：`cargo run -- 你好` 能看到逐段输出。
10. 改交互模式的 `PendingRun`：任务持发送端，界面持接收端，50 毫秒轮询里排空。
    验证：长回答在界面上逐段出现，状态栏在结束时回到就绪。
11. 加取消路径：`Esc` 或 `Ctrl-C` 时 `JoinHandle::abort()`。丢弃 future 即丢弃流。
    可选：改任务结构，取消前调 `partial()` 并写回半截回复。
    验证：中断后上下文没有半截助手消息（最小方案），或有一条 `Aborted` 消息（加强方案）。

---

## 5. 风险

### 5.1 版本差异

0.46 与 0.45 完全不同。网上的 rig 教程、`rig` 仓库旧示例、以及任务书里的符号名都失效。
升级到 0.47 时，先看 `CHANGELOG.md` 的 `StreamEvent` 与 `Streamed` 条目，
再确认 `stream` 签名。补丁版本（0.46.x）内这些形状稳定，仍应在升级后重跑第 5 至 8 步的测试。

另一个版本风险是工具链。`rust-version = "1.97.1"`（`Cargo.toml:13`），
系统 `rustc` 是 1.96，必须进 nix devShell 构建。项目 `Cargo.toml` 已注明这一点。

### 5.2 取消语义

- 没有取消 API。取消只能靠丢弃。丢到一半时提供商会怎么计费、会不会留下半开连接，
  由底层传输决定，rig 不做保证。
- 丢弃后再也拿不到 `finish()`。要保留已见文本，必须在丢弃前 `partial()`。
- 半截回复不可原样重放。`partial()` 会剥掉原生块，重放时只剩文本
  （`src/operation/completion.rs:1099-1108`）。这是 rig 的有意设计，不是缺陷。
- 停止 poll 是暂停，不是取消。任务若被 `tokio::spawn` 挂着却不 poll，连接会一直占着。
  界面侧必须保证要么 poll 完，要么丢弃。

### 5.3 工具调用分片

- 不要自己拼接字符串去 `serde_json::from_str`。半截 JSON 一定解析失败。
  显示用 `parse_partial_arguments`，执行用 `End` 里的对象。
- `Start` 里的名字可能与 `End` 里的不同。以 `End` 为准，界面上的临时名字标为未定。
- 从没命名的调用不会产生任何事件，会被静默丢弃。若某厂商出现「模型发了参数但没发名字」，
  这一次调用就消失了，需要看日志确认，而不是假定它在。
- 一次响应里多个调用的参数分片交错到达。必须按 `part` 分组，不能按到达顺序拼。
  最小方案里不拼装，只在 `End` 取定稿，天然避开这个问题。

### 5.4 `DynModel` 不支持流式时的替代

本版本不存在这种情况，`DynModel<Completion>::stream` 就在那里。
仍需保留一次性路径的两种实际情形：

1. 某些 OpenAI 兼容的第三方端点接受 `stream: true` 但返回整块 JSON。
   OpenAI 的 wire 在流式模式下要求 SSE 帧（`src/providers/openai/wire/chat.rs:771,806`），
   帧不对会以错误结束。兜底做法：留一个配置开关 `streaming = true|false`，
   关闭时走 `run`，即原来的 `call` 路径。因为 `run` 就是 `run_streaming` 的空回调特例，
   这条兜底几乎零成本。
2. 遥测与审计需要完整响应体时，一次性路径更容易对照。调试期可临时关闭流式。

### 5.5 其他

- 事件顺序错误会让折叠报错。不要自己重排或丢事件。
  `StreamRecord::parse` 的检查规则在 `src/streaming/event.rs:209-273`。
- `Item::Unknown` 必须显式忽略。匹配写成 `_ => {}` 即可，不要用通配去当文本处理。
- 通道要有上限或排空保证。界面每 50 毫秒排空一次，长回答可能积压。
  建议用 `unbounded_channel` 加每帧排空，不要在推理侧 `await` 发送，否则会反压模型读取。

---

## 附：本次读取的文件

| 文件 | 用途 |
| --- | --- |
| `src/lib.rs` | 顶层导出、`Send` 断言 |
| `src/driver.rs` | `Model::stream` 签名与文档 |
| `src/driver/dyn_model.rs` | `DynModel::stream`、擦除边界 |
| `src/streaming/mod.rs` | `Streamed`、`finish`、`partial`、取消契约 |
| `src/streaming/event.rs` | `StreamEvent`、`Item`、`Part`、`PartKind`、顺序检查 |
| `src/operation/completion.rs` | `Operation` 绑定、`Finish`、工具调用收尾、`partial` |
| `src/wire.rs` | `Operation`、`Mode`、`Shared`、`conclude` |
| `src/completion/request.rs` | `CompletionResponse`、`Usage`、`stop()` |
| `src/completion/message.rs` | `AssistantContent`、`ToolCall`、`ToolFunction` |
| `src/completion/message/native.rs` | `StopReason` |
| `src/observe/adapter.rs` | 丢弃时的观察收尾 |
| `src/json_utils.rs` | `parse_partial_arguments` |
| `src/test_utils/completion.rs` | `MockCompletionModel`、流式分支、`from_stream_turns` |
| `src/test_utils/streaming.rs` | `MockStreamEvent` |
| `src/providers/openai/wire/chat.rs` | OpenAI 流式帧要求 |
