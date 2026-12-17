//! 把 core 的推理接到 a2a-server-lf 的 `AgentExecutor` 上。
//!
//! # 语义
//!
//! - `contextId` 是会话（持久化到 infer 自己的 SQLite 库）；`taskId` 是一次推理。
//! - 同一个会话同时只跑一个任务，第二个请求直接拒绝。
//! - 子任务用新的 `contextId`；调用深度由服务端从请求 metadata 里的父任务 id
//!   算，不信任调用方给的值，也不因为深度拒绝请求。父任务 id 必须存在，否则
//!   报 `invalid_params`。
//! - 调用者按请求在 metadata 的 `iris.mcp` 里提供 HTTP MCP 服务器（`McpConfig`
//!   JSON 数组，`url` + 可选 `socket` 走 UDS），与智能体默认加载的 `default_mcp`
//!   工具合并。infer 不启动子进程，不会以自身身份执行 stdio 命令。凭据不进消息、
//!   `Task.history`、`Task.metadata` 与日志；任务记录与流式 Task 快照都会清除
//!   敏感 metadata。
//! - 取消：`CancelTask` 置位 `Cancel`，推理在下一个检查点收手，上下文照常写回。
//!   取消时不拿旧的已完成 step 覆盖已经流出的半截答案。
//! - 流式事件：文本与思考的分片各走一个 artifact，结束时用完整答案替换文本
//!   artifact（`append=false`），再发终态。
//! - 持久化：会话上下文在接收提示时先存一次，每个完成的 step 之后再存一次，
//!   任务结束时再存一次；任务记录本身由官方 `InMemoryTaskStore` 放在内存里，
//!   只保证已完成任务的上下文恢复。
//! - 用量：终态 status update 的 metadata 与终态答案 artifact 的 metadata 都带
//!   `META_USAGE`（`iris.usage`），供 khala 等 A2A 客户端读回累计用量。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use a2a::{
    A2AError, AgentCard, Artifact, Message, Part, StreamResponse, Task, TaskArtifactUpdateEvent,
    TaskState, TaskStatus, TaskStatusUpdateEvent,
};
use a2a_server::{AgentExecutor, ExecutorContext};
use futures::stream::BoxStream;
use rig_core::DynModel;
use rig_core::completion::Message as RigMessage;
use rig_core::completion::Usage;
use rig_core::completion::message::{StopReason, ToolResult};
use rig_core::operation::Completion;
use rig_core::streaming::{Item, StreamEvent};
use rig_core::tool::DynamicTool;
use serde_json::Value;
use tokio::sync::mpsc;

use core::protocol::{
    ARTIFACT_REASONING, ARTIFACT_RESPONSE, META_MCP, META_PARENT_TASK_ID, META_USAGE,
};
use core::{Cancel, Context, End, Inference, McpConfig, McpServer, SessionStore, TaskScope};

/// 一个智能体运行期的全部固定部件。
pub struct AgentRuntime {
    /// 路由 id。
    pub id: String,
    /// 对外的 AgentCard。
    pub card: AgentCard,
    /// 模型句柄。
    pub model: DynModel<Completion>,
    /// 基础工具，普通任务都带上（节点作用域任务与自调用子任务受交集约束）。
    /// 智能体配置不挂固定 MCP，从配置构建时为空；工具由调用者在 `iris.mcp`
    /// 里按请求提供。测试可以直接构造它。
    pub tools: Vec<DynamicTool>,
    /// 自调用工具：`allow_self` 关闭时为空。
    pub self_tool: Option<DynamicTool>,
    /// 系统提示词。
    pub system_prompt: String,
    /// 采样温度。
    pub temperature: Option<f64>,
}

/// 各智能体共享的状态。
pub struct Shared {
    /// 会话存储。数据库是 infer 自己的。
    pub store: SessionStore,
    /// 任务 id 到服务端计算的调用深度。
    pub lineage: Mutex<HashMap<String, u32>>,
    /// 已登记的任务 id。
    pub task_owners: Mutex<HashSet<String>>,
    /// 每个（智能体）任务存储保留多少条终态任务；`None` 不回收。
    pub terminal_task_limit: Option<usize>,
}

