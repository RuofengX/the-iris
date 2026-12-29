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
//! 不复用通用 agent 运行时那套做法：那种 `Agent` 自带消息历史，历史才是它的状态。
//! 本项目的约束相反，上下文是唯一状态，所以循环自己写。循环短，换来可审计、可重放。
//!
//! # 不变量
//!
//! - 模型回复整块入栈。思考块与厂商原生块都在，下一轮才能被正确重放。
//! - 工具失败不中断推理。失败作为错误结果回填，模型据此改主意。
//! - 回复里的每条工具调用都有一条工具结果。这一轮失败或没有可用的工具时，
//!   调用不执行，但照样补一条错误结果，不留没有回应的调用。
//! - 工具名唯一。重名不静默取舍，`run*` 开始前检查并报 [`InferError::DuplicateTool`]。
//! - 不设步数、深度或超时硬上限。只通过 [`Cancel`] 在检查点与工具执行期间响应
//!   取消。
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
//! - 需要边跑边保存进度时用 [`Inference::with_step_hook`]：每个完成的 step 写回
//!   上下文后调用一次，拿到只读上下文。
//!
//! # 取消
//!
//! 取消是协作式的。[`Cancel`] 置位后推理在下一个检查点自己收手，
//! 上下文随返回值一起交回调用方。检查点有五类：每步开始、流里每收到一项之后、
//! 读完流收尾之前（`stream.finish()` 与取消竞争）、每次工具执行前后，以及工具
//! 执行期间（用 `select!` 等待取消，取消时 drop 工具 future 并为正在执行的调用补
//! 一条中断结果）。
//!
//! 收手时上下文保持自洽：已完成的回复整块入栈，半截回复不入栈，
//! 工具调用与工具结果数量相等。结束原因是 [`End::Cancelled`]。
//!
//! 取消时 drop 工具 future 不会等工具自己的收尾完成：例如 A2A 卡片工具会把
//! `CancelTask` 交给 Drop 守卫在后台补发，不等远端回应；推理这边只给它补一条
//! 中断结果。需要等取消确认时，直接调工具底层实现里的调用助手（见
//! [`crate::a2a::call`]）。
//!
//! # 工具上下文
//!
//! 每次执行工具都会建一个 `rig` 的 `ToolContext`：
//! - 设置了 [`TaskScope`] 时，把它作为可序列化的入站值注入，工具用
//!   `context.get::<TaskScope>()` 读取；
//! - 设置了 [`Cancel`] 时，把取消句柄作为运行时 scope 注入，需要取消能力的工具
//!   （如 A2A 卡片工具）用 `context.scope::<Cancel>()` 读取。运行时 scope 不参与
//!   序列化，也不进入 `TaskScope` 数据。

use std::collections::HashSet;
use std::sync::Arc;

use futures::StreamExt;
use rig_core::completion::message::{StopReason, ToolCall, ToolResult};
use rig_core::completion::{
    AssistantContent, AssistantMessage, CompletionRequest, Message, ToolDefinition, Usage,
};
use rig_core::operation::Completion;
use rig_core::streaming::{Item, StreamEvent};
use rig_core::tool::{
    ContextValue, DynamicTool, ToolContext, ToolExecutionError, ToolOutput,
    ToolResult as DispatchResult,
};
use rig_core::{DynModel, ProviderError};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::context::Context;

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
    /// 模型要调工具，但这次推理没有注册任何工具。这些调用各写了一条错误结果。
    UnresolvedToolCalls,
    /// 模型这一轮失败：被拒、被取消，或者输出被截断（[`StopReason::Length`]）
    /// 且没有工具调用。这一轮不会重放。
    ///
    /// 这一轮里的工具调用不执行，但同样各写了一条错误结果。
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

    /// 工具集合里有重名工具。工具名是模型调用时的唯一标识，重名不静默取舍。
    #[error("工具重名: {0}")]
    DuplicateTool(String),
}

impl From<ProviderError> for InferError {
    fn from(error: ProviderError) -> Self {
        Self::Model(Box::new(error))
    }
}

/// 取消句柄。置位后下一次检查点会结束推理，也可以 `cancelled().await` 等取消发生。
///
/// 直接转出 `tokio_util::sync::CancellationToken`，不自己拿原子加通知拼：
/// 句柄可以克隆，克隆共享同一个标记；已取消后再 `cancelled()` 也立刻返回。
/// 所以界面、推理任务与工具各持一份，谁置位另一方都能看到。
pub use tokio_util::sync::CancellationToken as Cancel;

/// 一次推理任务的作用域：只放可序列化的数据，不放开销、通道或原子。
///
/// 每次执行工具时自动注入 `ToolContext`（实现 `ContextValue`），工具用
/// `context.get::<TaskScope>()` / `context.require::<TaskScope>()` 读取。
/// 需要取消句柄这类运行时能力时，用 `ToolContext::scope::<Cancel>()` 读取
/// 推理注入的运行时 scope，不要把句柄塞进这个结构。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskScope {
    /// 当前推理所属的 A2A/图任务 id。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// 当前会话上下文 id。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    /// 父任务 id；顶层任务为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<String>,
    /// 服务端计算的调用深度；顶层任务为 0。
    #[serde(default)]
    pub depth: u32,
}

impl TaskScope {
    /// 一个空作用域。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置任务 id。
    pub fn task_id(mut self, task_id: impl Into<String>) -> Self {
        self.task_id = Some(task_id.into());
        self
    }

    /// 设置上下文 id。
    pub fn context_id(mut self, context_id: impl Into<String>) -> Self {
        self.context_id = Some(context_id.into());
        self
    }

    /// 设置父任务 id。
    pub fn parent_task_id(mut self, parent_task_id: impl Into<String>) -> Self {
        self.parent_task_id = Some(parent_task_id.into());
        self
    }

    /// 设置调用深度。
    pub fn depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }
}

impl ContextValue for TaskScope {
    const KEY: &'static str = "iris.task_scope";
}

