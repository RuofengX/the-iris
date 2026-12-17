//! A2A 调用助手：一次调用的流式/轮询、取消守护与 artifact 合并。
//!
//! # 复用什么
//!
//! 协议类型（`Message`、`Part`、`Artifact`、`Task`、`TaskState`、`StreamResponse`）、
//! 接口协商、传输与鉴权全部来自官方 SDK：`a2a` 提供类型，`a2a-client-lf` 提供
//! `A2AClient`。这里只用官方方法（`send_streaming_message` / `send_message` /
//! `get_task` / `cancel_task`），不重造协议类型、传输或客户端。
//!
//! 本机入口走 Unix 域套接字：用 reqwest 的 `ClientBuilder::unix_socket` 建 HTTP
//! 客户端，再交给 `a2a-client-lf` 既有的 JSON-RPC/REST 传输工厂；URL 的 host 在
//! UDS 下被忽略，只用路径。
//!
//! # 补的是 SDK 不管的四件事
//!
//! - 流式与非流式归成一条路径：卡片支持流式就消费 SSE 事件；不支持就用
//!   `returnImmediately=true` 先拿 task_id 再轮询 `GetTask`。两条路径的收尾
//!   规则与结果相同。
//! - 事件累积：把 `Task` / `Message` / `StatusUpdate` / `ArtifactUpdate` 合并成
//!   一个答案，`append` 为真的 artifact 把文本续在上一个部件上。
//! - 取消：调用方置位 [`Cancel`] 后中断并向远端显式发 `CancelTask`；远端确认
//!   `Canceled` 才返回 [`CallError::Cancelled`]，否则返回
//!   [`CallError::CancelUnconfirmed`]（任务可能还在跑）。**只有直接调 [`call`]
//!   才有这个取消确认**，因为确认要等远端对 `CancelTask` 的回应。
//!   调用 future 被 drop（例如经 `Inference` 工具执行时收到取消，`Inference`
//!   用 `select!` 抢先 drop 工具 future，走不到显式取消）时，等不到确认：
//!   取消守护（`CancelGuard`）在后台补发 `CancelTask`（fire-and-forget，不等
//!   回应），`Inference` 只给这次调用补一条中断结果，远端任务可能还在跑。
//! - 何时收尾：终态，或者远端在等调用方输入/鉴权。
//!
//! 客户端不设深度、超时、步数预算，也不给取消 RPC 设等待上限。
//!
//! # 取舍规则
//!
//! 收尾时按这个顺序取答案：直接回复的 `Message`；完成状态或没有状态消息时的
//! artifact；状态消息；都没有就用工作过程里的进度文本。`reasoning` artifact 的
//! 文本单独放进 [`Reply::reasoning`]，不算答案正文（infer 把正文放在 `response`，
//! 思考放在 `reasoning`）。

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ::a2a::{
    A2AError, AgentCard, Artifact, CancelTaskRequest, GetTaskRequest, Message, Part, PartContent,
    SendMessageConfiguration, SendMessageRequest, SendMessageResponse, StreamResponse, TaskState,
};
use a2a_client::agent_card::AgentCardResolver;
use a2a_client::auth::AuthInterceptor;
use a2a_client::jsonrpc::JsonRpcTransportFactory;
use a2a_client::rest::RestTransportFactory;
use a2a_client::{A2AClient, A2AClientFactory, Transport};
use futures::StreamExt;
use serde_json::Value;
use thiserror::Error;

use crate::infer::Cancel;
use crate::protocol::ARTIFACT_REASONING;

/// 非流式卡片轮询 `GetTask` 的间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// 一次调用失败。
///
/// 远端错误直接用上游的 [`A2AError`]；这里只多出三个上游没有的状态：
/// 调用方取消（已确认与未确认），以及流在任务收尾前断开。
#[derive(Debug, Error)]
pub enum CallError {
    /// 调用方取消，且远端确认任务已到 `Canceled`。
    #[error("已取消，远端确认 A2A 任务已中断")]
    Cancelled,

    /// 显式取消没能得到远端确认：`CancelTask` 失败、还没拿到 task id，或远端
    /// 返回的状态不是 `Canceled`。任务可能还在跑。
    ///
    /// 只在直接调 [`call`] 且取消检查点自己等到回应时才会返回；经 `Inference`
    /// 取消时推理直接 drop 工具 future，走不到这里，只剩后台补发。
    #[error("取消没能确认，任务可能还在跑：{0}")]
    CancelUnconfirmed(String),

