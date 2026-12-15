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
//! 模型调用走 rig 的流式入口。`run_streaming` 把流里的每一项原样交给回调，
//! `run` 是空回调的特例，两者语义完全相同。
//!
//! - 回调拿到的是 rig 的 [`Item<StreamEvent>`]，不加包装，顺序与流一致，
//!   `Item::Unknown` 也交出去。
//! - 事件只用于显示。上下文仍然在每一步结束时整块写入，与一次性路径一致。
//! - 工具调用只在流结束后统一执行。参数分片只用于显示，执行取流里已解析的定稿。
//! - 流没有步的开始与结束标记。步界与工具执行时点不在事件里。
//! - 工具结果另开一条回调交出去。它在这一步的工具全部执行完、结果写回上下文后调用，
//!   所以界面能在下一段文本到达前把工具块落进历史。
//!
//! # 取消
//!
//! 取消是协作式的。[`Cancel`] 只置一个标记，推理在下一个检查点自己收手，
//! 上下文随返回值一起交回调用方。检查点有三处：每步开始、流里每收到一项之后、
//! 每次工具执行前后。
//!
//! 收手时上下文保持自洽：已完成的回复整块入栈，半截回复不入栈，
//! 工具调用与工具结果数量相等。结束原因是 [`End::Cancelled`]。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt;
use rig_core::completion::message::{StopReason, ToolCall, ToolResult};
use rig_core::completion::{
    AssistantContent, AssistantMessage, CompletionRequest, Message, ToolDefinition, Usage,
};
use rig_core::operation::Completion;
use rig_core::streaming::{Item, StreamEvent};
use rig_core::tool::{DynamicTool, ToolExecutionError, ToolResult as DispatchResult};
use rig_core::{DynModel, ProviderError};
use thiserror::Error;

use crate::context::{Context, ContextError};
use crate::store::{MemoryStore, TextStore};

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
    /// 模型要调工具，但这次推理没有注册任何工具。
    UnresolvedToolCalls,
    /// 模型这一轮失败：被拒、被截断、被取消。这一轮不会重放。
    Failed(StopReason),
    /// 收到取消请求，这一轮提前收手。已经写回上下文的内容保留。
    Cancelled,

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