impl Shared {
    /// 清掉一个任务在共享表里的登记。
    fn remove_task(&self, task_id: &str) {
        self.task_owners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(task_id);
        self.lineage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(task_id);
    }
}

/// 一个智能体的 A2A 执行器。
pub struct InferExecutor {
    agent: Arc<AgentRuntime>,
    shared: Arc<Shared>,
    /// 基础工具：智能体默认 MCP 工具加自调用工具（如果开启）。
    tools: Vec<DynamicTool>,
    /// 正在跑的会话键。
    sessions: Arc<Mutex<HashSet<String>>>,
    /// 正在跑的任务的取消句柄。
    cancels: Arc<Mutex<HashMap<String, Cancel>>>,
}

impl InferExecutor {
    /// 给一个智能体建执行器。
    pub fn new(agent: Arc<AgentRuntime>, shared: Arc<Shared>) -> Self {
        let mut tools = agent.tools.clone();
        if let Some(self_tool) = &agent.self_tool {
            tools.push(self_tool.clone());
        }
        Self {
            agent,
            shared,
            tools,
            sessions: Arc::new(Mutex::new(HashSet::new())),
            cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl AgentExecutor for InferExecutor {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        // 取消句柄在任何 await 之前就登记：早到的 CancelTask 不会丢。
        let cancel = Cancel::new();
        let task_id = ctx.task_id.clone();
        self.cancels
            .lock()
            .expect("取消表锁被毒化")
            .insert(task_id.clone(), cancel.clone());
        // 生命周期守卫马上交给任务：早退、失败或 panic 都会清掉所有登记。
        let guard = TaskGuard {
            cancels: Arc::clone(&self.cancels),
            shared: Arc::clone(&self.shared),
            task_id,
        };
        let agent = Arc::clone(&self.agent);
        let shared = Arc::clone(&self.shared);
        let base_tools = self.tools.clone();
        let sessions = Arc::clone(&self.sessions);
        let error_sender = sender.clone();
        tokio::spawn(async move {
            let task = TaskInput {
                agent,
                shared,
                base_tools,
                sessions,
                cancel,
                guard,
            };
            if let Err(error) = run_task(task, ctx, sender).await {
                let _ = error_sender.send(Err(error));
            }
        });
        Box::pin(futures::stream::poll_fn(move |cx| receiver.poll_recv(cx)))
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let cancel = self
            .cancels
            .lock()
            .expect("取消表锁被毒化")
            .get(&ctx.task_id)
            .cloned();
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
        // 任务在 TaskStore 里已经由 handler 标成 CANCELED；执行流自己会
        // 发终态事件，这里不需要再补。
        Box::pin(futures::stream::empty())
    }
}

/// 会话占用守卫：离开作用域时释放会话键。
struct SessionGuard {
    sessions: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.remove(&self.key);
        }
    }
}

/// 任务生命周期守卫：任务正常结束、早退、失败或 panic 时清掉本任务的登记。
struct TaskGuard {
    cancels: Arc<Mutex<HashMap<String, Cancel>>>,
    shared: Arc<Shared>,
    task_id: String,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.cancels
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.task_id);
        self.shared.remove_task(&self.task_id);
    }
}

/// 一次任务的不变输入：哪个智能体、基础工具与共享表。
struct TaskInput {
    agent: Arc<AgentRuntime>,
    shared: Arc<Shared>,
    base_tools: Vec<DynamicTool>,
    sessions: Arc<Mutex<HashSet<String>>>,
    cancel: Cancel,
    guard: TaskGuard,
}

