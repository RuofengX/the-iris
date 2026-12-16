//! khala 作为 A2A 客户端的节点派发器：一次节点尝试 = 一个 A2A task。
//!
//! # 复用评估
//!
//! 优先评估了 `core::tool::a2a::A2aCardBuilder`：它把一张卡片变成 rig 的
//! `DynamicTool`，但工具参数只有 `{message, context_id, task_id}`，无法把
//! `khala.graph_id` / `khala.node_id` / `khala.attempt` / 节点作用域 MCP 描述
//! 放进 A2A `metadata`（研究 §4.3、§4.6 要求凭据走 metadata，不信任模型参数）；
//! 且它是面向模型工具的面，不直接返回任务终态供节点写回。
//!
//! 所以这里走官方 `a2a-client-lf`（与 `core::tool::a2a` 同一路径）：
//! `AgentCardResolver` 取卡片，`A2AClientFactory::create_from_card` 协商传输，
//! `SendStreamingMessage` / `SendMessage` + `GetTask` / `CancelTask` 都是官方方法。
//! 本模块只补 khala 需要的三件事：
//! - 把 `khala.*` metadata 带进消息与请求；
//! - 把最终任务状态/产物映射成 [`DispatchOutcome`]；
//! - 监听父取消（[`Cancel`]）并显式向远端发 `CancelTask`，future 被 drop 时
//!   也尽力取消。
//!
//! 用量：把远端终态 metadata 里的 [`METADATA_USAGE`]（`iris.usage`，rig `Usage`
//! 的 JSON）解析回 `Usage` 填进 [`DispatchOutcome`]。infer 在终态 status
//! update、Task 与答案 artifact 的 metadata 都写这个键；缺键或解析失败就当作
//! 用量未上报（默认值），不把一次成功调用变成失败。
//!
//! 不设步数/深度/上下文窗口/token 预算/任务超时；`CANCEL_TASK_GRACE` 只限制
//! 取消管理 RPC 的等待。

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use ::a2a::{
    A2AError, AgentCard, Artifact, CancelTaskRequest, GetTaskRequest, Message, Part, PartContent,
    Role as A2aRole, SendMessageConfiguration, SendMessageRequest, SendMessageResponse,
    StreamResponse, Task, TaskState,
};
use a2a_client::agent_card::AgentCardResolver;
use a2a_client::auth::AuthInterceptor;
use a2a_client::{A2AClient, A2AClientFactory, Transport};
use futures::StreamExt;
use rig_core::completion::Usage;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::config::A2aConfig;
use crate::graph::{DispatchOutcome, NodeTask};

/// 显式 CancelTask 管理 RPC 的最多等待时间；不是任务执行超时。
const CANCEL_TASK_GRACE: Duration = Duration::from_secs(2);
/// 非流式卡片轮询 GetTask 的间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// 远端终态 metadata 里的累计用量键（rig `Usage` 的 JSON）。
const METADATA_USAGE: &str = "iris.usage";

/// A2A 节点派发器。
#[derive(Clone)]
pub struct A2aDispatcher {
    inner: Arc<Inner>,
}

struct Inner {
    config: A2aConfig,
    cards: Mutex<HashMap<String, AgentCard>>,
}

