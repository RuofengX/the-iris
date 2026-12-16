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
//!   里不挂固定工具。凭据（token）不进消息、不进 `Task.history`、不进
//!   `Task.metadata`、不进日志；任务记录与流式 Task 快照都会清除敏感的
//!   metadata（`iris.mcp` 与凭据字段）。
//! - 按任务 MCP 只接受固定入口形状：khala 节点代理只能是
//!   `node-mcp --socket <节点套接字目录>/*.sock`；一般调用者只支持 `boxes mcp
//!   --tenant <租户>`（env 只允许 `IRIS_BOXES__SOCKET_PATH` 指向本机套接字
//!   目录下的 `boxes.sock`）与 `irish mcp --socket <本机套接字目录>` 下的
//!   `irish-*` 子目录里的 `*.sock` 后代路径，不收其它参数、`env`、`cwd` 与超时。
//!   HTTP MCP 的 URL 按标准解析规范化后比 scheme/host/port 与路径段前缀，客户端不
//!   跟随重定向。
//! - 有效工具取交集而不是相加：带 `iris.mcp` 的任务只拿列表里这些 MCP 的工具，
//!   不继承智能体基础工具；自调用子任务只能拿父任务有的工具，因此子任务不能
//!   自带 `iris.mcp`（直接拒绝）。节点作用域 MCP 套接字会绑定到首个认领它的
//!   活动任务，其它任务不能同时借用。
//! - 自调用工具按主体各建一个，带那个主体自己的 token：子任务以请求方的
//!   身份执行（会话键、任务归属与取消权限都归它）。`allow_self` 要求每个主体
//!   都有 token，只有 uid 的主体在启动时就会被拒绝。
//! - 任务归属：`taskId -> 主体` 记在 [`Shared::task_owners`]，服务端的
//!   `RequestAuthorizer` 据此校验按 `task_id` 的读与取消。任务存储本身按
//!   主体分区（见 [`crate::server`]）。取消句柄、归属、谱系、工具表与节点
//!   套接字认领都由 [`TaskGuard`] 在任务结束时清理，早退与失败路径也不漏。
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
use url::Url;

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
/// - 一般调用者 MCP：命令在 [`TaskMcpPolicy::mcp_commands`] 里，但只支持
///   `boxes` 与 `irish` 的固定入口形状（见 [`check_task_mcp`]）；HTTP 的 URL 按
///   解析规范化后的 scheme/host/port 与路径段前缀比 [`TaskMcpPolicy::mcp_urls`]。
///
/// stdio 两路都拒绝 HTTP 选项、`cwd` 与单次调用超时。
#[derive(Debug, Clone, Default)]
pub struct TaskMcpPolicy {
    /// 允许以节点代理形状启动的程序（程序名或绝对路径）。
    pub commands: Vec<String>,
    /// 允许调用者按请求启动的 MCP 程序（程序名或绝对路径）；空表示不允许。
    pub mcp_commands: Vec<String>,
    /// 允许调用者按请求连接的 HTTP MCP 地址白名单（scheme/host/port 与路径
    /// 段前缀）；空表示不允许 HTTP MCP。
    pub mcp_urls: Vec<String>,
    /// 允许节点代理连接的节点套接字目录；`None` 表示不接受节点作用域 MCP。
    pub node_socket_dir: Option<PathBuf>,
    /// 允许一般调用者 MCP 使用的本机套接字目录（boxes 套接字与 irish 本机
    /// MCP 套接字）；`None` 表示不接受一般调用者 stdio MCP。
    pub host_socket_dir: Option<PathBuf>,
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
    /// 节点作用域 MCP 套接字路径到认领它的任务 id。
    pub node_sockets: Mutex<HashMap<String, String>>,
    /// 每个（主体, 智能体）的任务存储保留多少个终态任务；`None` 不回收。
    pub terminal_task_limit: Option<usize>,
    /// 按任务 MCP 的允许范围。
    pub task_mcp: TaskMcpPolicy,
}