    /// 远端返回错误。
    #[error("A2A 请求失败: {}（code {}）", .0.message, .0.code)]
    Remote(#[source] A2AError),

    /// 流在任务收尾前中止（连接断开或被拒绝）。
    #[error("A2A 流在任务结束前中止（连接断开或被拒绝）")]
    Incomplete,
}

/// 一次调用的请求。
#[derive(Debug, Clone)]
pub struct Call {
    message: Message,
    streaming: bool,
    metadata: Option<HashMap<String, Value>>,
    cancel: Option<Cancel>,
}

impl Call {
    /// 一条要发给远端智能体的消息。默认非流式、不带 metadata、不可取消。
    pub fn new(message: Message) -> Self {
        Self {
            message,
            streaming: false,
            metadata: None,
            cancel: None,
        }
    }

    /// 卡片支持流式（`capabilities.streaming == Some(true)`）时置为 `true`，
    /// 否则走 `returnImmediately` 加 `GetTask` 轮询。
    pub fn streaming(mut self, streaming: bool) -> Self {
        self.streaming = streaming;
        self
    }

    /// 请求 metadata（例如父任务 id）。`None` 时不带这个字段。
    pub fn metadata(mut self, metadata: Option<HashMap<String, Value>>) -> Self {
        self.metadata = metadata;
        self
    }