impl A2aDispatcher {
    /// 用 A2A 配置建派发器。
    pub fn new(config: A2aConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                cards: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// 派发一次节点尝试；失败变成 `DispatchOutcome::Failed`，不 panic。
    pub async fn dispatch(&self, task: NodeTask) -> DispatchOutcome {
        match self.try_dispatch(task).await {
            Ok(outcome) => outcome,
            Err(error) => DispatchOutcome::Failed {
                note: error,
                usage: Usage::default(),
            },
        }
    }

    async fn try_dispatch(&self, task: NodeTask) -> Result<DispatchOutcome, String> {
        let card_url = if task.agent.card_url.trim().is_empty() {
            self.inner.config.card_url.trim().to_string()
        } else {
            task.agent.card_url.trim().to_string()
        };
        if card_url.is_empty() {
            return Err(
                "没有配置 A2A 卡片地址（khala.a2a.card_url 或 Agent.card_url）".to_string(),
            );
        }
        let card = self.card_for(&card_url).await?;
        let mut factory = A2AClientFactory::builder();
        if let Some(token) = self.inner.config.bearer() {
            factory = factory.with_interceptor(Arc::new(AuthInterceptor::bearer(token)));
        }
        let client: Arc<A2AClient<Box<dyn Transport>>> = Arc::new(
            factory
                .build()
                .create_from_card(&card)
                .await
                .map_err(|error| format!("建立 A2A 客户端失败：{error}"))?,
        );
        let metadata = khala_metadata(&task);
        let mut message = Message::new(A2aRole::User, vec![Part::text(task.input.clone())]);
        // A2A contextId 只使用本次尝试的随机会话 id（持久化在图节点里），
        // 不携带图 id，避免拿到会话 id 就能反推出可写图凭据。
        message.context_id = Some(attempt_context_id(&task));
        // 消息上的 metadata 只放非敏感节点尝试信息；凭据与节点 MCP 只走在请求
        // metadata，不会进 Task.history。
        message.metadata = Some(khala_lineage_metadata(&task));
        let streams = card.capabilities.streaming == Some(true);
        let mut guard = CancelGuard::new(Arc::clone(&client));
        let result = if streams {
            run_streaming(&client, message, metadata, &mut guard, &task.cancel).await
        } else {
            run_blocking(&client, message, metadata, &mut guard, &task.cancel).await
        };
        match result {
            Ok(reply) => {
                guard.disarm();
                Ok(reply.into_outcome())
            }
            Err(error) if error.cancelled => Ok(DispatchOutcome::Cancelled {
                usage: *error.usage,
            }),
            Err(error) => Ok(DispatchOutcome::Failed {
                note: error.message,
                usage: *error.usage,
            }),
        }
    }

    async fn card_for(&self, url: &str) -> Result<AgentCard, String> {
        if let Some(card) = self.inner.cards.lock().await.get(url).cloned() {
            return Ok(card);
        }
        let base = url.trim_end_matches('/');
        let base = base
            .strip_suffix("/.well-known/agent-card.json")
            .unwrap_or(base);
        let resolver = AgentCardResolver::new(None);
        let card = resolver
            .resolve(base)
            .await
            .map_err(|error| format!("获取 AgentCard 失败（{url}）：{error}"))?;
        self.inner
            .cards
            .lock()
            .await
            .insert(url.to_string(), card.clone());
        Ok(card)
    }
}

/// 本次尝试的 A2A contextId：优先用图节点持久化的随机会话 id，
/// 缺失时现场生成随机值；两者都不含图 id。
fn attempt_context_id(task: &NodeTask) -> String {
    if task.node.attempt_session.is_empty() {
        crate::util::random_hex(16)
    } else {
        task.node.attempt_session.clone()
    }
}

/// 请求 metadata 里的节点尝试信息与 `iris.mcp` 节点作用域 MCP 描述。
///
/// 图 id 是写 capability，不写进 A2A metadata（也不写进消息 metadata 与
/// contextId）。`iris.mcp` 的 `command` 是 `khala node-mcp --socket <path>`
/// 的程序名 `khala`，与 infer 默认的 `task_mcp_commands`
/// （`khala` / `/usr/bin/khala`）白名单一致。
fn khala_metadata(task: &NodeTask) -> HashMap<String, Value> {
    let mut metadata = khala_lineage_metadata(task);
    if !task.endpoint.is_null() {
        metadata.insert("khala.node_mcp".to_string(), task.endpoint.clone());
        metadata.insert(
            "khala.graph_token".to_string(),
            serde_json::json!(task.token),
        );
        if let Some(command) = task.endpoint.get("command").and_then(Value::as_array) {
            let mut parts: Vec<String> = command
                .iter()
                .filter_map(|part| part.as_str())
                .map(str::to_string)
                .collect();
            if !parts.is_empty() {
                let program = parts.remove(0);
                metadata.insert(
                    "iris.mcp".to_string(),
                    serde_json::json!([{
                        "name": "khala-node",
                        "command": program,
                        "args": parts,
                        "prefix_tools": false,
                    }]),
                );
            }
        }
    }
    metadata
}

/// 非敏感谱系：节点、尝试、智能体与角色。可放进消息 metadata；不含图 id。
fn khala_lineage_metadata(task: &NodeTask) -> HashMap<String, Value> {
    let mut metadata = HashMap::new();
    metadata.insert("khala.node_id".to_string(), serde_json::json!(task.node.id));
    metadata.insert("khala.attempt".to_string(), serde_json::json!(task.attempt));
    metadata.insert(
        "khala.agent_id".to_string(),
        serde_json::json!(task.agent.id),
    );
    metadata.insert(
        "khala.role".to_string(),
        serde_json::json!(task.agent.role.as_str()),
    );
    metadata
}

/// 一次 A2A 调用的失败信息；`cancelled` 表示已发过 CancelTask。
///
/// `usage` 用 `Box` 装：`Usage` 有一堆 `Option<u64>` 与 `Option<Cost>`，
/// 直接内嵌会让 `Result<CardReply, CallError>` 的 `Err` 变体超过 128 字节。
struct CallError {
    message: String,
    cancelled: bool,
    usage: Box<Usage>,
}

impl CallError {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cancelled: false,
            usage: Box::default(),
        }
    }

    fn cancelled() -> Self {
        Self {
            message: "已取消，A2A 任务已中断".to_string(),
            cancelled: true,
            usage: Box::default(),
        }
    }
}

