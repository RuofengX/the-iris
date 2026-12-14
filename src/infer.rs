//! 推理：把上下文交给模型，一直跑到模型不再要工具为止。
//!
//! # 语义
//!
//! 一次推理不是一次请求。它是这样的循环：
//!
//! 1. 把整个上下文和工具定义交给模型。
//! 2. 模型产出一个回复：思考块、文本块、工具调用，可能同时有。
//! 3. 把这个回复原样写回上下文，连同它来自哪个厂商与模型、为什么停下。
//! 4. 回复里有工具调用，就逐个执行，把结果作为工具结果消息写回上下文，回到第 1 步。
//! 5. 回复里没有工具调用，或者模型停下来了，一次推理结束。
//!
//! # 复用什么，不复用什么
//!
//! 模型调用用 rig 的 `DynModel<Completion>`：厂商、传输、请求折叠全由 rig 负责。
//! 工具用 rig 的 `DynamicTool`：定义、参数校验、执行、错误到模型反馈的转换都由它负责。
//! 不复用的是 rig 的 agent 运行时：它的 `Agent` 自带消息历史，历史才是它的状态。
//! 本项目的约束相反，上下文是唯一状态，所以循环自己写。循环短，换来可审计、可重放。
//!
//! # 不变量
//!
//! - 模型回复整块入栈。思考块与厂商原生块都在，下一轮才能被正确重放。
//! - 工具失败不中断推理。失败作为错误结果回填，模型据此改主意。
//! - 步数上限一定存在。没有上限的工具循环是事故。
//! - 推理不写隐藏状态。`Inference` 持有 `Context`，`run()` 前后是同一个对象，
//!   没有第二份消息副本。
//!
//! # 流式
//!
//! 模型调用走 rig 的流式入口。`run_streaming` 一边读流一边把 [`InferEvent`]
//! 推给回调，`run` 是空回调的特例，两者语义完全相同。
//!
//! - 事件只用于显示。上下文仍然在每一步结束时整块写入，与一次性路径一致。
//! - 一次 `Ok` 返回恰好推一条 `Finished`，且它是最后一条。出错时没有 `Finished`。
//! - 工具调用只在流结束后统一执行。参数分片只用于显示，执行取流里已解析的定稿。

use futures::StreamExt;
use rig_core::completion::message::{StopReason, ToolCall, ToolResult};
use rig_core::completion::{
    AssistantContent, AssistantMessage, CompletionRequest, Message, ToolDefinition, Usage,
};
use rig_core::operation::Completion;
use rig_core::streaming::{Item, PartKind, StreamEvent};
use rig_core::tool::{DynamicTool, ToolExecutionError, ToolResult as DispatchResult};
use rig_core::{DynModel, ProviderError};
use thiserror::Error;

use crate::context::{Context, ContextError};
use crate::store::{MemoryStore, TextStore};

/// 默认步数上限。
pub const DEFAULT_MAX_STEPS: usize = 300;

/// 推理的一步：一次模型回复加上它要的工具结果。
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// 模型这一步输出的全部块，按厂商给的顺序：思考、文本、工具调用。
    pub reply: Vec<AssistantContent>,
    /// 模型为什么停下。
    pub stop: StopReason,
    /// 这一步的工具结果，顺序与调用一致。`ToolResult` 带调用 id 与工具名，
    /// 所以每条结果都能对回 `reply` 里的调用。
    pub tools: Vec<ToolResult>,
}

impl Step {
    /// 这一步的文本块拼成的字符串。
    pub fn text(&self) -> String {
        join(&self.reply, |block| match block {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
    }

    /// 这一步的思考块拼成的字符串。
    pub fn reasoning(&self) -> String {
        join(&self.reply, |block| match block {
            AssistantContent::Reasoning(reasoning) => Some(reasoning.text.as_str()),
            _ => None,
        })
    }
}

/// 一次推理为什么结束。
#[derive(Debug, Clone, PartialEq)]
pub enum End {
    /// 模型给出了回答，没有更多的工具调用。
    Answer,
    /// 达到步数上限，工具调用还有未完成的部分。
    MaxSteps,
    /// 模型要调工具，但这次推理没有注册任何工具。
    UnresolvedToolCalls,
    /// 模型这一轮失败：被拒、被截断、被取消。这一轮不会重放。
    Failed(StopReason),

    /// 上下文里已经有回答，这次推理什么都不做。
    AlreadyAnswered,
}

impl End {
    /// 是否正常给出了回答。
    pub fn is_answer(&self) -> bool {
        matches!(self, Self::Answer)
    }
}

/// 一次推理的过程记录。
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    /// 每一步，按发生顺序。
    pub steps: Vec<Step>,
    /// 全程累计的用量。
    pub usage: Usage,
    /// 为什么结束。
    pub end: End,
}

impl Run {
    /// 最后一步。
    pub fn last_step(&self) -> Option<&Step> {
        self.steps.last()
    }

