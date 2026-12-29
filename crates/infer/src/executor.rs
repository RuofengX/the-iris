//! 把 core 的推理接到 a2a-server-lf 的 `AgentExecutor` 上。
//!
//! # 语义
//!
//! - `contextId` 是会话（持久化到 infer 自己的 SQLite 库）；`taskId` 是一次推理。
//! - 会话按「主体 + 智能体 + 上下文」隔离，见 [`session_key`]。主体由入口中间件
//!   （[`crate::server`]）从可信来源算出：本机 UDS 用连接方 `SO_PEERCRED` 的 uid，
//!   对外 HTTP 用 Bearer token 的摘要。同一个套接字上不同 uid 各有自己的会话空间，
//!   拿别人的 `contextId` 接不上别人的会话。没有主体头的调用（只可能来自不经入口、
//!   直接挂路由的测试）共享 [`NO_PRINCIPAL`] 空间；这不是漏洞，因为入口总在转发前
//!   清掉客户端自己送的 [`PRINCIPAL_HEADER`]。
//! - 任务记录按主体隔离：[`Shared::task_owners`] 记 task id 到主体的归属，跟终态
//!   任务记录同寿命（[`SanitizingTaskStore`] 在内层存储回收记录时一起清）。官方
//!   `RequestAuthorizer`（[`authorize_task`]）把跨主体的 `GetTask` / `CancelTask` /
//!   `SubscribeToTask` 一律按「任务不存在」拒掉，不会先把别人的任务改成已取消；
//!   `ListTasks` 由 [`PrincipalScopedHandler`] 按主体过滤响应。`run_task` panic 时
//!   任务记录停在非终态、不会被终态回收，[`TaskGuard`] 在析构里把该任务的归属与
//!   谱系一起清掉；正常结束或错误返回的任务归属保留到终态记录回收。
//! - 自调用（`allow_self`）：自调用工具走本机 UDS，连接方是 infer 自己的 uid。
//!   执行器把这类「内部调用」单独放行：可以引用任何存在的父任务，子任务的主体继承
//!   父任务主体（不继承调用者自己的 uid 主体），也可以读取/取消这些任务。只有
//!   infer 进程自己（单进程）能在这个 uid 上出现，其他主体之间仍互不可见。
//! - 同一个会话同时只跑一个任务，第二个请求直接拒绝。会话互斥与取消登记挂在跨卡片
//!   共享的 [`Shared`] 里，改/删卡片重建执行器不会丢掉在跑任务的互斥与取消句柄。
//! - 子任务用新的 `contextId`；调用深度由服务端从请求 metadata 里的父任务 id
//!   算，不信任调用方给的值，也不因为深度拒绝请求。父任务 id 必须存在；普通调用
//!   还要求它属于同一主体，否则报 `invalid_params`。
//! - 调用者按请求在 metadata 的 `iris.mcp` 里提供 HTTP MCP 服务器（`McpConfig`
//!   JSON 数组，`url` + 可选 `socket` 走 UDS），与全局 `default_mcp` 工具、
//!   卡片自带的 `mcp` 工具（建卡时连接并追加在 `default_mcp` 之后）一起构成本轮
//!   的有效工具。同名工具不静默取舍，本轮以 `Failed` 结束
//!   （规则来自 `core::InferError::DuplicateTool`）。infer 不启动子进程，不会以
//!   自身身份执行 stdio 命令。凭据不进消息、`Task.history`、`Task.metadata` 与
//!   日志；任务记录与流式 Task 快照都会清除敏感 metadata。
//! - 安全边界（已写入文档的设计，不做白名单）：能连上 infer 的任何入口，就等于
//!   能以 `iris-infer` 进程的身份向任意可达的 HTTP 服务发起请求，并且能带上调用方
//!   给的任意请求头（含 `authorization`）。套接字权限与入口鉴权是唯一的边界，
//!   不要把本进程暴露给不受信任的调用方。
//! - 取消：`CancelTask` 置位 `Cancel`，推理在下一个检查点收手，上下文照常写回。
//!   流被调用方端掉（`send` 失败）等价于取消：a2a-server 在「任务已入 store、
//!   `execute` 还没登记取消句柄」的窗口里收到 `CancelTask` 时会丢掉执行流，把发送
//!   失败当作取消可以让那段窗口里的取消也不丢。取消时不拿旧的已完成 step 覆盖
//!   已经流出的半截答案。
//! - 流式事件：文本与思考的分片各走一个 artifact，结束时用完整答案替换文本
//!   artifact（`append=false`），再发终态。
//! - 持久化：会话上下文在接收提示时先存一次，每个完成的 step 之后再存一次，
//!   任务结束时再存一次；任务记录由 `crate::tasks::SqliteTaskStore` 落到任务库
//!   （`IRIS_INFER__TASKS_DB`），重启后仍能按主体查到（归属与谱系随任务记录
//!   落库并在装载卡片时恢复到 `Shared`）。答案与终态事件先发给调用方，之后才等
//!   落库；落库失败只在 stderr 告警，不把已经算出来的答案抹掉。
//! - 用量：终态 status update 的 metadata 与终态答案 artifact 的 metadata 都带
//!   `META_USAGE`（`iris.usage`），供 khala 等 A2A 客户端读回累计用量。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use a2a::{
    A2AError, AgentCard, Artifact, CancelTaskRequest, DeleteTaskPushNotificationConfigRequest,
    GetExtendedAgentCardRequest, GetTaskPushNotificationConfigRequest, GetTaskRequest,
    ListTaskPushNotificationConfigsRequest, ListTaskPushNotificationConfigsResponse,
    ListTasksRequest, ListTasksResponse, Message, Part, SendMessageRequest, SendMessageResponse,
    StreamResponse, SubscribeToTaskRequest, Task, TaskArtifactUpdateEvent,
    TaskPushNotificationConfig, TaskState, TaskStatus, TaskStatusUpdateEvent,
};
use a2a_server::middleware::ServiceParams;
use a2a_server::pagination::{MAX_PAGE_SIZE, resolve_page_size};
use a2a_server::{AgentExecutor, DefaultRequestHandler, ExecutorContext, RequestHandler};
use futures::stream::BoxStream;
use rig_core::DynModel;
use rig_core::completion::Message as RigMessage;
use rig_core::completion::Usage;
use rig_core::completion::message::{StopReason, ToolResult};
use rig_core::operation::Completion;
use rig_core::streaming::{Item, StreamEvent};
use rig_core::tool::DynamicTool;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use core::protocol::{
    ARTIFACT_REASONING, ARTIFACT_RESPONSE, META_MCP, META_PARENT_TASK_ID, META_SYSTEM_INSTRUCTIONS,
    META_TOOL_EVENT, META_USAGE,
};
use core::{Cancel, Context, End, Inference, McpConfig, McpServer, SessionStore, TaskScope};

/// 主体来源的请求头：入口中间件（[`crate::server`]）从可信来源算出后写进来。
///
/// 它在 [`crate::server`] 的转发处注入，客户端自己送的同一个头会被清掉，所以
/// 执行器读到的值不可能由调用方伪造。
pub const PRINCIPAL_HEADER: &str = "x-iris-principal";

/// 没有主体头时的主体名：只可能来自不经入口、直接挂路由的调用（测试等）。
pub const NO_PRINCIPAL: &str = "none";

/// 一个智能体运行期的全部固定部件。
pub struct AgentRuntime {
    /// 路由 id。
    pub id: String,
    /// 对外的 AgentCard。
    pub card: AgentCard,
    /// 模型句柄（建卡时若能构出就存下；未配置 provider 时为 `None`）。
    pub model: Option<DynModel<Completion>>,
    /// 基础工具，普通任务都带上（节点作用域任务与自调用子任务受交集约束）。
    /// 从配置构建时先放全局 `default_mcp` 工具、再追加卡片自带的 `mcp` 工具；
    /// 调用者还可以在 `iris.mcp` 里按请求追加。测试可以直接构造它。
    pub tools: Vec<DynamicTool>,
    /// 自调用工具：`allow_self` 关闭时为空。
    pub self_tool: Option<DynamicTool>,
    /// 系统提示词。
    pub system_prompt: String,
    /// 采样温度。
    pub temperature: Option<f64>,
    /// 卡片定义（原生工具与模型解析需要）。
    pub spec: crate::config::InferAgent,
    /// 注册表弱引用：原生工具与每任务模型解析用它；测试可直接构造为 `None`。
    pub registry: Option<std::sync::Weak<crate::cards::Registry>>,
    /// 每次任务开始时解析模型的工厂（优先于固定 `model`）；
    /// `None` 时直接用 `model`。
    pub model_resolver: Option<crate::cards::ModelFactory>,
}

/// 内部头：入口门控写入的「允许携带父任务 id」开关（默认 true）。
pub const ALLOW_PARENT_TASK_HEADER: &str = "x-iris-allow-parent-task";

/// 内部头：入口门控写入的「本作用域允许委派」开关（默认 true）。
pub const SCOPE_ALLOW_DELEGATE_HEADER: &str = "x-iris-scope-allow-delegate";

/// 各智能体共享的状态。
///
/// 跨卡片版本共享：改/删卡片会重建 `AgentEntry` 与 `InferExecutor`，但正在跑的
/// 任务的会话互斥（[`Shared::sessions`]）与取消句柄（[`Shared::cancels`]）挂在这
/// 里，不会随旧卡片丢弃。
pub struct Shared {
    /// 会话存储。数据库是 infer 自己的。
    pub store: SessionStore,
    /// 任务 id 到服务端计算的调用深度；跟任务记录同寿命（终态记录回收时清）。
    pub lineage: Mutex<HashMap<String, u32>>,
    /// 任务 id 到它所属的主体；跟任务记录同寿命（终态记录回收时清）。
    ///
    /// 已结束但记录还在的任务也要能按主体查到，所以不在任务结束时删，而是由
    /// [`SanitizingTaskStore`] 跟着内层存储的终态回收一起清掉。
    pub task_owners: Mutex<HashMap<String, String>>,
    /// 每个（智能体）任务存储保留多少条终态任务；`None` 不回收。
    pub terminal_task_limit: Option<usize>,
    /// 正在跑的会话键。
    sessions: Mutex<HashSet<String>>,
    /// 正在跑的任务的取消句柄，带它所属的主体与卡片。
    cancels: Mutex<HashMap<String, CancelEntry>>,
    /// 按最终归属主体（`owner`）的运行中任务数。
    running: Mutex<HashMap<String, usize>>,
    /// context_id 到运行中回合的插话队列（steer）。
    steers: std::sync::Arc<Mutex<HashMap<String, core::SteerQueue>>>,
    /// 按主体的并发任务上限（默认无上限）。
    limits: Mutex<HashMap<String, usize>>,
    /// 宿主注入的统一文件保存目录空间（供 A2A / delegate 产物保存使用）。
    save_space: Mutex<Option<core::save_space::SaveSpace>>,
    /// 底层上下文折叠配置（所有会话默认开启；宿主改配置后新任务立即生效）。
    pub compact_config: std::sync::RwLock<core::compact::CompactConfig>,
}

impl Shared {
    /// 建一份新的跨卡片共享状态：归属/谱系/会话互斥/取消登记都从空开始。
    pub fn new(store: SessionStore, terminal_task_limit: Option<usize>) -> Self {
        Self {
            store,
            lineage: Mutex::new(HashMap::new()),
            task_owners: Mutex::new(HashMap::new()),
            terminal_task_limit,
            sessions: Mutex::new(HashSet::new()),
            cancels: Mutex::new(HashMap::new()),
            running: Mutex::new(HashMap::new()),
            steers: std::sync::Arc::new(Mutex::new(HashMap::new())),
            limits: Mutex::new(HashMap::new()),
            save_space: Mutex::new(None),
            compact_config: std::sync::RwLock::new(core::compact::CompactConfig::default()),
        }
    }

    /// 写入上下文折叠配置（下次新任务读取时生效）。
    pub fn set_compact_config(&self, config: core::compact::CompactConfig) {
        *self
            .compact_config
            .write()
            .unwrap_or_else(|error| error.into_inner()) = config;
    }