/// 汇总后的回答。
#[derive(Debug, Default)]
#[allow(dead_code)]
struct CardReply {
    text: String,
    context_id: Option<String>,
    task_id: Option<String>,
    state: Option<TaskState>,
    usage: Usage,
}

impl CardReply {
    fn into_outcome(self) -> DispatchOutcome {
        let text = self.text;
        match self.state {
            Some(TaskState::Completed) | None => DispatchOutcome::Done {
                result: text,
                usage: self.usage,
            },
            Some(TaskState::Canceled) => DispatchOutcome::Cancelled { usage: self.usage },
            Some(state) => DispatchOutcome::Failed {
                note: format!(
                    "A2A 任务未完成：state={}，{}",
                    state_name(&state),
                    text.trim()
                ),
                usage: self.usage,
            },
        }
    }
}

/// 从 metadata 里读远端上报的累计用量 [`METADATA_USAGE`]。
///
/// 缺键或解析失败都返回 `None`，调用方当作用量未上报处理。
fn usage_from(metadata: Option<&HashMap<String, Value>>) -> Option<Usage> {
    let value = metadata?.get(METADATA_USAGE)?;
    serde_json::from_value(value.clone()).ok()
}

/// 从一条任务快照里读用量：先看任务 metadata，再看各 artifact 的 metadata。
fn task_usage(task: &Task) -> Option<Usage> {
    usage_from(task.metadata.as_ref()).or_else(|| {
        task.artifacts.as_ref().and_then(|artifacts| {
            artifacts
                .iter()
                .find_map(|artifact| usage_from(artifact.metadata.as_ref()))
        })
    })
}