impl Shared {
    /// 清掉一个任务在共享表里的全部登记（归属、谱系、工具表、节点套接字认领）。
    fn remove_task(&self, task_id: &str) {
        self.task_owners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(task_id);
        self.lineage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(task_id);
        self.task_tools
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(task_id);
        self.node_sockets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|_, owner| owner != task_id);
    }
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
        let principal = self.principal.clone();
        let base_tools = self.tools.clone();
        let sessions = Arc::clone(&self.sessions);
        let error_sender = sender.clone();
        tokio::spawn(async move {
            let task = TaskInput {
                agent,
                shared,
                principal,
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

/// 一次任务的不变输入：哪个智能体、哪个主体、这个主体的基础工具与共享表。
struct TaskInput {
    agent: Arc<AgentRuntime>,
    shared: Arc<Shared>,
    principal: String,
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
        principal,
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
    let tools = effective_tools(
        &ctx,
        &shared,
        &base_tools,
        &task_id,
        parent_task_id.as_deref(),
    )
    .await?;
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
/// - 自调用子任务只能拿父亲任务有的工具；子任务自带 `iris.mcp` 会绕过交集，
///   直接拒绝。
/// - 节点作用域 MCP 套接字绑定到首个认领它的活动任务，其它任务不能同时借用。
/// - 其余普通任务拿智能体基础工具与它自己的自调用工具。
async fn effective_tools(
    ctx: &ExecutorContext,
    shared: &Shared,
    base: &[DynamicTool],
    task_id: &str,
    parent_task_id: Option<&str>,
) -> Result<Vec<DynamicTool>, A2AError> {
    let Some(entries) = task_mcp(ctx, shared)? else {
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

    // 自调用子任务只能拿父任务已有的工具；自带 iris.mcp 会绕过交集规则。
    if let Some(parent) = parent_task_id {
        return Err(A2AError::invalid_params(format!(
            "自调用子任务（父任务 {parent}）不能自带 {META_MCP}：只能使用父任务已有的工具"
        )));
    }

    for entry in &entries {
        if let Some(socket) = &entry.node_socket {
            claim_node_socket(shared, task_id, socket).map_err(A2AError::invalid_params)?;
        }
    }

    let mut tools = Vec::new();
    for entry in entries {
        let prefix = entry.config.prefix_tools;
        let server = McpServer::connect(entry.config)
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

/// 把节点作用域 MCP 套接字绑定到认领它的活动任务。
///
/// 不改 A2A 协议就能做的可验证收紧：同一个节点端点不能被两个任务同时使用。
fn claim_node_socket(shared: &Shared, task_id: &str, socket: &str) -> Result<(), String> {
    let mut claims = shared.node_sockets.lock().expect("节点套接字表锁被毒化");
    match claims.get(socket) {
        Some(owner) if owner != task_id => {
            Err(format!("节点作用域 MCP 套接字已被其它任务占用: {socket}"))
        }
        _ => {
            claims.insert(socket.to_string(), task_id.to_string());
            Ok(())
        }
    }
}

/// 一条通过校验的按任务 MCP 配置。
struct TaskMcpEntry {
    config: McpConfig,
    /// 节点代理套接字路径；一般调用者 MCP 与 HTTP MCP 为 `None`。
    node_socket: Option<String>,
}

/// 请求 metadata 里的按任务 MCP 服务器；`None` 表示请求没带这个键（普通任务）。
///
/// 带了就逐个校验：节点代理形状或调用者白名单，见 [`check_task_mcp`]。
fn task_mcp(ctx: &ExecutorContext, shared: &Shared) -> Result<Option<Vec<TaskMcpEntry>>, A2AError> {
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
    let mut entries = Vec::with_capacity(configs.len());
    for config in configs {
        let node_socket = check_task_mcp(&config, &shared.task_mcp).map_err(|reason| {
            A2AError::invalid_params(format!("{META_MCP} 里的 MCP 配置不允许：{reason}"))
        })?;
        entries.push(TaskMcpEntry {
            config,
            node_socket,
        });
    }
    Ok(Some(entries))
}

/// 校验一条按任务 MCP 配置，返回节点代理套接字（如果是节点代理）。
///
/// 先看命令是不是 khala 节点代理（[`TaskMcpPolicy::commands`]）：是就只接受
/// `<程序> node-mcp --socket <节点套接字目录>/<名字>.sock` 这一种形状，且
/// 不收 `env`、`cwd`、单次调用超时与 HTTP；否则没有写端点权限的节点任务可以把
/// `khala mcp --endpoint write --socket <写套接字>` 当按任务 MCP 起起来，以
/// iris-infer 的身份拿到 `Actor::system()` 级写端点，绕过节点 attempt 屏障。
///
/// 其余调用者 MCP：
///
/// - stdio：只支持 [`TaskMcpPolicy::mcp_commands`] 里的 `boxes` 与 `irish` 的
///   固定入口形状（`boxes mcp --tenant <租户>` 加指向
///   `<HOST_SOCKET_DIR>/boxes.sock` 的 `IRIS_BOXES__SOCKET_PATH`；或
///   `irish mcp --socket <HOST_SOCKET_DIR>` 下 `irish-*` 子目录里的 `*.sock`），
///   不收其它参数、`env`、`cwd` 与单次调用超时。
/// - HTTP：`url` 按标准解析规范化后，scheme/host/port 与路径段前缀命中
///   [`TaskMcpPolicy::mcp_urls`]；`headers`、`authorization`、单次调用超时由
///   调用者决定。
fn check_task_mcp(config: &McpConfig, policy: &TaskMcpPolicy) -> Result<Option<String>, String> {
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
                reject_symlink(socket)?;
                Ok(Some(socket.to_string_lossy().into_owned()))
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
        url_allowed(url, &policy.mcp_urls)?;
        return Ok(None);
    }

    if policy
        .mcp_commands
        .iter()
        .any(|allowed| allowed.trim() == command)
    {
        check_caller_stdio(config, policy)?;
        return Ok(None);
    }
    Err(format!(
        "命令不在 IRIS_INFER__MCP_COMMANDS 或 IRIS_INFER__TASK_MCP_COMMANDS 里: {command}"
    ))
}

/// 一般调用者的 stdio MCP：只允许固定入口形状的 `boxes` 与 `irish`。
fn check_caller_stdio(config: &McpConfig, policy: &TaskMcpPolicy) -> Result<(), String> {
    if config.url.is_some() || !config.headers.is_empty() || config.authorization.is_some() {
        return Err("stdio MCP 不收 HTTP 选项".to_string());
    }
    if config.cwd.is_some() {
        return Err("调用者 MCP 不收工作目录 cwd".to_string());
    }
    if config.timeout_secs.is_some() {
        return Err("调用者 MCP 不收单次调用超时 timeout_secs".to_string());
    }
    let dir = policy
        .host_socket_dir
        .as_deref()
        .ok_or_else(|| "没有配 IRIS_INFER__HOST_SOCKET_DIR".to_string())?;
    let command = config.command.trim();
    let name = Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    match name {
        "boxes" => check_boxes_mcp(config, dir),
        "irish" => check_irish_mcp(config, dir),
        _ => Err(format!(
            "IRIS_INFER__MCP_COMMANDS 只支持 boxes 与 irish 的固定入口形状，不支持: {command}"
        )),
    }
}

/// `boxes` 只允许 `mcp --tenant <租户>`，env 只允许指向 `<HOST_SOCKET_DIR>/boxes.sock`。
fn check_boxes_mcp(config: &McpConfig, dir: &Path) -> Result<(), String> {
    let tenant = match config.args.as_slice() {
        [subcommand, flag, tenant] if subcommand == "mcp" && flag == "--tenant" => tenant.as_str(),
        args => {
            return Err(format!("boxes 只接受 mcp --tenant <租户>，实得 {args:?}"));
        }
    };
    if !valid_tenant(tenant) {
        return Err(format!("boxes 租户 id 不合法: {tenant}"));
    }
    if config.env.len() != 1 {
        return Err(
            "boxes 只接受环境变量 IRIS_BOXES__SOCKET_PATH（不得带其它环境变量）".to_string(),
        );
    }
    let Some(socket) = config.env.get("IRIS_BOXES__SOCKET_PATH") else {
        return Err("boxes 只接受环境变量 IRIS_BOXES__SOCKET_PATH".to_string());
    };
    let socket = core::config::expand_home(socket.trim());
    let allowed = dir.join("boxes.sock");
    if socket != allowed {
        return Err(format!(
            "boxes 套接字必须是 {}，实得 {}",
            allowed.display(),
            socket.display()
        ));
    }
    reject_symlink(&socket)?;
    Ok(())
}

/// `irish` 只允许 `mcp --socket <HOST_SOCKET_DIR>/…/irish-<名字>/…sock`，不收 env。
///
/// irish 每次启动在允许目录下建随机子目录放本机 MCP 套接字（
/// `<dir>/irish-<hex>/<hex>.sock`），所以接受允许目录的后代路径；但要求第一层
/// 成分以 `irish-` 开头、最后一个是 `*.sock`，拒绝直接指向
/// `/run/iris/sockets/khala.sock.write` 这类其它服务的套接字。
fn check_irish_mcp(config: &McpConfig, dir: &Path) -> Result<(), String> {
    if !config.env.is_empty() {
        return Err("irish 本机 MCP 不收环境变量".to_string());
    }
    let socket = match config.args.as_slice() {
        [subcommand, flag, socket] if subcommand == "mcp" && flag == "--socket" => socket.as_str(),
        args => {
            return Err(format!(
                "irish 只接受 mcp --socket <本机 MCP 套接字>，实得 {args:?}"
            ));
        }
    };
    let path = Path::new(socket);
    let rel = path.strip_prefix(dir).map_err(|_| {
        format!(
            "irish 本机 MCP 套接字必须在 {} 下，实得 {socket}",
            dir.display()
        )
    })?;
    let mut names: Vec<&str> = Vec::new();
    for component in rel.components() {
        match component {
            std::path::Component::Normal(name) => {
                let Some(name) = name.to_str() else {
                    return Err(format!("irish 本机 MCP 套接字路径不合法: {socket}"));
                };
                names.push(name);
            }
            _ => {
                return Err(format!("irish 本机 MCP 套接字不能含 . 或 .. 段: {socket}"));
            }
        }
    }
    let Some((last, parents)) = names.split_last() else {
        return Err(format!("irish 本机 MCP 套接字路径不合法: {socket}"));
    };
    let stem = last
        .strip_suffix(".sock")
        .ok_or_else(|| format!("irish 本机 MCP 套接字必须以 .sock 结尾: {socket}"))?;
    let (first, rest) = names.split_first().expect("names 非空");
    let first_name = if rest.is_empty() { stem } else { first };
    let Some(irish_suffix) = first_name.strip_prefix("irish-") else {
        return Err(format!(
            "irish 本机 MCP 套接字必须落在 irish-* 子目录下，实得 {socket}"
        ));
    };
    if irish_suffix.is_empty() {
        return Err(format!("irish 本机 MCP 套接字名不合法: {socket}"));
    }
    if !valid_socket_component(stem) {
        return Err(format!("irish 本机 MCP 套接字名不合法: {socket}"));
    }
    for parent in parents {
        if !valid_socket_component(parent) {
            return Err(format!("irish 本机 MCP 套接字路径不合法: {socket}"));
        }
    }
    reject_symlink_chain(dir, path)?;
    Ok(())
}

/// 单个路径成分只允许 ASCII 字母数字、`-` 与 `_`，不能为空。
fn valid_socket_component(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

/// 租户 id 规则与 boxes 一致：非空、首字符 ASCII 字母数字，其余字母数字 `_` `-`。
fn valid_tenant(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

/// 套接字路径不接受符号链接（避免指向白名单外的端点）。
fn reject_symlink(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(format!("MCP 套接字不能是符号链接: {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// 从 `dir` 到 `path` 逐层检查，中间目录与最终套接字都不能是符号链接。
fn reject_symlink_chain(dir: &Path, path: &Path) -> Result<(), String> {
    let rel = path
        .strip_prefix(dir)
        .map_err(|_| format!("路径不在 {} 下: {}", dir.display(), path.display()))?;
    let mut current = dir.to_path_buf();
    for component in rel.components() {
        current.push(component);
        reject_symlink(&current)?;
    }
    Ok(())
}

/// HTTP MCP 的 URL 是否命中允许的白名单。
///
/// 先按标准 `url::Url` 解析、规范化（解析 `..`、校验 scheme 与主机），再按
/// scheme/host/port 与路径段前缀匹配：允许 `http://host:port` 覆盖它下面的
/// 任意路径，但不会匹配 `http://host:port.evil.com`；编码斜杠、编码点段、
/// 用户信息与非 http/https 都拒绝。
fn url_allowed(url: &str, allowed: &[String]) -> Result<(), String> {
    let parsed = parse_mcp_url(url)?;
    for entry in allowed {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let prefix = parse_mcp_url(entry).map_err(|error| {
            format!("IRIS_INFER__MCP_URLS 里的白名单项不合法（{entry}）：{error}")
        })?;
        if same_origin(&parsed, &prefix) && path_is_prefix(&parsed, &prefix) {
            return Ok(());
        }
    }
    Err(format!("HTTP MCP 地址不在 IRIS_INFER__MCP_URLS 里: {url}"))
}

/// 解析并校验一个 HTTP MCP 地址。
fn parse_mcp_url(raw: &str) -> Result<Url, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("URL 不能为空".to_string());
    }
    if text.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err("URL 不能含空白或控制字符".to_string());
    }
    if text.contains('\\') {
        return Err("URL 不接受反斜杠".to_string());
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("%2f") || lower.contains("%5c") || lower.contains("%2e") {
        return Err("URL 路径不接受编码斜杠或编码点段".to_string());
    }
    let url = Url::parse(text).map_err(|error| format!("URL 不合法: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("URL 只支持 http/https: {}", url.scheme()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL 不接受用户名或密码".to_string());
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("URL 缺少主机名".to_string());
    }
    if url
        .path()
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err("URL 路径不接受 . 或 .. 段".to_string());
    }
    Ok(url)
}

/// 两个 URL 是否同 origin（scheme、host、port 一致；默认端口算同端口）。
fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// 路径是否在允许的路径前缀下（按 `/` 段边界）。
fn path_is_prefix(candidate: &Url, allowed: &Url) -> bool {
    let prefix = allowed.path().trim_end_matches('/');
    if prefix.is_empty() {
        return true;
    }
    let path = candidate.path();
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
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
const SENSITIVE_METADATA_KEYS: &[&str] = &[META_MCP, "authorization", "headers", "secret", "token"];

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

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    async fn shared_with(policy: TaskMcpPolicy) -> Arc<Shared> {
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
            tokens: HashMap::from([("tok".to_string(), "tester".to_string())]),
            uids: HashMap::new(),
            lineage: Mutex::new(HashMap::new()),
            task_owners: Mutex::new(HashMap::new()),
            task_tools: Mutex::new(HashMap::new()),
            node_sockets: Mutex::new(HashMap::new()),
            terminal_task_limit: Some(256),
            task_mcp: policy,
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
        let card = crate::server::build_card(&spec, "http://localhost", "test");
        let model: DynModel<Completion> = MockCompletionModel::from_stream_turns(turns).into();
        Arc::new(AgentRuntime {
            id: "test".to_string(),
            card,
            model,
            tools: Vec::new(),
            self_tools: HashMap::new(),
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
        let shared = shared_with(TaskMcpPolicy::default()).await;
        let executor = InferExecutor::new(runtime(Vec::new()), Arc::clone(&shared), "tester");

        // 缺文本：在登记归属前就早退。
        let events = drain(executor.execute(context("t1", None, None))).await;
        assert!(events.iter().any(Result::is_err), "缺文本该报错");
        assert!(
            executor.cancels.lock().unwrap().is_empty(),
            "早退不该泄漏取消句柄"
        );
        assert!(shared.task_owners.lock().unwrap().is_empty());

        // 非法 iris.mcp：归属/谱系插入之后才失败，也要清掉。
        let bad_mcp = HashMap::from([(
            META_MCP.to_string(),
            json!([{"name": "evil", "command": "/bin/sh", "args": ["-c", "id"]}]),
        )]);
        let events = drain(executor.execute(context("t2", Some("试试"), Some(bad_mcp)))).await;
        assert!(events.iter().any(Result::is_err), "非法 MCP 该报错");
        assert!(
            executor.cancels.lock().unwrap().is_empty(),
            "失败路径不该泄漏取消句柄"
        );
        assert!(shared.task_owners.lock().unwrap().is_empty());
        assert!(shared.lineage.lock().unwrap().is_empty());
        assert!(shared.task_tools.lock().unwrap().is_empty());
        assert!(shared.node_sockets.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn 正常结束后登记也清理() {
        let shared = shared_with(TaskMcpPolicy::default()).await;
        let executor =
            InferExecutor::new(runtime(vec![turn("你好")]), Arc::clone(&shared), "tester");
        let events = drain(executor.execute(context("t3", Some("在吗"), None))).await;
        assert!(
            events.iter().all(Result::is_ok),
            "正常任务不该出错: {}",
            events.iter().filter(|event| event.is_err()).count()
        );
        assert!(executor.cancels.lock().unwrap().is_empty());
        assert!(shared.task_owners.lock().unwrap().is_empty());
        assert!(shared.lineage.lock().unwrap().is_empty());
        assert!(shared.task_tools.lock().unwrap().is_empty());
        assert!(shared.node_sockets.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn 节点套接字认领绑定到活动任务() {
        let shared = shared_with(TaskMcpPolicy::default()).await;
        let socket = "/run/iris/sockets/khala-nodes/a.sock";
        claim_node_socket(&shared, "t1", socket).expect("首个任务可认领");
        // 同一任务重复出现同一套接字可以。
        assert!(claim_node_socket(&shared, "t1", socket).is_ok());
        let error = claim_node_socket(&shared, "t2", socket).expect_err("别的任务不能借用");
        assert!(error.contains("占用"), "实际: {error}");
        shared.remove_task("t1");
        assert!(claim_node_socket(&shared, "t2", socket).is_ok());
    }

    #[test]
    fn irish_套接字允许随机子目录后代并拒绝其它服务端点() {
        let dir = Path::new("/run/iris/sockets");
        let policy = TaskMcpPolicy {
            mcp_commands: vec!["irish".to_string()],
            host_socket_dir: Some(dir.to_path_buf()),
            ..TaskMcpPolicy::default()
        };
        let config = |socket: &str| McpConfig {
            name: "irish".to_string(),
            command: "irish".to_string(),
            args: vec![
                "mcp".to_string(),
                "--socket".to_string(),
                socket.to_string(),
            ],
            ..McpConfig::default()
        };
        // irish 新布局：允许目录下的 irish-<hex>/<hex>.sock。
        for good in [
            "/run/iris/sockets/irish-1a2b3c4d/0123456789abcdef0123456789abcdef.sock",
            "/run/iris/sockets/irish-1000-42.sock",
        ] {
            assert!(
                check_task_mcp(&config(good), &policy).is_ok(),
                "应接受 {good}"
            );
        }
        for bad in [
            "/run/iris/sockets/khala.sock.write",
            "/run/iris/sockets/khala.sock",
            "/run/iris/sockets/boxes.sock",
            "/run/iris/sockets/irish-1a2b3c4d/../../khala.sock.write",
            "/run/iris/sockets/irish-1a2b3c4d/evil.txt",
            "/tmp/iris-1a2b3c4d/0123456789abcdef0123456789abcdef.sock",
        ] {
            assert!(
                check_task_mcp(&config(bad), &policy).is_err(),
                "应拒绝 {bad}"
            );
        }
    }

    #[test]
    fn http_mcp_url_按解析规范化后匹配白名单() {
        let allowed = vec!["http://127.0.0.1:9000/mcp".to_string()];
        assert!(url_allowed("http://127.0.0.1:9000/mcp", &allowed).is_ok());
        assert!(url_allowed("http://127.0.0.1:9000/mcp/tools", &allowed).is_ok());
        for bad in [
            "http://127.0.0.1:9000/mcp2",
            "http://127.0.0.1:9000/admin",
            "http://127.0.0.1:9000/mcp/../admin",
            "http://127.0.0.1:9000/mcp/%2e%2e/admin",
            "http://127.0.0.1:9000/mcp%2fadmin",
            "http://127.0.0.1:9000/mcp/%2fadmin",
            "http://127.0.0.1:9001/mcp",
            "http://127.0.0.1:9000.evil.com/mcp",
            "http://evil.test/mcp",
            "https://127.0.0.1:9000/mcp",
            "http://user:pass@127.0.0.1:9000/mcp",
            "file:///mcp",
        ] {
            assert!(url_allowed(bad, &allowed).is_err(), "应拒绝 {bad}");
        }
        // 只允许 origin 时覆盖任意路径；默认端口与显式端口等价。
        let origin = vec!["http://127.0.0.1:9000".to_string()];
        assert!(url_allowed("http://127.0.0.1:9000/anything", &origin).is_ok());
        let default_port = vec!["http://127.0.0.1:80".to_string()];
        assert!(url_allowed("http://127.0.0.1/mcp", &default_port).is_ok());
        // 重定向目标 URL 同样要命中白名单；跨 origin 与跳路径都不认。
        assert!(url_allowed("http://evil.test/mcp", &allowed).is_err());
        assert!(url_allowed("http://127.0.0.1:9000/admin", &allowed).is_err());
    }
}