    /// 取消句柄。不设置就一直跑到任务收尾。
    pub fn cancel(mut self, cancel: Cancel) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

/// 一次调用的结果。
///
/// 部件沿用官方的 [`Part`]，不另立类型；`reasoning` artifact 的文本已经分出去。
#[derive(Debug, Default)]
pub struct Reply {
    /// 答案的部件，按取舍规则选好。
    pub parts: Vec<Part>,
    /// `reasoning` artifact 的文本，按出现顺序换行拼接；不算答案正文。
    pub reasoning: String,
    /// 会话上下文 id，留到下次续聊用。
    pub context_id: Option<String>,
    /// 任务 id，留到下次续接未终态任务用。
    pub task_id: Option<String>,
    /// 任务状态；直接回复的 `Message` 没有状态。
    pub state: Option<TaskState>,
}

impl Reply {
    /// 答案正文：只取文本部件，多条之间换行。
    pub fn text(&self) -> String {
        parts_text(&self.parts)
    }
}

/// 消息里的全部文本片段，多条之间换行。
pub fn parts_text(parts: &[Part]) -> String {
    parts
        .iter()
        .filter_map(Part::as_text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 任务状态名，用上游的 `Serialize` 得到 `TASK_STATE_*`。
pub fn state_name(state: &TaskState) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "TASK_STATE_UNSPECIFIED".to_string())
}

/// 按卡片建立官方 A2A 客户端；`bearer` 非空时带 `Authorization: Bearer`。
///
/// 接口协商与传输选择都由 `a2a-client-lf` 的工厂完成，这里只把鉴权拦截器接上。
pub async fn client_from_card(
    card: &AgentCard,
    bearer: Option<&str>,
) -> Result<A2AClient<Box<dyn Transport>>, A2AError> {
    let mut factory = A2AClientFactory::builder();
    if let Some(token) = bearer {
        factory = factory.with_interceptor(Arc::new(AuthInterceptor::bearer(token.to_string())));
    }
    factory.build().create_from_card(card).await
}

/// 构造走 Unix 域套接字的 reqwest 客户端。
///
/// 请求 URL 的 host 与端口被忽略，只按路径在套接字上发 HTTP。
pub fn unix_socket_client(socket: impl AsRef<Path>) -> Result<reqwest::Client, A2AError> {
    reqwest::Client::builder()
        .unix_socket(socket.as_ref())
        .build()
        .map_err(|error| A2AError::internal(format!("构造 UDS HTTP 客户端失败：{error}")))
}

/// 走 Unix 域套接字取 AgentCard。`base` 可以是 `http://localhost` 或带智能体路径的
/// `http://localhost/agents/<id>`，host 被忽略。
pub async fn resolve_card_over_socket(
    base: &str,
    socket: impl AsRef<Path>,
) -> Result<AgentCard, A2AError> {
    let client = unix_socket_client(socket)?;
    AgentCardResolver::new(Some(client)).resolve(base).await
}

/// 按卡片建立走 Unix 域套接字的官方 A2A 客户端；UDS 上免鉴权，不带 bearer。
///
/// JSON-RPC 与 REST 传输工厂都换成走这个套接字的 reqwest 客户端；接口协商仍由
/// `a2a-client-lf` 的工厂完成。
pub async fn client_from_card_over_socket(
    card: &AgentCard,
    socket: impl AsRef<Path>,
) -> Result<A2AClient<Box<dyn Transport>>, A2AError> {
    let client = unix_socket_client(socket)?;
    let factory = A2AClientFactory::builder()
        .register(Arc::new(JsonRpcTransportFactory::new(Some(client.clone()))))
        .register(Arc::new(RestTransportFactory::new(Some(client))));
    factory.build().create_from_card(card).await
}

/// 发起一次调用，直到任务收尾、被取消或出错。
///
/// `on_event` 每条事件回调一次，拿到的是官方的 [`StreamResponse`] 只读引用，
/// 不加包装；非流式路径把每次轮询到的任务也包成 `StreamResponse::Task` 交出来。
pub async fn call<F>(
    client: &Arc<A2AClient<Box<dyn Transport>>>,
    request: Call,
    mut on_event: F,
) -> Result<Reply, CallError>
where
    F: FnMut(&StreamResponse),
{
    let mut guard = CancelGuard::new(Arc::clone(client));
    let result = if request.streaming {
        streaming(client, request, &mut guard, &mut on_event).await
    } else {
        blocking(client, request, &mut guard, &mut on_event).await
    };
    // 正常收尾不再向远端发 CancelTask；出错或被取消时取消守护已经发过。
    if result.is_ok() {
        guard.disarm();
    }
    result
}

/// 流式路径：消费事件，拿到 task_id 后登记取消守护；终态或中断态收尾。
async fn streaming<F>(
    client: &Arc<A2AClient<Box<dyn Transport>>>,
    request: Call,
    guard: &mut CancelGuard,
    on_event: &mut F,
) -> Result<Reply, CallError>
where
    F: FnMut(&StreamResponse),
{
    let cancel = request.cancel;
    let send = SendMessageRequest {
        message: request.message,
        configuration: None,
        metadata: request.metadata,
        tenant: None,
    };
    let mut stream =
        match wait_or_cancel(client.send_streaming_message(&send), cancel.as_ref()).await {
            Some(result) => result.map_err(CallError::Remote)?,
            None => return Err(cancel_error(guard).await),
        };

    let mut assembly = Assembly::default();
    loop {
        let next = match cancel.as_ref() {
            Some(cancel) => match cancel.run_until_cancelled(stream.next()).await {
                Some(next) => next,
                None => return Err(cancel_error(guard).await),
            },
            None => stream.next().await,
        };
        let Some(event) = next else {
            if !assembly.settled() {
                return Err(CallError::Incomplete);
            }
            break;
        };
        let event = event.map_err(CallError::Remote)?;
        let task_id = event_task_id(&event);
        on_event(&event);
        assembly.apply(&event);
        if let Some(task_id) = task_id.or_else(|| assembly.task_id.clone()) {
            guard.arm(task_id);
        }
        if assembly.settled() {
            break;
        }
    }
    Ok(assembly.current())
}

/// 非流式路径：`returnImmediately=true` 先拿 task_id，再轮询 `GetTask`。
///
/// 轮询到的任务与流式事件走同一套累积与收尾规则；服务端忽略 `returnImmediately`
/// 直接返回终态时，第一次就收尾。
async fn blocking<F>(
    client: &Arc<A2AClient<Box<dyn Transport>>>,
    request: Call,
    guard: &mut CancelGuard,
    on_event: &mut F,
) -> Result<Reply, CallError>
where
    F: FnMut(&StreamResponse),
{
    let cancel = request.cancel;
    let send = SendMessageRequest {
        message: request.message,
        configuration: Some(SendMessageConfiguration {
            accepted_output_modes: None,
            task_push_notification_config: None,
            history_length: None,
            return_immediately: Some(true),
        }),
        metadata: request.metadata,
        tenant: None,
    };
    let response = match wait_or_cancel(client.send_message(&send), cancel.as_ref()).await {
        Some(result) => result.map_err(CallError::Remote)?,
        None => return Err(cancel_error(guard).await),
    };

    let mut event = match response {
        SendMessageResponse::Message(message) => StreamResponse::Message(message),
        SendMessageResponse::Task(task) => StreamResponse::Task(task),
    };
    let mut assembly = Assembly::default();
    loop {
        let task_id = event_task_id(&event);
        on_event(&event);
        assembly.apply(&event);
        if let Some(task_id) = task_id.or_else(|| assembly.task_id.clone()) {
            guard.arm(task_id);
        }
        if assembly.settled() {
            return Ok(assembly.current());
        }
        if sleep_or_cancel(POLL_INTERVAL, cancel.as_ref()).await {
            return Err(cancel_error(guard).await);
        }
        let id = assembly.task_id.clone().ok_or(CallError::Incomplete)?;
        let get = GetTaskRequest {
            id,
            history_length: None,
            tenant: None,
        };
        event = match wait_or_cancel(client.get_task(&get), cancel.as_ref()).await {
            Some(result) => StreamResponse::Task(result.map_err(CallError::Remote)?),
            None => return Err(cancel_error(guard).await),
        };
    }
}

/// 等一个请求；被取消时返回 `None`。
async fn wait_or_cancel<F: Future>(future: F, cancel: Option<&Cancel>) -> Option<F::Output> {
    match cancel {
        Some(cancel) => cancel.run_until_cancelled(future).await,
        None => Some(future.await),
    }
}

/// 睡一会；被取消时返回 `true`。
async fn sleep_or_cancel(duration: Duration, cancel: Option<&Cancel>) -> bool {
    match cancel {
        Some(cancel) => cancel
            .run_until_cancelled(tokio::time::sleep(duration))
            .await
            .is_none(),
        None => {
            tokio::time::sleep(duration).await;
            false
        }
    }
}

/// 取消守护：调用 future 被 drop（例如 `Inference` 的 `select!` 取消）时尽力发
/// `CancelTask`，不等回应（fire-and-forget）。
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
        let client = Arc::clone(&self.client);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(send_cancel(client, task_id));
            return;
        }
        // 不在 tokio runtime 里（例如在普通线程上 drop）：仍尽量补发，起一个
        // 一次性线程跑 current-thread runtime；起不来只往 stderr 写一行，不 panic。
        let spawned = std::thread::Builder::new()
            .name("iris-a2a-cancel".to_string())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(send_cancel(client, task_id)),
                    Err(error) => {
                        eprintln!("补发 A2A CancelTask 失败（建不了 runtime）：{error}")
                    }
                }
            });
        if let Err(error) = spawned {
            eprintln!("补发 A2A CancelTask 失败（起不了线程）：{error}");
        }
    }
}