    /// 读取当前上下文折叠配置。
    pub fn compact_config(&self) -> core::compact::CompactConfig {
        self.compact_config
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 注入统一文件保存目录空间（宿主工作目录 + 各沙箱 workspace）。
    pub fn set_save_space(&self, space: core::save_space::SaveSpace) {
        *self.save_space.lock().unwrap_or_else(|e| e.into_inner()) = Some(space);
    }

    /// 读取统一文件保存目录空间（未注入时为 None）。
    pub fn save_space(&self) -> Option<core::save_space::SaveSpace> {
        self.save_space
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 设置某个主体的并发任务数上限。
    pub fn set_principal_task_limit(&self, principal: &str, limit: usize) {
        self.limits
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(principal.to_string(), limit);
    }

    /// 给某个主体占一个运行名额；超限时返回 `false`（不占位）。
    pub(crate) fn try_acquire(&self, owner: &str) -> bool {
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let limit = self
            .limits
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(owner)
            .copied();
        let count = running.get(owner).copied().unwrap_or(0);
        if limit.is_some_and(|limit| count >= limit) {
            return false;
        }
        *running.entry(owner.to_string()).or_insert(0) += 1;
        true
    }

    /// 释放主体一个运行名额。
    pub(crate) fn release(&self, owner: &str) {
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(count) = running.get_mut(owner) {
            if *count <= 1 {
                running.remove(owner);
            } else {
                *count -= 1;
            }
        }
    }

    /// 当前某主体在跑的任务数。
    pub fn running_tasks(&self, owner: &str) -> usize {
        self.running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(owner)
            .copied()
            .unwrap_or(0)
    }

    /// 取消该主体名下所有在跑任务。
    pub fn cancel_principal(&self, principal: &str) {
        let entries = self
            .cancels
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for entry in entries.values() {
            if entry.owner == principal {
                entry.cancel.cancel();
            }
        }
    }

    /// 向某个上下文正在运行的回合投递一条中途插话（steer）；没有运行中的回合时返回 false。
    pub fn steer_context(&self, context_id: &str, text: &str) -> bool {
        let queues = self
            .steers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(queue) = queues.get(context_id) else {
            return false;
        };
        queue.push(text.to_string());
        true
    }

    /// 取消某个上下文（`contextId`）下正在跑的所有任务，返回取消的任务数。
    pub fn cancel_context(&self, context_id: &str) -> usize {
        let entries = self
            .cancels
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut count = 0;
        for entry in entries.values() {
            if entry.context_id == context_id {
                entry.cancel.cancel();
                count += 1;
            }
        }
        count
    }

    /// 某个上下文是否有任务正在运行（取消登记表里存在该上下文的任务）。
    pub fn is_context_running(&self, context_id: &str) -> bool {
        self.cancels
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .any(|entry| entry.context_id == context_id)
    }

    /// 取消某张卡片正在跑的所有任务。
    pub fn cancel_card(&self, card_id: &str) {
        let entries = self
            .cancels
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for entry in entries.values() {
            if entry.card == card_id {
                entry.cancel.cancel();
            }
        }
    }

    /// 清掉一个任务在共享表里的登记（随终态任务记录一起回收时调用）。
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

    /// 任务登记在哪个主体名下；未登记（不存在或已随记录回收）时返回 `None`。
    pub(crate) fn task_owner(&self, task_id: &str) -> Option<String> {
        self.task_owners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(task_id)
            .cloned()
    }

    /// 任务登记的调用深度；未登记时返回 `None`。
    pub(crate) fn task_depth(&self, task_id: &str) -> Option<u32> {
        self.lineage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(task_id)
            .copied()
    }

    /// 装载任务库时把持久化的任务归属与深度写回共享表。
    pub(crate) fn restore_task(&self, task_id: &str, owner: &str, depth: u32) {
        self.task_owners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(task_id.to_string(), owner.to_string());
        self.lineage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(task_id.to_string(), depth);
    }
}

/// 一个智能体的 A2A 执行器。
///
/// 会话互斥与取消句柄都在 [`Shared`] 里：改/删卡片新建执行器不会丢掉在跑任务的
/// 会话互斥与取消登记。
pub struct InferExecutor {
    agent: Arc<AgentRuntime>,
    shared: Arc<Shared>,
    /// 基础工具：智能体默认 MCP 工具加自调用工具（如果开启）。
    tools: Vec<DynamicTool>,
}

/// 一个正在跑的任务的取消句柄与它所属的主体。
///
/// 主体先是调用方主体，任务开始执行、算出最终归属（自调用会继承父任务主体）后
/// 改成任务主体；取消时内部调用与任务主体都能停它，别人拿到 taskId 也停不了。
struct CancelEntry {
    owner: String,
    cancel: Cancel,
    card: String,
    context_id: String,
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
        let principal = request_principal(&ctx.service_params);
        self.shared
            .cancels
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                task_id.clone(),
                CancelEntry {
                    owner: principal.clone(),
                    cancel: cancel.clone(),
                    card: self.agent.id.clone(),
                    context_id: ctx.context_id.clone(),
                },
            );
        // 生命周期守卫：早退、失败或 panic 都会清掉取消句柄；panic 时任务停在
        // 非终态，还要把归属与谱系一起清掉（已终态的留给终态记录回收）。
        let shared = Arc::clone(&self.shared);
        let guard = TaskGuard {
            shared: Arc::clone(&shared),
            task_id,
            terminal: false,
        };
        let agent = Arc::clone(&self.agent);
        let base_tools = self.tools.clone();
        let error_sender = sender.clone();
        tokio::spawn(async move {
            let mut guard = guard;
            let task = TaskInput {
                agent,
                shared,
                base_tools,
                cancel,
                principal,
            };
            let result = run_task(task, ctx, sender).await;
            // 正常返回（含错误返回）说明任务会被 handler 收敛到终态或本就没登记，
            // 归属与谱系留给终态记录回收；只有 panic 时 `terminal` 仍是 false，
            // 由 `TaskGuard::drop` 兜底清掉。守卫在发送错误前显式析构，早退的
            // 清理对调用方是可见的。
            guard.mark_terminal();
            drop(guard);
            if let Err(error) = result {
                let _ = error_sender.send(Err(error));
            }
        });
        Box::pin(futures::stream::poll_fn(move |cx| receiver.poll_recv(cx)))
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let principal = request_principal(&ctx.service_params);
        let internal = is_self_principal(&principal);
        let cancel = self
            .shared
            .cancels
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&ctx.task_id)
            .filter(|entry| internal || entry.owner == principal)
            .map(|entry| entry.cancel.clone());
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
        // 任务在 TaskStore 里已经由 handler 标成 CANCELED；执行流自己会
        // 发终态事件，这里不需要再补。
        Box::pin(futures::stream::empty())
    }
}

/// 按主体并发名额守卫：离开作用域时释放（正常结束、早退、错误、panic 均释放）。
struct LimitGuard {
    shared: Arc<Shared>,
    owner: String,
}

impl Drop for LimitGuard {
    fn drop(&mut self) {
        self.shared.release(&self.owner);
    }
}

/// 从内部头取布尔开关：缺省 `true`（只在服务端入口显式关闭时为 false）。
fn header_flag(params: &ServiceParams, header: &str) -> bool {
    params
        .get(header)
        .and_then(|values| values.first())
        .map(|value| value.trim())
        .map(|value| !matches!(value, "0" | "false" | "no"))
        .unwrap_or(true)
}

/// 本地 `delegate` 可继承的 MCP 列表：外部自带与 `khala.node_mcp` 绝不继承，
/// 由宿主过滤钩子按 `(url, authorization)` 判定。
async fn inheritable_mcp(
    ctx: &ExecutorContext,
    registry: &crate::cards::Registry,
) -> Vec<McpConfig> {
    let Some(value) = ctx
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(META_MCP))
    else {
        return Vec::new();
    };
    let Ok(configs) = serde_json::from_value::<Vec<McpConfig>>(value.clone()) else {
        return Vec::new();
    };
    let filter = registry.mcp_inheritance();
    eprintln!(
        "infer：inheritable_mcp 检查上下文 {}，收到原始 iris.mcp 共 {} 项",
        ctx.context_id,
        configs.len()
    );
    let mut out = Vec::new();
    for config in configs {
        if filter.inheritable(&config).await {
            out.push(config);
        }
    }
    crate::delegate::dedup_mcp(out)
}

/// 折叠工具结果转成 `iris.tool_event` 事件体（与 `delegate` 的 emit 格式兼容）。
///
/// `id` 用工具调用 id（`ToolResult.call`），前端 `ToolPart` 按它配对；`output`
/// 是解析后的 JSON 摘要，去掉 `covered_indices` 这类大数组以控制事件体积。
fn compact_tool_event(result: &ToolResult) -> Value {
    let text: String = result
        .content
        .iter()
        .filter_map(|content| match content {
            rig_core::completion::message::ToolResultContent::Text(text) => {
                Some(text.text.as_str())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let parsed = serde_json::from_str::<Value>(&text).ok();
    let error_text = if result.is_error {
        let reason = parsed
            .as_ref()
            .and_then(|value| value.get("errors"))
            .and_then(Value::as_array)
            .map(|errors| {
                errors
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("；")
            })
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| text.chars().take(300).collect());
        Some(reason)
    } else {
        None
    };
    let output = match parsed {
        Some(value) => compact_event_output_summary(&value),
        None => serde_json::json!(text.chars().take(300).collect::<String>()),
    };
    let mut event = serde_json::json!({
        "id": result.call.to_string(),
        "name": result.name.as_str(),
        "state": if result.is_error { "output-error" } else { "output-available" },
        "input": { "tool": result.name.as_str() },
        "output": output,
    });
    if let Some(error_text) = error_text {
        event["errorText"] = Value::String(error_text);
    }
    event
}

/// 折叠工具结果摘要：保留 `block_id`/`blocks`/`topic`/`folded_chars`/`ok` 等，
/// 去掉 `covered_indices`（可能上千项）。
fn compact_event_output_summary(value: &Value) -> Value {
    fn block_summary(block: &Value) -> Value {
        let mut summary = serde_json::Map::new();
        if let Some(object) = block.as_object() {
            for key in ["block_id", "tier", "topic", "folded_chars", "summary"] {
                if let Some(item) = object.get(key) {
                    summary.insert(key.to_string(), item.clone());
                }
            }
        }
        Value::Object(summary)
    }
    let mut out = serde_json::Map::new();
    if let Some(object) = value.as_object() {
        for key in ["ok", "block_id", "tier", "topic", "folded_chars"] {
            if let Some(item) = object.get(key) {
                out.insert(key.to_string(), item.clone());
            }
        }
        if let Some(blocks) = object.get("blocks").and_then(Value::as_array) {
            out.insert(
                "blocks".to_string(),
                Value::Array(blocks.iter().map(block_summary).collect()),
            );
        }
        for key in ["errors", "warnings"] {
            if let Some(items) = object.get(key).and_then(Value::as_array) {
                let list: Vec<Value> = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|text| {
                        Value::String(text.split_whitespace().collect::<Vec<_>>().join(" "))
                    })
                    .collect();
                out.insert(key.to_string(), Value::Array(list));
            }
        }
    }
    if out.is_empty() {
        return value.clone();
    }
    Value::Object(out)
}

/// 带 `iris.tool_event` 的 StatusUpdate（顶层 metadata）。
pub(crate) fn tool_event_update(
    task_id: &str,
    context_id: &str,
    metadata: HashMap<String, Value>,
) -> StreamResponse {
    status_update(
        task_id,
        context_id,
        TaskState::Working,
        None,
        Some(metadata),
    )
}

/// 会话占用守卫：离开作用域时释放会话键。
struct SessionGuard {
    shared: Arc<Shared>,
    key: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.shared
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.key);
    }
}

/// 任务生命周期守卫：任务正常结束、早退、失败或 panic 时清掉本任务的取消句柄。
///
/// 已进入终态登记（正常返回）的任务：归属与谱系不在这里清，已结束的任务只要记录
/// 还在就要能按主体查到，所以它们跟着 [`SanitizingTaskStore`] 里的终态记录回收
/// 一起清。`run_task` panic 时任务记录停在非终态、不会被终态回收，守卫在析构时
/// 兜底把 `task_owners` 与 `lineage` 里的本任务条目一起清掉。
struct TaskGuard {
    shared: Arc<Shared>,
    task_id: String,
    /// 是否已进入过终态登记（正常返回后由外层标记；panic 时仍是 false）。
    terminal: bool,
}

impl TaskGuard {
    fn mark_terminal(&mut self) {
        self.terminal = true;
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.shared
            .cancels
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.task_id);
        if !self.terminal {
            self.shared.remove_task(&self.task_id);
        }
    }
}