/// 取消标记。置位后下一次检查点会结束推理。
///
/// 句柄可以克隆，克隆共享同一个标记。所以界面与推理任务各持一份，
/// 谁置位另一方都能看到。
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    /// 新建一个未置位的标记。
    pub fn new() -> Self {
        Self::default()
    }

    /// 请求取消。
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// 是否已被取消。
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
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
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    /// 取消标记。没设置就一直跑到底。
    cancel: Option<Cancel>,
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
            temperature: None,
            max_tokens: None,
            cancel: None,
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

    /// 接上一个取消标记。
    ///
    /// 置位后推理在下一个检查点收手，正常返回 `Ok`，`run.end` 是
    /// [`End::Cancelled`]。上下文不受影响，随返回值一起交回。
    pub fn with_cancel(mut self, cancel: Cancel) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// 是否已被要求取消。没有设置标记时永远为假。
    fn cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(Cancel::is_cancelled)
    }

    /// 跑一次推理，把每一步都写回自己的上下文。
    ///
    /// 返回过程记录。上下文在返回前已经含有全部新消息，无论结束方式如何。
    ///
    /// 不关心中间状态时用它。它等价于空回调的
    /// [`run_streaming`](Self::run_streaming)。
    pub async fn run(&mut self) -> Result<Run, InferError> {
        self.run_streaming_with_tools(|_| {}, |_| {}).await
    }

    /// 跑一次推理，流里的每一项原样交给 `on_event`。
    ///
    /// 语义与 [`run`](Self::run) 完全相同：上下文在返回前已含全部新消息，
    /// 返回同一个过程记录。区别只是多了一条流通道。
    ///
    /// 传给回调的是 rig 的 [`Item<StreamEvent>`]，本项目不加包装。
    /// 顺序与流一致，`Item::Unknown` 也交出去。出错时不再回调，错误由返回值给出。
    ///
    /// 事件在推理任务线程上同步推送，回调里不要长时间阻塞，否则会拖慢读流。
    /// 要跳线程显示，就在回调里往通道发送。
    ///
    /// 流里没有「步开始」「步结束」「工具开始执行」这三类标记。可用的判断：
    /// 每一步的流读完，下一批 `Start` 事件才是下一步的第一个事件；
    /// 工具执行在流结束之后，事件里没有任何痕迹。需要工具结果的时点，
    /// 用 [`run_streaming_with_tools`](Self::run_streaming_with_tools)，
    /// 不要猜事件。
    pub async fn run_streaming<F>(&mut self, on_event: F) -> Result<Run, InferError>
    where
        F: FnMut(Item<StreamEvent>) + Send,
    {
        self.run_streaming_with_tools(on_event, |_| {}).await
    }

    /// 跑一次推理，流项交给 `on_event`，工具结果交给 `on_tool`。
    ///
    /// 语义与 [`run`](Self::run) 完全相同。两个回调的区别只在时机：
    /// `on_event` 在读到流项时立刻调用，`on_tool` 在这一步的工具全部执行完、
    /// 结果写回上下文之后调用。所以 `on_tool` 收到结果时，下一步的流还没开始。
    ///
    /// 传给 `on_tool` 的是 rig 的 [`ToolResult`]，顺序与调用一致。
    /// 界面据此在下一段文本到达前把工具块落进历史，不必等整个推理返回。
    pub async fn run_streaming_with_tools<F, G>(
        &mut self,
        mut on_event: F,
        mut on_tool: G,
    ) -> Result<Run, InferError>
    where
        F: FnMut(Item<StreamEvent>) + Send,
        G: FnMut(&ToolResult) + Send,
    {
        // 开始前就已被取消：不请求模型，上下文原样交回。
        if self.cancelled() {
            return Ok(Run {
                steps: Vec::new(),
                usage: Usage::default(),
                end: End::Cancelled,
            });
        }

        // 幂等：上下文末尾已经是回答，就不再请求模型。
        if already_answered(&self.context)? {
            return Ok(Run {
                steps: Vec::new(),
                usage: Usage::default(),
                end: End::AlreadyAnswered,
            });
        }

        let mut run = Run {
            steps: Vec::new(),
            usage: Usage::default(),
            end: End::Answer,
        };

        loop {
            // 步界检查点。上一轮的回复与工具结果已经写回，此处收手不留半截。
            if self.cancelled() {
                run.end = End::Cancelled;
                return Ok(run);
            }

            // 流只用于显示。定稿、用量、来源都从结束帧取，与一次性路径同源。
            let mut stream = self.model.stream(self.request())?;
            while let Some(item) = stream.next().await {
                on_event(item?);
                // 每收到一项才查一次，取消最多晚一个分片生效。半截回复不入栈。
                if self.cancelled() {
                    run.end = End::Cancelled;
                    return Ok(run);
                }
            }
            let response = stream.finish().await?;
            run.usage += response.usage;

            let stop = response.stop();
            let reply = response.choice;
            let calls = tool_calls(&reply);

            // 回复整块入栈：思考、原生块、来源、结束原因都留着。
            let assistant = AssistantMessage::new(reply.clone())
                .with_origin(response.origin)
                .with_stop(stop.clone());
            self.context.push(Message::Assistant(assistant)).await;

            if stop.is_failure() {
                run.end = End::Failed(stop.clone());
                run.steps.push(Step {
                    reply,
                    stop,
                    tools: Vec::new(),
                });
                return Ok(run);
            }

            if calls.is_empty() {
                run.end = End::Answer;
                run.steps.push(Step {
                    reply,
                    stop,
                    tools: Vec::new(),
                });
                return Ok(run);
            }

            if self.tools.is_empty() {
                run.end = End::UnresolvedToolCalls;
                run.steps.push(Step {
                    reply,
                    stop,
                    tools: Vec::new(),
                });
                return Ok(run);
            }

            // 工具执行前后各查一次。已执行的调用照常把结果写回；
            // 没执行的调用补一条中断结果，调用与结果数量才相等。
            let mut results = Vec::with_capacity(calls.len());
            let mut stopped = false;
            for call in &calls {
                let outcome = if stopped || self.cancelled() {
                    stopped = true;
                    interrupted()
                } else {
                    let outcome = self.run_tool(call).await;
                    stopped = self.cancelled();
                    outcome
                };
                results.push(call.answer(&outcome));
            }
            self.context
                .push(Message::tool_results(results.clone()))
                .await;
            // 结果已写回上下文，下一步的流还没开始，此刻交出去最准。
            for result in &results {
                on_tool(result);
            }
            run.steps.push(Step {
                reply,
                stop,
                tools: results,
            });
            if stopped {
                run.end = End::Cancelled;
                return Ok(run);
            }
        }

        // 循环只在模型给出回答、失败、或没有工具可用时退出。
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
        let arguments = call.function.arguments_value();
        match tool.run(arguments).await {
            Ok(output) => DispatchResult::success(output),
            Err(error) => DispatchResult::failed(error),
        }
    }
}