/// 向远端补发一次 `CancelTask`，不看回应。
async fn send_cancel(client: Arc<A2AClient<Box<dyn Transport>>>, task_id: String) {
    let request = CancelTaskRequest {
        id: task_id,
        metadata: None,
        tenant: None,
    };
    let _ = client.cancel_task(&request).await;
}

/// 显式取消：向远端发 `CancelTask`，按结果给出错误。
async fn cancel_error(guard: &mut CancelGuard) -> CallError {
    match cancel_remote(guard).await {
        Ok(()) => CallError::Cancelled,
        Err(reason) => CallError::CancelUnconfirmed(reason),
    }
}

/// 显式向远端发 `CancelTask`（幂等）；Drop guard 不再重复发。
///
/// 只有远端确认任务到了 `Canceled` 才算取消成功；还没拿到 task id 时无从确认，
/// 同样算未确认。
async fn cancel_remote(guard: &mut CancelGuard) -> Result<(), String> {
    guard.disarm();
    let Some(task_id) = guard.task_id.take() else {
        return Err("还没拿到任务 id，无法确认远端任务是否已停".to_string());
    };
    let request = CancelTaskRequest {
        id: task_id,
        metadata: None,
        tenant: None,
    };
    match guard.client.cancel_task(&request).await {
        Ok(task) if task.status.state == TaskState::Canceled => Ok(()),
        Ok(task) => Err(format!("远端返回状态 {:?}，不是已取消", task.status.state)),
        Err(error) => Err(format!(
            "CancelTask 请求失败：{}（code {}）",
            error.message, error.code
        )),
    }
}