/// 一次任务的不变输入：哪个智能体、基础工具与共享表。
struct TaskInput {
    agent: Arc<AgentRuntime>,
    shared: Arc<Shared>,
    base_tools: Vec<DynamicTool>,
    cancel: Cancel,
    /// 请求主体：会话键、父任务校验与任务归属都按它分。内部调用（自调用工具）
    /// 可能继承父任务主体，见 [`run_task`]。
    principal: String,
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
        cancel,
        principal,
    } = task;
    let task_id = ctx.task_id.clone();
    let context_id = ctx.context_id.clone();

    let prompt = ctx
        .message
        .as_ref()
        .and_then(prompt_text)
        .ok_or_else(|| A2AError::invalid_params("消息里没有文本片段"))?;

    // 临时附加系统指令：仅内部可信入口可传入；非法值按 INVALID_PARAMS 拒绝。
    let ephemeral_system = ephemeral_system_instructions(&ctx)?;

    // 父任务：非空时必须已经在服务端登记；普通调用还要求它属于当前主体，否则
    // 拒绝，不能拿别人的任务当父亲来继承它的深度。
    let parent_task_id = ctx
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(META_PARENT_TASK_ID))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|parent| !parent.is_empty())
        .map(str::to_string);
    // 内部调用：主体就是 infer 自己（本机 UDS 上 peer uid 等于自己的 uid），
    // 也就是 `allow_self` 自调用工具。它持有父任务 id，但调用方主体是 infer 的
    // uid，不是父任务的主体；所以允许引用任何存在的父任务，并继承父任务主体。
    let caller = principal;
    let internal = is_self_principal(&caller);
    // 任务归属、谱系与新增的任务登记在同一段里：子任务引用父亲时，父亲的
    // 归属与谱系都已经在。
    let (principal, depth) = {
        let mut owners = shared
            .task_owners
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut lineage = shared
            .lineage
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (owner, depth) = match &parent_task_id {
            Some(parent) => {
                let owner = match owners.get(parent) {
                    Some(owner) if internal || *owner == caller => owner.clone(),
                    _ => {
                        return Err(A2AError::invalid_params(format!(
                            "父任务（{META_PARENT_TASK_ID}）不存在或不属于当前主体: {parent}"
                        )));
                    }
                };
                // 子任务的主体继承父任务主体，内部调用也不继承调用者自己的 uid。
                let depth = lineage.get(parent).map(|depth| depth + 1).unwrap_or(0);
                (owner, depth)
            }
            None => (caller.clone(), 0),
        };
        // 续接已有任务时保留原归属：内部调用续接别人的任务不能把归属改成自己的
        // uid；同一主体续接时本来就同一个值。
        let owner = owners.get(&task_id).cloned().unwrap_or(owner);
        owners.insert(task_id.clone(), owner.clone());
        lineage.insert(task_id.clone(), depth);
        (owner, depth)
    };
    // 按最终归属主体做并发准入（继承后的 owner 也算在原主体头上）。
    if !shared.try_acquire(&principal) {
        return Err(A2AError::invalid_request(
            "rate_limited: 该主体运行中任务数已达上限".to_string(),
        ));
    }
    let _limit_guard = LimitGuard {
        shared: Arc::clone(&shared),
        owner: principal.clone(),
    };

    // 取消句柄登记时用的是调用方主体；最终归属（自调用可能继承父任务主体）
    // 算出来后同步过去，任务主体与内部调用都能取消它。
    if let Some(entry) = shared
        .cancels
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get_mut(&task_id)
    {
        entry.owner = principal.clone();
    }

    // 会话键包含主体与智能体：不同主体、不同智能体互不串会话。互斥表在
    // `Shared` 里，改/删卡片后新卡片仍能看到旧任务占着这个会话。
    let key = session_key(&principal, &agent.id, &context_id);
    let acquired = shared
        .sessions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(key.clone());
    if !acquired {
        return Err(A2AError::invalid_request(format!(
            "会话 {context_id} 已有任务在运行"
        )));
    }
    let _session_guard = SessionGuard {
        shared: Arc::clone(&shared),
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
    let mut scope = TaskScope::new()
        .task_id(task_id.clone())
        .context_id(context_id.clone())
        .depth(depth);
    if let Some(parent) = &parent_task_id {
        scope = scope.parent_task_id(parent.clone());
    }

    // 本次任务的 trace id：合法则沿用，否则新生成。
    let trace_id = ctx
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(core::protocol::META_TRACE_ID))
        .and_then(Value::as_str)
        .filter(|value| crate::delegate::valid_trace_id(value))
        .map(str::to_string)
        .unwrap_or_else(crate::delegate::new_trace_id);

    // 原生编排工具（`agent_list` / `delegate`）：每次任务开始时动态构造。
    let scope_allow_delegate = header_flag(&ctx.service_params, SCOPE_ALLOW_DELEGATE_HEADER);
    let allow_parent_task_id = header_flag(&ctx.service_params, ALLOW_PARENT_TASK_HEADER);
    let khala_scope = ctx.metadata.as_ref().is_some_and(|metadata| {
        metadata.contains_key("khala.node_id") || metadata.contains_key("khala.graph_token")
    });
    let registry = agent.registry.as_ref().and_then(std::sync::Weak::upgrade);
    let mut native_tools = Vec::new();
    if agent.spec.allow_delegate
        && scope_allow_delegate
        && !khala_scope
        && let Some(registry) = &registry
    {
        let inheritable_mcp = inheritable_mcp(&ctx, registry).await;
        let deps = crate::delegate::NativeToolDeps {
            shared: Arc::clone(&shared),
            registry: Some(Arc::downgrade(registry)),
            owner: principal.clone(),
            task_id: task_id.clone(),
            context_id: context_id.clone(),
            sender: sender.clone(),
            cancel: cancel.clone(),
            trace_id: trace_id.clone(),
            inheritable_mcp,
            allow_parent_task_id,
        };
        if registry.tool_policy_allows("agent_list") {
            native_tools.push(crate::delegate::agent_list_tool(deps.clone()));
        }
        if registry.tool_policy_allows("delegate") {
            native_tools.push(crate::delegate::delegate_tool(deps));
        }
    }
    let mut base_tools = base_tools;
    base_tools.extend(native_tools);

    // 本次任务的有效工具：基础工具（含原生编排工具）加请求 `iris.mcp`。
    let tools = tokio::select! {
        tools = effective_tools(&ctx, &base_tools) => tools?,
        _ = cancel.cancelled() => {
            send(
                &sender,
                &cancel,
                status_update(&task_id, &context_id, TaskState::Canceled, None, None),
            );
            return Ok(());
        }
    };

    // 取消句柄已在 execute 里登记（早到的 CancelTask 也在）；这里已经拿到副本，
    // 清理由 run_task 开头的 TaskGuard 负责。
    send(&sender, &cancel, task_snapshot(&ctx));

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

    let model = match &agent.model_resolver {
        Some(resolver) => match resolver(&agent.spec.model) {
            Ok(model) => model,
            Err(error) => {
                send(
                    &sender,
                    &cancel,
                    status_update(
                        &task_id,
                        &context_id,
                        TaskState::Failed,
                        Some(format!("模型未配置或不可用: {error}")),
                        None,
                    ),
                );
                return Ok(());
            }
        },
        None => match &agent.model {
            Some(model) => model.clone(),
            None => {
                send(
                    &sender,
                    &cancel,
                    status_update(
                        &task_id,
                        &context_id,
                        TaskState::Failed,
                        Some("模型未配置".to_string()),
                        None,
                    ),
                );
                return Ok(());
            }
        },
    };
    let step_saves = save_tx.clone();
    let steer_queue = core::SteerQueue::default();
    shared
        .steers
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(context_id.clone(), steer_queue.clone());
    struct SteerGuard {
        steers: std::sync::Arc<Mutex<HashMap<String, core::SteerQueue>>>,
        context_id: String,
    }
    impl Drop for SteerGuard {
        fn drop(&mut self) {
            self.steers
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&self.context_id);
        }
    }
    let _steer_guard = SteerGuard {
        steers: std::sync::Arc::clone(&shared.steers),
        context_id: context_id.clone(),
    };
    let mut inference = Inference::new(model, context)
        .with_tools(tools)
        .with_task_scope(scope)
        .with_cancel(cancel.clone())
        .with_steer(steer_queue)
        .with_step_hook(move |context| {
            let _ = step_saves.send(context.clone());
        });
    // 底层上下文折叠：所有会话（普通、子代理、对端）默认开启，每个新任务读最新配置。
    let compact_cfg = shared.compact_config();
    if compact_cfg.enabled {
        inference = inference.with_compact(compact_cfg);
    }
    if let Some(temperature) = agent.temperature {
        inference = inference.with_temperature(temperature);
    }
    if let Some(instructions) = ephemeral_system {
        inference = inference.with_ephemeral_system(instructions);
    }

    // 上游 a2a-server-lf 用容量 32 的 broadcast 把执行事件交给流式订阅者；
    // 模型逐 token 吐文本时事件数很容易超过 32，订阅者稍慢就收到
    // 「subscription fell behind active execution」（客户端只能看到一条
    // Internal error）。把文本/思考增量按字节攒一批再发，既保留流式观感，
    // 又把事件数压到缓冲容量以内。
    const STREAM_FLUSH_BYTES: usize = 128;
    #[derive(Default)]
    struct StreamBuffer {
        text: String,
        text_started: bool,
        reasoning: String,
        reasoning_started: bool,
    }
    let buffer = Arc::new(Mutex::new(StreamBuffer::default()));
    // 有没有文本真的流出去过。取消时据此决定要不要补发答案：已经流出去的
    // 半截文本不能被旧的已完成 step 整段替换。
    let streamed_text = Arc::new(AtomicBool::new(false));
    let event_sender = sender.clone();
    let event_cancel = cancel.clone();
    let event_task = task_id.clone();
    let event_context = context_id.clone();
    let event_buffer = Arc::clone(&buffer);
    let event_streamed = Arc::clone(&streamed_text);
    let on_event = move |item: Item<StreamEvent>| {
        let Item::Event(event) = item else {
            return;
        };
        let mut buffer = event_buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match event {
            StreamEvent::Text { text, .. } if !text.is_empty() => {
                buffer.text.push_str(&text);
                if buffer.text.len() >= STREAM_FLUSH_BYTES {
                    let append = buffer.text_started;
                    buffer.text_started = true;
                    let chunk = std::mem::take(&mut buffer.text);
                    event_streamed.store(true, Ordering::Relaxed);
                    send(
                        &event_sender,
                        &event_cancel,
                        artifact_update(
                            &event_task,
                            &event_context,
                            ARTIFACT_RESPONSE,
                            append,
                            chunk,
                        ),
                    );
                }
            }
            StreamEvent::Reasoning { text, .. } if !text.is_empty() => {
                buffer.reasoning.push_str(&text);
                if buffer.reasoning.len() >= STREAM_FLUSH_BYTES {
                    let append = buffer.reasoning_started;
                    buffer.reasoning_started = true;
                    let chunk = std::mem::take(&mut buffer.reasoning);
                    send(
                        &event_sender,
                        &event_cancel,
                        artifact_update(
                            &event_task,
                            &event_context,
                            ARTIFACT_REASONING,
                            append,
                            chunk,
                        ),
                    );
                }
            }
            _ => {}
        }
    };

    // 把攒着的文本/思考增量在终态（或失败）之前发掉。
    let flush_pending = {
        let sender = sender.clone();
        let cancel = cancel.clone();
        let task_id = task_id.clone();
        let context_id = context_id.clone();
        let streamed_text = Arc::clone(&streamed_text);
        let buffer = Arc::clone(&buffer);
        move || {
            let mut buffer = buffer.lock().unwrap_or_else(|error| error.into_inner());
            if !buffer.text.is_empty() {
                let append = buffer.text_started;
                buffer.text_started = true;
                let chunk = std::mem::take(&mut buffer.text);
                streamed_text.store(true, Ordering::Relaxed);
                send(
                    &sender,
                    &cancel,
                    artifact_update(&task_id, &context_id, ARTIFACT_RESPONSE, append, chunk),
                );
            }
            if !buffer.reasoning.is_empty() {
                let append = buffer.reasoning_started;
                buffer.reasoning_started = true;
                let chunk = std::mem::take(&mut buffer.reasoning);
                send(
                    &sender,
                    &cancel,
                    artifact_update(&task_id, &context_id, ARTIFACT_REASONING, append, chunk),
                );
            }
        }
    };

    let tool_sender = sender.clone();
    let tool_cancel = cancel.clone();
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
        send(&tool_sender, &tool_cancel, update);
        // 四个折叠工具额外上抛 `iris.tool_event`，让界面能按 call id 配对并展示
        // 摘要块（其余工具由宿主自己的 MCP 端点上报，不在这里重复）。
        if core::compact::COMPACT_TOOL_NAMES.contains(&result.name.as_str()) {
            let event = compact_tool_event(result);
            let metadata = HashMap::from([(META_TOOL_EVENT.to_string(), event)]);
            send(
                &tool_sender,
                &tool_cancel,
                tool_event_update(&tool_task, &tool_context, metadata),
            );
        }
    };

    let outcome = inference.run_streaming_with_tools(on_event, on_tool).await;
    flush_pending();
    let context = inference.into_context();
    // 最后一份上下文走同一个队列；关掉队列后由 saver 把队列排空并落盘。
    let _ = save_tx.send(context);
    drop(save_tx);

    let run = match outcome {
        Ok(run) => run,
        Err(error) => {
            send(
                &sender,
                &cancel,
                status_update(
                    &task_id,
                    &context_id,
                    TaskState::Failed,
                    Some(format!("推理失败: {error}")),
                    None,
                ),
            );
            flush(saver, &key).await;
            return Ok(());
        }
    };

    let final_text = match run.answer() {
        Some(text) if !text.trim().is_empty() => text,
        _ => run.text(),
    };

    match &run.end {
        End::Answer | End::AlreadyAnswered => {
            // 即使本轮答案为空也发一次空的 `final_artifact`（`append=false`）：
            // 续接非终态任务时 `Task.artifacts` 可能还留着上一轮的 `response`，
            // 不替换掉的话 `Assembly` 在 `Completed` 会优先取 artifact，把旧答案
            // 当成本轮答案。
            send(
                &sender,
                &cancel,
                final_artifact(&task_id, &context_id, final_text, &run.usage),
            );
            send(
                &sender,
                &cancel,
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
                    &cancel,
                    final_artifact(&task_id, &context_id, final_text, &run.usage),
                );
            }
            send(
                &sender,
                &cancel,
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
                &cancel,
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
                &cancel,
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
    // 答案与终态已经发出，现在才等落库：写盘失败不能把已经算出来的答案抹掉，
    // 所以 flush 只告警，不用 `?` 把整轮变成错误。
    flush(saver, &key).await;
    Ok(())
}

/// 会话键的最大字节数：与 rig-memory 新建日志名的上限一致。
const MAX_SESSION_KEY_BYTES: usize = rig_memory::MAX_NEW_LOG_NAME;

/// 会话键的段分隔符；它不在转义后的安全字符集里，所以只在段与段之间出现。
const SESSION_KEY_SEPARATOR: char = '!';

/// 会话键：`<主体>!<智能体>!<上下文>`，每段各自转义（见 [`escape_key_part`]）。
///
/// 直拼三段有歧义：客户端给的 contextId 里带分隔符时，两组不同的（主体, 智能体,
/// 上下文）会算出同一个键。转义把安全字符集外的字节（包括分隔符、`%`、`/`、`\`）
/// 全写成 `%XX`，所以键自定界、无歧义、可逆，而且键里不会有 rig-memory 日志名
/// 不允许的 `/`。整键超过 [`MAX_SESSION_KEY_BYTES`] 时改用整键的 sha256 摘要：
/// 客户端可以给任意长的 contextId，而太长的日志名会让该会话永久失败。
///
/// 旧键（不含主体、长度前缀的两种旧格式）不迁移：升级后旧会话看起来像新会话，
/// 历史需要重新累积。
pub fn session_key(principal: &str, agent: &str, context_id: &str) -> String {
    let raw = format!(
        "{}{SESSION_KEY_SEPARATOR}{}{SESSION_KEY_SEPARATOR}{}",
        escape_key_part(principal),
        escape_key_part(agent),
        escape_key_part(context_id),
    );
    if raw.len() <= MAX_SESSION_KEY_BYTES {
        return raw;
    }
    // 摘要不可逆，但能保证不同（主体, 智能体, 上下文）仍落到不同的日志名。
    format!("h{}", hex::encode(Sha256::digest(raw.as_bytes())))
}

/// 把一段转成能放进会话键的形式：`A-Za-z0-9-_` 原样，其余字节写成 `%XX`。
///
/// 转义可逆，测试与排查能从键还原主体、智能体与上下文。
fn escape_key_part(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for byte in part.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// 从请求头里取调用主体（[`PRINCIPAL_HEADER`]）。
///
/// 这个头只由 [`crate::server`] 的入口层写入；找不到时归到 [`NO_PRINCIPAL`]。
pub(crate) fn request_principal(params: &ServiceParams) -> String {
    params
        .get(PRINCIPAL_HEADER)
        .and_then(|values| values.first())
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .unwrap_or(NO_PRINCIPAL)
        .to_string()
}

/// 请求主体是不是 infer 自己的内部调用主体（本机 UDS 上 peer uid 等于自己的 uid）。
///
/// UDS 上同 uid 无法伪造别的 uid 凭据，所以只有 infer 进程自己（单进程）能在这个
/// 主体上出现；自调用工具就是走这条。
fn is_self_principal(principal: &str) -> bool {
    principal == crate::server::self_principal()
}

/// 任务访问规则（授权、取消与列表过滤共用）：任务已登记，且调用方是它的主体或
/// infer 自己的内部调用。未登记的任务一律不可访问。
///
/// 内部调用可以访问任何任务：`allow_self` 的子任务主体继承父任务主体，取消、
/// 读取、续接它只能靠这一条；只有 infer 进程自己能以这个主体出现。
fn visible_to(shared: &Shared, principal: &str, task_id: &str) -> bool {
    let internal = is_self_principal(principal);
    shared
        .task_owner(task_id)
        .is_some_and(|owner| owner == principal || internal)
}

/// 官方 `RequestAuthorizer` 的实现：按任务归属拒绝跨主体的任务访问。
///
/// `task_id` 为 `None`（`ListTasks`、无任务上下文的请求）时不拦；`ListTasks` 的
/// 过滤由 [`PrincipalScopedHandler`] 做。针对单个任务的请求里，任务不存在或属于
/// 别的主体一律按 [`A2AError::task_not_found`] 拒绝，不泄露存在性，也就不会让
/// handler 先把别人的任务标成已取消。
pub(crate) fn authorize_task(
    shared: &Shared,
    params: &ServiceParams,
    task_id: Option<&str>,
) -> Result<(), A2AError> {
    let Some(task_id) = task_id else {
        return Ok(());
    };
    let principal = request_principal(params);
    if visible_to(shared, &principal, task_id) {
        Ok(())
    } else {
        Err(A2AError::task_not_found(task_id))
    }
}

/// 把一条 A2A 消息里的全部文本片段拼成提示词。
fn prompt_text(message: &Message) -> Option<String> {
    let has_text = message.parts.iter().any(|part| part.as_text().is_some());
    has_text.then(|| core::a2a::parts_text(&message.parts))
}

/// 本次任务的有效工具：智能体基础工具（全局 `default_mcp` 加卡片自带的 `mcp`）
/// 加请求 metadata 里的 `iris.mcp`。
///
/// 安全边界（设计如此，不做白名单）：infer 对本机开放，调用者可以给任意 HTTP MCP
/// 服务（可经 UDS，不限 host）；能连上 infer 的入口就等于能以 `iris-infer` 的身份
/// 向任意可达地址发请求并带任意请求头。这里只做 `McpConfig` 反序列化与连接，不维护
/// 白名单或特殊形状，也不启动子进程。工具直接按名字并入同一张表：与基础工具重名时
/// 本轮推理会因工具重名而失败（`core::InferError::DuplicateTool`），不静默取舍。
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
    // 本机回环 MCP 注入归因头（哪个上下文/任务调的工具，供宿主把工具卡与审批
    // 事件送回对应会话）；公网地址绝不注入，避免把内部标识外泄。
    for config in inject_context_headers(configs, &ctx.task_id, &ctx.context_id) {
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

/// 给本机回环 MCP 条目注入上下文/任务归因头（公网 URL 不动）。
fn inject_context_headers(
    configs: Vec<McpConfig>,
    task_id: &str,
    context_id: &str,
) -> Vec<McpConfig> {
    configs
        .into_iter()
        .map(|mut config| {
            if is_loopback_mcp(&config) {
                config
                    .headers
                    .insert("X-Iris-Context-Id".to_string(), context_id.to_string());
                config
                    .headers
                    .insert("X-Iris-Task-Id".to_string(), task_id.to_string());
            }
            config
        })
        .collect()
}

/// MCP 条目是否指向本机回环（`url` 的 host 是 `127.0.0.1` 或 `localhost`）。
/// 走 Unix 域套接字的条目（`socket` 有值）也是本机。
fn is_loopback_mcp(config: &McpConfig) -> bool {
    if config.socket.is_some() {
        return true;
    }
    let Some(url) = config.url.as_deref() else {
        return false;
    };
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    parsed
        .host_str()
        .is_some_and(|host| host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost"))
}

fn store_error(error: core::StoreError) -> A2AError {
    A2AError::internal(format!("会话存储失败: {error}"))
}

/// 从请求级（或消息级）metadata 读出并校验 `iris.system_instructions`。
fn ephemeral_system_instructions(ctx: &ExecutorContext) -> Result<Option<String>, A2AError> {
    let value = ctx
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(META_SYSTEM_INSTRUCTIONS))
        .or_else(|| {
            ctx.message
                .as_ref()
                .and_then(|message| message.metadata.as_ref())
                .and_then(|metadata| metadata.get(META_SYSTEM_INSTRUCTIONS))
        });
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(text) = value.as_str() else {
        return Err(A2AError::invalid_params(format!(
            "{META_SYSTEM_INSTRUCTIONS} 必须是字符串"
        )));
    };
    if text.trim().is_empty() {
        return Err(A2AError::invalid_params(format!(
            "{META_SYSTEM_INSTRUCTIONS} 不能是纯空白字符串"
        )));
    }
    if text.len() > 65_536 {
        return Err(A2AError::invalid_params(format!(
            "{META_SYSTEM_INSTRUCTIONS} 超过 65536 字节上限"
        )));
    }
    Ok(Some(text.to_string()))
}

/// 往流里发一个事件；接收端已经不在（流被丢掉）时置位取消。
///
/// 流被端掉等价于取消：a2a-server 在「任务已入 store、`execute` 还没登记取消句柄」
/// 的窗口里收到 `CancelTask` 时会丢掉执行流，此时 `CancelTask` 找不到取消句柄，
/// 但 `send` 从此一定失败。把发送失败当作取消，推理立即在下一个检查点收手。
///
/// 调用方自己的流被端掉时这里没有别的后果。
fn send(
    sender: &mpsc::UnboundedSender<Result<StreamResponse, A2AError>>,
    cancel: &Cancel,
    event: StreamResponse,
) {
    if sender.send(Ok(event)).is_err() {
        cancel.cancel();
    }
}

fn task_snapshot(ctx: &ExecutorContext) -> StreamResponse {
    // 这个快照会被官方 handler 整条覆盖写回 TaskStore，少带字段就等于把
    // handler 刚写进去的用户消息、已有 artifacts 与 metadata 清掉。所以保留
    // `ctx.stored_task` 的内容；流式新任务官方不给 stored_task，就从本次
    // 请求消息拼一条只含用户消息的 history。
    //
    // 续接轮次（流式路径下）`stored_task` 是入队前的旧任务，它的 history 不含本
    // 轮的用户消息，而 handler 刚推过的那份又不传给执行器。所以不按「history
    // 非空就信任」判断，而是按 `message_id` 看本轮消息是不是已经在里面。
    let stored = ctx.stored_task.as_ref();
    let mut history = stored
        .and_then(|task| task.history.clone())
        .unwrap_or_default();
    if let Some(message) = &ctx.message
        && !history
            .iter()
            .any(|seen| seen.message_id == message.message_id)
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
    META_SYSTEM_INSTRUCTIONS,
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
///
/// 失败只在 stderr 告警：调用方已经拿到答案与终态，不能因为落库失败把这一轮
/// 变成错误，也不能把已经算出来的答案丢掉。
async fn flush(saver: tokio::task::JoinHandle<Result<(), A2AError>>, key: &str) {
    let result = match saver.await {
        Ok(result) => result,
        Err(error) => Err(A2AError::internal(format!("会话保存任务失败: {error}"))),
    };
    if let Err(error) = result {
        eprintln!("infer：会话 {key} 保存失败（本轮答案已返回）：{error}");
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

/// 任务存储包装：任务记录落盘与读出都先清掉敏感 metadata，并跟着终态记录的回收
/// 一同清掉任务归属与谱系。
///
/// 内层存储（生产是 `crate::tasks::SqliteTaskStore`，测试也用官方
/// `InMemoryTaskStore`）在终态任务超过上限时按进入终态的先后回收最早的记录；包装器
/// 用同样的规则、同样的上限记一份终态队列，回收时把 [`Shared::task_owners`] 与
/// [`Shared::lineage`] 里的登记一起清掉：已结束的任务只要记录还在就仍能按主体
/// 查到，记录被回收后登记也一起消失。持久化存储重启后已有的终态记录通过
/// [`SanitizingTaskStore::with_terminal_ids`] 恢复到队列里，保持两边同步。
pub(crate) struct SanitizingTaskStore<S> {
    inner: S,
    shared: Arc<Shared>,
    /// 每个任务存储保留多少条终态任务；`None` 不回收。由建卡片处同一处取值
    /// 同时传给内层 `InMemoryTaskStore` 与本包装器，两处不会漂移。
    terminal_task_limit: Option<usize>,
    /// 已进入终态的 task id（按进入顺序）；`terminal_task_limit` 为 `None` 时不记。
    terminal: Mutex<TerminalQueue>,
}

/// 终态任务队列：跟内层存储的回收队列一一对应（同一次调用、同一个上限）。
#[derive(Default)]
struct TerminalQueue {
    order: VecDeque<String>,
    /// 已经记过的 task id：终态事件可能重复重发，不重复计数。
    seen: HashSet<String>,
}

impl<S> SanitizingTaskStore<S> {
    pub(crate) fn new(inner: S, shared: Arc<Shared>, terminal_task_limit: Option<usize>) -> Self {
        Self {
            inner,
            shared,
            terminal_task_limit,
            terminal: Mutex::new(TerminalQueue::default()),
        }
    }

    /// 装载持久化存储里已有的终态任务 id（按进入终态先后），让包装器的回收
    /// 队列与内层存储一致；没有上限时不记队列。
    pub(crate) fn with_terminal_ids(self, ids: impl IntoIterator<Item = String>) -> Self {
        if self.terminal_task_limit.is_some() {
            let mut terminal = self
                .terminal
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            for task_id in ids {
                if terminal.seen.insert(task_id.clone()) {
                    terminal.order.push_back(task_id);
                }
            }
        }
        self
    }

    /// 记一个任务进入终态；超过上限时把最早进入终态的任务登记一起回收。
    fn retire(&self, task_id: &str) {
        let Some(limit) = self.terminal_task_limit else {
            return;
        };
        let mut terminal = self
            .terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !terminal.seen.insert(task_id.to_string()) {
            return;
        }
        terminal.order.push_back(task_id.to_string());
        while terminal.order.len() > limit {
            if let Some(oldest) = terminal.order.pop_front() {
                terminal.seen.remove(&oldest);
                self.shared.remove_task(&oldest);
            }
        }
    }
}

#[async_trait::async_trait]
impl<S: a2a_server::TaskStore> a2a_server::TaskStore for SanitizingTaskStore<S> {
    async fn create(
        &self,
        mut task: Task,
    ) -> Result<a2a_server::task_store::TaskVersion, A2AError> {
        sanitize_task(&mut task);
        let task_id = task.id.clone();
        let terminal = task.status.state.is_terminal();
        let version = self.inner.create(task).await?;
        if terminal {
            self.retire(&task_id);
        }
        Ok(version)
    }

    async fn update(
        &self,
        mut task: Task,
    ) -> Result<a2a_server::task_store::TaskVersion, A2AError> {
        sanitize_task(&mut task);
        let task_id = task.id.clone();
        let terminal = task.status.state.is_terminal();
        let version = self.inner.update(task).await?;
        // 内层存储只在新进入终态时回收（重复写同一个终态不算）；`seen` 保证了
        // 同一条规则。
        if terminal {
            self.retire(&task_id);
        }
        Ok(version)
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
        self.retire(task_id);
        sanitize_task(&mut task);
        Ok(task)
    }
}

/// 在官方 [`DefaultRequestHandler`] 外面套一层，补上 `RequestAuthorizer` 做不到的
/// 事：按调用主体过滤 `ListTasks` 的响应。
///
/// `TaskStore::list` 只拿到查询条件，拿不到调用主体，官方 `RequestAuthorizer` 也
/// 没有响应钩子；除 `list_tasks` 外每个方法都原样转调内层 handler，鉴权、任务
/// 生命周期与流式仍由官方实现负责。单个任务的访问由 [`authorize_task`] 在
/// [`DefaultRequestHandler`] 里拦。
pub(crate) struct PrincipalScopedHandler {
    inner: DefaultRequestHandler,
    shared: Arc<Shared>,
}

impl PrincipalScopedHandler {
    pub(crate) fn new(inner: DefaultRequestHandler, shared: Arc<Shared>) -> Self {
        Self { inner, shared }
    }
}

#[async_trait::async_trait]
impl RequestHandler for PrincipalScopedHandler {
    async fn send_message(
        &self,
        params: &ServiceParams,
        req: SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        self.inner.send_message(params, req).await
    }

    async fn send_streaming_message(
        &self,
        params: &ServiceParams,
        req: SendMessageRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.inner.send_streaming_message(params, req).await
    }

    async fn get_task(
        &self,
        params: &ServiceParams,
        req: GetTaskRequest,
    ) -> Result<Task, A2AError> {
        self.inner.get_task(params, req).await
    }

    /// 过滤分页与总数：内层 store 拿不到主体，所以逐页取回、只留本主体可访问的
    /// 任务，再按调用方的页大小从过滤后的集合重新切页。
    ///
    /// 返回的 `next_page_token` 是**过滤后**集合里的偏移量（十进制），与内层
    /// store 的 token 不是同一个集合上的偏移，不能拿来直接用；`total_size` 也是
    /// 过滤后的总数。查条件（contextId / 状态 / 时间）、history 与 artifacts
    /// 裁剪仍由内层按原请求处理。
    async fn list_tasks(
        &self,
        params: &ServiceParams,
        req: ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        let principal = request_principal(params);
        let page_size = resolve_page_size(req.page_size);
        let mut tasks = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let page = self
                .inner
                .list_tasks(
                    params,
                    ListTasksRequest {
                        page_size: Some(MAX_PAGE_SIZE as i32),
                        page_token: token.clone(),
                        ..req.clone()
                    },
                )
                .await?;
            tasks.extend(
                page.tasks
                    .into_iter()
                    .filter(|task| visible_to(&self.shared, &principal, &task.id)),
            );
            if page.next_page_token.is_empty() {
                break;
            }
            token = Some(page.next_page_token);
        }
        let total = tasks.len();
        let start = match req.page_token.as_deref() {
            Some(token) => token
                .parse::<usize>()
                .map_err(|_| A2AError::invalid_params("invalid page token"))?
                .min(total),
            None => 0,
        };
        let end = start.saturating_add(page_size).min(total);
        let page = tasks.into_iter().skip(start).take(end - start).collect();
        let next_page_token = if end < total {
            end.to_string()
        } else {
            String::new()
        };
        Ok(ListTasksResponse {
            tasks: page,
            next_page_token,
            page_size: page_size as i32,
            total_size: total as i32,
        })
    }

    async fn cancel_task(
        &self,
        params: &ServiceParams,
        req: CancelTaskRequest,
    ) -> Result<Task, A2AError> {
        self.inner.cancel_task(params, req).await
    }

    async fn subscribe_to_task(
        &self,
        params: &ServiceParams,
        req: SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, Result<StreamResponse, A2AError>>, A2AError> {
        self.inner.subscribe_to_task(params, req).await
    }

    async fn create_push_config(
        &self,
        params: &ServiceParams,
        req: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.inner.create_push_config(params, req).await
    }

    async fn get_push_config(
        &self,
        params: &ServiceParams,
        req: GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.inner.get_push_config(params, req).await
    }

    async fn list_push_configs(
        &self,
        params: &ServiceParams,
        req: ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        self.inner.list_push_configs(params, req).await
    }

    async fn delete_push_config(
        &self,
        params: &ServiceParams,
        req: DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        self.inner.delete_push_config(params, req).await
    }

    async fn get_extended_agent_card(
        &self,
        params: &ServiceParams,
        req: GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        self.inner.get_extended_agent_card(params, req).await
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use a2a::{ListTasksRequest, Message, Part, StreamResponse, Task, TaskState, TaskStatus};
    use a2a_server::task_store::TaskVersion;
    use a2a_server::{AgentExecutor, ExecutorContext, InMemoryTaskStore, TaskStore};
    use futures::StreamExt;
    use rig_core::DynModel;
    use rig_core::completion::Usage;
    use rig_core::completion::message::ToolName;
    use rig_core::operation::Completion;
    use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
    use rig_core::tool::{ToolContext, ToolExecutionError, ToolOutput};
    use serde_json::json;

    use super::*;
    use crate::config::InferAgent;

    const AGENT: &str = "test";

    /// 把会话键拆回三段：转义可逆，拆得回来才证明键没有歧义。
    fn split_key(key: &str) -> Vec<String> {
        key.split(SESSION_KEY_SEPARATOR)
            .map(unescape_key_part)
            .collect()
    }

    fn unescape_key_part(part: &str) -> String {
        let bytes = part.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).expect("转义是 ASCII");
                out.push(u8::from_str_radix(hex, 16).expect("转义是十六进制"));
                index += 3;
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8(out).expect("转义能还原成 UTF-8")
    }

    #[test]
    fn 会话键可逆且不受分隔符影响() {
        let key = session_key("uid:1000", AGENT, "x!agent/y");
        assert_eq!(split_key(&key), vec!["uid:1000", AGENT, "x!agent/y"]);
        assert!(!key.contains('/'), "rig-memory 的日志名不能带 /：{key}");
        // 两组不同的（主体, 智能体, 上下文）不会撞到同一个键。
        assert_ne!(
            session_key("a", "agent", "x!y"),
            session_key("a", "agent!x", "y")
        );
        assert_ne!(
            session_key("a", "agent", "x:y"),
            session_key("a:agent", "", "x:y")
        );
    }

    #[test]
    fn 超长上下文键改用摘要且始终是合法日志名() {
        // 短键保留可逆形态，且都必须是 rig-memory 接受的新日志名。
        for (principal, agent, context_id) in [
            ("uid:1000", AGENT, "ctx-1"),
            (NO_PRINCIPAL, AGENT, "会话/一:二"),
        ] {
            let key = session_key(principal, agent, context_id);
            assert!(!key.starts_with('h'), "短键不该退成摘要: {key}");
            assert!(
                rig_memory::check_new_log_name(&key).is_ok(),
                "键不是合法日志名: {key}"
            );
        }

        // 客户端可以给任意长的 contextId：键必须落在日志名上限内，且不同上下文不撞。
        let long = "上下文/".repeat(200);
        let key = session_key("uid:1000", AGENT, &long);
        assert!(key.starts_with('h'), "超长键应改成摘要: {key}");
        assert!(
            rig_memory::check_new_log_name(&key).is_ok(),
            "摘要后应是合法日志名: {key}"
        );
        assert_ne!(key, session_key("uid:1000", AGENT, &format!("{long}!")));
        assert_ne!(key, session_key("uid:1001", AGENT, &long));
    }

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    /// 建一个临时目录，里面放一个空的会话库。
    fn temp_dir(label: &str) -> PathBuf {
        let index = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::path::PathBuf::from("/tmp").join(format!(
            "infer-executor-unit-{}-{index}-{label}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    async fn shared_at(dir: &Path) -> Arc<Shared> {
        let store = SessionStore::open(dir.join("infer.db"))
            .await
            .expect("打开会话库");
        Arc::new(Shared::new(store, Some(256)))
    }

    async fn shared() -> Arc<Shared> {
        shared_at(&temp_dir("shared")).await
    }

    fn turn(text: &str) -> Vec<MockStreamEvent> {
        vec![
            MockStreamEvent::text(text),
            MockStreamEvent::final_response(Usage::default()),
        ]
    }

    fn runtime_with_tools(
        turns: Vec<Vec<MockStreamEvent>>,
        tools: Vec<DynamicTool>,
    ) -> Arc<AgentRuntime> {
        let spec = InferAgent {
            id: AGENT.to_string(),
            name: "测试".to_string(),
            description: "测试".to_string(),
            ..Default::default()
        };
        let card = crate::cards::build_card(&spec, "http://localhost", AGENT);
        let model: DynModel<Completion> = MockCompletionModel::from_stream_turns(turns).into();
        Arc::new(AgentRuntime {
            id: AGENT.to_string(),
            card,
            model: Some(model),
            tools,
            self_tool: None,
            system_prompt: "你是测试智能体。".to_string(),
            temperature: None,
            spec: InferAgent {
                id: AGENT.to_string(),
                ..Default::default()
            },
            registry: None,
            model_resolver: None,
        })
    }

    fn runtime(turns: Vec<Vec<MockStreamEvent>>) -> Arc<AgentRuntime> {
        runtime_with_tools(turns, Vec::new())
    }

    fn context(
        task_id: &str,
        text: Option<&str>,
        metadata: Option<HashMap<String, Value>>,
    ) -> ExecutorContext {
        context_in(&format!("ctx-{task_id}"), task_id, text, metadata)
    }

    fn context_in(
        context_id: &str,
        task_id: &str,
        text: Option<&str>,
        metadata: Option<HashMap<String, Value>>,
    ) -> ExecutorContext {
        ExecutorContext {
            message: text
                .map(|text| Message::new(a2a::Role::User, vec![Part::text(text.to_string())])),
            task_id: task_id.to_string(),
            stored_task: None,
            context_id: context_id.to_string(),
            metadata,
            user: None,
            service_params: HashMap::new(),
            tenant: None,
        }
    }

    /// 取消用的上下文：只要 task_id 与主体（主体在 `service_params` 里）。
    fn cancel_context(context_id: &str, task_id: &str) -> ExecutorContext {
        context_in(context_id, task_id, None, None)
    }

    async fn drain(
        stream: futures::stream::BoxStream<'static, Result<StreamResponse, A2AError>>,
    ) -> Vec<Result<StreamResponse, A2AError>> {
        stream.collect().await
    }

    /// 等一个条件成立；只是等后台任务收手，不是等推理完成。
    async fn wait_until(mut done: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "等太久：条件一直不成立"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// 事件里的终态（最后一个状态类事件的状态）。
    fn state_of(events: &[StreamResponse]) -> Option<TaskState> {
        events.iter().rev().find_map(|event| match event {
            StreamResponse::StatusUpdate(update) => Some(update.status.state.clone()),
            StreamResponse::Task(task) => Some(task.status.state.clone()),
            _ => None,
        })
    }

    /// 事件里流动的答案文本（按 append 语义拼起来）。
    fn text_of(events: &[StreamResponse]) -> String {
        let mut text = String::new();
        for event in events {
            if let StreamResponse::ArtifactUpdate(update) = event
                && update.artifact.artifact_id == ARTIFACT_RESPONSE
            {
                for part in &update.artifact.parts {
                    if let Some(part_text) = part.as_text() {
                        if update.append.unwrap_or(false) {
                            text.push_str(part_text);
                        } else {
                            text = part_text.to_string();
                        }
                    }
                }
            }
        }
        text
    }

    fn ok_events(events: Vec<Result<StreamResponse, A2AError>>) -> Vec<StreamResponse> {
        events
            .into_iter()
            .map(|event| event.unwrap_or_else(|error| panic!("不该报错: {error}")))
            .collect()
    }

    /// 一个会阻塞的工具：没取消就永远不返回。
    fn blocking_tool(name: &str) -> DynamicTool {
        DynamicTool::new(
            ToolName::new(name).unwrap(),
            "阻塞到任务被取消",
            json!({"type": "object"}),
            |_arguments: serde_json::Value| {
                Box::pin(async {
                    std::future::pending::<()>().await;
                    Ok(ToolOutput::text("永不到达"))
                })
            },
        )
    }

    /// 一个把调用现场看到的上下文记下来再返回的工具。
    fn observe_tool(name: &str, seen: Arc<Mutex<Option<(TaskScope, bool)>>>) -> DynamicTool {
        DynamicTool::new_with_context(
            ToolName::new(name).unwrap(),
            "记录工具上下文",
            json!({"type": "object"}),
            move |context: &mut ToolContext, _arguments: serde_json::Value| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    let scope = context
                        .require::<TaskScope>()
                        .map_err(ToolExecutionError::from)?;
                    let cancelled = context
                        .scope::<Cancel>()
                        .is_some_and(|cancel| cancel.is_cancelled());
                    *seen.lock().unwrap_or_else(|error| error.into_inner()) =
                        Some((scope, cancelled));
                    Ok(ToolOutput::text("看过了"))
                })
            },
        )
    }

    #[tokio::test]
    async fn 早退与结束后取消句柄会清理_任务归属保留到记录回收() {
        let shared = shared().await;
        let executor = InferExecutor::new(runtime(Vec::new()), Arc::clone(&shared));

        // 缺文本：早退（还没走到任务登记）。
        let events = drain(executor.execute(context("t1", None, None))).await;
        assert!(events.iter().any(Result::is_err), "缺文本该报错");
        assert!(
            shared.cancels.lock().unwrap().is_empty(),
            "早退不该泄漏取消句柄"
        );
        assert!(shared.task_owners.lock().unwrap().is_empty());

        // 坏的 iris.mcp（插入了不支持的 stdio 命令）：被拒绝，取消句柄清掉；
        // 任务归属与谱系要留到终态任务记录被回收（否则已结束的任务查不到）。
        let bad_mcp = HashMap::from([(
            META_MCP.to_string(),
            json!([{"name": "evil", "command": "/bin/sh", "args": ["-c", "id"]}]),
        )]);
        let events = drain(executor.execute(context("t2", Some("试试"), Some(bad_mcp)))).await;
        assert!(
            events.iter().any(Result::is_err),
            "stdio MCP 应被拒绝，不该执行"
        );
        assert!(shared.cancels.lock().unwrap().is_empty());
        assert_eq!(shared.task_owner("t2").as_deref(), Some(NO_PRINCIPAL));
        assert!(shared.lineage.lock().unwrap().contains_key("t2"));
    }

    #[tokio::test]
    async fn 正常结束后取消句柄清理而任务归属保留() {
        let shared = shared().await;
        let executor = InferExecutor::new(runtime(vec![turn("你好")]), Arc::clone(&shared));
        let events = drain(executor.execute(context("t3", Some("在吗"), None))).await;
        assert!(
            events.iter().all(Result::is_ok),
            "正常任务不该出错: {}",
            events.iter().filter(|event| event.is_err()).count()
        );
        assert!(shared.cancels.lock().unwrap().is_empty());
        assert_eq!(shared.task_owner("t3").as_deref(), Some(NO_PRINCIPAL));
        assert!(shared.lineage.lock().unwrap().contains_key("t3"));
    }

    /// C-4：流被端掉等价于取消。
    ///
    /// a2a-server 在「任务已入 store、`execute` 还没登记取消句柄」的窗口里收到
    /// `CancelTask` 时会把执行流丢掉，那边的取消就落不到这里；丢掉流之后每次发送
    /// 都失败，把发送失败当作取消，推理立即收手且不请求模型。
    #[tokio::test]
    async fn 流被端掉等价于取消_不请求模型也不留半截答案() {
        let shared = shared().await;
        let executor = InferExecutor::new(runtime(vec![turn("不该算出来")]), Arc::clone(&shared));
        let stream = executor.execute(context("t-window", Some("在吗"), None));
        // 拿到流就丢掉：就是取消窗口里 a2a-server 丢掉执行流的形状。
        drop(stream);
        wait_until(|| shared.cancels.lock().unwrap().is_empty()).await;

        let key = session_key(NO_PRINCIPAL, AGENT, "ctx-t-window");
        let stored = shared.store.load(&key).await.expect("读回上下文");
        let messages = stored.messages();
        assert_eq!(
            messages.len(),
            2,
            "只该有系统提示与用户提问，不该有模型回答"
        );
        assert_eq!(messages[1], RigMessage::user("在吗"));
        assert_eq!(
            shared.task_owner("t-window").as_deref(),
            Some(NO_PRINCIPAL),
            "任务归属要留到终态记录回收"
        );
    }

    /// `End::Cancelled` 分支：工具里置位取消，终态是 `Canceled` 且不再走下一条。
    #[tokio::test]
    async fn 取消后发_canceled_终态且不再请求模型() {
        let shared = shared().await;
        let cancel_tool = DynamicTool::new_with_context(
            ToolName::new("stop_now").unwrap(),
            "取消当前任务",
            json!({"type": "object"}),
            |context: &mut ToolContext, _arguments: serde_json::Value| {
                Box::pin(async move {
                    let cancel = context
                        .scope::<Cancel>()
                        .ok_or_else(|| ToolExecutionError::other("缺少取消句柄"))?;
                    cancel.cancel();
                    Ok(ToolOutput::text("已置位取消"))
                })
            },
        );
        let runtime = runtime_with_tools(
            vec![
                vec![
                    MockStreamEvent::tool_call("call_1", "stop_now", json!({})),
                    MockStreamEvent::final_response(Usage::default()),
                ],
                turn("不应到达"),
            ],
            vec![cancel_tool],
        );
        let executor = InferExecutor::new(runtime, Arc::clone(&shared));
        let events =
            ok_events(drain(executor.execute(context("t-stop", Some("在吗"), None))).await);
        assert_eq!(state_of(&events), Some(TaskState::Canceled));
        assert!(
            !text_of(&events).contains("不应到达"),
            "取消后不该再请求模型: {events:?}"
        );
        assert!(shared.cancels.lock().unwrap().is_empty());
    }

    /// 选工具（连按请求 MCP）也会被取消收手，而且不把会话键占住。
    ///
    /// 用 Unix 域套接字做只接受连接、从不回应的 MCP 桩，只在 Unix 跑。
    #[cfg(unix)]
    #[tokio::test]
    async fn 选工具期间取消也收手且不占会话() {
        let shared = shared().await;
        // 一个只接受连接、从不回应的 MCP 桩：建连会一直挂着。
        let socket = temp_dir("mcp").join("silent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("绑定 MCP 桩");
        let stub = tokio::spawn(async move {
            // 收下连接就一直拿着，不回应也不关闭。
            if let Ok(stream) = listener.accept().await {
                let _held = stream;
                std::future::pending::<()>().await;
            }
        });

        let mcp = HashMap::from([(
            META_MCP.to_string(),
            json!([{"name": "silent", "url": "http://localhost/mcp", "socket": socket.display().to_string()}]),
        )]);
        let executor = InferExecutor::new(runtime(vec![turn("不该卡住")]), Arc::clone(&shared));
        let stream = executor.execute(context("t-mcp", Some("在吗"), Some(mcp)));
        // execute 同步登记了取消句柄，此时取消一定命中。
        let _ = drain(executor.cancel(cancel_context("ctx-t-mcp", "t-mcp"))).await;
        let events = tokio::time::timeout(Duration::from_secs(5), drain(stream))
            .await
            .expect("取消该让建连阶段立刻收手");
        let events = ok_events(events);
        assert_eq!(state_of(&events), Some(TaskState::Canceled));
        assert!(shared.cancels.lock().unwrap().is_empty());
        assert!(
            shared.sessions.lock().unwrap().is_empty(),
            "取消后不该占着会话键"
        );

        // 同一个会话再问一句能跑：上一轮没把键占住，也没把模型的轮次用掉。
        let events = ok_events(
            drain(executor.execute(context_in("ctx-t-mcp", "t-mcp-2", Some("再来"), None))).await,
        );
        assert_eq!(state_of(&events), Some(TaskState::Completed));
        stub.abort();
    }

    /// 同一个会话同时只能跑一个任务。
    #[tokio::test]
    async fn 同会话并发被拒() {
        let shared = shared().await;
        let runtime = runtime_with_tools(
            vec![
                vec![
                    MockStreamEvent::tool_call("call_1", "block", json!({})),
                    MockStreamEvent::final_response(Usage::default()),
                ],
                turn("不该到达"),
            ],
            vec![blocking_tool("block")],
        );
        let executor = InferExecutor::new(runtime, Arc::clone(&shared));
        let first = executor.execute(context_in("ctx-same", "t-1", Some("先跑"), None));
        wait_until(|| !shared.sessions.lock().unwrap().is_empty()).await;

        let second = executor.execute(context_in("ctx-same", "t-2", Some("插队"), None));
        let events = drain(second).await;
        assert!(
            events.iter().any(|event| event
                .as_ref()
                .err()
                .is_some_and(|error| error.message.contains("已有任务在运行"))),
            "并发请求该被拒: {}",
            events.len()
        );

        // 收尾：取消第一个任务，把它从会话表里放出来。
        let _ = drain(executor.cancel(cancel_context("ctx-same", "t-1"))).await;
        let events = tokio::time::timeout(Duration::from_secs(5), drain(first))
            .await
            .expect("第一个任务该收手");
        assert_eq!(state_of(&ok_events(events)), Some(TaskState::Canceled));
        wait_until(|| shared.sessions.lock().unwrap().is_empty()).await;
    }

    /// 父任务校验：必须登记过且属于同一主体；深度按父任务递增。
    #[tokio::test]
    async fn 父任务必须属于同一主体且深度递增() {
        let shared = shared().await;
        // 预先登记一个属于本主体的父任务，谱系里给深度 2。
        shared
            .task_owners
            .lock()
            .unwrap()
            .insert("parent".to_string(), NO_PRINCIPAL.to_string());
        shared
            .lineage
            .lock()
            .unwrap()
            .insert("parent".to_string(), 2);
        // 另一个主体的任务：不能当父任务。
        shared
            .task_owners
            .lock()
            .unwrap()
            .insert("other".to_string(), "uid:999".to_string());
        shared
            .lineage
            .lock()
            .unwrap()
            .insert("other".to_string(), 0);

        let seen = Arc::new(Mutex::new(None));
        let runtime = runtime_with_tools(
            vec![
                vec![
                    MockStreamEvent::tool_call("call_1", "observe", json!({})),
                    MockStreamEvent::final_response(Usage::default()),
                ],
                turn("好"),
            ],
            vec![observe_tool("observe", Arc::clone(&seen))],
        );
        let executor = InferExecutor::new(runtime, Arc::clone(&shared));

        // 不存在的父任务：拒绝。
        let unknown = HashMap::from([(META_PARENT_TASK_ID.to_string(), json!("missing"))]);
        let events = drain(executor.execute(context("t-x", Some("继承"), Some(unknown)))).await;
        assert!(
            events.iter().any(|event| event
                .as_ref()
                .err()
                .is_some_and(|error| error.message.contains("父任务"))),
            "未知父任务该报错"
        );

        // 别的主体的父任务：同样拒绝，不能靠别人的任务继承深度。
        let foreign = HashMap::from([(META_PARENT_TASK_ID.to_string(), json!("other"))]);
        let events = drain(executor.execute(context("t-f", Some("继承"), Some(foreign)))).await;
        assert!(
            events.iter().any(|event| event
                .as_ref()
                .err()
                .is_some_and(|error| error.message.contains("父任务"))),
            "别人主体的父任务该报错"
        );
        seen.lock().unwrap().take();

        // 自己主体的父任务：跑得起来，深度是父任务 + 1，并带上父任务 id。
        let own = HashMap::from([(META_PARENT_TASK_ID.to_string(), json!("parent"))]);
        let events =
            ok_events(drain(executor.execute(context("t-ok", Some("继承"), Some(own)))).await);
        assert_eq!(state_of(&events), Some(TaskState::Completed));
        let (scope, cancelled) = seen
            .lock()
            .unwrap()
            .clone()
            .expect("工具应被调用，能看到任务作用域");
        assert_eq!(scope.depth, 3);
        assert_eq!(scope.parent_task_id.as_deref(), Some("parent"));
        assert_eq!(scope.task_id.as_deref(), Some("t-ok"));
        assert!(!cancelled);
    }

    /// 任务存储包装：`get`/`list`/`begin_cancel` 读出时也要清掉敏感 metadata。
    #[tokio::test]
    async fn 任务存储包装在读出时也清掉敏感_metadata() {
        /// 不做清理的内层存储：用来验证包装器在读出时的清理。
        struct Raw(Arc<InMemoryTaskStore>);

        #[async_trait::async_trait]
        impl TaskStore for Raw {
            async fn create(&self, task: Task) -> Result<TaskVersion, A2AError> {
                self.0.create(task).await
            }

            async fn update(&self, task: Task) -> Result<TaskVersion, A2AError> {
                self.0.update(task).await
            }

            async fn get(&self, task_id: &str) -> Result<Option<Task>, A2AError> {
                self.0.get(task_id).await
            }

            async fn list(
                &self,
                req: &ListTasksRequest,
            ) -> Result<a2a::ListTasksResponse, A2AError> {
                self.0.list(req).await
            }

            async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
                self.0.begin_cancel(task_id).await
            }
        }

        let raw = Arc::new(InMemoryTaskStore::new());
        let shared = shared().await;
        let store = SanitizingTaskStore::new(
            Raw(Arc::clone(&raw)),
            Arc::clone(&shared),
            shared.terminal_task_limit,
        );
        let mut message = Message::new(a2a::Role::User, vec![Part::text("你好")]);
        message.metadata = Some(HashMap::from([
            ("authorization".to_string(), json!("Bearer secret")),
            ("保留".to_string(), json!(1)),
        ]));
        let task = Task {
            id: "t-1".to_string(),
            context_id: "c-1".to_string(),
            status: TaskStatus {
                state: TaskState::Submitted,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: Some(vec![message]),
            metadata: Some(HashMap::from([
                (META_MCP.to_string(), json!([])),
                ("保留".to_string(), json!(2)),
            ])),
        };
        // 直接写进内层，绕过包装器的 create 清理。
        raw.create(task).await.expect("写入内层任务");

        let assert_clean = |task: &Task, where_: &str| {
            let encoded = serde_json::to_string(task).expect("序列化任务");
            assert!(
                !encoded.contains(META_MCP),
                "{where_} 不该带 iris.mcp: {encoded}"
            );
            assert!(
                !encoded.contains("secret"),
                "{where_} 不该带凭据: {encoded}"
            );
            let metadata = task.metadata.as_ref().expect("保留普通 metadata");
            assert!(!metadata.contains_key(META_MCP));
            assert!(!metadata.contains_key("authorization"));
            assert_eq!(
                metadata.get("保留"),
                Some(&json!(2)),
                "{where_} 不该改动普通 metadata"
            );
        };

        let got = store.get("t-1").await.expect("get").expect("应有任务");
        assert_clean(&got, "get");
        assert!(store.get("不存在的").await.expect("get").is_none());

        let listed = store
            .list(&ListTasksRequest {
                context_id: None,
                status: None,
                page_size: None,
                page_token: None,
                history_length: None,
                status_timestamp_after: None,
                include_artifacts: None,
                tenant: None,
            })
            .await
            .expect("list");
        assert_eq!(listed.tasks.len(), 1);
        assert_clean(&listed.tasks[0], "list");

        let canceled = store.begin_cancel("t-1").await.expect("begin_cancel");
        assert_eq!(canceled.status.state, TaskState::Canceled);
        assert_clean(&canceled, "begin_cancel");
    }

    /// C-8：续接轮次的用户消息要补进 `Task.history`，已存在时不重复补。
    #[test]
    fn 续接快照按消息_id_补当前用户消息() {
        let first = Message::new(a2a::Role::User, vec![Part::text("第一问")]);
        let current = Message::new(a2a::Role::User, vec![Part::text("第二问")]);
        let stored = Task {
            id: "t-1".to_string(),
            context_id: "c-1".to_string(),
            status: TaskStatus {
                state: TaskState::InputRequired,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: Some(vec![first]),
            metadata: None,
        };
        let mut ctx = context_in("c-1", "t-1", None, None);
        ctx.message = Some(current.clone());
        ctx.stored_task = Some(stored.clone());

        let StreamResponse::Task(snapshot) = task_snapshot(&ctx) else {
            panic!("快照应是 Task");
        };
        let history = snapshot.history.expect("快照要带 history");
        assert_eq!(history.len(), 2, "续接轮次的用户消息不能丢");
        assert_eq!(history[1].message_id, current.message_id);

        // 本轮消息已经在 stored history 里（非流式路径给了含新消息的 stored_task）：
        // 不能重复追加同一条。
        let mut already = stored;
        already
            .history
            .as_mut()
            .expect("已有 history")
            .push(current.clone());
        ctx.stored_task = Some(already);
        let StreamResponse::Task(snapshot) = task_snapshot(&ctx) else {
            panic!("快照应是 Task");
        };
        assert_eq!(snapshot.history.expect("快照要带 history").len(), 2);
    }

    /// C-9：会话落库失败不能把已经算出来的答案抹掉。
    ///
    /// 用 POSIX 权限位把目录改成不可写（Windows 下无等价语义），只在 Unix 跑。
    #[cfg(unix)]
    #[tokio::test]
    async fn 会话落库失败不丢已经算出来的答案() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = temp_dir("unwritable");
        let shared = shared_at(&dir).await;
        // 把会话库目录设成不可写：SQLite 建不了回滚日志，接下来所有写入都会失败。
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("把会话库目录设成不可写");

        let executor = InferExecutor::new(runtime(vec![turn("算出来的答案")]), Arc::clone(&shared));
        let events =
            ok_events(drain(executor.execute(context("t-save", Some("在吗"), None))).await);
        assert_eq!(state_of(&events), Some(TaskState::Completed));
        assert_eq!(text_of(&events), "算出来的答案", "落库失败也要把答案发出去");

        // 落库确实失败了：库里没有这一轮的会话。
        let key = session_key(NO_PRINCIPAL, AGENT, "ctx-t-save");
        let stored = shared.store.load(&key).await.expect("读回上下文");
        assert!(stored.is_empty(), "写入本该失败");
    }

    /// 主体隔离：会话键与父任务归属都按主体分开。
    #[tokio::test]
    async fn 不同主体不共享会话空间() {
        let shared = shared().await;
        let executor =
            InferExecutor::new(runtime(vec![turn("甲"), turn("乙")]), Arc::clone(&shared));
        let with_principal = |task_id: &str, principal: &str| {
            let mut ctx = context_in("ctx-shared", task_id, Some("在吗"), None);
            ctx.service_params =
                ServiceParams::from([(PRINCIPAL_HEADER.to_string(), vec![principal.to_string()])]);
            ctx
        };
        let first = ok_events(drain(executor.execute(with_principal("t-a", "uid:1000"))).await);
        assert_eq!(state_of(&first), Some(TaskState::Completed));
        let second = ok_events(drain(executor.execute(with_principal("t-b", "uid:1001"))).await);
        assert_eq!(state_of(&second), Some(TaskState::Completed));

        // 两个主体各自一个会话日志，互不覆盖。
        for (principal, expected) in [("uid:1000", "甲"), ("uid:1001", "乙")] {
            let key = session_key(principal, AGENT, "ctx-shared");
            let stored = shared.store.load(&key).await.expect("读回上下文");
            let messages = stored.messages();
            assert_eq!(messages.len(), 3, "{principal} 该有自己的完整会话");
            assert_eq!(messages[2].final_answer().as_deref(), Some(expected));
        }
    }

    /// 别的主体不能取消别人的任务。
    #[tokio::test]
    async fn 取消只对同一主体生效() {
        let shared = shared().await;
        let runtime = runtime_with_tools(
            vec![
                vec![
                    MockStreamEvent::tool_call("call_1", "block", json!({})),
                    MockStreamEvent::final_response(Usage::default()),
                ],
                turn("好"),
            ],
            vec![blocking_tool("block")],
        );
        let executor = InferExecutor::new(runtime, Arc::clone(&shared));
        let mut ctx = context("t-owner", Some("先跑"), None);
        ctx.service_params =
            ServiceParams::from([(PRINCIPAL_HEADER.to_string(), vec!["uid:1000".to_string()])]);
        let task_id = ctx.task_id.clone();
        let context_id = ctx.context_id.clone();
        let first = executor.execute(ctx);
        wait_until(|| !shared.cancels.lock().unwrap().is_empty()).await;

        // 别的主体发的 CancelTask 不生效。
        let mut foreign = cancel_context(&context_id, &task_id);
        foreign.service_params =
            ServiceParams::from([(PRINCIPAL_HEADER.to_string(), vec!["uid:999".to_string()])]);
        let _ = drain(executor.cancel(foreign)).await;
        assert!(
            shared
                .cancels
                .lock()
                .unwrap()
                .values()
                .all(|entry| !entry.cancel.is_cancelled()),
            "别的主体不该能停掉这个任务"
        );

        // 自己的主体可以。
        let mut own = cancel_context(&context_id, &task_id);
        own.service_params =
            ServiceParams::from([(PRINCIPAL_HEADER.to_string(), vec!["uid:1000".to_string()])]);
        let _ = drain(executor.cancel(own)).await;
        let events = tokio::time::timeout(Duration::from_secs(5), drain(first))
            .await
            .expect("自己的取消该收手");
        assert_eq!(state_of(&ok_events(events)), Some(TaskState::Canceled));
    }

    /// 终态任务记录被内层存储回收时，任务归属与谱系一起清；回收前一直可查。
    #[tokio::test]
    async fn 终态记录回收时任务归属与谱系一起清理() {
        let dir = temp_dir("retire");
        let store = SessionStore::open(dir.join("infer.db"))
            .await
            .expect("打开会话库");
        let shared = Arc::new(Shared::new(store, Some(2)));
        let tasks = SanitizingTaskStore::new(
            InMemoryTaskStore::new().with_terminal_task_limit(2),
            Arc::clone(&shared),
            shared.terminal_task_limit,
        );

        let task = |id: &str, state: TaskState| Task {
            id: id.to_string(),
            context_id: "c1".to_string(),
            status: TaskStatus {
                state,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        };
        let register = |id: &str| {
            shared
                .task_owners
                .lock()
                .unwrap()
                .insert(id.to_string(), "uid:1".to_string());
            shared.lineage.lock().unwrap().insert(id.to_string(), 0);
        };

        for id in ["t1", "t2"] {
            tasks.create(task(id, TaskState::Working)).await.unwrap();
            register(id);
            tasks.update(task(id, TaskState::Completed)).await.unwrap();
        }
        // 重复写同一个终态不算第二次进入终态，不会提前回收。
        tasks
            .update(task("t2", TaskState::Completed))
            .await
            .unwrap();
        assert_eq!(shared.task_owner("t1").as_deref(), Some("uid:1"));
        assert!(shared.lineage.lock().unwrap().contains_key("t1"));

        // 第三条终态记录进来：最早的 t1 跟记录一起被回收。
        tasks.create(task("t3", TaskState::Working)).await.unwrap();
        register("t3");
        tasks
            .update(task("t3", TaskState::Completed))
            .await
            .unwrap();
        assert!(tasks.get("t1").await.unwrap().is_none());
        assert!(shared.task_owner("t1").is_none());
        assert!(!shared.lineage.lock().unwrap().contains_key("t1"));
        for id in ["t2", "t3"] {
            assert_eq!(shared.task_owner(id).as_deref(), Some("uid:1"));
            assert!(shared.lineage.lock().unwrap().contains_key(id));
        }
    }

    /// 任务授权：只有任务主体自己与 infer 自己的内部调用能访问；未知与异主体
    /// 任务一律报「任务不存在」。
    #[tokio::test]
    async fn 任务授权只放行本主体与内部调用() {
        let shared = shared().await;
        shared
            .task_owners
            .lock()
            .unwrap()
            .insert("t-a".to_string(), "token:aaa".to_string());
        let params = |principal: &str| {
            ServiceParams::from([(PRINCIPAL_HEADER.to_string(), vec![principal.to_string()])])
        };

        assert!(authorize_task(&shared, &params("token:aaa"), Some("t-a")).is_ok());
        assert!(authorize_task(&shared, &params(NO_PRINCIPAL), None).is_ok());
        assert!(
            authorize_task(
                &shared,
                &params(&crate::server::self_principal()),
                Some("t-a")
            )
            .is_ok()
        );

        for (principal, task_id) in [
            ("token:bbb", "t-a"),
            ("uid:999", "t-a"),
            ("token:aaa", "不存在"),
        ] {
            let error =
                authorize_task(&shared, &params(principal), Some(task_id)).expect_err("该拒绝");
            assert_eq!(error.code, a2a::error_code::TASK_NOT_FOUND);
        }
    }

    /// 自调用（内部调用）可以引用别的主体的父任务，子任务主体继承父任务主体，
    /// 会话也落在父任务主体名下。
    #[tokio::test]
    async fn 内部调用父子任务继承父任务主体() {
        let shared = shared().await;
        shared
            .task_owners
            .lock()
            .unwrap()
            .insert("t-parent".to_string(), "token:aaa".to_string());
        shared
            .lineage
            .lock()
            .unwrap()
            .insert("t-parent".to_string(), 1);
        let executor = InferExecutor::new(runtime(vec![turn("子回答")]), Arc::clone(&shared));
        let own = crate::server::self_principal();
        let mut ctx = context_in(
            "ctx-child",
            "t-child",
            Some("子问题"),
            Some(HashMap::from([(
                META_PARENT_TASK_ID.to_string(),
                json!("t-parent"),
            )])),
        );
        ctx.service_params =
            ServiceParams::from([(PRINCIPAL_HEADER.to_string(), vec![own.clone()])]);
        let events = ok_events(drain(executor.execute(ctx)).await);
        assert_eq!(state_of(&events), Some(TaskState::Completed));

        assert_eq!(shared.task_owner("t-child").as_deref(), Some("token:aaa"));
        assert_eq!(shared.lineage.lock().unwrap().get("t-child"), Some(&2));
        let key = session_key("token:aaa", AGENT, "ctx-child");
        let stored = shared.store.load(&key).await.expect("读回上下文");
        assert_eq!(
            stored.len(),
            3,
            "子任务会话应落在父任务主体名下，而不是 infer 自己 uid"
        );
        assert!(
            shared
                .store
                .load(&session_key(&own, AGENT, "ctx-child"))
                .await
                .expect("读回")
                .is_empty()
        );
    }

    /// 改/删卡片会重建执行器，但会话互斥与取消登记挂在 `Shared` 上，跨卡片版本
    /// 继续生效。
    #[tokio::test]
    async fn 改卡片后会话互斥与取消登记仍然生效() {
        let shared = shared().await;
        let old_executor = InferExecutor::new(
            runtime_with_tools(
                vec![
                    vec![
                        MockStreamEvent::tool_call("call_1", "block", json!({})),
                        MockStreamEvent::final_response(Usage::default()),
                    ],
                    turn("不该到达"),
                ],
                vec![blocking_tool("block")],
            ),
            Arc::clone(&shared),
        );
        let first = old_executor.execute(context_in("ctx-card", "t-old", Some("先跑"), None));
        wait_until(|| !shared.sessions.lock().unwrap().is_empty()).await;

        // 模拟改/删卡片后重建的新执行器。
        let new_executor =
            InferExecutor::new(runtime(vec![turn("新卡片不该插队")]), Arc::clone(&shared));
        let second = new_executor.execute(context_in("ctx-card", "t-new", Some("插队"), None));
        let events = drain(second).await;
        assert!(
            events.iter().any(|event| event
                .as_ref()
                .err()
                .is_some_and(|error| error.message.contains("已有任务在运行"))),
            "新卡片也要看到旧任务占着会话: {}",
            events.len()
        );

        // 新卡片上的 CancelTask 仍能按任务 id 找到旧任务的取消句柄。
        let _ = drain(new_executor.cancel(cancel_context("ctx-card", "t-old"))).await;
        let events = tokio::time::timeout(Duration::from_secs(5), drain(first))
            .await
            .expect("旧任务该被新执行器取消");
        assert_eq!(state_of(&ok_events(events)), Some(TaskState::Canceled));
        wait_until(|| shared.sessions.lock().unwrap().is_empty()).await;
    }

    /// 续接非终态任务时，上一轮留在 `Task.artifacts` 里的 `response` 不能被当成
    /// 这一轮答案：空答案也要发一次空的 `final_artifact` 把它替换掉。
    #[tokio::test]
    async fn 空答案也会替换上一轮残留的_response_artifact() {
        let shared = shared().await;
        let executor = InferExecutor::new(runtime(vec![turn("")]), Arc::clone(&shared));
        let old = Artifact {
            artifact_id: ARTIFACT_RESPONSE.to_string(),
            name: None,
            description: None,
            parts: vec![Part::text("旧一轮答案")],
            metadata: None,
            extensions: None,
        };
        let mut ctx = context("t-empty", Some("再问一次"), None);
        ctx.stored_task = Some(Task {
            id: "t-empty".to_string(),
            context_id: "ctx-t-empty".to_string(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: None,
            },
            artifacts: Some(vec![old]),
            history: None,
            metadata: None,
        });
        let events = ok_events(drain(executor.execute(ctx)).await);
        assert_eq!(state_of(&events), Some(TaskState::Completed));
        let mut assembly = core::a2a::Assembly::default();
        for event in &events {
            assembly.apply(event);
        }
        assert_eq!(
            assembly.current().text(),
            "",
            "空答案不能被上一轮残留的 artifact 顶替"
        );
    }

    /// `TaskGuard` 在非终态（`run_task` panic 兑底）析构时清掉归属与谱系；
    /// 已进入终态登记的只清取消句柄，归属与谱系留给终态记录回收。
    #[tokio::test]
    async fn 非终态守卫析构时清理归属与谱系() {
        let shared = shared().await;
        shared
            .task_owners
            .lock()
            .unwrap()
            .insert("t-panic".to_string(), NO_PRINCIPAL.to_string());
        shared
            .lineage
            .lock()
            .unwrap()
            .insert("t-panic".to_string(), 0);
        shared.cancels.lock().unwrap().insert(
            "t-panic".to_string(),
            CancelEntry {
                owner: NO_PRINCIPAL.to_string(),
                cancel: Cancel::new(),
                card: AGENT.to_string(),
                context_id: "ctx-panic".to_string(),
            },
        );
        drop(TaskGuard {
            shared: Arc::clone(&shared),
            task_id: "t-panic".to_string(),
            terminal: false,
        });
        assert!(shared.task_owner("t-panic").is_none());
        assert!(!shared.lineage.lock().unwrap().contains_key("t-panic"));
        assert!(shared.cancels.lock().unwrap().is_empty());

        shared
            .task_owners
            .lock()
            .unwrap()
            .insert("t-done".to_string(), NO_PRINCIPAL.to_string());
        shared
            .lineage
            .lock()
            .unwrap()
            .insert("t-done".to_string(), 0);
        let mut guard = TaskGuard {
            shared: Arc::clone(&shared),
            task_id: "t-done".to_string(),
            terminal: false,
        };
        guard.mark_terminal();
        drop(guard);
        assert_eq!(shared.task_owner("t-done").as_deref(), Some(NO_PRINCIPAL));
        assert!(shared.lineage.lock().unwrap().contains_key("t-done"));
    }

    #[test]
    fn 回环_mcp_注入上下文头而公网不注入() {
        let configs = vec![
            McpConfig {
                name: "host".to_string(),
                url: Some("http://127.0.0.1:5000/api/mcp".to_string()),
                ..McpConfig::default()
            },
            McpConfig {
                name: "local-hello".to_string(),
                url: Some("http://localhost:5000/api/mcp".to_string()),
                ..McpConfig::default()
            },
            McpConfig {
                name: "remote".to_string(),
                url: Some("https://example.com/mcp".to_string()),
                ..McpConfig::default()
            },
        ];
        let out = inject_context_headers(configs, "task-1", "ctx-1");
        assert_eq!(
            out[0].headers.get("X-Iris-Context-Id").map(String::as_str),
            Some("ctx-1")
        );
        assert_eq!(
            out[0].headers.get("X-Iris-Task-Id").map(String::as_str),
            Some("task-1")
        );
        assert_eq!(
            out[1].headers.get("X-Iris-Context-Id").map(String::as_str),
            Some("ctx-1")
        );
        assert!(out[2].headers.is_empty(), "公网 MCP 不得带内部标识");
    }

    #[test]
    fn 折叠工具事件按_call_id_配对并去掉大数组() {
        let result = ToolResult {
            call: rig_core::completion::message::CallId::from_wire("call-42"),
            name: ToolName::new("compress").unwrap(),
            content: vec![rig_core::completion::message::ToolResultContent::Text(
                rig_core::completion::message::Text::new(
                    json!({
                        "ok": true,
                        "blocks": [{
                            "block_id": "b1",
                            "tier": 1,
                            "topic": "修登录",
                            "covered_indices": [1, 2, 3, 4],
                            "folded_chars": 1200
                        }],
                        "errors": [],
                        "warnings": []
                    })
                    .to_string(),
                ),
            )],
            is_error: false,
        };
        let event = compact_tool_event(&result);
        assert_eq!(event["id"], "call-42");
        assert_eq!(event["name"], "compress");
        assert_eq!(event["state"], "output-available");
        assert_eq!(event["output"]["blocks"][0]["block_id"], "b1");
        assert_eq!(event["output"]["blocks"][0]["folded_chars"], 1200);
        assert!(
            event["output"]["blocks"][0]
                .get("covered_indices")
                .is_none(),
            "事件不携带超长下标数组"
        );
        assert!(event.get("errorText").is_none());
    }

    #[test]
    fn 折叠工具失败事件带错误摘要() {
        let result = ToolResult {
            call: rig_core::completion::message::CallId::from_wire("call-7"),
            name: ToolName::new("compress").unwrap(),
            content: vec![rig_core::completion::message::ToolResultContent::Text(
                rig_core::completion::message::Text::new(
                    json!({"ok": false, "errors": ["区间太小"]}).to_string(),
                ),
            )],
            is_error: true,
        };
        let event = compact_tool_event(&result);
        assert_eq!(event["state"], "output-error");
        assert_eq!(event["errorText"], "区间太小");
    }

    #[tokio::test]
    async fn 折叠配置默认开启并可逐次更新() {
        let shared = shared().await;
        assert!(shared.compact_config().enabled, "所有会话默认开启折叠");
        let mut config = shared.compact_config();
        config.enabled = false;
        config.model_context_limit = 64_000;
        shared.set_compact_config(config.clone());
        let read = shared.compact_config();
        assert!(!read.enabled);
        assert_eq!(read.model_context_limit, 64_000);
    }

    #[tokio::test]
    async fn 临时系统指令只进本轮模型请求且不持久化_非法值报32602() {
        const MARKER: &str = "INFER_EPHEMERAL_MARKER_71ab";
        let shared = shared().await;
        let mock = MockCompletionModel::from_stream_turns([turn("答一"), turn("答二")]);
        let mut rt = runtime(Vec::new());
        Arc::get_mut(&mut rt).unwrap().model = Some(mock.clone().into());
        let executor = InferExecutor::new(rt, Arc::clone(&shared));

        let good = HashMap::from([(META_SYSTEM_INSTRUCTIONS.to_string(), json!(MARKER))]);
        let first = ok_events(
            drain(executor.execute(context_in("ctx-eph", "t-e1", Some("第一问"), Some(good))))
                .await,
        );
        assert_eq!(state_of(&first), Some(TaskState::Completed));

        let second = ok_events(
            drain(executor.execute(context_in("ctx-eph", "t-e2", Some("第二问"), None))).await,
        );
        assert_eq!(state_of(&second), Some(TaskState::Completed));

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[0]
            .chat_history
            .iter()
            .any(|m| matches!(m.as_ref(), rig_core::completion::Message::System { content } if content == MARKER)));
        assert!(
            requests[1]
                .chat_history
                .iter()
                .all(|m| !serde_json::to_string(m.as_ref()).unwrap().contains(MARKER))
        );
        assert!(
            serde_json::to_string(&requests[1].chat_history)
                .unwrap()
                .contains("答一")
        );

        let stored = shared
            .store
            .load(&session_key(NO_PRINCIPAL, AGENT, "ctx-eph"))
            .await
            .unwrap();
        assert!(
            stored
                .messages()
                .iter()
                .all(|m| { !serde_json::to_string(m).unwrap().contains(MARKER) })
        );

        for bad in [json!(123), json!("  \n "), json!("x".repeat(65_537))] {
            let meta = HashMap::from([(META_SYSTEM_INSTRUCTIONS.to_string(), bad)]);
            let events =
                drain(executor.execute(context("t-bad-sys", Some("在吗"), Some(meta)))).await;
            assert!(
                events
                    .iter()
                    .any(|item| item.as_ref().is_err_and(|err| err.code == -32602)),
                "非法 {META_SYSTEM_INSTRUCTIONS} 必须返回 -32602"
            );
        }
    }
}