/// 流式路径：消费事件直到终态或中断态。
async fn run_streaming(
    client: &Arc<A2AClient<Box<dyn Transport>>>,
    message: Message,
    metadata: HashMap<String, Value>,
    guard: &mut CancelGuard,
    cancel: &core::infer::Cancel,
) -> Result<CardReply, CallError> {
    let request = SendMessageRequest {
        message,
        configuration: None,
        metadata: Some(metadata),
        tenant: None,
    };
    let mut stream = match wait_or_cancel(client.send_streaming_message(&request), cancel).await {
        Waited::Value(result) => result.map_err(remote_error)?,
        Waited::Cancelled => {
            cancel_remote(client, guard).await;
            return Err(CallError::cancelled());
        }
    };
    enum StreamStep {
        Cancelled,
        Next(Box<Option<Result<StreamResponse, A2AError>>>),
    }
    let mut assembly = Assembly::default();
    loop {
        let step = tokio::select! {
            biased;
            _ = cancel.cancelled() => StreamStep::Cancelled,
            next = stream.next() => StreamStep::Next(Box::new(next)),
        };
        let next = match step {
            StreamStep::Cancelled => {
                cancel_remote(client, guard).await;
                return Err(CallError::cancelled());
            }
            StreamStep::Next(next) => *next,
        };
        let Some(event) = next else {
            if !assembly.settled() {
                return Err(CallError::failed(
                    "A2A 流在任务结束前中止（连接断开或被拒绝）",
                ));
            }
            break;
        };
        let event = event.map_err(remote_error)?;
        let task_id = event_task_id(&event);
        assembly.apply(event);
        if let Some(task_id) = task_id.or_else(|| assembly.task_id.clone()) {
            guard.arm(task_id);
        }
        if assembly.settled() {
            break;
        }
    }
    Ok(assembly.finish())
}

/// 非流式路径：`returnImmediately=true` 先拿 taskId，再轮询 GetTask。
async fn run_blocking(
    client: &Arc<A2AClient<Box<dyn Transport>>>,
    message: Message,
    metadata: HashMap<String, Value>,
    guard: &mut CancelGuard,
    cancel: &core::infer::Cancel,
) -> Result<CardReply, CallError> {
    let request = SendMessageRequest {
        message,
        configuration: Some(SendMessageConfiguration {
            accepted_output_modes: None,
            task_push_notification_config: None,
            history_length: None,
            return_immediately: Some(true),
        }),
        metadata: Some(metadata),
        tenant: None,
    };
    let response = match wait_or_cancel(client.send_message(&request), cancel).await {
        Waited::Value(result) => result.map_err(remote_error)?,
        Waited::Cancelled => {
            cancel_remote(client, guard).await;
            return Err(CallError::cancelled());
        }
    };
    match response {
        SendMessageResponse::Message(message) => Ok(reply_from_message(message)),
        SendMessageResponse::Task(task) => {
            guard.arm(task.id.clone());
            let mut task = task;
            loop {
                if task_settled(&task.status.state) {
                    return Ok(reply_from_task(task));
                }
                if sleep_or_cancel(POLL_INTERVAL, cancel).await {
                    cancel_remote(client, guard).await;
                    return Err(CallError::cancelled());
                }
                let get = GetTaskRequest {
                    id: task.id.clone(),
                    history_length: None,
                    tenant: None,
                };
                task = match wait_or_cancel(client.get_task(&get), cancel).await {
                    Waited::Value(result) => result.map_err(remote_error)?,
                    Waited::Cancelled => {
                        cancel_remote(client, guard).await;
                        return Err(CallError::cancelled());
                    }
                };
            }
        }
    }
}

enum Waited<T> {
    Value(T),
    Cancelled,
}

async fn wait_or_cancel<F: Future>(future: F, cancel: &core::infer::Cancel) -> Waited<F::Output> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Waited::Cancelled,
        value = future => Waited::Value(value),
    }
}

async fn sleep_or_cancel(duration: Duration, cancel: &core::infer::Cancel) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => true,
        _ = tokio::time::sleep(duration) => false,
    }
}

/// 取消守护：future 被 drop 时尽力发 CancelTask。
struct CancelGuard {
    client: Arc<A2AClient<Box<dyn Transport>>>,
    task_id: Option<String>,
    armed: bool,
}

impl CancelGuard {
    fn new(client: Arc<A2AClient<Box<dyn Transport>>>) -> Self {
        Self {
            client,
            task_id: None,
            armed: true,
        }
    }