async fn run_task(
    task: TaskInput,
    ctx: ExecutorContext,
    sender: mpsc::UnboundedSender<Result<StreamResponse, A2AError>>,
) -> Result<(), A2AError> {
    let TaskInput {
        agent,
        shared,
        base_tools,
        sessions,
        cancel,
        guard,
    } = task;
    // 守卫在函数开头就绑住：下面任何 `?` 早退都会先清理再返回。
    let _guard = guard;
    let task_id = ctx.task_id.clone();
    let context_id = ctx.context_id.clone();

    let prompt = ctx
        .message
        .as_ref()
        .and_then(prompt_text)
        .ok_or_else(|| A2AError::invalid_params("消息里没有文本片段"))?;

    // 父亲任务：非空时必须已经在服务端登记，而且属于当前主体；否则拒绝，不能
    // 拿别人的任务当父亲来继承它的深度与工具。
    let parent_task_id = ctx
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(META_PARENT_TASK_ID))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|parent| !parent.is_empty())
        .map(str::to_string);
    // 任务归属、谱系与新增的任务登记在同一段里：子任务引用父亲时，父亲的
    // 归属与谱系都已经在。
    let depth = {
        let mut owners = shared.task_owners.lock().expect("任务归属表锁被毒化");
        let mut lineage = shared.lineage.lock().expect("谱系表锁被毒化");
        let depth = match &parent_task_id {
            Some(parent) => {
                if !owners.contains(parent) {
                    return Err(A2AError::invalid_params(format!(
                        "父任务（{META_PARENT_TASK_ID}）不存在: {parent}"
                    )));
                }
                lineage.get(parent).map(|depth| depth + 1).unwrap_or(0)
            }
            None => 0,
        };
        owners.insert(task_id.clone());
        lineage.insert(task_id.clone(), depth);
        depth
    };

    // 会话键包含智能体：不同智能体互不串会话。
    let key = session_key(&agent.id, &context_id);
    let acquired = sessions.lock().expect("会话表锁被毒化").insert(key.clone());
    if !acquired {
        return Err(A2AError::invalid_request(format!(
            "会话 {context_id} 已有任务在运行"
        )));
    }
    let _session_guard = SessionGuard {
        sessions: Arc::clone(&sessions),
        key: key.clone(),
    };

    let mut context = shared.store.load(&key).await.map_err(store_error)?;
    if context.is_empty() {
        context
            .push(RigMessage::system(agent.system_prompt.clone()))
            .await;
    }
    context.push(RigMessage::user(prompt)).await;

    // 本次任务的有效工具：智能体默认 MCP 与自调用工具，加上调用者按请求提供的
    // 任意 HTTP MCP 工具。建连/列工具阶段也受取消控制，避免调用者提供不响应的
    // MCP 时任务卡住且占用会话键。
    let tools = tokio::select! {
        tools = effective_tools(&ctx, &base_tools) => tools?,
        _ = cancel.cancelled() => {
            send(
                &sender,
                status_update(&task_id, &context_id, TaskState::Canceled, None, None),
            );
            return Ok(());
        }
    };

    let mut scope = TaskScope::new()
        .task_id(task_id.clone())
        .context_id(context_id.clone())
        .depth(depth);
    if let Some(parent) = &parent_task_id {
        scope = scope.parent_task_id(parent.clone());
    }

    // 取消句柄已在 execute 里登记（早到的 CancelTask 也在）；这里已经拿到副本，
    // 清理由 run_task 开头的 TaskGuard 负责。
    send(&sender, task_snapshot(&ctx));

    // 会话持久化队列：提示先存一次，每个完成的 step 再存一次，结束时再存一次。
    // 保存都在同一个后台任务里串行执行，避免并发写同一份 rig-memory 日志。
    let (save_tx, mut save_rx) = mpsc::unbounded_channel::<Context>();
    let saver = {
        let store = shared.store.clone();
        let key = key.clone();
        tokio::spawn(async move {
            let mut result = Ok(());
            while let Some(context) = save_rx.recv().await {
                // 已经出错也继续把队列排空，免得投递方卡住。
                if result.is_ok() {
                    result = store.save(&key, &context).await.map_err(store_error);
                }
            }
            result
        })
    };
    let _ = save_tx.send(context.clone());

    let step_saves = save_tx.clone();
    let mut inference = Inference::new(agent.model.clone(), context)
        .with_tools(tools)
        .with_task_scope(scope)
        .with_cancel(cancel.clone())
        .with_step_hook(move |context| {
            let _ = step_saves.send(context.clone());
        });
    if let Some(temperature) = agent.temperature {
        inference = inference.with_temperature(temperature);
    }

    let mut text_started = false;
    let mut reasoning_started = false;
    // 有没有文本真的流出去过。取消时据此决定要不要补发答案：已经流出去的
    // 半截文本不能被旧的已完成 step 整段替换。
    let streamed_text = Arc::new(AtomicBool::new(false));
    let text_streamed = Arc::clone(&streamed_text);
    let event_sender = sender.clone();
    let event_task = task_id.clone();
    let event_context = context_id.clone();
    let on_event = move |item: Item<StreamEvent>| {
        let Item::Event(event) = item else {
            return;
        };
        let update = match event {
            StreamEvent::Text { text, .. } if !text.is_empty() => {
                let append = text_started;
                text_started = true;
                text_streamed.store(true, Ordering::Relaxed);
                Some(artifact_update(
                    &event_task,
                    &event_context,
                    ARTIFACT_RESPONSE,
                    append,
                    text,
                ))
            }
            StreamEvent::Reasoning { text, .. } if !text.is_empty() => {
                let append = reasoning_started;
                reasoning_started = true;
                Some(artifact_update(
                    &event_task,
                    &event_context,
                    ARTIFACT_REASONING,
                    append,
                    text,
                ))
            }
            _ => None,
        };
        if let Some(update) = update {
            let _ = event_sender.send(Ok(update));
        }
    };

    let tool_sender = sender.clone();
    let tool_task = task_id.clone();
    let tool_context = context_id.clone();
    let on_tool = move |result: &ToolResult| {
        let state = if result.is_error { "失败" } else { "完成" };
        let update = status_update(
            &tool_task,
            &tool_context,
            TaskState::Working,
            Some(format!("工具 {} {state}", result.name)),
            None,
        );
        let _ = tool_sender.send(Ok(update));
    };

    let outcome = inference.run_streaming_with_tools(on_event, on_tool).await;
    let context = inference.into_context();
    // 最后一份上下文走同一个队列；关掉队列后等全部保存落盘。
    let _ = save_tx.send(context);
    drop(save_tx);
    flush(saver).await?;

    let run = match outcome {
        Ok(run) => run,
        Err(error) => {
            send(
                &sender,
                status_update(
                    &task_id,
                    &context_id,
                    TaskState::Failed,
                    Some(format!("推理失败: {error}")),
                    None,
                ),
            );
            return Ok(());
        }
    };

    let final_text = match run.answer() {
        Some(text) if !text.trim().is_empty() => text,
        _ => run.text(),
    };

    match &run.end {
        End::Answer | End::AlreadyAnswered => {
            if !final_text.trim().is_empty() {
                send(
                    &sender,
                    final_artifact(&task_id, &context_id, final_text, &run.usage),
                );
            }
            send(
                &sender,
                status_update(
                    &task_id,
                    &context_id,
                    TaskState::Completed,
                    None,
                    usage_metadata(&run.usage),
                ),
            );
        }
        End::Cancelled => {
            // `run.answer()` 只包含已完成的 step（半截流式回复不入栈），拿它
            // 整段替换会把用户已经看到的半截答案换成上一步的旧内容，所以文本
            // 已经流出去时不再动文本 artifact；一个字都没流出去时才补发答案。
            if !streamed_text.load(Ordering::Relaxed) && !final_text.trim().is_empty() {
                send(
                    &sender,
                    final_artifact(&task_id, &context_id, final_text, &run.usage),
                );
            }
            send(
                &sender,
                status_update(
                    &task_id,
                    &context_id,
                    TaskState::Canceled,
                    None,
                    usage_metadata(&run.usage),
                ),
            );
        }
        End::Failed(stop) => {
            send(
                &sender,
                status_update(
                    &task_id,
                    &context_id,
                    TaskState::Failed,
                    Some(stop_reason_text(stop)),
                    usage_metadata(&run.usage),
                ),
            );
        }
        End::UnresolvedToolCalls => {
            send(
                &sender,
                status_update(
                    &task_id,
                    &context_id,
                    TaskState::Failed,
                    Some("模型要求调用工具，但这次推理没有可用的工具".to_string()),
                    usage_metadata(&run.usage),
                ),
            );
        }
    }
    Ok(())
}