/// 每个完成的 step 写回上下文后调用的回调。
///
/// 带 `Sync`：推理的 future 在 await 期间持有 `&Inference`。
/// 运行中「插话」（steer）队列：外部投递的用户消息在下一步请求模型前写入上下文，
/// 若当前正在流式生成则立即截断本段生成、带着插话进入下一轮模型调用。
#[derive(Debug, Clone, Default)]
pub struct SteerQueue {
    inner: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    notify: std::sync::Arc<tokio::sync::Notify>,
}

impl SteerQueue {
    /// 投递一条用户插话并唤醒正在流式读取的推理循环。
    pub fn push(&self, text: impl Into<String>) {
        let text = text.into();
        if text.trim().is_empty() {
            return;
        }
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(text);
        self.notify.notify_one();
    }

    /// 取走当前排队的全部插话。
    pub fn drain(&self) -> Vec<String> {
        std::mem::take(&mut *self.inner.lock().unwrap_or_else(|e| e.into_inner()))
    }

    async fn notified(&self) {
        self.notify.notified().await;
    }
}

type StepHook = Box<dyn FnMut(&Context) + Send + Sync>;

/// 一次推理的配置与执行者。
///
/// 模型来自 rig 的模型句柄，工具来自 rig 的 `DynamicTool`，对话状态是唯一的
/// [`Context`]。
pub struct Inference {
    model: DynModel<Completion>,
    tools: Vec<DynamicTool>,
    /// 这次推理的对话。推理只改它，不持有别的消息副本。
    context: Context,
    temperature: Option<f64>,
    /// 取消标记。没设置就一直跑到底。
    cancel: Option<Cancel>,
    /// 每次工具调用注入 `ToolContext` 的任务作用域。
    task_scope: Option<TaskScope>,
    /// 每个完成的 step 写回上下文后调用的回调。
    step_hook: Option<StepHook>,
    /// 可选的底层上下文折叠配置；开启后请求模型前用折叠视图并注入折叠工具。
    compact: Option<crate::compact::CompactConfig>,
    /// 可选的中途插话队列：在步间与流式读取中响应外部 steer 消息。
    steer: Option<SteerQueue>,
    /// 只在本次推理的模型请求消息列表中临时插入的附加系统指令，不写 `self.context`。
    ephemeral_system: Option<String>,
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

    /// 用模型与既有对话建一次推理。模型可以是厂商模型，也可以是测试用模型。
    pub fn new(model: impl Into<DynModel<Completion>>, context: Context) -> Self {
        Self {
            model: model.into(),
            tools: Vec::new(),
            context,
            temperature: None,
            cancel: None,
            task_scope: None,
            step_hook: None,
            compact: None,
            steer: None,
            ephemeral_system: None,
        }
    }

    /// 开启底层上下文折叠视图与原生折叠工具。
    ///
    /// 语义契约（由 core 折叠实现者完成循环接线）：
    /// - 原始 `self.context` 只追加、不被折叠改写；
    /// - 每次模型请求前用 `crate::compact::render_view(&self.context, &config)` 生成临时消息列表；
    /// - 合并 `crate::compact::compact_tools(config)` 到工具表并统一走重名检查；
    /// - `run_tool` 时通过 `context.with_scope(Arc::new(self.context.clone()))` 把原始上下文快照注入 ToolContext。
    pub fn with_compact(mut self, config: crate::compact::CompactConfig) -> Self {
        self.compact = Some(config);
        self
    }

    /// 设置本轮临时附加系统指令：每次构造模型请求时插在基础 system 消息之后。
    ///
    /// 它与 `with_compact` 的投影兼容（折叠先 `render_view`，再插入临时 system），
    /// 但绝不写入 `self.context`、`with_step_hook` 回调或持久化存储；下一轮不调用即消失。
    pub fn with_ephemeral_system(mut self, instructions: impl Into<String>) -> Self {
        self.ephemeral_system = Some(instructions.into());
        self
    }

    /// 这次推理的对话，只读。
    pub fn context(&self) -> &Context {
        &self.context
    }

    /// 这次推理的对话，可改。两次推理之间用它加新的提问。
    pub fn context_mut(&mut self) -> &mut Context {
        &mut self.context
    }

    /// 取出对话，结束这次推理。
    pub fn into_context(self) -> Context {
        self.context
    }

    /// 换上工具集合。
    ///
    /// 工具名必须唯一：重名不会静默保留第一份，`run` / `run_streaming` 开始前
    /// 检查并返回 [`InferError::DuplicateTool`]。
    pub fn with_tools(mut self, tools: impl IntoIterator<Item = DynamicTool>) -> Self {
        self.tools = tools.into_iter().collect();
        self
    }

    /// 设置采样温度。
    pub fn with_temperature(mut self, temperature: f64) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// 接上一个取消标记。
    ///
    /// 置位后推理在下一个检查点收手，正常返回 `Ok`，`run.end` 是
    /// [`End::Cancelled`]。上下文不受影响，随返回值一起交回。
    /// 工具执行期间也会监听同一个标记：取消时 drop 工具 future，并给正在执行的
    /// 调用写回一条中断结果。
    pub fn with_cancel(mut self, cancel: Cancel) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// 设置每次工具调用注入的任务作用域。
    pub fn with_task_scope(mut self, scope: TaskScope) -> Self {
        self.task_scope = Some(scope);
        self
    }

    /// 接上一个 step 回调：每个完成的 step 写回上下文之后调用一次。
    ///
    /// 回调拿到只读上下文，此时这一轮的回复与工具结果都已入栈，下一步还没开始，
    /// 所以可以在这里保存进度（例如落盘），推理中途被打断也不丢已完成的步骤。
    /// 回调在推理任务上同步调用，不要在里面长时间阻塞；要写盘就在回调里投递，
    /// 由别的任务完成。
    pub fn with_step_hook(mut self, hook: impl FnMut(&Context) + Send + Sync + 'static) -> Self {
        self.step_hook = Some(Box::new(hook));
        self
    }

    /// 注入中途插话（steer）队列：流式输出中收到插话会立即截断当前流并进入下一步推理。
    pub fn with_steer(mut self, queue: SteerQueue) -> Self {
        self.steer = Some(queue);
        self
    }

