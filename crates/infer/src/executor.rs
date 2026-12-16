//! 把 core 的推理接到 a2a-server-lf 的 `AgentExecutor` 上。
//!
//! # 语义
//!
//! - `contextId` 是会话（持久化到 infer 自己的 SQLite 库，键为
//!   `<主体><智能体><上下文>` 三段长度前缀编码）；`taskId` 是一次推理。
//! - 同一个会话同时只跑一个任务，第二个请求直接拒绝。
//! - 子任务用新的 `contextId`；调用深度由服务端从请求 metadata 里的父
//!   任务 id 算，不信任调用方给的值，也不因为深度拒绝请求。父任务 id 必须
//!   存在且属于当前主体，否则报 `invalid_params`。
//! - 请求 metadata 里的 `iris.mcp` 是本次任务专有的 MCP 服务器列表：调用方
//!   按请求给出工具（irish 的沙盒/本机 shell、khala 的节点尝试等），智能体配置
//!   里不挂固定工具。`env` 可以带套接字路径等，但凭据（token）不进消息、不进
//!   `Task.history`、不进 `Task.metadata`、不进日志。
//! - 有效工具取交集而不是相加：带 `iris.mcp` 的任务只拿列表里这些 MCP 的工具，
//!   不继承智能体基础工具；自调用子任务只能拿父任务有的工具。
//! - 自调用工具按主体各建一个，带那个主体自己的 token：子任务以请求方的
//!   身份执行（会话键、任务归属与取消权限都归它）。
//! - 任务归属：`taskId -> 主体` 记在 [`Shared::task_owners`]，服务端的
//!   `RequestAuthorizer` 据此校验按 `task_id` 的读与取消。任务存储本身按
//!   主体分区（见 [`crate::server`]）。
//! - 取消：`CancelTask` 置位 `Cancel`，推理在下一个检查点收手，上下文
//!   照常写回。取消时不拿旧的已完成 step 覆盖已经流出的半截答案。
//! - 流式事件：文本与思考的分片各走一个 artifact，结束时用完整答案替换
//!   文本 artifact（`append=false`），再发终态。
//! - 持久化：会话上下文（`Context`）在接收提示时先存一次，每个完成的 step
//!   之后再存一次，任务结束时再存一次；保存都在同一个后台任务里串行执行。
//!   所以进行中的消息不丢：进程被杀后重新打开同一个 `contextId`，上下文里有
//!   已完成的步骤。
//! - **只保证已完成任务的恢复**：任务记录本身（`Task` 的 history、artifacts、
//!   metadata）仍由官方 `InMemoryTaskStore` 放在内存里，重启后全部丢失，客户端
//!   拿旧 `taskId` 读不到也续跑不了。重启后能恢复的是会话上下文；要完整的
//!   任务记录需要换成持久化的官方 `TaskStore` 实现。
//! - 用量：终态 status update 的 metadata 与终态答案 artifact 的 metadata 都
//!   带 [`META_USAGE`]（`iris.usage`，`Run.usage` 的 JSON），供 khala 等
//!   A2A 客户端读回累计用量。artifact metadata 会被官方 handler 落进
//!   `Task.artifacts`，所以 `GetTask` 也能读到。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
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
    /// 自调用工具：按主体（客户端名）各一个，带那个主体自己的 bearer token。
    /// `allow_self` 关闭时为空。
    pub self_tools: HashMap<String, DynamicTool>,
    /// 系统提示词。
    pub system_prompt: String,
    /// 采样温度。
    pub temperature: Option<f64>,
}