/// 取消后还没执行的工具调用，结果用这一条顶替。
///
/// 上下文里调用与结果数量必须相等，否则下一次请求会被厂商拒绝。
fn interrupted() -> DispatchResult {
    DispatchResult::failed(ToolExecutionError::other("已中断，未执行"))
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
    // rig 已给出同样的筛选，这里只补一次 clone。
    AssistantMessage::new(reply.to_vec())
        .tool_calls()
        .cloned()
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
    use rig_core::completion::{AssistantContent, Message, Usage};
    use rig_core::streaming::{PartKind, StreamEvent};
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

    /// 测试用：跑一次推理并收集回调收到的全部流项。
    async fn go_streaming<S: TextStore>(
        mut inference: Inference<S>,
    ) -> (Run, Context<S>, Vec<Item<StreamEvent>>) {
        let mut events = Vec::new();
        let run = inference
            .run_streaming(|item| events.push(item))
            .await
            .expect("推理不该失败");
        (run, inference.into_context(), events)
    }

    /// 回调收到的全部文本增量，按到达顺序拼起来。
    fn texts(events: &[Item<StreamEvent>]) -> String {
        events
            .iter()
            .filter_map(|item| match item {
                Item::Event(StreamEvent::Text { text, .. }) => Some(text.as_str()),
                _ => None,
            })
            .collect()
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
    async fn 工具调用后继续并带上结果() {
        let model = MockCompletionModel::from_stream_turns([
            turn([MockStreamEvent::tool_call(
                "call_1",
                "add",
                json!({"a": 1, "b": 2}),
            )]),
            turn([MockStreamEvent::text("等于 3。")]),
        ]);
        let (run, ctx) = go(Inference::new(
            model.clone(),
            Context::from_messages([Message::user("1 加 2 是多少")]).await,
        )
        .with_tools([adder()]))
        .await;

        assert_eq!(run.end, End::Answer);
        assert_eq!(run.steps.len(), 2);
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

        // 第二次请求带上了工具结果与工具表。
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
        // 没有请求就没有流，也就没有回调。
        assert!(events.is_empty(), "幂等时不推任何事件：{events:?}");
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

        let joined = texts(&events);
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

        // 开流：Start 带了工具名。
        let names: Vec<&str> = events
            .iter()
            .filter_map(|item| match item {
                Item::Event(StreamEvent::Start {
                    kind: PartKind::ToolCall,
                    name: Some(name),
                    ..
                }) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["add"]);

        // 参数分片按到达顺序连接，就是完整 JSON。
        let deltas: String = events
            .iter()
            .filter_map(|item| match item {
                Item::Event(StreamEvent::Arguments { json, .. }) => Some(json.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&deltas).unwrap(),
            json!({"a": 1, "b": 2})
        );

        // 定稿：整轮只有一个 ToolCall，参数已是对象。
        let calls: Vec<&ToolCall> = events
            .iter()
            .filter_map(|item| match item {
                Item::Event(StreamEvent::End {
                    content: AssistantContent::ToolCall(call),
                    ..
                }) => Some(call),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1, "分片只应该定稿一次：{events:?}");
        assert_eq!(calls[0].function.name.as_str(), "add");
        assert_eq!(
            serde_json::Value::Object(calls[0].function.arguments.clone()),
            json!({"a": 1, "b": 2})
        );
        assert_eq!(run.end, End::Answer);
    }

    /// `Item::Unknown` 是厂商私有载荷，不吞，按原顺序透传给回调。
    #[tokio::test]
    async fn 未知载荷原样透传() {
        let payload = json!({"vendor_item": {"kind": "search"}});
        let model = MockCompletionModel::from_stream_turns([turn([
            MockStreamEvent::text("先"),
            MockStreamEvent::Unknown(payload.clone()),
            MockStreamEvent::text("答"),
        ])]);
        let context = Context::from_messages([Message::user("问")]).await;

        let (run, _ctx, events) = go_streaming(Inference::new(model, context)).await;

        let unknowns: Vec<&serde_json::Value> = events
            .iter()
            .filter_map(|item| match item {
                Item::Unknown(unknown) => Some(unknown.value()),
                _ => None,
            })
            .collect();
        assert_eq!(unknowns, vec![&payload]);

        // 位置也在：文本在前，载荷在中，文本在后。
        let order: Vec<&str> = events
            .iter()
            .map(|item| match item {
                Item::Event(StreamEvent::Text { .. }) => "text",
                Item::Unknown(_) => "unknown",
                Item::Event(_) => "other",
            })
            .collect();
        let middle: Vec<&str> = order
            .iter()
            .copied()
            .filter(|kind| *kind != "other")
            .collect();
        assert_eq!(middle, vec!["text", "unknown", "text"]);
        assert_eq!(run.answer().unwrap(), "先答");
    }

    /// 两步推理：两次请求，两个步骤，用量累加。
    #[tokio::test]
    async fn 两步推理的请求数与用量() {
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
            Inference::new(
                model.clone(),
                Context::from_messages([Message::user("加")]).await,
            )
            .with_tools([adder()]),
        )
        .await;

        assert_eq!(model.requests().len(), 2, "两步就该发两次请求");

        // part 编号在每次回复里从 0 起。所以第一个 Start 的 part 为 0，
        // 这是流里唯一能用的步界信号：两步就有两个 part 0。
        let starts: Vec<usize> = events
            .iter()
            .filter_map(|item| match item {
                Item::Event(StreamEvent::Start { part, .. }) => Some(part.index()),
                _ => None,
            })
            .collect();
        assert_eq!(starts, vec![0, 0], "实得 {events:?}");

        assert_eq!(run.steps.len(), 2);
        assert_eq!(run.usage.total_tokens, Some(30));
        assert_eq!(run.usage.input_tokens, Some(20));
        assert_eq!(run.usage.output_tokens, Some(10));
        assert_eq!(run.steps[0].tools.len(), 1, "第一步要了并跑了一个工具");
        assert!(run.steps[1].tools.is_empty());
        assert_eq!(run.tool_results().count(), 1);
        assert_eq!(run.end, End::Answer);
    }

    /// 工具结果在下一步的流开始前交给 `on_tool`，顺序与调用一致。
    #[tokio::test]
    async fn 工具结果在下一步流之前回调() {
        let model = MockCompletionModel::from_stream_turns([
            turn([
                MockStreamEvent::tool_call("call_1", "add", json!({"a": 1, "b": 2})),
                MockStreamEvent::tool_call("call_2", "add", json!({"a": 3, "b": 4})),
            ]),
            turn([MockStreamEvent::text("7")]),
        ]);
        let context = Context::from_messages([Message::user("加")]).await;
        let mut inference = Inference::new(model, context).with_tools([adder()]);
        // 两个回调同时拿着同一份记录，所以用能跨线程的互斥量。
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let events = order.clone();
        let tools = order.clone();

        let run = inference
            .run_streaming_with_tools(
                move |item| {
                    if let Item::Event(StreamEvent::Text { text, .. }) = item {
                        events.lock().unwrap().push(format!("text:{text}"));
                    }
                },
                move |result| {
                    let text = result.content[0].as_text().unwrap_or_default().to_string();
                    tools.lock().unwrap().push(format!("tool:{text}"));
                },
            )
            .await
            .unwrap();

        // 两条结果先到，且按调用顺序；下一步的文本最后到。
        assert_eq!(
            order.lock().unwrap().as_slice(),
            ["tool:3", "tool:7", "text:7"]
        );
        assert_eq!(run.tool_results().count(), 2);
    }

    /// 流没有收尾帧：报模型错误，上下文不新增助手消息。
    #[tokio::test]
    async fn 流没有收尾时报错且不写回上下文() {
        let model = MockCompletionModel::from_stream_turns([vec![MockStreamEvent::text("半截")]]);
        let context: Context = Context::from_messages([Message::user("问")]).await;
        let mut inference = Inference::new(model, context);
        let mut events = Vec::new();

        let error = inference
            .run_streaming(|item| events.push(item))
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
        // 报错前已经到达的增量照样回调过，只是没有定稿。
        assert_eq!(texts(&events), "半截");
    }

    /// 取消在开始前就置位：不请求模型，返回中断，上下文不新增助手消息。
    #[tokio::test]
    async fn 开始前取消就不请求模型() {
        let model =
            MockCompletionModel::from_stream_turns([turn([MockStreamEvent::text("不该出现")])]);
        let cancel = Cancel::new();
        cancel.cancel();

        let (run, ctx) = go(Inference::new(
            model.clone(),
            Context::from_messages([Message::user("问")]).await,
        )
        .with_cancel(cancel))
        .await;

        assert_eq!(run.end, End::Cancelled);
        assert!(run.steps.is_empty());
        assert_eq!(model.requests().len(), 0, "取消后不该请求模型");
        assert_eq!(ctx.len(), 1, "上下文不该新增助手消息");
        assert!(
            !ctx.messages()
                .iter()
                .any(|message| matches!(message, Message::Assistant(_)))
        );
    }

    /// 流式回调里置位取消：当前这轮收手，半截回复不入栈，上下文还能继续用。
    #[tokio::test]
    async fn 流式回调里取消就收手() {
        let model = MockCompletionModel::from_stream_turns([
            turn([MockStreamEvent::text("说到一半")]),
            turn([MockStreamEvent::text("第二轮不该开始")]),
        ]);
        let cancel = Cancel::new();
        let mut inference = Inference::new(
            model.clone(),
            Context::from_messages([Message::user("问")]).await,
        )
        .with_cancel(cancel.clone());
        let mut events = Vec::new();

        let run = inference
            .run_streaming(|item| {
                // 文本已经交出去过，此处取消才能验「半截不入栈」。
                if matches!(item, Item::Event(StreamEvent::Text { .. })) {
                    cancel.cancel();
                }
                events.push(item);
            })
            .await
            .expect("取消不是错误");

        assert_eq!(run.end, End::Cancelled);
        assert!(run.steps.is_empty(), "半截回复不入栈");
        assert_eq!(model.requests().len(), 1, "取消后不该进入第二轮");
        assert_eq!(texts(&events), "说到一半");
        assert_eq!(inference.context().len(), 1, "上下文停在提问上");

        // 上下文可以继续用。
        inference
            .context_mut()
            .push(Message::user("换个问法"))
            .await;
        assert_eq!(inference.context().len(), 2);
    }

    /// 工具结果写回之后取消：在步界收手，已执行的调用不失。
    #[tokio::test]
    async fn 工具结果之后取消就在步界收手() {
        let model = MockCompletionModel::from_stream_turns([
            turn([MockStreamEvent::tool_call(
                "call_1",
                "add",
                json!({"a": 1, "b": 2}),
            )]),
            turn([MockStreamEvent::text("第二轮不该开始")]),
        ]);
        let cancel = Cancel::new();
        let mut inference = Inference::new(
            model.clone(),
            Context::from_messages([Message::user("加")]).await,
        )
        .with_cancel(cancel.clone())
        .with_tools([adder()]);

        let run = inference
            .run_streaming_with_tools(|_| {}, |_| cancel.cancel())
            .await
            .expect("取消不是错误");

        assert_eq!(run.end, End::Cancelled);
        assert_eq!(model.requests().len(), 1, "不该进入第二轮");
        assert_eq!(run.steps.len(), 1);
        assert!(!run.steps[0].tools[0].is_error, "已执行的工具结果照常写回");
        // 提问、回复、工具结果都在。
        assert_eq!(inference.context().len(), 3);

        inference.context_mut().push(Message::user("再问")).await;
        assert_eq!(inference.context().len(), 4);
    }

    /// 没执行的调用补一条中断结果，调用与结果数量才相等。
    #[test]
    fn 中断结果是一条错误() {
        let result = interrupted();
        assert!(result.is_error(), "中断要算失败结果");
        assert_eq!(result.output().as_text(), Some("已中断，未执行"));
    }
}
