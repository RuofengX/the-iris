//! 把 core 的推理接到 a2a-server-lf 的 `AgentExecutor` 上。
//!
//! # 语义
//!
//! - `contextId` 是会话（持久化到 infer 自己的 SQLite 库，键为
//!   `<主体><智能体><上下文>` 三段长度前缀编码）；`taskId` 是一次推理。
//! - 同一个会话同时只跑一个任务，第二个请求直接拒绝。
//! - 子任务用新的 `contextId`；调用深度由服务端从请求 metadata 里的父
//!   任务 id 算，不信任调用方给的值，也不因为深度拒绝请求。
//! - 请求 metadata 里的 `iris.mcp` 是本次任务专有的 MCP 服务器列表
//!   （例如 khala 的节点 grant）。它们只在这个任务里当工具用，token 不进
//!   消息、不进 `Task.history`、不进 `Task.metadata`、不进日志。
//! - 任务归属：`taskId -> 主体` 记在 [`Shared::task_owners`]，服务端的
//!   `RequestAuthorizer` 据此校验按 `task_id` 的读与取消。任务存储本身按
//!   主体分区（见 [`crate::server`]）。
//! - 取消：`CancelTask` 置位 `Cancel`，推理在下一个检查点收手，上下文
//!   照常写回。取消时不拿旧的已完成 step 覆盖已经流出的半截答案。
//! - 流式事件：文本与思考的分片各走一个 artifact，结束时用完整答案替换
//!   文本 artifact（`append=false`），再发终态。队列满时丢弃分片，最终
//!   答案总是完整发送。
//! - 持久化：会话上下文（`Context`）在接收提示时先存一次，每个完成的 step
//!   之后再存一次，任务结束时再存一次；保存都在同一个后台任务里串行执行。
//!   所以进行中的消息不丢：进程被杀后重新打开同一个 `contextId`，上下文里有
//!   已完成的步骤。
//! - **只保证已完成任务的恢复**：任务记录本身（`Task` 的 history、artifacts、
//!   metadata）仍由官方 `InMemoryTaskStore` 放在内存里，重启后全部丢失，客户端
//!   拿旧 `taskId` 读不到也续跑不了。重启后能恢复的是会话上下文；要完整的
//!   任务记录需要换成持久化的官方 `TaskStore` 实现。
//! - 用量：终态 status update 的 metadata 与终态答案 artifact 的 metadata 都
//!   带 [`METADATA_USAGE`]（`iris.usage`，`Run.usage` 的 JSON），供 khala 等
//!   A2A 客户端读回累计用量。artifact metadata 会被官方 handler 落进
//!   `Task.artifacts`，所以 `GetTask` 也能读到。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use a2a::{
    A2AError, AgentCard, Artifact, Message, Part, StreamResponse, Task, TaskArtifactUpdateEvent,
    TaskState, TaskStatus, TaskStatusUpdateEvent,
};
use a2a_server::{AgentExecutor, ExecutorContext, ServiceParams};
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

use core::{Cancel, Context, End, Inference, McpConfig, McpServer, SessionStore, TaskScope};

/// 请求 metadata 里的按任务 MCP 服务器列表（`McpConfig` 的 JSON 数组）。
pub const METADATA_MCP: &str = "iris.mcp";

/// 请求 metadata 里的父任务 id。
pub const METADATA_PARENT: &str = "iris.parent_task_id";

/// 终态 metadata 里的累计用量键（rig `Usage` 的 JSON）。
pub const METADATA_USAGE: &str = "iris.usage";

/// 文本答案的 artifact id。
const TEXT_ARTIFACT: &str = "response";

/// 思考过程的 artifact id。
const REASONING_ARTIFACT: &str = "reasoning";

/// 事件队列容量。显示用的增量事件在队列满时丢弃，最终答案不受影响。
const EVENT_QUEUE: usize = 256;

/// 一个智能体运行期的全部固定部件。
pub struct AgentRuntime {
    /// 路由 id。
    pub id: String,
    /// 对外的 AgentCard。
    pub card: AgentCard,
    /// 模型句柄。
    pub model: DynModel<Completion>,
    /// 固定工具，每个任务都带上。
    pub tools: Vec<DynamicTool>,
    /// 系统提示词。
    pub system_prompt: String,
    /// 采样温度。
    pub temperature: Option<f64>,
}

/// 各智能体共享的状态。
pub struct Shared {
    /// 会话存储。数据库是 infer 自己的。
    pub store: SessionStore,
    /// bearer token 到客户端名（主体）的映射。
    pub tokens: HashMap<String, String>,
    /// 任务 id 到服务端计算的调用深度。
    pub lineage: Mutex<HashMap<String, u32>>,
    /// 任务 id 到它的主体（客户端名）。`RequestAuthorizer` 据此校验归属。
    pub task_owners: Mutex<HashMap<String, String>>,
    /// 允许从请求 metadata 的 `iris.mcp` 起的 stdio 命令（空则一律不许）。
    pub task_mcp_commands: Vec<String>,
}