/// 从流式事件里取 task_id（直接回复的 `Message` 可能没有）。
fn event_task_id(event: &StreamResponse) -> Option<String> {
    match event {
        StreamResponse::Task(task) => Some(task.id.clone()),
        StreamResponse::StatusUpdate(update) => Some(update.task_id.clone()),
        StreamResponse::ArtifactUpdate(update) => Some(update.task_id.clone()),
        StreamResponse::Message(message) => message.task_id.clone(),
    }
}

/// 是否已经到了可以给调用方回话的状态：终态，或需要调用方输入/鉴权。
fn task_settled(state: &TaskState) -> bool {
    state.is_terminal() || matches!(state, TaskState::InputRequired | TaskState::AuthRequired)
}

/// 把流式事件与轮询到的任务累积成回答。
///
/// 一次调用的最终回答（[`call`]）与 streaming 界面都能用它：同一个事件顺序
/// 得出同一个 [`Reply`]，artifact 合并、答案取舍与思考分离只有这一套规则。
#[derive(Default)]
pub struct Assembly {
    task_id: Option<String>,
    context_id: Option<String>,
    state: Option<TaskState>,
    /// 工作状态消息里的进度文本。
    progress: String,
    /// 非工作状态的消息：失败原因、要补充的输入等。
    status_message: Option<Message>,
    artifacts: Vec<Artifact>,
    message: Option<Message>,
}