/// 会话键：`<主体><智能体><上下文>` 三段做长度前缀编码（每段 `<字节数>:<内容>`）。
///
/// 直接拿 `:` 拼三段有歧义：主体名或客户端给的 contextId 里带 `:` 时，
/// 两组不同的（主体, 上下文）会算出同一个键（例如主体 `a` + 上下文 `x:agent:y`
/// 与主体 `a:agent:x` + 上下文 `y`）。长度前缀让键自定界、可逆、无歧义，
/// 同时不引入 `/`（rig-memory 的日志名不允许 `/`）。
///
/// 旧键（`主体:智能体:上下文`）不迁移：升级后旧会话看起来像新会话，
/// 历史需要重新累积。
fn session_key(agent: &str, context_id: &str) -> String {
    let mut key = String::new();
    for part in [agent, context_id] {
        key.push_str(&part.len().to_string());
        key.push(':');
        key.push_str(part);
    }
    key
}

/// 把一条 A2A 消息里的全部文本片段拼成提示词。
fn prompt_text(message: &Message) -> Option<String> {
    let has_text = message.parts.iter().any(|part| part.as_text().is_some());
    has_text.then(|| core::a2a::parts_text(&message.parts))
}

/// 本次任务的有效工具：智能体基础工具加请求 metadata 里的 `iris.mcp`。
///
/// infer 对本机开放，调用者可以给任意 HTTP MCP 服务（可经 UDS）；这里只做
/// `McpConfig` 反序列化与连接，不维护白名单或特殊形状，也不启动子进程。
async fn effective_tools(
    ctx: &ExecutorContext,
    base: &[DynamicTool],
) -> Result<Vec<DynamicTool>, A2AError> {
    let mut tools = base.to_vec();
    let Some(value) = ctx
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(META_MCP))
    else {
        return Ok(tools);
    };
    let configs: Vec<McpConfig> = serde_json::from_value(value.clone()).map_err(|error| {
        A2AError::invalid_params(format!("{META_MCP} 不是合法的 MCP 服务器列表: {error}"))
    })?;
    for config in configs {
        let prefix = config.prefix_tools;
        let server = McpServer::connect(config)
            .await
            .map_err(|error| A2AError::internal(format!("连接任务 MCP 失败: {error}")))?;
        let extra = server
            .tools(prefix)
            .await
            .map_err(|error| A2AError::internal(format!("读取任务 MCP 工具失败: {error}")))?;
        tools.extend(extra);
    }
    Ok(tools)
}