    /// 记下已完成的一步，并把它交给 step 回调。
    fn record_step(&mut self, run: &mut Run, step: Step) {
        run.steps.push(step);
        if let Some(hook) = &mut self.step_hook {
            hook(&self.context);
        }
    }

    /// 是否已被要求取消。没有设置标记时永远为假。
    fn cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(Cancel::is_cancelled)
    }

    /// 把队列中的插话作为普通用户消息写回上下文并通过 step_hook 触发持久化。
    async fn apply_steers(&mut self) {
        let Some(steer) = &self.steer else { return };
        let texts = steer.drain();
        if texts.is_empty() {
            return;
        }
        for text in texts {
            self.context.push(Message::user(text)).await;
        }
        if let Some(hook) = &mut self.step_hook {
            hook(&self.context);
        }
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
        // 开启底层折叠时合并折叠工具；合并后统一做工具重名检查。
        let effective_tools: Vec<DynamicTool> = match &self.compact {
            Some(config) if config.enabled => {
                let mut merged = self.tools.clone();
                merged.extend(crate::compact::compact_tools(config.clone()));
                merged
            }
            _ => self.tools.clone(),
        };
        // 工具重名是配置错误：在请求模型之前就报出来，不静默保留其中一份。
        if let Some(name) = duplicate_tool(&effective_tools) {
            return Err(InferError::DuplicateTool(name));
        }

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
            // 步间 steer 检查：上一步工具执行期间收到的插话直接并入上下文再请求模型。
            self.apply_steers().await;
            // 步界检查点。上一轮的回复与工具结果已经写回，此处收手不留半截。
            if self.cancelled() {
                run.end = End::Cancelled;
                return Ok(run);
            }

            let mut partial_text = String::new();
            let mut steered = false;

            // 流只用于显示。定稿、用量、来源都从结束帧取，与一次性路径同源。
            let mut stream = self.model.stream(self.request(&effective_tools))?;
            // 模型没有输出时也要能被取消：读下一项与收尾都跟取消竞争。
            loop {
                let item = match (&self.cancel, &self.steer) {
                    (Some(cancel), Some(steer)) => tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            run.end = End::Cancelled;
                            return Ok(run);
                        }
                        _ = steer.notified() => {
                            steered = true;
                            break;
                        }
                        item = stream.next() => item,
                    },
                    (Some(cancel), None) => tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            run.end = End::Cancelled;
                            return Ok(run);
                        }
                        item = stream.next() => item,
                    },
                    (None, Some(steer)) => tokio::select! {
                        biased;
                        _ = steer.notified() => {
                            steered = true;
                            break;
                        }
                        item = stream.next() => item,
                    },
                    (None, None) => stream.next().await,
                };
                let Some(item) = item else { break };
                if let Ok(rig_core::streaming::Item::Event(
                    rig_core::streaming::StreamEvent::Text { text, .. },
                )) = &item
                {
                    partial_text.push_str(text);
                }
                on_event(item?);
                // 每收到一项再查一次；取消时半截回复不入栈。
                if self.cancelled() {
                    run.end = End::Cancelled;
                    return Ok(run);
                }
            }
            if steered {
                // steer 截断当前流：已流出的半截纯文本作为 assistant 消息保留入栈，
                // 再写入插话消息并持久化，然后带着完整上下文进入下一轮模型调用。
                drop(stream);
                if !partial_text.trim().is_empty() {
                    self.context.push(Message::assistant(partial_text)).await;
                }
                self.apply_steers().await;
                continue;
            }
            let response = match &self.cancel {
                Some(cancel) => tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        run.end = End::Cancelled;
                        return Ok(run);
                    }
                    // 收尾也跟取消竞争：rig 现在读完流后 finish 立即完成，但仍
                    // 把这一步当检查点，上游改成收尾还要等 I/O 时不会漏取消。
                    response = stream.finish() => response?,
                },
                None => stream.finish().await?,
            };
            // rig 0.47 的 Usage 加法会把未报告用量的一轮标成 incomplete；保持
            // 原有累计行为，只累加真正报告了用量的一轮。
            if response.usage.is_reported() {
                run.usage += response.usage;
            }

            let stop = response.stop();
            let reply = response.choice;
            let calls = tool_calls(&reply);

            // 回复整块入栈：思考、原生块、来源、结束原因都留着。
            let assistant = AssistantMessage::new(reply.clone())
                .with_origin(response.origin)
                .with_stop(stop.clone());
            self.context.push(Message::Assistant(assistant)).await;

            // 这一轮结束、但回复里的调用不会执行：模型失败，输出被截断且没有
            // 工具调用，或一个工具都没注册。回复已经入栈，所以照样给每条调用
            // 写一条错误结果，调用与结果数量才相等。
            let refused = if stop.is_failure() {
                Some((End::Failed(stop.clone()), "模型这一轮失败，工具未执行"))
            } else if matches!(stop, StopReason::Length) && calls.is_empty() {
                Some((
                    End::Failed(stop.clone()),
                    "模型输出被截断（达到输出长度上限），工具未执行",
                ))
            } else if effective_tools.is_empty() && !calls.is_empty() {
                Some((End::UnresolvedToolCalls, "这次推理没有可用工具"))
            } else {
                None
            };
            if let Some((end, reason)) = refused {
                let unexecuted = DispatchResult::failed(ToolExecutionError::other(reason));
                let results = calls.iter().map(|call| call.answer(&unexecuted)).collect();
                let step = settle(&mut self.context, reply, stop, results, &mut on_tool).await;
                self.record_step(&mut run, step);
                run.end = end;
                return Ok(run);
            }

            if calls.is_empty() {
                run.end = End::Answer;
                let step = settle(&mut self.context, reply, stop, Vec::new(), &mut on_tool).await;
                self.record_step(&mut run, step);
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
                    let outcome = self.run_tool(call, &effective_tools).await;
                    stopped = self.cancelled();
                    outcome
                };
                results.push(call.answer(&outcome));
            }
            let step = settle(&mut self.context, reply, stop, results, &mut on_tool).await;
            self.record_step(&mut run, step);
            if stopped {
                run.end = End::Cancelled;
                return Ok(run);
            }
        }

        // 循环只在模型给出回答、失败、或没有工具可用时退出。
    }

    /// 按当前上下文拼一个请求（开启折叠时只替换本次临时视图，不改写原始上下文）。
    fn request(&self, tools: &[DynamicTool]) -> CompletionRequest {
        let mut messages = match &self.compact {
            Some(config) if config.enabled => crate::compact::render_view(&self.context, config),
            _ => self.context.messages().to_vec(),
        };
        if let Some(extra) = self
            .ephemeral_system
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let position = messages
                .iter()
                .position(|message| matches!(message, Message::System { .. }))
                .map_or(0, |index| index + 1);
            messages.insert(position, Message::system(extra.to_string()));
        }
        CompletionRequest::from(messages)
            .tools(self.definitions(tools))
            .temperature(self.temperature)
    }

    /// 工具定义，顺序与注册一致。
    fn definitions(&self, tools: &[DynamicTool]) -> Vec<ToolDefinition> {
        tools.iter().map(DynamicTool::definition).collect()
    }

    /// 执行一次工具调用。失败也给出结果，交给模型判断。
    ///
    /// 每次调用新建 `ToolContext`：任务作用域作为可序列化的入站值注入，取消句柄
    /// 作为运行时 scope 注入。等待工具执行时用 `select!` 监听取消；取消时 drop
    /// 工具 future，并给这一条调用返回中断结果，保证调用与结果数量相等。
    async fn run_tool(&self, call: &ToolCall, tools: &[DynamicTool]) -> DispatchResult {
        let name = call.function.name.as_str();
        if let Some(invalid) = &call.function.invalid_arguments {
            return DispatchResult::failed(ToolExecutionError::other(format!(
                "参数不是 JSON 对象: {invalid}"
            )));
        }
        let Some(tool) = tools.iter().find(|tool| tool.name().as_str() == name) else {
            return DispatchResult::failed(ToolExecutionError::not_found(format!(
                "没有名为 {name} 的工具"
            )));
        };

        // 工具名在 `run*` 开头已验过唯一，所以这里找到的就是唯一一份。
        let mut context = ToolContext::new();
        if let Some(scope) = &self.task_scope
            && let Err(error) = context.insert(scope.clone())
        {
            return DispatchResult::failed(ToolExecutionError::other(format!(
                "注入任务作用域失败: {error}"
            )));
        }
        if let Some(cancel) = &self.cancel {
            context = context.with_scope(Arc::new(cancel.clone()));
        }
        if self.compact.as_ref().is_some_and(|c| c.enabled) {
            // 向折叠工具注入当前原始上下文只读快照（运行时 scope，不序列化）。
            context = context.with_scope(Arc::new(self.context.clone()));
        }

        let arguments = call.function.arguments_value();
        let running = tool.run_with(&mut context, arguments);
        enum ToolOutcome {
            Finished(Result<ToolOutput, ToolExecutionError>),
            Cancelled,
        }
        let outcome = match &self.cancel {
            Some(cancel) => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => ToolOutcome::Cancelled,
                    result = running => ToolOutcome::Finished(result),
                }
            }
            None => ToolOutcome::Finished(running.await),
        };
        match outcome {
            ToolOutcome::Cancelled => cancelled_running(),
            ToolOutcome::Finished(Ok(output)) => DispatchResult::success(output),
            ToolOutcome::Finished(Err(error)) => DispatchResult::failed(error),
        }
    }
}