/// 按任务 MCP 的允许范围。
///
/// 从请求 metadata 的 `iris.mcp` 启动的 MCP 分两路校验：
///
/// - khala 节点代理：命令在 [`TaskMcpPolicy::commands`] 里，只接受
///   `<程序> node-mcp --socket <节点套接字目录>/<名字>.sock` 这一种形状，不收
///   `env`、额外参数与节点套接字目录外的路径。
/// - 一般调用者 MCP：命令在 [`TaskMcpPolicy::mcp_commands`] 里，`args`、`env`、
///   `prefix_tools` 由调用者按请求决定（stdio）。
///
/// 两路都先拒绝 HTTP、`cwd` 与单次调用超时。
#[derive(Debug, Clone, Default)]
pub struct TaskMcpPolicy {
    /// 允许以节点代理形状启动的程序（程序名或绝对路径）。
    pub commands: Vec<String>,
    /// 允许调用者按请求启动的 MCP 程序（程序名或绝对路径）；空表示不允许。
    pub mcp_commands: Vec<String>,
    /// 允许调用者按请求连接的 HTTP MCP 地址前缀；空表示不允许 HTTP MCP。
    pub mcp_urls: Vec<String>,
    /// 允许节点代理连接的节点套接字目录；`None` 表示不接受节点作用域 MCP。
    pub node_socket_dir: Option<PathBuf>,
}

/// 各智能体共享的状态。
pub struct Shared {
    /// 会话存储。数据库是 infer 自己的。
    pub store: SessionStore,
    /// bearer token 到客户端名（主体）的映射。
    pub tokens: HashMap<String, String>,
    /// UDS peer uid 到客户端名（主体）的映射。
    pub uids: HashMap<u32, String>,
    /// 任务 id 到服务端计算的调用深度。
    pub lineage: Mutex<HashMap<String, u32>>,
    /// 任务 id 到它的主体（客户端名）。`RequestAuthorizer` 据此校验归属。
    pub task_owners: Mutex<HashMap<String, String>>,
    /// 任务 id 到它的有效工具名。自调用子任务只能拿父任务有的工具。
    pub task_tools: Mutex<HashMap<String, HashSet<String>>>,
    /// 按任务 MCP 的允许范围。
    pub task_mcp: TaskMcpPolicy,
}

/// 一个智能体的 A2A 执行器。
///
/// 每个主体（bearer token 对应的客户端名）一个：自调用子任务用这个主体的
/// 身份，工具也只包含它的自调用工具。
pub struct InferExecutor {
    agent: Arc<AgentRuntime>,
    shared: Arc<Shared>,
    /// 这个执行器服务的主体。
    principal: String,
    /// 这个主体的基础工具：智能体固定工具加它自己的自调用工具。
    tools: Vec<DynamicTool>,
    /// 正在跑的会话键。
    sessions: Arc<Mutex<HashSet<String>>>,
    /// 正在跑的任务的取消句柄。
    cancels: Arc<Mutex<HashMap<String, Cancel>>>,
}