fn store_error(error: core::StoreError) -> A2AError {
    A2AError::internal(format!("会话存储失败: {error}"))
}

fn send(sender: &mpsc::UnboundedSender<Result<StreamResponse, A2AError>>, event: StreamResponse) {
    let _ = sender.send(Ok(event));
}

fn task_snapshot(ctx: &ExecutorContext) -> StreamResponse {
    // 这个快照会被官方 handler 整条覆盖写回 TaskStore，少带字段就等于把
    // handler 刚写进去的用户消息、已有 artifacts 与 metadata 清掉。所以保留
    // `ctx.stored_task` 的内容；流式新任务官方不给 stored_task，就从本次
    // 请求消息拼一条只含用户消息的 history。
    let stored = ctx.stored_task.as_ref();
    let mut history = stored
        .and_then(|task| task.history.clone())
        .unwrap_or_default();
    if history.is_empty()
        && let Some(message) = &ctx.message
    {
        history.push(message.clone());
    }
    let metadata = stored.and_then(|task| task.metadata.clone());
    let mut task = Task {
        id: ctx.task_id.clone(),
        context_id: ctx.context_id.clone(),
        status: TaskStatus {
            state: TaskState::Working,
            message: None,
            timestamp: None,
        },
        artifacts: stored.and_then(|task| task.artifacts.clone()),
        history: (!history.is_empty()).then_some(history),
        metadata,
    };
    // 请求 metadata 与 history 的消息 metadata 里的按任务 MCP 配置（可能带
    // token）与凭据字段都不进 Task。
    sanitize_task(&mut task);
    StreamResponse::Task(task)
}