/// 一个智能体的 A2A 执行器。
pub struct InferExecutor {
    agent: Arc<AgentRuntime>,
    shared: Arc<Shared>,
    /// 正在跑的会话键。
    sessions: Arc<Mutex<HashSet<String>>>,
    /// 正在跑的任务的取消句柄。
    cancels: Arc<Mutex<HashMap<String, Cancel>>>,
}

impl InferExecutor {
    /// 给一个智能体建执行器。
    pub fn new(agent: Arc<AgentRuntime>, shared: Arc<Shared>) -> Self {
        Self {
            agent,
            shared,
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
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE);
        // 取消句柄在任何 await 之前就登记：早到的 CancelTask 不会丢。
        let cancel = Cancel::new();
        self.cancels
            .lock()
            .expect("取消表锁被毒化")
            .insert(ctx.task_id.clone(), cancel.clone());
        let agent = Arc::clone(&self.agent);
        let shared = Arc::clone(&self.shared);
        let sessions = Arc::clone(&self.sessions);
        let cancels = Arc::clone(&self.cancels);
        let error_sender = sender.clone();
        tokio::spawn(async move {
            if let Err(error) = run_task(agent, shared, sessions, cancels, ctx, sender).await {
                let _ = error_sender.send(Err(error)).await;
            }
        });
        let mut receiver = receiver;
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

/// 取消表守卫：任务结束时拿掉入口。
struct CancelGuard {
    cancels: Arc<Mutex<HashMap<String, Cancel>>>,
    task_id: String,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if let Ok(mut cancels) = self.cancels.lock() {
            cancels.remove(&self.task_id);
        }
    }
}

async fn run_task(
    agent: Arc<AgentRuntime>,
    shared: Arc<Shared>,
    sessions: Arc<Mutex<HashSet<String>>>,
    cancels: Arc<Mutex<HashMap<String, Cancel>>>,
    ctx: ExecutorContext,
    sender: mpsc::Sender<Result<StreamResponse, A2AError>>,
) -> Result<(), A2AError> {
    let principal = principal_of(&ctx.service_params, &shared)
        .ok_or_else(|| A2AError::invalid_request("缺少有效的 bearer token"))?;
    let task_id = ctx.task_id.clone();
    let context_id = ctx.context_id.clone();

    // 任务归属：按 task_id 的读与取消都由服务端校验主体。
    shared
        .task_owners
        .lock()
        .expect("任务归属表锁被毒化")
        .insert(task_id.clone(), principal.clone());

    // 会话键包含主体与智能体：不同客户端、不同智能体互不串会话。
    let key = session_key(&principal, &agent.id, &context_id);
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

    let prompt = ctx
        .message
        .as_ref()
        .and_then(prompt_text)
        .ok_or_else(|| A2AError::invalid_params("消息里没有文本片段"))?;

    // 谱系：深度由服务端从父任务算；父任务未知时从 0 起算。
    let parent_task_id = ctx
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(METADATA_PARENT))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|parent| !parent.is_empty())
        .map(str::to_string);
    let depth = match &parent_task_id {
        Some(parent) => shared
            .lineage
            .lock()
            .expect("谱系表锁被毒化")
            .get(parent)
            .map(|depth| depth + 1)
            .unwrap_or(0),
        None => 0,
    };
    shared
        .lineage
        .lock()
        .expect("谱系表锁被毒化")
        .insert(task_id.clone(), depth);

    let mut context = shared.store.load(&key).await.map_err(store_error)?;
    if context.is_empty() {
        context
            .push(RigMessage::system(agent.system_prompt.clone()))
            .await;
    }
    context.push(RigMessage::user(prompt)).await;

    // 本次任务可用的工具：智能体固定工具加请求 metadata 里的按任务 MCP。
    let mut tools = agent.tools.clone();
    for config in task_mcp(&ctx, &shared)? {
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

    let mut scope = TaskScope::new()
        .task_id(task_id.clone())
        .context_id(context_id.clone())
        .depth(depth);
    if let Some(parent) = &parent_task_id {
        scope = scope.parent_task_id(parent.clone());
    }

    // 取消句柄已在 execute 里登记（早到的 CancelTask 也在）；这里只接管清理。
    let cancel = cancels
        .lock()
        .expect("取消表锁被毒化")
        .get(&task_id)
        .cloned()
        .unwrap_or_default();
    let _cancel_guard = CancelGuard {
        cancels: Arc::clone(&cancels),
        task_id: task_id.clone(),
    };

    send(&sender, task_snapshot(&ctx)).await;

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
                    TEXT_ARTIFACT,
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
                    REASONING_ARTIFACT,
                    append,
                    text,
                ))
            }
            _ => None,
        };
        if let Some(update) = update {
            // 队列满就丢掉这条分片；最终答案结束时整段重发。
            let _ = event_sender.try_send(Ok(update));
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
        let _ = tool_sender.try_send(Ok(update));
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
            )
            .await;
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
                )
                .await;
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
            )
            .await;
        }
        End::Cancelled => {
            // `run.answer()` 只包含已完成的 step（半截流式回复不入栈），拿它
            // 整段替换会把用户已经看到的半截答案换成上一步的旧内容，所以文本
            // 已经流出去时不再动文本 artifact；一个字都没流出去时才补发答案。
            if !streamed_text.load(Ordering::Relaxed) && !final_text.trim().is_empty() {
                send(
                    &sender,
                    final_artifact(&task_id, &context_id, final_text, &run.usage),
                )
                .await;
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
            )
            .await;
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
            )
            .await;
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
            )
            .await;
        }
    }
    Ok(())
}