    /// 全部文本块拼成的字符串。
    pub fn text(&self) -> String {
        self.steps
            .iter()
            .map(Step::text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 最后一步的文本。正常结束时这就是回答。
    pub fn answer(&self) -> Option<String> {
        self.last_step().map(Step::text)
    }

    /// 全部思考块拼成的字符串。
    pub fn reasoning(&self) -> String {
        self.steps
            .iter()
            .map(Step::reasoning)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 全程的工具结果。
    pub fn tool_results(&self) -> impl Iterator<Item = &ToolResult> {
        self.steps.iter().flat_map(|step| step.tools.iter())
    }
}

/// 推理过程中推给界面的事件。
///
/// 事件只是通知，不改变推理行为。界面按需显示，不认识的变体直接忽略。
///
/// 一次 `run_streaming` 调用里 `Finished` 恰好出现一次，并且是最后一条事件。
/// 出错时没有 `Finished`，错误从返回值给出。
#[derive(Debug, Clone, PartialEq)]
pub enum InferEvent {
    /// 一步开始。`step` 从 0 起。
    StepStarted { step: usize },
    /// 回答文本增量。片段可能带换行，也可能为空以外的任意长度。
    Text { delta: String },
    /// 思考增量。
    Reasoning { delta: String },
    /// 工具调用开始，名字已定。定稿时的名字以 `ToolCallFinished` 为准。
    ToolCallStarted { name: String },
    /// 工具调用参数增量，原始 JSON 片段，只用于显示。
    ///
    /// 片段不带调用 id。一步里有多个调用时，不同调用的片段会交错到达，
    /// 无法按事件自身区分归属。要拼装完整参数请用 `ToolCallFinished`。
    ToolCallArguments { delta: String },
    /// 工具调用定稿，参数已解析成对象。
    ToolCallFinished { call: ToolCall },
    /// 一步结束。`usage` 只是这一步的用量。
    StepFinished {
        step: usize,
        stop: StopReason,
        usage: Usage,
    },
    /// 一个工具执行完毕，结果已写回上下文。
    ToolFinished { name: String, failed: bool },
    /// 整次推理结束。`usage` 是全程累计的。
    Finished { end: End, usage: Usage },
}

/// 推理失败的原因。
#[derive(Debug, Error)]
pub enum InferError {
    /// 上下文没有消息，模型没有可推理的东西。
    #[error("上下文没有消息")]
    EmptyContext,

    /// 上下文的最后一条不是提示，模型没有要回答的东西。
    #[error("上下文的最后一条消息不是用户或工具结果，模型没有可回答的提示")]
    MissingPrompt,

    /// 模型调用失败。传输层或厂商拒绝了这次请求。
    #[error("模型调用失败: {0}")]
    Model(Box<ProviderError>),

    /// 读写上下文失败。
    #[error("读写上下文失败: {0}")]
    Context(#[from] ContextError),
}

impl From<ProviderError> for InferError {
    fn from(error: ProviderError) -> Self {
        Self::Model(Box::new(error))
    }
}

/// 一次推理的配置与执行者。
///
/// 模型来自 rig 的模型句柄，工具来自 rig 的 `DynamicTool`。
pub struct Inference<S: TextStore = MemoryStore> {
    model: DynModel<Completion>,
    tools: Vec<DynamicTool>,
    /// 这次推理的对话。推理只改它，不持有别的消息副本。
    context: Context<S>,
    max_steps: usize,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
}

impl Inference {
    /// 从一句用户提问开始，对话里只有这条提问。
    pub async fn from_prompt(
        model: impl Into<DynModel<Completion>>,
        prompt: impl Into<String>,
    ) -> Self {
        Self::new(
            model,
            Context::from_messages([Message::user(prompt.into())]).await,
        )
    }
}

impl<S: TextStore> Inference<S> {
    /// 用模型与既有对话建一次推理。模型可以是厂商模型，也可以是测试用模型。
    pub fn new(model: impl Into<DynModel<Completion>>, context: Context<S>) -> Self {
        Self {
            model: model.into(),
            tools: Vec::new(),
            context,
            max_steps: DEFAULT_MAX_STEPS,
            temperature: None,
            max_tokens: None,
        }
    }

    /// 这次推理的对话，只读。
    pub fn context(&self) -> &Context<S> {
        &self.context
    }

    /// 这次推理的对话，可改。两次推理之间用它加新的提问。
    pub fn context_mut(&mut self) -> &mut Context<S> {
        &mut self.context
    }

    /// 取出对话，结束这次推理。
    pub fn into_context(self) -> Context<S> {
        self.context
    }

    /// 换上工具集合。同名工具以后注册的为准。
    pub fn with_tools(mut self, tools: impl IntoIterator<Item = DynamicTool>) -> Self {
        self.tools = tools.into_iter().collect();
        self
    }

    /// 设置步数上限。传 0 会当 1 处理，不会空转。
    pub fn with_max_steps(mut self, max_steps: usize) -> Self {
        self.max_steps = max_steps.max(1);
        self
    }

    /// 设置采样温度。
    pub fn with_temperature(mut self, temperature: f64) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// 设置单步输出上限。
    pub fn with_max_tokens(mut self, max_tokens: u64) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    /// 跑一次推理，把每一步都写回自己的上下文。
    ///
    /// 返回过程记录。上下文在返回前已经含有全部新消息，无论结束方式如何。
    ///
    /// 不关心中间状态时用它。它等价于空回调的
    /// [`run_streaming`](Self::run_streaming)。
    pub async fn run(&mut self) -> Result<Run, InferError> {
        self.run_streaming(|_| {}).await
    }

    /// 跑一次推理，一边跑一边把事件推给 `on_event`。
    ///
    /// 语义与 [`run`](Self::run) 完全相同：上下文在返回前已含全部新消息，
    /// 返回同一个过程记录。区别只是多了一条事件通道。
    ///
    /// 事件在调用者线程上同步推送，回调里不要长时间阻塞，否则会拖慢读流。
    /// 要跨线程显示，就在回调里往通道发送。
    pub async fn run_streaming<F>(&mut self, mut on_event: F) -> Result<Run, InferError>
    where
        F: FnMut(InferEvent) + Send,
    {
        // 幂等：上下文末尾已经是回答，就不再请求模型。
        if already_answered(&self.context)? {
            return Ok(emit_finished(
                Run {
                    steps: Vec::new(),
                    usage: Usage::default(),
                    end: End::AlreadyAnswered,
                },
                &mut on_event,
            ));
        }

        let mut run = Run {
            steps: Vec::new(),
            usage: Usage::default(),
            end: End::Answer,
        };

        for step in 0..self.max_steps {
            on_event(InferEvent::StepStarted { step });

            // 流只用于显示。定稿、用量、来源都从结束帧取，与一次性路径同源。
            let mut stream = self.model.stream(self.request())?;
            while let Some(item) = stream.next().await {
                match item? {
                    Item::Event(StreamEvent::Text { text, .. }) => {
                        on_event(InferEvent::Text { delta: text });
                    }
                    Item::Event(StreamEvent::Reasoning { text, .. }) => {
                        on_event(InferEvent::Reasoning { delta: text });
                    }
                    Item::Event(StreamEvent::Start {
                        kind: PartKind::ToolCall,
                        name: Some(name),
                        ..
                    }) => {
                        on_event(InferEvent::ToolCallStarted {
                            name: name.as_str().to_owned(),
                        });
                    }
                    Item::Event(StreamEvent::Arguments { json, .. }) => {
                        on_event(InferEvent::ToolCallArguments { delta: json });
                    }
                    Item::Event(StreamEvent::End {
                        content: AssistantContent::ToolCall(call),
                        ..
                    }) => {
                        on_event(InferEvent::ToolCallFinished { call });
                    }
                    // 厂商私有载荷，rig 不建模，界面也不用。
                    Item::Unknown(_) => {}
                    // 其余事件：各 part 的开合与图片、原生块，界面不用。
                    Item::Event(_) => {}
                }
            }
            let response = stream.finish().await?;
            let step_usage = response.usage;
            run.usage += step_usage;

            let stop = response.stop();
            let reply = response.choice;
            let calls = tool_calls(&reply);

            // 回复整块入栈：思考、原生块、来源、结束原因都留着。
            let assistant = AssistantMessage::new(reply.clone())
                .with_origin(response.origin)
                .with_stop(stop.clone());
            self.context.push(Message::Assistant(assistant)).await;

            on_event(InferEvent::StepFinished {
                step,
                stop: stop.clone(),
                usage: step_usage,
            });

            if stop.is_failure() {
                run.end = End::Failed(stop.clone());
                run.steps.push(Step {
                    reply,
                    stop,
                    tools: Vec::new(),
                });
                return Ok(emit_finished(run, &mut on_event));
            }

            if calls.is_empty() {
                run.end = End::Answer;
                run.steps.push(Step {
                    reply,
                    stop,
                    tools: Vec::new(),
                });
                return Ok(emit_finished(run, &mut on_event));
            }

            if self.tools.is_empty() {
                run.end = End::UnresolvedToolCalls;
                run.steps.push(Step {
                    reply,
                    stop,
                    tools: Vec::new(),
                });
                return Ok(emit_finished(run, &mut on_event));
            }

            let mut results = Vec::with_capacity(calls.len());
            for call in &calls {
                let outcome = self.run_tool(call).await;
                results.push(call.answer(&outcome));
            }
            self.context
                .push(Message::tool_results(results.clone()))
                .await;
            for result in &results {
                on_event(InferEvent::ToolFinished {
                    name: result.name.as_str().to_owned(),
                    failed: result.is_error,
                });
            }
            run.steps.push(Step {
                reply,
                stop,
                tools: results,
            });
        }

        run.end = End::MaxSteps;
        Ok(emit_finished(run, &mut on_event))
    }

    /// 按当前上下文拼一个请求。
    fn request(&self) -> CompletionRequest {
        CompletionRequest::from(self.context.messages().to_vec())
            .tools(self.definitions())
            .temperature(self.temperature)
            .max_tokens(self.max_tokens)
    }

    /// 工具定义，顺序与注册一致。
    fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools.iter().map(DynamicTool::definition).collect()
    }

    /// 执行一次工具调用。失败也给出结果，交给模型判断。
    async fn run_tool(&self, call: &ToolCall) -> DispatchResult {
        let name = call.function.name.as_str();
        if let Some(invalid) = &call.function.invalid_arguments {
            return DispatchResult::failed(ToolExecutionError::other(format!(
                "参数不是 JSON 对象: {invalid}"
            )));
        }
        let Some(tool) = self.tools.iter().find(|tool| tool.name().as_str() == name) else {
            return DispatchResult::failed(ToolExecutionError::not_found(format!(
                "没有名为 {name} 的工具"
            )));
        };
        let arguments = serde_json::Value::Object(call.function.arguments.clone());
        match tool.run(arguments).await {
            Ok(output) => DispatchResult::success(output),
            Err(error) => DispatchResult::failed(error),
        }
    }
}

/// 推最后一条事件，然后把记录交回。
fn emit_finished(run: Run, on_event: &mut impl FnMut(InferEvent)) -> Run {
    on_event(InferEvent::Finished {
        end: run.end.clone(),
        usage: run.usage,
    });
    run
}

/// 上下文能不能立刻推理。返回 true 表示已经有回答，这次不用跑。
fn already_answered<S: TextStore>(ctx: &Context<S>) -> Result<bool, InferError> {
    match ctx.messages().last() {
        None => Err(InferError::EmptyContext),
        Some(Message::User { .. }) => Ok(false),
        Some(Message::Assistant(_)) => Ok(true),
        Some(Message::System { .. }) => Err(InferError::MissingPrompt),
    }
}

/// 回复里的全部工具调用，保持顺序。
fn tool_calls(reply: &[AssistantContent]) -> Vec<ToolCall> {
    reply
        .iter()
        .filter_map(|block| match block {
            AssistantContent::ToolCall(call) => Some(call.clone()),
            _ => None,
        })
        .collect()
}

/// 按取块规则拼接文本，块之间换行。
fn join<'a>(
    reply: &'a [AssistantContent],
    pick: impl Fn(&'a AssistantContent) -> Option<&'a str>,
) -> String {
    reply.iter().filter_map(pick).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use rig_core::completion::message::{ToolName, ToolResultContent};
    use rig_core::completion::{Message, Usage};
    use rig_core::test_utils::{MOCK_PROVIDER, MockCompletionModel, MockStreamEvent};
    use rig_core::tool::{ToolExecutionError, ToolOutput};
    use rig_core::wasm_compat::WasmBoxedFuture;
    use serde_json::json;

    use super::*;

    /// 只认 add 的测试工具。
    fn adder() -> DynamicTool {
        DynamicTool::new(
            ToolName::new("add").unwrap(),
            "两个数相加",
            json!({"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}}),
            |arguments: serde_json::Value| -> WasmBoxedFuture<
                'static,
                Result<ToolOutput, ToolExecutionError>,
            > {
                Box::pin(async move {
                    let numbers = (
                        arguments.get("a").and_then(|value| value.as_i64()),
                        arguments.get("b").and_then(|value| value.as_i64()),
                    );
                    match numbers {
                        (Some(a), Some(b)) => Ok(ToolOutput::text((a + b).to_string())),
                        _ => Err(ToolExecutionError::other("缺少 a 或 b")),
                    }
                })
            },
        )
    }

    /// 测试用：跑一次推理，把过程记录与最终上下文一起交回。
    async fn go<S: TextStore>(mut inference: Inference<S>) -> (Run, Context<S>) {
        let run = inference.run().await.expect("推理不该失败");
        (run, inference.into_context())
    }

    fn usage() -> Usage {
        Usage::new()
            .input_tokens(10)
            .output_tokens(5)
            .total_tokens(15)
    }

    /// 一轮流式回复：给定事件后面补一个结束帧，用量可以指定。
    fn ending_with(mut events: Vec<MockStreamEvent>, usage: Usage) -> Vec<MockStreamEvent> {
        events.push(MockStreamEvent::final_response(usage));
        events
    }

    /// 一轮流式回复，用量全空。
    fn turn(events: impl IntoIterator<Item = MockStreamEvent>) -> Vec<MockStreamEvent> {
        ending_with(events.into_iter().collect(), Usage::default())
    }

    /// 测试用：跑一次推理并收集全部事件。
    async fn go_streaming<S: TextStore>(
        mut inference: Inference<S>,
    ) -> (Run, Context<S>, Vec<InferEvent>) {
        let mut events = Vec::new();
        let run = inference
            .run_streaming(|event| events.push(event))
            .await
            .expect("推理不该失败");
        (run, inference.into_context(), events)
    }

    /// 事件里某一类的全部载荷。
    fn pick<'a, T>(
        events: &'a [InferEvent],
        pick_one: impl Fn(&'a InferEvent) -> Option<T>,
    ) -> Vec<T> {
        events.iter().filter_map(pick_one).collect()
    }

    fn texts(events: &[InferEvent]) -> Vec<&str> {
        pick(events, |event| match event {
            InferEvent::Text { delta } => Some(delta.as_str()),
            _ => None,
        })
    }

    fn finished(events: &[InferEvent]) -> Vec<(End, Usage)> {
        pick(events, |event| match event {
            InferEvent::Finished { end, usage } => Some((end.clone(), *usage)),
            _ => None,
        })
    }

    #[tokio::test]
    async fn 一次回答() {
        let model =
            MockCompletionModel::from_stream_turns([turn([MockStreamEvent::text("你好。")])]);
        let (run, ctx) = go(Inference::new(
            model,
            Context::from_messages([Message::user("你好")]).await,
        ))
        .await;

        assert_eq!(run.end, End::Answer);
        assert_eq!(run.steps.len(), 1);
        assert_eq!(run.answer().unwrap(), "你好。");
        assert_eq!(ctx.len(), 2);
        assert!(ctx.text().contains("\"role\":\"assistant\""));
    }

    #[tokio::test]
    async fn 工具调用后继续() {
        let model = MockCompletionModel::from_stream_turns([
            turn([MockStreamEvent::tool_call(
                "call_1",
                "add",
                json!({"a": 1, "b": 2}),
            )]),
            turn([MockStreamEvent::text("等于 3。")]),
        ]);
        let (run, ctx) = go(Inference::new(
            model,
            Context::from_messages([Message::user("1 加 2 是多少")]).await,
        )
        .with_tools([adder()]))
        .await;

        assert_eq!(run.end, End::Answer);
        assert_eq!(run.steps.len(), 2);
        assert_eq!(run.steps[0].tools.len(), 1);
        assert!(!run.steps[0].tools[0].is_error);
        assert_eq!(
            run.steps[0].tools[0].content,
            vec![ToolResultContent::text("3")]
        );
        assert_eq!(run.answer().unwrap(), "等于 3。");

        // 上下文：用户、模型的工具调用、工具结果、模型的回答。
        assert_eq!(ctx.len(), 4);
        assert!(matches!(ctx[2], Message::User { .. }));
        assert!(!ctx.text().contains("\"is_error\""));
        assert_eq!(Context::parse(ctx.text()).unwrap(), ctx);
    }

    #[tokio::test]
    async fn 第二次请求带上了工具结果() {
        let model = MockCompletionModel::from_stream_turns([
            turn([MockStreamEvent::tool_call(
                "call_1",
                "add",
                json!({"a": 1, "b": 2}),
            )]),
            turn([MockStreamEvent::text("好")]),
        ]);
        let context = Context::from_messages([Message::user("加")]).await;

        go(Inference::new(model.clone(), context).with_tools([adder()])).await;

        let requests = model.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].chat_history.len(), 1);
        assert_eq!(requests[1].chat_history.len(), 3);
        assert_eq!(requests[1].tools.len(), 1);
        assert_eq!(requests[1].tools[0].name, ToolName::new("add").unwrap());
    }

    #[tokio::test]
    async fn 工具失败回填而不中断() {
        let model = MockCompletionModel::from_stream_turns([
            turn([MockStreamEvent::tool_call("call_1", "add", json!({"a": 1}))]),
            turn([MockStreamEvent::text("参数不全。")]),
        ]);
        let (run, ctx) = go(Inference::new(
            model,
            Context::from_messages([Message::user("加")]).await,
        )
        .with_tools([adder()]))
        .await;

        assert_eq!(run.end, End::Answer);
        assert!(run.steps[0].tools[0].is_error);
        assert_eq!(
            run.steps[0].tools[0].content[0].as_text(),
            Some("缺少 a 或 b")
        );
        assert!(ctx.text().contains("\"is_error\":true"));
    }

    #[tokio::test]
    async fn 未注册的工具也回填() {
        let model = MockCompletionModel::from_stream_turns([
            turn([MockStreamEvent::tool_call("call_1", "multiply", json!({}))]),
            turn([MockStreamEvent::text("没有这个工具。")]),
        ]);
        let (run, _ctx) = go(Inference::new(
            model,
            Context::from_messages([Message::user("乘")]).await,
        )
        .with_tools([adder()]))
        .await;

        assert_eq!(run.end, End::Answer);
        assert!(run.steps[0].tools[0].is_error);
    }

    #[tokio::test]
    async fn 步数上限挡住无限循环() {
        let model = MockCompletionModel::from_stream_turns(std::iter::repeat_n(
            turn([MockStreamEvent::tool_call(
                "call_1",
                "add",
                json!({"a": 1, "b": 2}),
            )]),
            5,
        ));
        let (run, ctx) = go(Inference::new(
            model,
            Context::from_messages([Message::user("加")]).await,
        )
        .with_tools([adder()])
        .with_max_steps(2))
        .await;

        assert_eq!(run.end, End::MaxSteps);
        assert_eq!(run.steps.len(), 2);
        // 每一步：模型回复加工具结果。
        assert_eq!(ctx.len(), 1 + 2 * 2);
        assert!(!run.end.is_answer());
    }

    #[tokio::test]
    async fn 没有工具却要调工具() {
        let model = MockCompletionModel::from_stream_turns([turn([
            MockStreamEvent::text("先算"),
            MockStreamEvent::tool_call("call_1", "add", json!({})),
        ])]);
        let (run, ctx) = go(Inference::new(
            model,
            Context::from_messages([Message::user("加")]).await,
        ))
        .await;

        assert_eq!(run.end, End::UnresolvedToolCalls);
        assert_eq!(run.steps.len(), 1);
        // 模型的回复留在上下文里，工具结果没有。
        assert_eq!(ctx.len(), 2);
        assert_eq!(run.text(), "先算");
    }

    #[tokio::test]
    async fn 思考块保留并可重放() {
        let model = MockCompletionModel::from_stream_turns([turn([
            MockStreamEvent::reasoning("先想一下。"),
            MockStreamEvent::text("答"),
        ])]);
        let (run, ctx) = go(Inference::new(
            model,
            Context::from_messages([Message::user("问")]).await,
        ))
        .await;

        assert_eq!(run.reasoning(), "先想一下。");
        assert_eq!(run.answer().unwrap(), "答");
        assert!(ctx.text().contains("先想一下。"));
        assert_eq!(Context::parse(ctx.text()).unwrap(), ctx);
    }

    #[tokio::test]
    async fn 已经有回答时直接退出() {
        let model =
            MockCompletionModel::from_stream_turns([turn([MockStreamEvent::text("不该被调用")])]);
        let context: Context =
            Context::from_messages([Message::user("问"), Message::assistant("答")]).await;
        let mut inference = Inference::new(model.clone(), context);
        let mut events = Vec::new();

        let run = inference
            .run_streaming(|event| events.push(event))
            .await
            .unwrap();

        assert_eq!(run.end, End::AlreadyAnswered);
        assert!(run.steps.is_empty());
        assert_eq!(model.requests().len(), 0, "幂等时不该请求模型");
        assert_eq!(inference.context().len(), 2, "上下文原样不动");
        // 幂等也推一条结束事件，界面不必分辨两种返回路。
        assert_eq!(
            events,
            vec![InferEvent::Finished {
                end: End::AlreadyAnswered,
                usage: Usage::default(),
            }]
        );
    }

    #[tokio::test]
    async fn 空上下文与缺提示都报错() {
        let model = MockCompletionModel::from_stream_turns([turn([MockStreamEvent::text("x")])]);
        let mut empty: Inference = Inference::new(model.clone(), Context::new());
        let error = empty.run().await.unwrap_err();
        assert!(matches!(error, InferError::EmptyContext));

        let system_only: Context = Context::from_messages([Message::system("规则")]).await;
        let mut system_only = Inference::new(model, system_only);
        let error = system_only.run().await.unwrap_err();
        assert!(matches!(error, InferError::MissingPrompt));
    }

    #[tokio::test]
    async fn 模型失败向上报() {
        let model =
            MockCompletionModel::from_stream_turns([vec![MockStreamEvent::error("厂商拒绝了")]]);
        let context: Context = Context::from_messages([Message::user("问")]).await;

        let mut inference = Inference::new(model, context);
        let error = inference.run().await.unwrap_err();

        assert!(matches!(error, InferError::Model(_)));
        // 失败的那次调用没有往上下文写东西。
        assert_eq!(inference.context().len(), 1);
    }

    #[tokio::test]
    async fn 用量累加() {
        let model = MockCompletionModel::from_stream_turns([
            ending_with(
                vec![MockStreamEvent::tool_call(
                    "call_1",
                    "add",
                    json!({"a": 1, "b": 2}),
                )],
                usage(),
            ),
            ending_with(vec![MockStreamEvent::text("3")], usage()),
        ]);
        let (run, _ctx) = go(Inference::new(
            model,
            Context::from_messages([Message::user("加")]).await,
        )
        .with_tools([adder()]))
        .await;

        assert_eq!(run.steps.len(), 2);
        assert_eq!(run.usage.total_tokens, Some(30));
        assert_eq!(run.usage.input_tokens, Some(20));
        assert_eq!(run.tool_results().count(), 1);
    }

    /// 回复的来源要跟着写进上下文，否则厂商原生块无法重放。
    #[tokio::test]
    async fn 来源写进上下文() {
        let model = MockCompletionModel::from_stream_turns([turn([MockStreamEvent::text("答")])]);
        let context = Context::from_messages([Message::user("问")]).await;

        let (_, ctx) = go(Inference::new(model, context)).await;

        let text = ctx.text();
        assert!(text.contains("\"origin\""));
        match &ctx[1] {
            Message::Assistant(assistant) => {
                let origin = assistant.origin.as_ref().expect("回答必须带来源");
                assert_eq!(origin.provider, MOCK_PROVIDER);
            }
            other => panic!("期望回答消息，实得 {other:?}"),
        }
    }

    /// 增量拼起来就是终稿。界面不需要另存一份回答。
    #[tokio::test]
    async fn 文本增量拼起来等于回答() {
        let model = MockCompletionModel::from_stream_turns([turn([
            MockStreamEvent::text("你"),
            MockStreamEvent::text("好"),
            MockStreamEvent::text("。"),
        ])]);
        let context = Context::from_messages([Message::user("问")]).await;

        let (run, _ctx, events) = go_streaming(Inference::new(model, context)).await;

        let joined: String = texts(&events).concat();
        assert_eq!(joined, "你好。");
        assert_eq!(Some(joined), run.answer());
    }

    /// 分片的工具调用只定稿一次，参数已解析成对象。
    #[tokio::test]
    async fn 分片工具调用只定稿一次() {
        let model = MockCompletionModel::from_stream_turns([
            turn([
                MockStreamEvent::tool_call_name_delta("call_1", "add"),
                MockStreamEvent::tool_call_arguments_delta("call_1", "{\"a\": 1,"),
                MockStreamEvent::tool_call_arguments_delta("call_1", " \"b\": 2}"),
                MockStreamEvent::tool_call_end("call_1"),
            ]),
            turn([MockStreamEvent::text("3")]),
        ]);

        let (run, _ctx, events) = go_streaming(
            Inference::new(model, Context::from_messages([Message::user("加")]).await)
                .with_tools([adder()]),
        )
        .await;

        assert_eq!(
            pick(&events, |event| match event {
                InferEvent::ToolCallStarted { name } => Some(name.clone()),
                _ => None,
            }),
            vec!["add".to_string()]
        );

        let deltas: String = pick(&events, |event| match event {
            InferEvent::ToolCallArguments { delta } => Some(delta.as_str()),
            _ => None,
        })
        .concat();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&deltas).unwrap(),
            json!({"a": 1, "b": 2})
        );

        let calls = pick(&events, |event| match event {
            InferEvent::ToolCallFinished { call } => Some(call.clone()),
            _ => None,
        });
        assert_eq!(calls.len(), 1, "分片只应该定稿一次：{events:?}");
        assert_eq!(calls[0].function.name.as_str(), "add");
        assert_eq!(
            serde_json::Value::Object(calls[0].function.arguments.clone()),
            json!({"a": 1, "b": 2})
        );
        assert_eq!(run.end, End::Answer);
    }

    /// 两步推理：步结束两次，总结束一次，用量一致。
    #[tokio::test]
    async fn 两步推理的步结束与总结束() {
        let model = MockCompletionModel::from_stream_turns([
            ending_with(
                vec![MockStreamEvent::tool_call(
                    "call_1",
                    "add",
                    json!({"a": 1, "b": 2}),
                )],
                usage(),
            ),
            ending_with(vec![MockStreamEvent::text("3")], usage()),
        ]);

        let (run, _ctx, events) = go_streaming(
            Inference::new(model, Context::from_messages([Message::user("加")]).await)
                .with_tools([adder()]),
        )
        .await;

        assert_eq!(
            pick(&events, |event| match event {
                InferEvent::StepStarted { step } => Some(*step),
                _ => None,
            }),
            vec![0, 1]
        );
        assert_eq!(
            pick(&events, |event| match event {
                InferEvent::StepFinished { step, .. } => Some(*step),
                _ => None,
            }),
            vec![0, 1]
        );
        assert_eq!(
            pick(&events, |event| match event {
                InferEvent::ToolFinished { name, failed } => Some((name.clone(), *failed)),
                _ => None,
            }),
            vec![("add".to_string(), false)]
        );

        let ends = finished(&events);
        assert_eq!(ends.len(), 1, "总结束只能推一次：{events:?}");
        assert_eq!(ends[0].0, End::Answer);
        assert_eq!(ends[0].1, run.usage);
        assert_eq!(run.usage.total_tokens, Some(30));
        assert_eq!(
            events.last(),
            Some(&InferEvent::Finished {
                end: End::Answer,
                usage: run.usage,
            })
        );
    }

    /// 流没有收尾帧：报模型错误，上下文不新增助手消息。
    #[tokio::test]
    async fn 流没有收尾时报错且不写回上下文() {
        let model = MockCompletionModel::from_stream_turns([vec![MockStreamEvent::text("半截")]]);
        let context: Context = Context::from_messages([Message::user("问")]).await;
        let mut inference = Inference::new(model, context);
        let mut events = Vec::new();

        let error = inference
            .run_streaming(|event| events.push(event))
            .await
            .unwrap_err();

        assert!(matches!(error, InferError::Model(_)), "实得 {error:?}");
        assert_eq!(inference.context().len(), 1);
        assert!(
            !inference
                .context()
                .messages()
                .iter()
                .any(|message| matches!(message, Message::Assistant(_)))
        );
        assert!(finished(&events).is_empty(), "出错时不推总结束：{events:?}");
    }
}