    fn arm(&mut self, task_id: String) {
        self.task_id = Some(task_id);
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(task_id) = self.task_id.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let client = Arc::clone(&self.client);
            handle.spawn(async move {
                let request = CancelTaskRequest {
                    id: task_id,
                    metadata: None,
                    tenant: None,
                };
                let _ = client.cancel_task(&request).await;
            });
        }
    }
}

/// 显式向远端发 CancelTask（幂等），只对管理 RPC 有界等待。
async fn cancel_remote(client: &Arc<A2AClient<Box<dyn Transport>>>, guard: &mut CancelGuard) {
    let Some(task_id) = guard.task_id.take() else {
        guard.disarm();
        return;
    };
    guard.disarm();
    let client = Arc::clone(client);
    let request = CancelTaskRequest {
        id: task_id,
        metadata: None,
        tenant: None,
    };
    let cancel = tokio::spawn(async move {
        let _ = client.cancel_task(&request).await;
    });
    let _ = tokio::time::timeout(CANCEL_TASK_GRACE, cancel).await;
}

fn remote_error(error: A2AError) -> CallError {
    CallError::failed(format!(
        "A2A 请求失败：{}（code {}）",
        error.message, error.code
    ))
}

fn event_task_id(event: &StreamResponse) -> Option<String> {
    match event {
        StreamResponse::Task(task) => Some(task.id.clone()),
        StreamResponse::StatusUpdate(update) => Some(update.task_id.clone()),
        StreamResponse::ArtifactUpdate(update) => Some(update.task_id.clone()),
        StreamResponse::Message(message) => message.task_id.clone(),
    }
}

fn task_settled(state: &TaskState) -> bool {
    state.is_terminal() || matches!(state, TaskState::InputRequired | TaskState::AuthRequired)
}

/// 把流式事件累积成最终回答。
#[derive(Default)]
struct Assembly {
    task_id: Option<String>,
    context_id: Option<String>,
    state: Option<TaskState>,
    progress: String,
    status_message: Option<Message>,
    artifacts: Vec<Artifact>,
    message: Option<Message>,
    usage: Usage,
}

impl Assembly {
    fn apply(&mut self, event: StreamResponse) {
        match event {
            StreamResponse::Task(task) => {
                if let Some(usage) = task_usage(&task) {
                    self.usage = usage;
                }
                self.task_id = Some(task.id.clone());
                self.context_id = Some(task.context_id.clone());
                self.artifacts = task.artifacts.unwrap_or_default();
                self.note(&task.status.state, task.status.message);
                self.state = Some(task.status.state);
            }
            StreamResponse::Message(message) => {
                if let Some(task_id) = message.task_id.clone() {
                    self.task_id = Some(task_id);
                }
                if let Some(context_id) = message.context_id.clone() {
                    self.context_id = Some(context_id);
                }
                if let Some(usage) = usage_from(message.metadata.as_ref()) {
                    self.usage = usage;
                }
                self.message = Some(message);
            }
            StreamResponse::StatusUpdate(update) => {
                self.task_id = Some(update.task_id);
                self.context_id = Some(update.context_id);
                if let Some(usage) = usage_from(update.metadata.as_ref()) {
                    self.usage = usage;
                }
                self.note(&update.status.state, update.status.message);
                self.state = Some(update.status.state);
            }
            StreamResponse::ArtifactUpdate(update) => {
                self.task_id = Some(update.task_id);
                self.context_id = Some(update.context_id);
                if let Some(usage) = usage_from(update.artifact.metadata.as_ref()) {
                    self.usage = usage;
                }
                merge_artifact(
                    &mut self.artifacts,
                    update.artifact,
                    update.append.unwrap_or(false),
                );
            }
        }
    }

    fn note(&mut self, state: &TaskState, message: Option<Message>) {
        let Some(message) = message else {
            return;
        };
        if matches!(state, TaskState::Working | TaskState::Submitted) {
            for part in &message.parts {
                if let PartContent::Text(text) = &part.content {
                    self.progress.push_str(text);
                }
            }
        } else {
            self.status_message = Some(message);
        }
    }