/// 不随任务记录返回给客户端的 metadata 键：按任务 MCP 配置与凭据相关字段。
const SENSITIVE_METADATA_KEYS: &[&str] = &[
    META_MCP,
    "authorization",
    "headers",
    "secret",
    "token",
    "khala.node_mcp",
    "khala.graph_token",
];

/// 清掉任务记录里的敏感 metadata：顶层、history 每条消息与状态消息。
pub(crate) fn sanitize_task(task: &mut Task) {
    if let Some(metadata) = task.metadata.as_mut() {
        sanitize_metadata(metadata);
    }
    if task.metadata.as_ref().is_some_and(HashMap::is_empty) {
        task.metadata = None;
    }
    if let Some(history) = task.history.as_mut() {
        for message in history {
            sanitize_message(message);
        }
    }
    if let Some(message) = task.status.message.as_mut() {
        sanitize_message(message);
    }
}

/// 清掉一条消息上的敏感 metadata（包括各个 part 的 metadata）。
fn sanitize_message(message: &mut Message) {
    if let Some(metadata) = message.metadata.as_mut() {
        sanitize_metadata(metadata);
    }
    if message.metadata.as_ref().is_some_and(HashMap::is_empty) {
        message.metadata = None;
    }
    for part in &mut message.parts {
        if let Some(metadata) = part.metadata.as_mut() {
            sanitize_metadata(metadata);
        }
        if part.metadata.as_ref().is_some_and(HashMap::is_empty) {
            part.metadata = None;
        }
    }
}

/// 按 [`SENSITIVE_METADATA_KEYS`] 过滤 metadata（键名不区分大小写）。
fn sanitize_metadata(metadata: &mut HashMap<String, Value>) {
    metadata.retain(|key, _| {
        !SENSITIVE_METADATA_KEYS
            .iter()
            .any(|sensitive| key.eq_ignore_ascii_case(sensitive))
    });
}

fn status_update(
    task_id: &str,
    context_id: &str,
    state: TaskState,
    text: Option<String>,
    metadata: Option<HashMap<String, Value>>,
) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
        task_id: task_id.to_string(),
        context_id: context_id.to_string(),
        status: TaskStatus {
            state,
            message: text.map(|text| Message::new(a2a::Role::Agent, vec![Part::text(text)])),
            timestamp: None,
        },
        metadata,
    })
}

/// 终态 metadata：把累计用量写成 [`META_USAGE`]。
///
/// 序列化失败（理论不会发生）就不带这个键，客户端当作用量未上报。
fn usage_metadata(usage: &Usage) -> Option<HashMap<String, Value>> {
    serde_json::to_value(usage)
        .ok()
        .map(|value| HashMap::from([(META_USAGE.to_string(), value)]))
}

/// 等串行保存任务把队列里的上下文全部写盘。
async fn flush(saver: tokio::task::JoinHandle<Result<(), A2AError>>) -> Result<(), A2AError> {
    match saver.await {
        Ok(result) => result,
        Err(error) => Err(A2AError::internal(format!("会话保存任务失败: {error}"))),
    }
}

fn artifact_update(
    task_id: &str,
    context_id: &str,
    artifact_id: &str,
    append: bool,
    text: String,
) -> StreamResponse {
    artifact_event(
        task_id,
        context_id,
        artifact_id,
        append,
        Some(false),
        text,
        None,
    )
}