/// 找出第一个重名的工具名。
///
/// 工具名是模型调用时的唯一标识，重名会让定义重复、执行只能命中一份。
fn duplicate_tool(tools: &[DynamicTool]) -> Option<String> {
    let mut seen = HashSet::new();
    tools
        .iter()
        .map(|tool| tool.name().as_str().to_string())
        .find(|name| !seen.insert(name.clone()))
}

/// 写好一步的工具结果：写回上下文、交给回调，并记成一步。
///
/// 没有结果时不写工具结果消息，也不回调：没有要回应的调用。
/// 结果先入栈再回调，所以回调收到它时，下一步的流还没开始。
async fn settle<G>(
    context: &mut Context,
    reply: Vec<AssistantContent>,
    stop: StopReason,
    results: Vec<ToolResult>,
    on_tool: &mut G,
) -> Step
where
    G: FnMut(&ToolResult) + Send,
{
    if !results.is_empty() {
        context.push(Message::tool_results(results.clone())).await;
        for result in &results {
            on_tool(result);
        }
    }
    Step {
        reply,
        stop,
        tools: results,
    }
}

/// 取消后还没执行的工具调用，结果用这一条顶替。
///
/// 上下文里调用与结果数量必须相等，否则下一次请求会被厂商拒绝。
fn interrupted() -> DispatchResult {
    DispatchResult::failed(ToolExecutionError::other("已中断，未执行"))
}

/// 正在执行的工具调用被取消时，写回的结果。
///
/// 工具 future 已被 drop；这条结果与工具调用配对，模型下一轮能看到发生了什么。
fn cancelled_running() -> DispatchResult {
    DispatchResult::failed(ToolExecutionError::other("已取消，工具执行被中断"))
}