    fn settled(&self) -> bool {
        self.message.is_some() || self.state.as_ref().is_some_and(task_settled)
    }

    fn finish(self) -> CardReply {
        let usage = self.usage;
        if let Some(message) = &self.message {
            let mut reply = reply_from_parts(
                message.parts.iter(),
                self.context_id.clone(),
                self.task_id.clone(),
                self.state.clone(),
            );
            if reply.task_id.is_none() {
                reply.task_id = self.task_id.clone();
            }
            reply.usage = usage;
            return reply;
        }
        let artifact_parts: Vec<&Part> = self
            .artifacts
            .iter()
            .flat_map(|artifact| artifact.parts.iter())
            .collect();
        let finished = self.state == Some(TaskState::Completed);
        if (finished || self.status_message.is_none()) && !artifact_parts.is_empty() {
            let mut reply = reply_from_parts(
                artifact_parts.into_iter(),
                self.context_id.clone(),
                self.task_id.clone(),
                self.state.clone(),
            );
            reply.usage = usage;
            return reply;
        }
        if let Some(message) = &self.status_message {
            let mut reply = reply_from_parts(
                message.parts.iter(),
                self.context_id.clone(),
                self.task_id.clone(),
                self.state.clone(),
            );
            reply.usage = usage;
            return reply;
        }
        CardReply {
            text: self.progress.clone(),
            context_id: self.context_id.clone(),
            task_id: self.task_id.clone(),
            state: self.state.clone(),
            usage,
        }
    }
}

fn merge_artifact(artifacts: &mut Vec<Artifact>, artifact: Artifact, append: bool) {
    let Some(existing) = artifacts
        .iter_mut()
        .find(|known| known.artifact_id == artifact.artifact_id)
    else {
        artifacts.push(artifact);
        return;
    };
    if !append {
        *existing = artifact;
        return;
    }
    for part in artifact.parts {
        let merged = match (existing.parts.last_mut(), &part.content) {
            (Some(last), PartContent::Text(more)) => match &mut last.content {
                PartContent::Text(text) => {
                    text.push_str(more);
                    true
                }
                _ => false,
            },
            _ => false,
        };
        if !merged {
            existing.parts.push(part);
        }
    }
}

fn reply_from_message(message: Message) -> CardReply {
    let context_id = message.context_id.clone();
    let task_id = message.task_id.clone();
    reply_from_parts(message.parts.iter(), context_id, task_id, None)
}

fn reply_from_task(task: Task) -> CardReply {
    let usage = task_usage(&task).unwrap_or_default();
    let context_id = Some(task.context_id.clone());
    let task_id = Some(task.id.clone());
    let state = Some(task.status.state.clone());
    let artifact_parts: Vec<&Part> = task
        .artifacts
        .as_ref()
        .map(|artifacts| {
            artifacts
                .iter()
                .flat_map(|artifact| artifact.parts.iter())
                .collect()
        })
        .unwrap_or_default();
    let finished = task.status.state == TaskState::Completed;
    let mut reply = if (finished || task.status.message.is_none()) && !artifact_parts.is_empty() {
        reply_from_parts(artifact_parts.into_iter(), context_id, task_id, state)
    } else if let Some(message) = task.status.message {
        reply_from_parts(message.parts.iter(), context_id, task_id, state)
    } else {
        CardReply {
            context_id,
            task_id,
            state,
            ..CardReply::default()
        }
    };
    reply.usage = usage;
    reply
}

fn reply_from_parts<'a>(
    parts: impl Iterator<Item = &'a Part>,
    context_id: Option<String>,
    task_id: Option<String>,
    state: Option<TaskState>,
) -> CardReply {
    let mut lines = Vec::new();
    for part in parts {
        if let PartContent::Text(text) = &part.content {
            lines.push(text.as_str());
        }
    }
    CardReply {
        text: lines.join("\n"),
        context_id,
        task_id,
        state,
        usage: Usage::default(),
    }
}