impl Assembly {
    /// 吃进一个事件（流式的一条，或非流式轮询到的一个任务）。
    pub fn apply(&mut self, event: &StreamResponse) {
        match event {
            StreamResponse::Task(task) => {
                self.task_id = Some(task.id.clone());
                self.context_id = Some(task.context_id.clone());
                self.artifacts = task.artifacts.clone().unwrap_or_default();
                self.note(&task.status.state, task.status.message.clone());
                self.state = Some(task.status.state.clone());
            }
            StreamResponse::Message(message) => {
                if let Some(task_id) = message.task_id.clone() {
                    self.task_id = Some(task_id);
                }
                if let Some(context_id) = message.context_id.clone() {
                    self.context_id = Some(context_id);
                }
                self.message = Some(message.clone());
            }
            StreamResponse::StatusUpdate(update) => {
                self.task_id = Some(update.task_id.clone());
                self.context_id = Some(update.context_id.clone());
                self.note(&update.status.state, update.status.message.clone());
                self.state = Some(update.status.state.clone());
            }
            StreamResponse::ArtifactUpdate(update) => {
                self.task_id = Some(update.task_id.clone());
                self.context_id = Some(update.context_id.clone());
                merge_artifact(
                    &mut self.artifacts,
                    update.artifact.clone(),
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

    /// 是否已经能给出最终回答：直接回了 `Message`，或状态已经收尾。
    pub fn settled(&self) -> bool {
        self.message.is_some() || self.state.as_ref().is_some_and(task_settled)
    }

    /// 当前累积出的回答。
    pub fn current(&self) -> Reply {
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
            return reply;
        }
        let has_parts = self
            .artifacts
            .iter()
            .any(|artifact| !artifact.parts.is_empty());
        let finished = self.state == Some(TaskState::Completed);
        if (finished || self.status_message.is_none()) && has_parts {
            return reply_from_artifacts(
                &self.artifacts,
                self.context_id.clone(),
                self.task_id.clone(),
                self.state.clone(),
            );
        }
        if let Some(message) = &self.status_message {
            return reply_from_parts(
                message.parts.iter(),
                self.context_id.clone(),
                self.task_id.clone(),
                self.state.clone(),
            );
        }
        if self.progress.is_empty() {
            return Reply {
                context_id: self.context_id.clone(),
                task_id: self.task_id.clone(),
                state: self.state.clone(),
                ..Reply::default()
            };
        }
        Reply {
            parts: vec![Part::text(self.progress.clone())],
            context_id: self.context_id.clone(),
            task_id: self.task_id.clone(),
            state: self.state.clone(),
            ..Reply::default()
        }
    }
}

/// 按 `append` 合并同 id 的 artifact：文本续在上一个部件上，其它部件追加。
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

/// 从 artifact 组出回答。
///
/// `reasoning` artifact 的文本进思考字段，不算答案正文；其余部件（含 `response`
/// artifact 的正文、所有文件与结构化数据）照旧。
fn reply_from_artifacts(
    artifacts: &[Artifact],
    context_id: Option<String>,
    task_id: Option<String>,
    state: Option<TaskState>,
) -> Reply {
    let (reasoning, answer) = split_reasoning(artifacts);
    let mut reply = reply_from_parts(answer.into_iter(), context_id, task_id, state);
    reply.reasoning = reasoning.join("\n");
    reply
}

/// 把 artifact 的部件分成思考文本与其余两部分，各自保持顺序。
fn split_reasoning(artifacts: &[Artifact]) -> (Vec<&str>, Vec<&Part>) {
    let mut reasoning = Vec::new();
    let mut answer = Vec::new();
    for artifact in artifacts {
        let is_reasoning = artifact.artifact_id == ARTIFACT_REASONING;
        for part in &artifact.parts {
            match (&part.content, is_reasoning) {
                (PartContent::Text(text), true) => reasoning.push(text.as_str()),
                _ => answer.push(part),
            }
        }
    }
    (reasoning, answer)
}

fn reply_from_parts<'a>(
    parts: impl Iterator<Item = &'a Part>,
    context_id: Option<String>,
    task_id: Option<String>,
    state: Option<TaskState>,
) -> Reply {
    Reply {
        parts: parts.cloned().collect(),
        context_id,
        task_id,
        state,
        ..Reply::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::a2a::{Artifact, Part, TaskState};

    fn artifact(id: &str, parts: Vec<Part>) -> Artifact {
        Artifact {
            artifact_id: id.to_string(),
            name: None,
            description: None,
            parts,
            metadata: None,
            extensions: None,
        }
    }

    #[test]
    fn append_把文本续在上一个部件上() {
        let mut artifacts = Vec::new();
        merge_artifact(
            &mut artifacts,
            artifact("response", vec![Part::text("先")]),
            false,
        );
        merge_artifact(
            &mut artifacts,
            artifact("response", vec![Part::text("后")]),
            true,
        );
        assert_eq!(artifacts.len(), 1);
        assert_eq!(
            artifacts[0].parts[0].content,
            PartContent::Text("先后".to_string())
        );
    }

    #[test]
    fn reasoning_artifact_不算答案正文() {
        use crate::protocol::ARTIFACT_RESPONSE;

        let artifacts = vec![
            artifact(ARTIFACT_REASONING, vec![Part::text("想一下")]),
            artifact(ARTIFACT_RESPONSE, vec![Part::text("答案")]),
        ];
        let reply = reply_from_artifacts(
            &artifacts,
            Some("ctx".into()),
            Some("task".into()),
            Some(TaskState::Completed),
        );
        assert_eq!(reply.text(), "答案");
        assert_eq!(reply.reasoning, "想一下");
        assert_eq!(reply.context_id.as_deref(), Some("ctx"));
        assert_eq!(reply.task_id.as_deref(), Some("task"));
    }

    /// 没有 tokio runtime 时 drop 取消守护不 panic（仍会起线程尝试补发）。
    #[tokio::test]
    async fn 没有_runtime_时取消守护不_panic() {
        let card = AgentCard {
            name: "dead".into(),
            description: String::new(),
            version: "1".into(),
            supported_interfaces: vec![::a2a::AgentInterface::new(
                "http://127.0.0.1:1/jsonrpc",
                ::a2a::TRANSPORT_PROTOCOL_JSONRPC,
            )],
            capabilities: ::a2a::AgentCapabilities::default(),
            default_input_modes: vec!["text/plain".into()],
            default_output_modes: vec!["text/plain".into()],
            skills: Vec::new(),
            provider: None,
            documentation_url: None,
            icon_url: None,
            security_schemes: None,
            security_requirements: None,
            signatures: None,
        };
        let client: Arc<A2AClient<Box<dyn Transport>>> =
            Arc::new(client_from_card(&card, None).await.unwrap());

        let joined = std::thread::spawn(move || {
            let mut guard = CancelGuard::new(client);
            guard.arm("task-1".to_string());
            drop(guard);
        })
        .join();
        assert!(joined.is_ok(), "没有 tokio runtime 时 drop 也不应 panic");
    }
}