/// 上下文能不能立刻推理。返回 true 表示已经有回答，这次不用跑。
///
/// 失败停止（[`StopReason::Error`] / [`StopReason::Aborted`]）与被截断
/// （[`StopReason::Length`]）的回复不算答案：那一轮已经写进上下文，但调用方
/// 重试时应当再请求模型，而不是把半成品当成已完成。
fn already_answered(ctx: &Context) -> Result<bool, InferError> {
    match ctx.messages().last() {
        None => Err(InferError::EmptyContext),
        Some(Message::User { .. }) => Ok(false),
        Some(Message::Assistant(assistant)) => Ok(!matches!(
            &assistant.stop,
            Some(StopReason::Error(_) | StopReason::Aborted(_) | StopReason::Length)
        )),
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use rig_core::completion::message::{ToolName, ToolResultContent};
    use rig_core::completion::{AssistantContent, FinishReason, Message, Usage};
    use rig_core::operation::Finish;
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
    async fn go(mut inference: Inference) -> (Run, Context) {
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

    /// 一轮被输出长度截断的流式回复：结束帧的停止原因是 `Length`。
    fn truncated(mut events: Vec<MockStreamEvent>) -> Vec<MockStreamEvent> {
        events.push(MockStreamEvent::FinalResponse(Finish {
            reason: Some(FinishReason::Length),
            ..Finish::default()
        }));
        events
    }

    /// 测试用：跑一次推理并收集回调收到的全部流项。
    async fn go_streaming(mut inference: Inference) -> (Run, Context, Vec<Item<StreamEvent>>) {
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
        assert!(matches!(ctx[1], Message::Assistant(_)));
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
        assert_eq!(ctx[2].results().count(), 1, "工具结果写回上下文");
        assert!(
            !ctx[2].results().next().unwrap().is_error,
            "成功的工具结果不是错误"
        );

        // 第二次请求带上了工具结果与工具表。
        let requests = model.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].chat_history.len(), 1);
        assert_eq!(requests[1].chat_history.len(), 3);
        assert_eq!(requests[1].tools.len(), 1);
        assert_eq!(requests[1].tools[0].name, ToolName::new("add").unwrap());
    }

    #[tokio::test]
    async fn step_回调拿到每步写完的上下文() {
        let model = MockCompletionModel::from_stream_turns([
            turn([MockStreamEvent::tool_call(
                "call_1",
                "add",
                json!({"a": 1, "b": 2}),
            )]),
            turn([MockStreamEvent::text("等于 3。")]),
        ]);
        let seen = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
        let recorded = Arc::clone(&seen);
        let mut inference = Inference::new(
            model,
            Context::from_messages([Message::user("1 加 2 是多少")]).await,
        )
        .with_tools([adder()])
        .with_step_hook(move |context| {
            recorded.lock().expect("记录锁").push(context.len());
        });

        let run = inference.run().await.expect("推理不该失败");
        assert_eq!(run.steps.len(), 2);
        // 第一步（回复 + 工具结果）后 3 条，第二步（回复）后 4 条。
        assert_eq!(*seen.lock().expect("记录锁"), vec![3, 4]);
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
        let result = ctx[2].results().next().expect("工具结果在上下文里");
        assert!(result.is_error);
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
        assert_eq!(run.text(), "先算");

        // 回复里的调用不执行，但结果照样写回：上下文里调用与结果数量相等。
        assert_eq!(run.steps[0].tools.len(), 1, "调用要配一条结果");
        assert!(run.steps[0].tools[0].is_error);
        assert_eq!(
            run.steps[0].tools[0].content[0].as_text(),
            Some("这次推理没有可用工具")
        );
        assert_eq!(ctx.len(), 3, "用户、模型回复、工具结果");
        let results: Vec<_> = ctx[2].results().collect();
        assert_eq!(results.len(), 1);
        assert!(results[0].is_error);
        assert_eq!(results[0].name, ToolName::new("add").unwrap());
    }

    #[tokio::test]
    async fn 模型失败时调用也配平() {
        // 回复里带工具调用，但结束帧报了错：这一轮失败，调用不执行。
        let failed = Finish {
            error: Some("厂商拒绝了".to_string()),
            ..Finish::default()
        };
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::tool_call("call_1", "add", json!({"a": 1, "b": 2})),
            MockStreamEvent::FinalResponse(failed),
        ]]);
        let (run, ctx) = go(Inference::new(
            model,
            Context::from_messages([Message::user("加")]).await,
        )
        .with_tools([adder()]))
        .await;

        assert!(matches!(run.end, End::Failed(_)), "实际: {:?}", run.end);
        assert_eq!(run.steps.len(), 1);
        assert_eq!(run.steps[0].tools.len(), 1, "调用要配一条结果");
        assert!(run.steps[0].tools[0].is_error);
        assert_eq!(
            run.steps[0].tools[0].content[0].as_text(),
            Some("模型这一轮失败，工具未执行")
        );
        assert_eq!(ctx.len(), 3, "用户、模型回复、工具结果");
        let results: Vec<_> = ctx[2].results().collect();
        assert_eq!(results.len(), 1, "失败也要写回工具结果");
        assert!(results[0].is_error);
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
        match &ctx[1] {
            Message::Assistant(assistant) => assert!(
                assistant.content.iter().any(|block| matches!(
                    block,
                    AssistantContent::Reasoning(reasoning) if reasoning.text == "先想一下。"
                )),
                "思考块应该入栈"
            ),
            other => panic!("期望回答消息，实得 {other:?}"),
        }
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
    async fn 失败轮次不当作已回答且可以重试() {
        for stop in [
            StopReason::Error("厂商失败".into()),
            StopReason::Aborted("调用方中止".into()),
        ] {
            let model = MockCompletionModel::from_stream_turns([turn([MockStreamEvent::text(
                "重试的答案",
            )])]);
            let failed = Message::Assistant(
                AssistantMessage::new(vec![AssistantContent::text("半截")]).with_stop(stop.clone()),
            );
            let context = Context::from_messages([Message::user("问"), failed]).await;

            let (run, _ctx) = go(Inference::new(model.clone(), context)).await;
            assert_eq!(run.end, End::Answer, "停止原因 {stop:?}");
            assert_eq!(run.answer().unwrap(), "重试的答案");
            assert_eq!(model.requests().len(), 1, "失败轮次应重新请求模型");
        }
    }

    #[tokio::test]
    async fn 被截断且没有工具调用算失败() {
        let model =
            MockCompletionModel::from_stream_turns([truncated(vec![MockStreamEvent::text(
                "半截",
            )])]);
        let mut inference = Inference::new(
            model.clone(),
            Context::from_messages([Message::user("写长文")]).await,
        );

        let run = inference.run().await.unwrap();
        assert_eq!(run.end, End::Failed(StopReason::Length));
        assert_eq!(run.steps.len(), 1);
        assert_eq!(run.steps[0].stop, StopReason::Length);
        assert!(run.steps[0].tools.is_empty());
        assert_eq!(model.requests().len(), 1, "截断算失败，不重放也不续跑");
        let last = inference.context().messages().last().unwrap();
        assert!(
            matches!(last, Message::Assistant(message) if message.stop == Some(StopReason::Length)),
            "截断的回复仍整块入栈"
        );
    }

    #[tokio::test]
    async fn 被截断但有工具调用时照常执行() {
        let model = MockCompletionModel::from_stream_turns([
            truncated(vec![MockStreamEvent::tool_call(
                "call_1",
                "add",
                json!({"a": 1, "b": 2}),
            )]),
            turn([MockStreamEvent::text("等于 3。")]),
        ]);
        let (run, _ctx) = go(Inference::new(
            model.clone(),
            Context::from_messages([Message::user("加")]).await,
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
    async fn 工具重名直接报配置错误() {
        let model = MockCompletionModel::from_stream_turns(Vec::<Vec<MockStreamEvent>>::new());
        let mut inference =
            Inference::new(model, Context::from_messages([Message::user("你好")]).await)
                .with_tools([adder(), adder()]);

        let error = inference.run().await.unwrap_err();
        assert!(
            matches!(&error, InferError::DuplicateTool(name) if name == "add"),
            "实际: {error:?}"
        );
        // 没请求模型，上下文原样。
        assert_eq!(inference.context().len(), 1);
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
        let context = Context::from_messages([Message::user("问")]).await;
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

    /// 取消 token 已置位时再次 `run`：同样不请求模型、不调 step 回调。
    #[tokio::test]
    async fn 已取消的句柄再次运行仍立即收手() {
        let model =
            MockCompletionModel::from_stream_turns([turn([MockStreamEvent::text("不该出现")])]);
        let cancel = Cancel::new();
        cancel.cancel();
        let hook_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recorded = Arc::clone(&hook_calls);
        let mut inference = Inference::new(
            model.clone(),
            Context::from_messages([Message::user("问")]).await,
        )
        .with_cancel(cancel)
        .with_step_hook(move |_context| {
            recorded.fetch_add(1, Ordering::SeqCst);
        });

        for _ in 0..2 {
            let run = inference.run().await.expect("取消不是错误");
            assert_eq!(run.end, End::Cancelled);
            assert!(run.steps.is_empty());
        }
        assert_eq!(model.requests().len(), 0, "已取消时两次都不该请求模型");
        assert_eq!(
            hook_calls.load(Ordering::SeqCst),
            0,
            "没有完成的步就不该调 step 回调"
        );
        assert_eq!(inference.context().len(), 1, "上下文原样不动");
    }

    /// `FinishReason::Stop` 但回复里带工具调用：rig 把停止原因归一成 `ToolUse`，
    /// 推理照常执行工具并进入下一轮，最终仍是 `End::Answer`。
    #[tokio::test]
    async fn finish_reason_为_stop_但带工具调用时照常执行工具() {
        let stop_then_tool = vec![
            MockStreamEvent::tool_call("call_1", "add", json!({"a": 1, "b": 2})),
            MockStreamEvent::FinalResponse(Finish {
                reason: Some(FinishReason::Stop),
                ..Finish::default()
            }),
        ];
        let model = MockCompletionModel::from_stream_turns([
            stop_then_tool,
            turn([MockStreamEvent::text("等于 3。")]),
        ]);
        let (run, ctx) = go(Inference::new(
            model.clone(),
            Context::from_messages([Message::user("加")]).await,
        )
        .with_tools([adder()]))
        .await;

        assert_eq!(run.end, End::Answer);
        assert_eq!(run.steps.len(), 2, "工具执行后还要再跑一轮");
        assert_eq!(
            run.steps[0].stop,
            StopReason::ToolUse,
            "带工具调用时 rig 把 Stop 归一成 ToolUse"
        );
        assert!(!run.steps[0].tools[0].is_error, "工具应真的被执行");
        assert_eq!(
            run.steps[0].tools[0].content,
            vec![ToolResultContent::text("3")]
        );
        assert_eq!(run.answer().unwrap(), "等于 3。");
        assert_eq!(model.requests().len(), 2);
        assert_eq!(ctx.len(), 4);
    }

    /// 取消发生在步界：已完成的步照常记下并调用 step 回调，然后收手。
    #[tokio::test]
    async fn 取消的步也写回并调用_step_回调() {
        let model = MockCompletionModel::from_stream_turns([
            turn([MockStreamEvent::tool_call(
                "call_1",
                "add",
                json!({"a": 1, "b": 2}),
            )]),
            turn([MockStreamEvent::text("第二轮不该开始")]),
        ]);
        let seen = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
        let recorded = Arc::clone(&seen);
        let cancel = Cancel::new();
        let mut inference = Inference::new(
            model.clone(),
            Context::from_messages([Message::user("加")]).await,
        )
        .with_tools([adder()])
        .with_cancel(cancel.clone())
        .with_step_hook(move |context| {
            recorded.lock().expect("记录锁").push(context.len());
        });

        // 工具结果写回时（on_tool 回调里）取消：这一轮仍然算一步并回调。
        let run = inference
            .run_streaming_with_tools(|_| {}, |_| cancel.cancel())
            .await
            .expect("取消不是错误");
        assert_eq!(run.end, End::Cancelled);
        assert_eq!(run.steps.len(), 1);
        assert_eq!(
            *seen.lock().expect("记录锁"),
            vec![3],
            "取消的步也要调用 step 回调"
        );
        assert_eq!(model.requests().len(), 1, "不该进入第二轮");
    }

    /// 模型流一直挂在等第一项时取消：同样立刻收手，不写回半截回复。
    #[tokio::test]
    async fn 模型还没吐字时取消也立即收手() {
        use crate::config::{Provider, build_model};

        // 只接连接、从不回话的假端点：让模型流悬在等响应上。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let key_file =
            std::env::temp_dir().join(format!("the-iris-infer-silent-key-{}", std::process::id()));
        std::fs::write(&key_file, "test-key\n").unwrap();
        let provider = Provider {
            model: "silent".to_string(),
            base_url: Some(format!("http://{addr}/v1")),
            api_key_file: Some(key_file.display().to_string()),
            api_key_env: "IRIS_TEST_KEY_ABSENT".to_string(),
            timeout_secs: 0,
        };
        let model = build_model(&provider, &std::collections::BTreeMap::new(), "").unwrap();
        let cancel = Cancel::new();
        let mut inference =
            Inference::new(model, Context::from_messages([Message::user("问")]).await)
                .with_cancel(cancel.clone());
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            trigger.cancel();
        });

        let started = std::time::Instant::now();
        let run = inference.run().await.expect("取消不是错误");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "取消应在等模型时立刻收手，耗时 {:?}",
            started.elapsed()
        );
        assert_eq!(run.end, End::Cancelled);
        assert!(run.steps.is_empty(), "半截回复不入栈");
        assert_eq!(inference.context().len(), 1, "上下文停在提问上");
        silent.abort();
        let _ = std::fs::remove_file(&key_file);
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

        let running = cancelled_running();
        assert!(running.is_error());
        assert_eq!(running.output().as_text(), Some("已取消，工具执行被中断"));
    }

    #[tokio::test]
    async fn 未报告用量不污染累计用量() {
        let model = MockCompletionModel::from_stream_turns([turn([MockStreamEvent::text("答")])]);
        let (run, _ctx) = go(Inference::new(
            model,
            Context::from_messages([Message::user("问")]).await,
        ))
        .await;
        assert_eq!(run.usage, Usage::default());
        assert!(run.usage.tokens_complete());
    }

    #[tokio::test]
    async fn 取消通知可等待() {
        let cancel = Cancel::new();
        assert!(!cancel.is_cancelled());

        let waiter = cancel.clone();
        let waiting = async move { waiter.cancelled().await };
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut waiting)
                .await
                .is_err(),
            "未取消时不应立即完成"
        );

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), &mut waiting)
            .await
            .expect("取消后应很快唤醒");
        assert!(cancel.is_cancelled());

        // 已经取消的句柄再等待也立即返回。
        tokio::time::timeout(Duration::from_millis(50), cancel.cancelled())
            .await
            .expect("已取消应立即返回");
    }

    /// 工具 sleep 时取消：立刻收手，drop 工具 future，并给正在执行的调用写回配对结果。
    #[tokio::test]
    async fn 工具执行期间取消立即返回并配平() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let tool_dropped = dropped.clone();
        let slow = DynamicTool::new(
            ToolName::new("slow").unwrap(),
            "慢工具",
            json!({"type": "object"}),
            move |_arguments: serde_json::Value| -> WasmBoxedFuture<
                'static,
                Result<ToolOutput, ToolExecutionError>,
            > {
                let tool_dropped = tool_dropped.clone();
                Box::pin(async move {
                    let _guard = DropFlag(tool_dropped);
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok(ToolOutput::text("完成"))
                })
            },
        );
        let model = MockCompletionModel::from_stream_turns([
            turn([MockStreamEvent::tool_call("call_1", "slow", json!({}))]),
            turn([MockStreamEvent::text("第二轮不该开始")]),
        ]);
        let cancel = Cancel::new();
        let mut inference = Inference::new(
            model.clone(),
            Context::from_messages([Message::user("等")]).await,
        )
        .with_tools([slow])
        .with_cancel(cancel.clone());

        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            trigger.cancel();
        });

        let started = std::time::Instant::now();
        let run = inference.run().await.expect("取消不是错误");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "取消必须立刻返回，耗时 {:?}",
            started.elapsed()
        );
        assert_eq!(run.end, End::Cancelled);
        assert!(dropped.load(Ordering::SeqCst), "工具 future 应被 drop");
        assert_eq!(model.requests().len(), 1, "不该进入下一轮");
        assert_eq!(run.steps.len(), 1);
        assert_eq!(run.steps[0].tools.len(), 1, "正在执行的调用也要有结果");
        assert!(run.steps[0].tools[0].is_error);
        assert!(
            run.steps[0].tools[0].content[0]
                .as_text()
                .unwrap()
                .contains("取消")
        );

        // 上下文：提问、带 tool_call 的回复、配对的取消结果。
        let ctx = inference.context();
        assert_eq!(ctx.len(), 3);
        let call = match &ctx[1] {
            Message::Assistant(assistant) => assistant
                .tool_calls()
                .next()
                .cloned()
                .expect("回复里应有 tool_call"),
            other => panic!("期望回复消息，实得 {other:?}"),
        };
        let result = ctx[2].results().next().expect("上下文里应有工具结果");
        assert_eq!(result.call, call.id);
        assert_eq!(result.name, call.function.name);
        assert!(result.is_error);
        assert!(result.content[0].as_text().unwrap().contains("取消"));
    }

    /// 每次工具调用都自动注入任务作用域与取消句柄。
    #[tokio::test]
    async fn 任务作用域与取消句柄注入工具上下文() {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let seen_in_tool = seen.clone();
        let tool = DynamicTool::new_with_context(
            ToolName::new("inspect").unwrap(),
            "检查上下文",
            json!({"type": "object"}),
            move |context: &mut ToolContext, _arguments: serde_json::Value| {
                let seen = seen_in_tool.clone();
                Box::pin(async move {
                    let scope = context
                        .require::<TaskScope>()
                        .map_err(ToolExecutionError::from)?;
                    let cancel = context
                        .scope::<Cancel>()
                        .ok_or_else(|| ToolExecutionError::other("缺少取消句柄"))?;
                    *seen.lock().unwrap() = Some((scope, cancel.is_cancelled()));
                    Ok(ToolOutput::text("ok"))
                })
            },
        );
        let scope = TaskScope::new()
            .task_id("task-1")
            .context_id("ctx-1")
            .parent_task_id("parent")
            .depth(2);
        let cancel = Cancel::new();
        let model = MockCompletionModel::from_stream_turns([
            turn([MockStreamEvent::tool_call("call_1", "inspect", json!({}))]),
            turn([MockStreamEvent::text("好")]),
        ]);
        let mut inference =
            Inference::new(model, Context::from_messages([Message::user("看看")]).await)
                .with_tools([tool])
                .with_task_scope(scope.clone())
                .with_cancel(cancel);

        let run = inference.run().await.unwrap();
        assert_eq!(run.end, End::Answer);
        let (seen_scope, seen_cancelled) = seen.lock().unwrap().clone().expect("工具应被调用");
        assert_eq!(seen_scope, scope);
        assert!(!seen_cancelled);

        // TaskScope 是 ContextValue，可以按 rig 的约定在 ToolContext 里往返。
        let mut context = ToolContext::new();
        context.insert(scope.clone()).unwrap();
        assert_eq!(context.require::<TaskScope>().unwrap(), scope);
    }
    #[tokio::test]
    async fn steer_流式中途插话截断当前流并带入下一轮推理() {
        use rig_core::completion::Usage;
        use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
        let turns = vec![
            vec![
                MockStreamEvent::text("原本很长的回答前半截"),
                MockStreamEvent::text("后半截被插话截断"),
                MockStreamEvent::final_response(Usage::default()),
            ],
            vec![
                MockStreamEvent::text("收到插话，已按新指令调整"),
                MockStreamEvent::final_response(Usage::default()),
            ],
        ];
        let model: DynModel<Completion> = MockCompletionModel::from_stream_turns(turns).into();
        let queue = SteerQueue::default();
        let pushed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pushed_cb = pushed.clone();
        let queue_cb = queue.clone();
        let mut inference = Inference::new(
            model,
            Context::from_messages([Message::user("先随便写点什么")]).await,
        )
        .with_steer(queue);
        let run = inference
            .run_streaming(move |item| {
                if let rig_core::streaming::Item::Event(rig_core::streaming::StreamEvent::Text {
                    ..
                }) = item
                    && !pushed_cb.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    queue_cb.push("插话：别继续写了，直接改做B");
                }
            })
            .await
            .expect("steer 推理成功");
        assert_eq!(run.end, End::Answer);
        let messages = inference.context.messages();
        let texts: Vec<String> = messages
            .iter()
            .filter_map(|m| match m {
                Message::User { content } => content.iter().find_map(|c| match c {
                    rig_core::completion::message::UserContent::Text(t) => Some(t.text.clone()),
                    _ => None,
                }),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("插话：别继续写了")),
            "插话消息已写入上下文: {texts:?}"
        );
    }

    #[tokio::test]
    async fn 临时系统指令只进本轮模型请求不进上下文与持久化库() {
        const MARKER: &str = "A2UI_EPHEMERAL_INSTRUCTIONS_9f27";
        let dir = std::env::temp_dir().join(format!(
            "core-ephemeral-sys-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("infer.db");
        let store = crate::SessionStore::open(&db_path).await.unwrap();

        let model = MockCompletionModel::from_stream_turns([
            turn([MockStreamEvent::text("第一轮回答")]),
            turn([MockStreamEvent::text("第二轮回答")]),
            turn([MockStreamEvent::text("折叠投影回答")]),
        ]);
        let saved_steps = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let saved_steps_cb = saved_steps.clone();
        let first_ctx =
            Context::from_messages([Message::system("基础规则"), Message::user("你好")]).await;
        let mut first = Inference::new(model.clone(), first_ctx)
            .with_ephemeral_system(MARKER.to_string())
            .with_step_hook(move |ctx| saved_steps_cb.lock().unwrap().push(ctx.clone()));
        first.run().await.unwrap();
        let first_ctx = first.into_context();

        let requests = model.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].chat_history.len(), 3);
        assert!(matches!(
            requests[0].chat_history[0].as_ref(),
            Message::System { content } if content.contains("基础规则")
        ));
        assert!(matches!(
            requests[0].chat_history[1].as_ref(),
            Message::System { content } if content == MARKER
        ));
        assert!(
            first_ctx
                .messages()
                .iter()
                .all(|m| { !serde_json::to_string(m).unwrap().contains(MARKER) })
        );
        assert!(saved_steps.lock().unwrap().iter().all(|ctx| {
            ctx.messages()
                .iter()
                .all(|m| !serde_json::to_string(m).unwrap().contains(MARKER))
        }));

        store.save("s1", &first_ctx).await.unwrap();
        let mut reloaded = store.load("s1").await.unwrap();
        assert!(
            reloaded
                .messages()
                .iter()
                .all(|m| { !serde_json::to_string(m).unwrap().contains(MARKER) })
        );

        // 第二轮不携带临时指令：请求与存储里都不再出现。
        reloaded.push(Message::user("继续")).await;
        let mut second = Inference::new(model.clone(), reloaded)
            .with_compact(crate::compact::CompactConfig::default());
        second.run().await.unwrap();
        assert!(
            second
                .context()
                .messages()
                .iter()
                .all(|m| { !serde_json::to_string(m).unwrap().contains(MARKER) })
        );
        let requests = model.requests();
        assert!(
            !requests[1]
                .chat_history
                .iter()
                .any(|m| serde_json::to_string(m.as_ref()).unwrap().contains(MARKER))
        );

        let fold_ctx =
            Context::from_messages([Message::system("基础规则"), Message::user("折叠前问题")])
                .await;
        let mut folded = Inference::new(model.clone(), fold_ctx)
            .with_compact(crate::compact::CompactConfig::default())
            .with_ephemeral_system(MARKER.to_string());
        folded.run().await.unwrap();
        let requests = model.requests();
        let hist = &requests[2].chat_history;
        assert!(matches!(
            hist[0].as_ref(),
            Message::System { content } if content.contains("基础规则")
        ));
        assert!(matches!(
            hist[1].as_ref(),
            Message::System { content } if content == MARKER
        ));
        assert!(
            folded
                .context()
                .messages()
                .iter()
                .all(|m| { !serde_json::to_string(m).unwrap().contains(MARKER) })
        );

        store.save("s1-folded", folded.context()).await.unwrap();
        let stored_folded = store.load("s1-folded").await.unwrap();
        assert!(
            stored_folded
                .messages()
                .iter()
                .all(|m| { !serde_json::to_string(m).unwrap().contains(MARKER) })
        );

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