fn state_name(state: &TaskState) -> &'static str {
    match state {
        TaskState::Unspecified => "TASK_STATE_UNSPECIFIED",
        TaskState::Submitted => "TASK_STATE_SUBMITTED",
        TaskState::Working => "TASK_STATE_WORKING",
        TaskState::Completed => "TASK_STATE_COMPLETED",
        TaskState::Failed => "TASK_STATE_FAILED",
        TaskState::Canceled => "TASK_STATE_CANCELED",
        TaskState::InputRequired => "TASK_STATE_INPUT_REQUIRED",
        TaskState::Rejected => "TASK_STATE_REJECTED",
        TaskState::AuthRequired => "TASK_STATE_AUTH_REQUIRED",
    }
}

#[cfg(test)]
mod tests {
    use core::infer::Cancel;
    use rig_core::completion::Usage;
    use serde_json::json;

    use super::*;
    use crate::graph::{Agent, Node, NodeStatus, Role};

    fn sample_task() -> NodeTask {
        NodeTask {
            graph_id: "SECRET_GRAPH_ID_0123456789ABCDEF".to_string(),
            node: Node {
                id: "n1".to_string(),
                title: String::new(),
                agent: "w".to_string(),
                payload: String::new(),
                needs: Vec::new(),
                context: Vec::new(),
                status: NodeStatus::Running,
                result: None,
                note: None,
                attempt: 2,
                attempt_session: "random-context-123".to_string(),
                usage: Usage::default(),
            },
            agent: Agent {
                id: "w".to_string(),
                role: Role::Worker,
                card_url: String::new(),
            },
            attempt: 2,
            input: "做任务".to_string(),
            cancel: Cancel::new(),
            endpoint: json!({
                "transport": "unix",
                "socket": "/tmp/node.sock",
                "token": "token-1",
                "tools": ["submit", "fail", "cancel"],
                "command": ["khala", "node-mcp", "--socket", "/tmp/node.sock"],
            }),
            token: "token-1".to_string(),
        }
    }

    #[test]
    fn a2a_请求不带图_id_且_context_id_为随机会话_id() {
        let task = sample_task();
        assert_eq!(attempt_context_id(&task), "random-context-123");
        let metadata = khala_metadata(&task);
        let text = serde_json::to_string(&metadata).unwrap();
        assert!(
            !text.contains("SECRET_GRAPH_ID"),
            "metadata 不得含图 id：{text}"
        );
        assert_eq!(metadata["khala.node_id"], "n1");
        assert_eq!(metadata["khala.attempt"], 2);
        let lineage = khala_lineage_metadata(&task);
        let lineage_text = serde_json::to_string(&lineage).unwrap();
        assert!(!lineage_text.contains("SECRET_GRAPH_ID"));
        assert!(!lineage_text.contains("graph_id"));
    }

    #[test]
    fn iris_mcp_命令与_infer_白名单一致() {
        let task = sample_task();
        let metadata = khala_metadata(&task);
        let servers = metadata["iris.mcp"].as_array().expect("iris.mcp 数组");
        let server = &servers[0];
        assert_eq!(server["command"], "khala");
        assert_eq!(
            server["args"],
            json!(["node-mcp", "--socket", "/tmp/node.sock"])
        );
        // infer 默认 task_mcp_commands 白名单。
        let command = server["command"].as_str().unwrap();
        assert!(matches!(command, "khala" | "/usr/bin/khala"));
    }