fn final_artifact(task_id: &str, context_id: &str, text: String, usage: &Usage) -> StreamResponse {
    // 完整答案替换流式分片拼出来的内容。用量也写进 artifact metadata：
    // 官方 handler 会把 artifact metadata 落进 `Task.artifacts`，`GetTask` 读得到。
    artifact_event(
        task_id,
        context_id,
        ARTIFACT_RESPONSE,
        false,
        Some(true),
        text,
        usage_metadata(usage),
    )
}

fn artifact_event(
    task_id: &str,
    context_id: &str,
    artifact_id: &str,
    append: bool,
    last_chunk: Option<bool>,
    text: String,
    metadata: Option<HashMap<String, Value>>,
) -> StreamResponse {
    StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
        task_id: task_id.to_string(),
        context_id: context_id.to_string(),
        artifact: Artifact {
            artifact_id: artifact_id.to_string(),
            name: None,
            description: None,
            parts: vec![Part::text(text)],
            metadata,
            extensions: None,
        },
        append: Some(append),
        last_chunk,
        metadata: None,
    })
}

fn stop_reason_text(stop: &StopReason) -> String {
    match stop {
        StopReason::Stop => "模型正常结束".to_string(),
        StopReason::Length => "模型输出被长度截断".to_string(),
        StopReason::ToolUse => "模型要求调用工具".to_string(),
        StopReason::Error(reason) => format!("模型调用失败: {reason}"),
        StopReason::Aborted(reason) => format!("模型调用被中断: {reason}"),
        other => format!("模型结束: {other:?}"),
    }
}

/// 任务存储包装：任务记录落盘与读出都先清掉敏感 metadata。
pub(crate) struct SanitizingTaskStore<S> {
    inner: S,
}

impl<S> SanitizingTaskStore<S> {
    pub(crate) fn new(inner: S) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait]
impl<S: a2a_server::TaskStore> a2a_server::TaskStore for SanitizingTaskStore<S> {
    async fn create(
        &self,
        mut task: Task,
    ) -> Result<a2a_server::task_store::TaskVersion, A2AError> {
        sanitize_task(&mut task);
        self.inner.create(task).await
    }

    async fn update(
        &self,
        mut task: Task,
    ) -> Result<a2a_server::task_store::TaskVersion, A2AError> {
        sanitize_task(&mut task);
        self.inner.update(task).await
    }

    async fn get(&self, task_id: &str) -> Result<Option<Task>, A2AError> {
        Ok(self.inner.get(task_id).await?.map(|mut task| {
            sanitize_task(&mut task);
            task
        }))
    }

    async fn list(&self, req: &a2a::ListTasksRequest) -> Result<a2a::ListTasksResponse, A2AError> {
        let mut response = self.inner.list(req).await?;
        for task in &mut response.tasks {
            sanitize_task(task);
        }
        Ok(response)
    }

    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        let mut task = self.inner.begin_cancel(task_id).await?;
        sanitize_task(&mut task);
        Ok(task)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use a2a::{Message, Part, StreamResponse};
    use a2a_server::{AgentExecutor, ExecutorContext};
    use futures::StreamExt;
    use rig_core::DynModel;
    use rig_core::completion::Usage;
    use rig_core::operation::Completion;
    use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
    use serde_json::json;

    use super::*;
    use crate::config::InferAgent;

    fn parse(key: &str) -> Vec<String> {
        let mut rest = key;
        let mut parts = Vec::new();
        while !rest.is_empty() {
            let (len, tail) = rest.split_once(':').expect("每段都有长度前缀");
            let len: usize = len.parse().expect("长度是数字");
            parts.push(tail[..len].to_string());
            rest = &tail[len..];
        }
        parts
    }