impl InferExecutor {
    /// 给一个主体的一个智能体建执行器。
    pub fn new(
        agent: Arc<AgentRuntime>,
        shared: Arc<Shared>,
        principal: impl Into<String>,
    ) -> Self {
        let principal = principal.into();
        let mut tools = agent.tools.clone();
        if let Some(self_tool) = agent.self_tools.get(&principal) {
            tools.push(self_tool.clone());
        }
        Self {
            agent,
            shared,
            principal,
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
        self.cancels
            .lock()
            .expect("取消表锁被毒化")
            .insert(ctx.task_id.clone(), cancel.clone());
        let agent = Arc::clone(&self.agent);
        let shared = Arc::clone(&self.shared);
        let principal = self.principal.clone();
        let base_tools = self.tools.clone();
        let sessions = Arc::clone(&self.sessions);
        let cancels = Arc::clone(&self.cancels);
        let error_sender = sender.clone();
        tokio::spawn(async move {
            let task = TaskInput {
                agent,
                shared,
                principal,
                base_tools,
                sessions,
                cancels,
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

/// 一次任务的不变输入：哪个智能体、哪个主体、这个主体的基础工具与共享表。
struct TaskInput {
    agent: Arc<AgentRuntime>,
    shared: Arc<Shared>,
    principal: String,
    base_tools: Vec<DynamicTool>,
    sessions: Arc<Mutex<HashSet<String>>>,
    cancels: Arc<Mutex<HashMap<String, Cancel>>>,
}

async fn run_task(
    task: TaskInput,
    ctx: ExecutorContext,
    sender: mpsc::UnboundedSender<Result<StreamResponse, A2AError>>,
) -> Result<(), A2AError> {
    let TaskInput {
        agent,
        shared,
        principal,
        base_tools,
        sessions,
        cancels,
    } = task;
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
                if owners.get(parent).map(String::as_str) != Some(principal.as_str()) {
                    return Err(A2AError::invalid_params(format!(
                        "父任务（{META_PARENT_TASK_ID}）不存在或不属于当前客户端: {parent}"
                    )));
                }
                lineage.get(parent).map(|depth| depth + 1).unwrap_or(0)
            }
            None => 0,
        };
        owners.insert(task_id.clone(), principal.clone());
        lineage.insert(task_id.clone(), depth);
        depth
    };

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

    let mut context = shared.store.load(&key).await.map_err(store_error)?;
    if context.is_empty() {
        context
            .push(RigMessage::system(agent.system_prompt.clone()))
            .await;
    }
    context.push(RigMessage::user(prompt)).await;

    // 本次任务的有效工具：取交集，不是把按任务 MCP 加到智能体固定工具上。
    let tools = effective_tools(&ctx, &shared, &base_tools, parent_task_id.as_deref()).await?;
    shared
        .task_tools
        .lock()
        .expect("任务工具表锁被毒化")
        .insert(
            task_id.clone(),
            tools
                .iter()
                .map(|tool| tool.name().as_str().to_string())
                .collect(),
        );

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
    let has_text = message.parts.iter().any(|part| part.as_text().is_some());
    has_text.then(|| core::a2a::parts_text(&message.parts))
}

/// 本次任务的有效工具。
///
/// 规则是取交集而不是相加：
///
/// - 请求带 `iris.mcp` 时，任务只拿这些按任务 MCP 的工具，不继承智能体基础
///   工具（智能体配置本身不再挂固定 MCP）。
/// - 自调用子任务只能拿父亲任务有的工具。
/// - 其余普通任务拿智能体基础工具与它自己的自调用工具。
async fn effective_tools(
    ctx: &ExecutorContext,
    shared: &Shared,
    base: &[DynamicTool],
    parent_task_id: Option<&str>,
) -> Result<Vec<DynamicTool>, A2AError> {
    let Some(configs) = task_mcp(ctx, shared)? else {
        let Some(parent) = parent_task_id else {
            return Ok(base.to_vec());
        };
        // 父亲的工具表没登记（或者已不在了）就当它没有工具，交集为空。
        let allowed = shared
            .task_tools
            .lock()
            .expect("任务工具表锁被毒化")
            .get(parent)
            .cloned()
            .unwrap_or_default();
        return Ok(base
            .iter()
            .filter(|tool| allowed.contains(tool.name().as_str()))
            .cloned()
            .collect());
    };

    let mut tools = Vec::new();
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

/// 请求 metadata 里的按任务 MCP 服务器；`None` 表示请求没带这个键（普通任务）。
///
/// 带了就逐个校验：节点代理形状或调用者白名单，见 [`check_task_mcp`]。
fn task_mcp(ctx: &ExecutorContext, shared: &Shared) -> Result<Option<Vec<McpConfig>>, A2AError> {
    let Some(value) = ctx
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(META_MCP))
    else {
        return Ok(None);
    };
    let configs: Vec<McpConfig> = serde_json::from_value(value.clone()).map_err(|error| {
        A2AError::invalid_params(format!("{META_MCP} 不是合法的 MCP 服务器列表: {error}"))
    })?;
    for config in &configs {
        check_task_mcp(config, &shared.task_mcp).map_err(|reason| {
            A2AError::invalid_params(format!("{META_MCP} 里的 MCP 配置不允许：{reason}"))
        })?;
    }
    Ok(Some(configs))
}

/// 校验一条按任务 MCP 配置。
///
/// 先看命令是不是 khala 节点代理（[`TaskMcpPolicy::commands`]）：是就只接受
/// `<程序> node-mcp --socket <节点套接字目录>/<名字>.sock` 这一种形状，且
/// 不收 `env`、`cwd`、单次调用超时与 HTTP；否则没有写端点权限的节点任务可以把
/// `khala mcp --endpoint write --socket <写套接字>` 当按任务 MCP 起起来，以
/// iris-infer 的身份拿到 `Actor::system()` 级写端点，绕过节点 attempt 屏障。
///
/// 其余调用者 MCP 走通用配置：
///
/// - stdio：命令在 [`TaskMcpPolicy::mcp_commands`] 里，`args`、`env`、`cwd`、
///   `prefix_tools` 与单次调用超时都由调用者决定。
/// - HTTP：`url` 在 [`TaskMcpPolicy::mcp_urls`] 的前缀列表里，`headers`、
///   `authorization`、单次调用超时都由调用者决定。
fn check_task_mcp(config: &McpConfig, policy: &TaskMcpPolicy) -> Result<(), String> {
    let command = config.command.trim();
    if policy
        .commands
        .iter()
        .any(|allowed| allowed.trim() == command)
    {
        if config.is_http() {
            return Err("节点代理只接受 stdio".to_string());
        }
        if config.url.is_some() || !config.headers.is_empty() || config.authorization.is_some() {
            return Err("节点代理不收 HTTP 选项".to_string());
        }
        if !config.env.is_empty() {
            return Err("节点代理不收环境变量".to_string());
        }
        if config.cwd.is_some() {
            return Err("节点代理不收工作目录".to_string());
        }
        if config.timeout_secs.is_some() {
            return Err("节点代理不收单次调用超时".to_string());
        }
        let dir = policy
            .node_socket_dir
            .as_deref()
            .ok_or_else(|| "没有配 IRIS_INFER__NODE_SOCKET_DIR".to_string())?;
        return match config.args.as_slice() {
            [subcommand, flag, socket] if subcommand == "node-mcp" && flag == "--socket" => {
                let socket = Path::new(socket);
                let name = socket
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                if socket.parent() != Some(dir) || !name.ends_with(".sock") {
                    return Err(format!(
                        "节点代理套接字要落在节点套接字目录 {} 下的 *.sock: {}",
                        dir.display(),
                        socket.display()
                    ));
                }
                Ok(())
            }
            args => Err(format!(
                "节点代理参数只接受 node-mcp --socket <路径>，实得 {args:?}"
            )),
        };
    }

    if config.is_http() {
        let url = config.url.as_deref().map(str::trim).unwrap_or_default();
        if url.is_empty() {
            return Err("HTTP MCP 缺少 url".to_string());
        }
        if !url_allowed(url, &policy.mcp_urls) {
            return Err(format!("HTTP MCP 地址不在 IRIS_INFER__MCP_URLS 里: {url}"));
        }
        return Ok(());
    }

    if policy
        .mcp_commands
        .iter()
        .any(|allowed| allowed.trim() == command)
    {
        return Ok(());
    }
    Err(format!(
        "命令不在 IRIS_INFER__MCP_COMMANDS 或 IRIS_INFER__TASK_MCP_COMMANDS 里: {command}"
    ))
}

/// HTTP MCP 的 URL 是否命中允许的前缀。
///
/// 前缀按 URL 段边界匹配：允许 `http://host:port` 可以覆盖它下面的任意路径，
/// 但不会匹配 `http://host:port.evil.com`。
fn url_allowed(url: &str, allowed: &[String]) -> bool {
    let url = url.trim().trim_end_matches('/');
    allowed.iter().any(|prefix| {
        let prefix = prefix.trim().trim_end_matches('/');
        !prefix.is_empty()
            && (url == prefix
                || url
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/')))
    })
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
    // 请求 metadata 里的按任务 MCP 配置（可能带 token）不进 Task。
    let metadata = stored
        .and_then(|task| task.metadata.clone())
        .map(|mut metadata| {
            metadata.remove(META_MCP);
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