    #[test]
    fn 缺少持久化会话_id_时_回退为随机值() {
        let mut task = sample_task();
        task.node.attempt_session.clear();
        let context_id = attempt_context_id(&task);
        assert_eq!(context_id.len(), 32);
        assert!(context_id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(context_id, task.graph_id);
    }

    fn usage() -> Usage {
        Usage::new()
            .input_tokens(7)
            .output_tokens(3)
            .total_tokens(10)
    }

    fn usage_metadata(usage: &Usage) -> HashMap<String, Value> {
        HashMap::from([(
            METADATA_USAGE.to_string(),
            serde_json::to_value(usage).expect("用量能序列化"),
        )])
    }

    fn status_update(state: TaskState, metadata: Option<HashMap<String, Value>>) -> StreamResponse {
        StreamResponse::StatusUpdate(::a2a::TaskStatusUpdateEvent {
            task_id: "t1".to_string(),
            context_id: "c1".to_string(),
            status: ::a2a::TaskStatus {
                state,
                message: None,
                timestamp: None,
            },
            metadata,
        })
    }

    #[test]
    fn 流式终态_status_update_的用量被解析进结果() {
        let usage = usage();
        let mut assembly = Assembly::default();
        assembly.apply(status_update(
            TaskState::Completed,
            Some(usage_metadata(&usage)),
        ));
        let reply = assembly.finish();
        assert_eq!(reply.usage, usage);
        match reply.into_outcome() {
            DispatchOutcome::Done { usage: used, .. } => assert_eq!(used, usage),
            other => panic!("应为 Done：{other:?}"),
        }
    }

    #[test]
    fn 流式答案_artifact_的用量也被解析进结果() {
        let usage = usage();
        let mut assembly = Assembly::default();
        assembly.apply(StreamResponse::ArtifactUpdate(
            ::a2a::TaskArtifactUpdateEvent {
                task_id: "t1".to_string(),
                context_id: "c1".to_string(),
                artifact: Artifact {
                    artifact_id: "response".to_string(),
                    name: None,
                    description: None,
                    parts: vec![Part::text("答案")],
                    metadata: Some(usage_metadata(&usage)),
                    extensions: None,
                },
                append: Some(false),
                last_chunk: Some(true),
                metadata: None,
            },
        ));
        assembly.apply(status_update(TaskState::Completed, None));
        let reply = assembly.finish();
        assert_eq!(reply.text, "答案");
        assert_eq!(reply.usage, usage);
    }

    #[test]
    fn 非流式任务优先从_metadata_读用量() {
        let from_task = usage();
        let from_artifact = Usage::new().input_tokens(99).total_tokens(99);
        let task = Task {
            id: "t1".to_string(),
            context_id: "c1".to_string(),
            status: ::a2a::TaskStatus {
                state: TaskState::Completed,
                message: None,
                timestamp: None,
            },
            artifacts: Some(vec![Artifact {
                artifact_id: "response".to_string(),
                name: None,
                description: None,
                parts: vec![Part::text("答案")],
                metadata: Some(usage_metadata(&from_artifact)),
                extensions: None,
            }]),
            history: None,
            metadata: Some(usage_metadata(&from_task)),
        };
        let reply = reply_from_task(task);
        assert_eq!(reply.text, "答案");
        assert_eq!(reply.usage, from_task);
        match reply.into_outcome() {
            DispatchOutcome::Done { usage: used, .. } => assert_eq!(used, from_task),
            other => panic!("应为 Done：{other:?}"),
        }
    }

    #[test]
    fn 非流式任务没有任务_metadata_时读_artifact_用量() {
        let usage = usage();
        let task = Task {
            id: "t1".to_string(),
            context_id: "c1".to_string(),
            status: ::a2a::TaskStatus {
                state: TaskState::Completed,
                message: None,
                timestamp: None,
            },
            artifacts: Some(vec![Artifact {
                artifact_id: "response".to_string(),
                name: None,
                description: None,
                parts: vec![Part::text("答案")],
                metadata: Some(usage_metadata(&usage)),
                extensions: None,
            }]),
            history: None,
            metadata: None,
        };
        assert_eq!(reply_from_task(task).usage, usage);
    }

    #[test]
    fn 缺失或非法的_iris_usage_按未上报处理() {
        assert_eq!(usage_from(None), None);
        let bad = HashMap::from([(METADATA_USAGE.to_string(), json!({"input_tokens": "十"}))]);
        assert_eq!(usage_from(Some(&bad)), None);
        let mut assembly = Assembly::default();
        assembly.apply(status_update(TaskState::Completed, Some(bad)));
        assert_eq!(assembly.finish().usage, Usage::default());
    }
}