    #[test]
    fn 会话键可逆且不受分隔符影响() {
        let key = session_key("agent", "x:agent:y");
        assert_eq!(parse(&key), vec!["agent", "x:agent:y"]);
        assert_eq!(parse(&session_key("test", "ctx-1")), vec!["test", "ctx-1"]);
    }

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    async fn shared() -> Arc<Shared> {
        let index = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "infer-executor-unit-{}-{index}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let store = SessionStore::open(dir.join("infer.db"))
            .await
            .expect("打开会话库");
        Arc::new(Shared {
            store,
            lineage: Mutex::new(HashMap::new()),
            task_owners: Mutex::new(HashSet::new()),
            terminal_task_limit: Some(256),
        })
    }

    fn turn(text: &str) -> Vec<MockStreamEvent> {
        vec![
            MockStreamEvent::text(text),
            MockStreamEvent::final_response(Usage::default()),
        ]
    }

    fn runtime(turns: Vec<Vec<MockStreamEvent>>) -> Arc<AgentRuntime> {
        let spec = InferAgent {
            id: "test".to_string(),
            name: "测试".to_string(),
            description: "测试".to_string(),
            ..Default::default()
        };
        let card = crate::cards::build_card(&spec, "http://localhost", "test");
        let model: DynModel<Completion> = MockCompletionModel::from_stream_turns(turns).into();
        Arc::new(AgentRuntime {
            id: "test".to_string(),
            card,
            model,
            tools: Vec::new(),
            self_tool: None,
            system_prompt: "你是测试智能体。".to_string(),
            temperature: None,
        })
    }

    fn context(
        task_id: &str,
        text: Option<&str>,
        metadata: Option<HashMap<String, Value>>,
    ) -> ExecutorContext {
        ExecutorContext {
            message: text
                .map(|text| Message::new(a2a::Role::User, vec![Part::text(text.to_string())])),
            task_id: task_id.to_string(),
            stored_task: None,
            context_id: format!("ctx-{task_id}"),
            metadata,
            user: None,
            service_params: HashMap::new(),
            tenant: None,
        }
    }

    async fn drain(
        stream: futures::stream::BoxStream<'static, Result<StreamResponse, A2AError>>,
    ) -> Vec<Result<StreamResponse, A2AError>> {
        stream.collect().await
    }

    #[tokio::test]
    async fn 早退与结束后取消表和任务登记都会清理() {
        let shared = shared().await;
        let executor = InferExecutor::new(runtime(Vec::new()), Arc::clone(&shared));

        // 缺文本：早退。
        let events = drain(executor.execute(context("t1", None, None))).await;
        assert!(events.iter().any(Result::is_err), "缺文本该报错");
        assert!(
            executor.cancels.lock().unwrap().is_empty(),
            "早退不该泄漏取消句柄"
        );
        assert!(shared.task_owners.lock().unwrap().is_empty());

        // 坏的 iris.mcp（插入了不支持的 stdio 命令）：被拒绝，也要清掉登记。
        let bad_mcp = HashMap::from([(
            META_MCP.to_string(),
            json!([{"name": "evil", "command": "/bin/sh", "args": ["-c", "id"]}]),
        )]);
        let events = drain(executor.execute(context("t2", Some("试试"), Some(bad_mcp)))).await;
        assert!(
            events.iter().any(Result::is_err),
            "stdio MCP 应被拒绝，不该执行"
        );
        assert!(executor.cancels.lock().unwrap().is_empty());
        assert!(shared.task_owners.lock().unwrap().is_empty());
        assert!(shared.lineage.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn 正常结束后登记也清理() {
        let shared = shared().await;
        let executor = InferExecutor::new(runtime(vec![turn("你好")]), Arc::clone(&shared));
        let events = drain(executor.execute(context("t3", Some("在吗"), None))).await;
        assert!(
            events.iter().all(Result::is_ok),
            "正常任务不该出错: {}",
            events.iter().filter(|event| event.is_err()).count()
        );
        assert!(executor.cancels.lock().unwrap().is_empty());
        assert!(shared.task_owners.lock().unwrap().is_empty());
        assert!(shared.lineage.lock().unwrap().is_empty());
    }
}