/// 从 `Authorization: Bearer <token>` 找到客户端名。
fn principal_of(params: &ServiceParams, shared: &Shared) -> Option<String> {
    let header = params.get("authorization")?.first()?;
    let (scheme, token) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    shared.tokens.get(token.trim()).cloned()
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
fn session_key(principal: &str, agent: &str, context_id: &str) -> String {
    let mut key = String::new();
    for part in [principal, agent, context_id] {
        key.push_str(&part.len().to_string());
        key.push(':');
        key.push_str(part);
    }
    key
}

/// 把一条 A2A 消息里的全部文本片段拼成提示词。
fn prompt_text(message: &Message) -> Option<String> {
    let texts: Vec<&str> = message.parts.iter().filter_map(Part::as_text).collect();
    if texts.is_empty() {
        return None;
    }
    Some(texts.join("\n"))
}

/// 请求 metadata 里的按任务 MCP 服务器。
///
/// 只接受 `infer.task_mcp_commands` 允许的 stdio 命令；HTTP 与其余命令
/// 一律拒绍（否则拿到 bearer token 的客户端可以在这里以 iris-infer 身份
/// 起任意进程）。
fn task_mcp(ctx: &ExecutorContext, shared: &Shared) -> Result<Vec<McpConfig>, A2AError> {
    let Some(value) = ctx
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(METADATA_MCP))
    else {
        return Ok(Vec::new());
    };
    let configs: Vec<McpConfig> = serde_json::from_value(value.clone()).map_err(|error| {
        A2AError::invalid_params(format!("{METADATA_MCP} 不是合法的 MCP 服务器列表: {error}"))
    })?;
    for config in &configs {
        let allowed = !config.is_http()
            && shared
                .task_mcp_commands
                .iter()
                .any(|command| command.trim() == config.command.trim());
        if !allowed {
            return Err(A2AError::invalid_params(format!(
                "{METADATA_MCP} 里的 MCP 命令不允许（检查 infer.task_mcp_commands）: {}",
                config.command
            )));
        }
    }
    Ok(configs)
}

fn store_error(error: core::StoreError) -> A2AError {
    A2AError::internal(format!("会话存储失败: {error}"))
}

async fn send(sender: &mpsc::Sender<Result<StreamResponse, A2AError>>, event: StreamResponse) {
    let _ = sender.send(Ok(event)).await;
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
    // 请求 metadata 里的按任务 MCP 配置（可能带 token）不进 Task。
    let metadata = stored
        .and_then(|task| task.metadata.clone())
        .map(|mut metadata| {
            metadata.remove(METADATA_MCP);
            metadata
        });
    StreamResponse::Task(Task {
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
    })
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

/// 终态 metadata：把累计用量写成 [`METADATA_USAGE`]。
///
/// 序列化失败（理论不会发生）就不带这个键，客户端当作用量未上报。
fn usage_metadata(usage: &Usage) -> Option<HashMap<String, Value>> {
    serde_json::to_value(usage)
        .ok()
        .map(|value| HashMap::from([(METADATA_USAGE.to_string(), value)]))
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
        TEXT_ARTIFACT,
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

#[cfg(test)]
mod tests {
    use super::session_key;

    /// 解开长度前缀编码；段里带 `:` 也能切对。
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
        let key = session_key("a", "agent", "x:agent:y");
        assert_eq!(parse(&key), vec!["a", "agent", "x:agent:y"]);
        // 旧写法下这两组会算出同一个键。
        assert_ne!(key, session_key("a:agent:x", "agent", "y"));
        assert_eq!(
            parse(&session_key("tester", "test", "ctx-1")),
            vec!["tester", "test", "ctx-1"]
        );
    }
}
