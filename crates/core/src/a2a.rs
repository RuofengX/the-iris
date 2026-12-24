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
#[cfg(unix)]
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ::a2a::{
    A2AError, AgentCard, Artifact, CancelTaskRequest, GetTaskRequest, Message, Part, PartContent,
    SendMessageConfiguration, SendMessageRequest, SendMessageResponse, StreamResponse,
    TaskArtifactUpdateEvent, TaskState, TaskStatus,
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

/// 按 HTTP 地址取 AgentCard；`bearer` 非空时带 `Authorization: Bearer`。
///
/// `base` 可以是不带路径根的卡片（`http://127.0.0.1:4720`）或带智能体路径的
/// 卡片（`http://127.0.0.1:4720/agents/<id>`）。请求不跟随重定向，避免把鉴权头
/// 带到别的主机；`/healthz` 以外的入口在 infer 对外 HTTP 上都要这个头。
pub async fn resolve_card(base: &str, bearer: Option<&str>) -> Result<AgentCard, A2AError> {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(token) = bearer {
        let value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|error| A2AError::internal(format!("Bearer token 不能用作请求头：{error}")))?;
        headers.insert(reqwest::header::AUTHORIZATION, value);
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()
        .map_err(|error| A2AError::internal(format!("构造 HTTP 客户端失败：{error}")))?;
    AgentCardResolver::new(Some(client)).resolve(base).await
}

/// 构造走 Unix 域套接字的 reqwest 客户端。
///
/// 请求 URL 的 host 与端口被忽略，只按路径在套接字上发 HTTP。和 MCP 的 HTTP
/// 客户端一样**不跟随重定向**：直接拿 3xx 响应，不把请求（连同鉴权头）转到别的
/// 路径或主机去重试。
#[cfg(unix)]
pub fn unix_socket_client(socket: impl AsRef<Path>) -> Result<reqwest::Client, A2AError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .unix_socket(socket.as_ref())
        .build()
        .map_err(|error| A2AError::internal(format!("构造 UDS HTTP 客户端失败：{error}")))
}

/// 走 Unix 域套接字取 AgentCard。`base` 可以是 `http://localhost` 或带智能体路径的
/// `http://localhost/agents/<id>`，host 被忽略。
#[cfg(unix)]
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
#[cfg(unix)]
pub async fn client_from_card_over_socket(
    card: &AgentCard,
    socket: impl AsRef<Path>,
) -> Result<A2AClient<Box<dyn Transport>>, A2AError> {
    let client = unix_socket_client(socket)?;
    client_from_card_with_client(card, client, None).await
}

/// 用调用方配置好的 reqwest 客户端（例如宿主钉了证书指纹、禁了重定向的）建
/// 官方 A2A 客户端；`bearer` 非空时带 `Authorization: Bearer`。
///
/// JSON-RPC 与 REST 传输工厂都换成这个客户端；接口协商仍由 `a2a-client-lf`
/// 的工厂完成。
pub async fn client_from_card_with_client(
    card: &AgentCard,
    client: reqwest::Client,
    bearer: Option<&str>,
) -> Result<A2AClient<Box<dyn Transport>>, A2AError> {
    let mut factory = A2AClientFactory::builder()
        .register(Arc::new(JsonRpcTransportFactory::new(Some(client.clone()))))
        .register(Arc::new(RestTransportFactory::new(Some(client.clone()))));
    if let Some(token) = bearer {
        factory = factory.with_interceptor(Arc::new(AuthInterceptor::bearer(token.to_string())));
    }
    factory.build().create_from_card(card).await
}

/// 用调用方配置好的 reqwest 客户端取卡片（`{base}/.well-known/agent-card.json`）。
pub async fn resolve_card_with_client(
    base: &str,
    client: reqwest::Client,
) -> Result<AgentCard, A2AError> {
    AgentCardResolver::new(Some(client)).resolve(base).await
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

/// 流式界面更新：把 A2A 事件折成界面可显示的增量。
///
/// 规则（irish 与 iris-app 共用一份）：
/// - 流式路径不重算整段：服务端分片本身就是增量，直接发新增部分；
/// - 非流式路径与收尾时用 [`Assembly`] 给出整段，再与已发内容对比，延伸只发
///   差额，否则整段替换；
/// - 思考走 `reasoning` artifact，与回答分开。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    /// 回答文本的新增片段（追加）。
    Text(String),
    /// 用整段文本替掉当前显示的内容。
    Replace(String),
    /// 思考文本的新增片段（追加）。
    Reasoning(String),
    /// 用整段文字替掉当前思考内容。
    ReplaceReasoning(String),
    /// 服务端正在干活的状态说明。
    Progress(String),
}

/// 事件折叠器：吃进 [`StreamResponse`]，产出 [`Update`]。
pub struct Emitter<'a, F> {
    on: &'a mut F,
    /// 卡片支持流式：内容来自增量事件。
    streaming: bool,
    assembly: Assembly,
    /// 已经发出去的回答文本。
    emitted: String,
    /// 已经发出去的思考文本。
    emitted_reasoning: String,
}

impl<'a, F> Emitter<'a, F>
where
    F: FnMut(Update),
{
    /// `streaming` 为真时按流式分片发增量；`on` 收起每次更新。
    pub fn new(streaming: bool, on: &'a mut F) -> Self {
        Self {
            on,
            streaming,
            assembly: Assembly::default(),
            emitted: String::new(),
            emitted_reasoning: String::new(),
        }
    }

    /// 吃进一个流事件，把能显示的增量发出去。
    pub fn apply(&mut self, event: &StreamResponse) {
        match event {
            StreamResponse::Task(task) => {
                self.progress(&task.status);
                // 流式路径的内容来自增量事件：任务快照只是服务端当前状态，可能
                // 带上一轮的旧 artifact；非流式路径轮询到的任务才是内容来源。
                if self.streaming {
                    return;
                }
            }
            StreamResponse::StatusUpdate(update) => {
                self.progress(&update.status);
                if self.streaming {
                    return;
                }
            }
            StreamResponse::ArtifactUpdate(update) if self.streaming => {
                self.chunk(update);
                return;
            }
            _ => {}
        }
        self.assembly.apply(event);
        self.emit();
    }

    /// 收尾对齐：最终结果比流里发出去的多一截时补发差额。
    pub fn finish(&mut self, reply: &Reply) {
        self.set_text(reply.text());
        self.set_reasoning(reply.reasoning.clone());
    }

    /// 工作态的消息当进度；其它状态的消息进最终文本。
    fn progress(&mut self, status: &TaskStatus) {
        if !matches!(status.state, TaskState::Working | TaskState::Submitted) {
            return;
        }
        let Some(message) = &status.message else {
            return;
        };
        let text = parts_text(&message.parts);
        if !text.trim().is_empty() {
            (self.on)(Update::Progress(text));
        }
    }

    /// 流式路径的一片 artifact：思考进思考通道，其余进回答。
    fn chunk(&mut self, update: &TaskArtifactUpdateEvent) {
        let text = parts_text(&update.artifact.parts);
        if text.is_empty() {
            return;
        }
        let append = update.append.unwrap_or(false);
        if update.artifact.artifact_id == ARTIFACT_REASONING {
            if append {
                self.add_reasoning(&text);
            } else {
                self.set_reasoning(text);
            }
        } else if append {
            self.add_text(&text);
        } else {
            self.set_text(text);
        }
    }

    fn emit(&mut self) {
        let reply = self.assembly.current();
        self.set_text(reply.text());
        self.set_reasoning(reply.reasoning);
    }

    fn add_text(&mut self, delta: &str) {
        (self.on)(Update::Text(delta.to_string()));
        self.emitted.push_str(delta);
    }

    fn set_text(&mut self, text: String) {
        if text == self.emitted {
            return;
        }
        match text.strip_prefix(self.emitted.as_str()) {
            Some(suffix) => {
                let suffix = suffix.to_string();
                if !suffix.is_empty() {
                    (self.on)(Update::Text(suffix));
                }
            }
            None => (self.on)(Update::Replace(text.clone())),
        }
        self.emitted = text;
    }

    fn add_reasoning(&mut self, delta: &str) {
        (self.on)(Update::Reasoning(delta.to_string()));
        self.emitted_reasoning.push_str(delta);
    }

    fn set_reasoning(&mut self, text: String) {
        if text == self.emitted_reasoning {
            return;
        }
        match text.strip_prefix(self.emitted_reasoning.as_str()) {
            Some(suffix) => {
                let suffix = suffix.to_string();
                if !suffix.is_empty() {
                    (self.on)(Update::Reasoning(suffix));
                }
            }
            None => (self.on)(Update::ReplaceReasoning(text.clone())),
        }
        self.emitted_reasoning = text;
    }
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use ::a2a::{
        AgentCapabilities, AgentInterface, Role, TRANSPORT_PROTOCOL_JSONRPC, Task,
        TaskArtifactUpdateEvent, TaskStatus, TaskStatusUpdateEvent,
    };
    use a2a_server::agent_card::agent_card_router;
    use a2a_server::jsonrpc::jsonrpc_router;
    use a2a_server::{
        AgentExecutor, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore, StaticAgentCard,
    };
    use futures::stream::BoxStream;
    use serde_json::json;
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    use super::*;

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

    fn task_event(
        task_id: &str,
        context_id: &str,
        state: TaskState,
        message: Option<&str>,
        artifacts: Option<Vec<Artifact>>,
    ) -> StreamResponse {
        StreamResponse::Task(Task {
            id: task_id.to_string(),
            context_id: context_id.to_string(),
            status: TaskStatus {
                state,
                message: message.map(|text| Message::new(Role::Agent, vec![Part::text(text)])),
                timestamp: None,
            },
            artifacts,
            history: None,
            metadata: None,
        })
    }

    fn status_event(
        task_id: &str,
        context_id: &str,
        state: TaskState,
        text: Option<&str>,
    ) -> StreamResponse {
        StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
            task_id: task_id.to_string(),
            context_id: context_id.to_string(),
            status: TaskStatus {
                state,
                message: text.map(|text| Message::new(Role::Agent, vec![Part::text(text)])),
                timestamp: None,
            },
            metadata: None,
        })
    }

    fn artifact_event(
        task_id: &str,
        context_id: &str,
        artifact_id: &str,
        parts: Vec<Part>,
        append: bool,
    ) -> StreamResponse {
        StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
            task_id: task_id.to_string(),
            context_id: context_id.to_string(),
            artifact: artifact(artifact_id, parts),
            append: Some(append),
            last_chunk: Some(true),
            metadata: None,
        })
    }

    fn message_event(
        text: &str,
        task_id: Option<&str>,
        context_id: Option<&str>,
    ) -> StreamResponse {
        let mut message = Message::new(Role::Agent, vec![Part::text(text)]);
        message.task_id = task_id.map(str::to_string);
        message.context_id = context_id.map(str::to_string);
        StreamResponse::Message(message)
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
    fn append_为假替换同_id_的_artifact() {
        let mut artifacts = Vec::new();
        merge_artifact(
            &mut artifacts,
            artifact(
                "response",
                vec![Part::text("旧"), Part::data(json!({"v": 1}))],
            ),
            false,
        );
        merge_artifact(
            &mut artifacts,
            artifact("response", vec![Part::text("新")]),
            false,
        );
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].parts.len(), 1, "append=false 整份替换");
        assert_eq!(
            artifacts[0].parts[0].content,
            PartContent::Text("新".to_string())
        );
        // 不同 id 是新 artifact，追加在后面，顺序保持。
        merge_artifact(
            &mut artifacts,
            artifact("notes", vec![Part::text("附注")]),
            false,
        );
        assert_eq!(artifacts.len(), 2);
        assert_eq!(artifacts[1].artifact_id, "notes");
    }

    #[test]
    fn append_为真按部件合并文本并追加其它部件() {
        let mut artifacts = Vec::new();
        merge_artifact(
            &mut artifacts,
            artifact("response", vec![Part::text("a")]),
            false,
        );
        merge_artifact(
            &mut artifacts,
            artifact(
                "response",
                vec![Part::text("b"), Part::data(json!({"n": 1}))],
            ),
            true,
        );
        assert_eq!(artifacts[0].parts.len(), 2);
        assert_eq!(
            artifacts[0].parts[0].content,
            PartContent::Text("ab".to_string())
        );
        assert_eq!(
            artifacts[0].parts[1].content,
            PartContent::Data(json!({"n": 1}))
        );
        // 上一个部件不是文本时新文本另起部件，同批后面的文本再续到它上面。
        merge_artifact(
            &mut artifacts,
            artifact("response", vec![Part::text("c"), Part::text("d")]),
            true,
        );
        assert_eq!(artifacts[0].parts.len(), 3);
        assert_eq!(
            artifacts[0].parts[2].content,
            PartContent::Text("cd".to_string())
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

    #[test]
    fn 工作状态进度拼接并作为兜底答复() {
        let mut assembly = Assembly::default();
        assembly.apply(&status_event("t", "c", TaskState::Working, Some("先想")));
        assembly.apply(&status_event("t", "c", TaskState::Working, Some("再答")));
        assembly.apply(&task_event(
            "t",
            "c",
            TaskState::Submitted,
            Some("补充"),
            None,
        ));
        assert!(!assembly.settled());
        let reply = assembly.current();
        assert_eq!(reply.text(), "先想再答补充");
        assert_eq!(reply.state, Some(TaskState::Submitted));
        assert_eq!(reply.task_id.as_deref(), Some("t"));
        assert_eq!(reply.context_id.as_deref(), Some("c"));
    }

    #[test]
    fn 非工作状态消息优先于进度() {
        let mut assembly = Assembly::default();
        assembly.apply(&status_event(
            "t",
            "c",
            TaskState::Working,
            Some("干到一半"),
        ));
        assembly.apply(&status_event("t", "c", TaskState::Failed, Some("远端拒绝")));
        assert!(assembly.settled(), "失败是终态，可以收尾");
        let reply = assembly.current();
        assert_eq!(reply.text(), "远端拒绝");
        assert_eq!(reply.state, Some(TaskState::Failed));

        // 需要输入也收尾，但不算终态；状态消息同样优先于进度。
        let mut pending = Assembly::default();
        pending.apply(&status_event("t", "c", TaskState::Working, Some("进度")));
        pending.apply(&status_event(
            "t",
            "c",
            TaskState::InputRequired,
            Some("要补充"),
        ));
        assert!(pending.settled());
        assert_eq!(pending.current().text(), "要补充");
    }

    #[test]
    fn 完成时_artifact_优先于状态消息() {
        let mut assembly = Assembly::default();
        assembly.apply(&status_event("t", "c", TaskState::Working, Some("进度")));
        assembly.apply(&artifact_event(
            "t",
            "c",
            "response",
            vec![Part::text("答案")],
            false,
        ));
        assembly.apply(&status_event(
            "t",
            "c",
            TaskState::Completed,
            Some("完成说明"),
        ));
        assert!(assembly.settled());
        assert_eq!(assembly.current().text(), "答案");

        // 没收尾且状态消息在场时，状态消息优先于 artifact。
        let mut pending = Assembly::default();
        pending.apply(&artifact_event(
            "t",
            "c",
            "response",
            vec![Part::text("半成品")],
            false,
        ));
        pending.apply(&status_event(
            "t",
            "c",
            TaskState::InputRequired,
            Some("要补充"),
        ));
        assert_eq!(pending.current().text(), "要补充");

        // 没有状态消息时，即使没收尾也用 artifact。
        let mut working = Assembly::default();
        working.apply(&status_event("t", "c", TaskState::Working, Some("进度")));
        working.apply(&artifact_event(
            "t",
            "c",
            "response",
            vec![Part::text("已有")],
            false,
        ));
        assert_eq!(working.current().text(), "已有");
    }

    #[test]
    fn 直接回复的消息不做取舍() {
        let mut assembly = Assembly::default();
        assembly.apply(&message_event("直接回答", Some("t2"), Some("c2")));
        assert!(assembly.settled());
        let reply = assembly.current();
        assert_eq!(reply.text(), "直接回答");
        assert_eq!(reply.state, None, "直接回复不带任务状态");
        assert_eq!(reply.task_id.as_deref(), Some("t2"));
        assert_eq!(reply.context_id.as_deref(), Some("c2"));
    }

    #[test]
    fn 状态名用上游序列化结果() {
        for (state, expected) in [
            (TaskState::Unspecified, "TASK_STATE_UNSPECIFIED"),
            (TaskState::Submitted, "TASK_STATE_SUBMITTED"),
            (TaskState::Working, "TASK_STATE_WORKING"),
            (TaskState::Completed, "TASK_STATE_COMPLETED"),
            (TaskState::Failed, "TASK_STATE_FAILED"),
            (TaskState::Canceled, "TASK_STATE_CANCELED"),
            (TaskState::InputRequired, "TASK_STATE_INPUT_REQUIRED"),
            (TaskState::Rejected, "TASK_STATE_REJECTED"),
            (TaskState::AuthRequired, "TASK_STATE_AUTH_REQUIRED"),
        ] {
            assert_eq!(state_name(&state), expected);
        }
    }

    /// 测试服务端的状态：收到的请求文本与取消次数。
    struct StubState {
        cancel_calls: AtomicUsize,
        requests: Mutex<Vec<String>>,
    }

    #[derive(Clone)]
    struct StubExecutor {
        state: Arc<StubState>,
    }

    type EventSender = mpsc::UnboundedSender<Result<StreamResponse, A2AError>>;
    type EventStream = BoxStream<'static, Result<StreamResponse, A2AError>>;

    fn channel_stream() -> (EventSender, EventStream) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let stream = futures::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|item| (item, receiver))
        });
        (sender, Box::pin(stream))
    }

    impl AgentExecutor for StubExecutor {
        fn execute(&self, ctx: ExecutorContext) -> EventStream {
            let text = ctx
                .message
                .as_ref()
                .and_then(Message::text)
                .unwrap_or_default()
                .to_string();
            self.state.requests.lock().unwrap().push(text.clone());
            let task_id = ctx.task_id;
            let context_id = ctx.context_id;
            let (sender, stream) = channel_stream();
            tokio::spawn(async move {
                let _ = sender.send(Ok(task_event(
                    &task_id,
                    &context_id,
                    TaskState::Working,
                    None,
                    None,
                )));
                if text.contains("断流") {
                    // 不发终态就结束流：客户端应报 Incomplete。
                    return;
                }
                let _ = sender.send(Ok(status_event(
                    &task_id,
                    &context_id,
                    TaskState::Completed,
                    Some("完成"),
                )));
            });
            stream
        }

        fn cancel(&self, _ctx: ExecutorContext) -> EventStream {
            self.state.cancel_calls.fetch_add(1, Ordering::SeqCst);
            channel_stream().1
        }
    }

    fn stub_card(base: &str) -> AgentCard {
        AgentCard {
            name: "stub".into(),
            description: String::new(),
            version: "1".into(),
            supported_interfaces: vec![AgentInterface::new(
                format!("{base}/jsonrpc"),
                TRANSPORT_PROTOCOL_JSONRPC,
            )],
            capabilities: AgentCapabilities {
                streaming: Some(true),
                ..Default::default()
            },
            default_input_modes: vec!["text/plain".into()],
            default_output_modes: vec!["text/plain".into()],
            skills: Vec::new(),
            provider: None,
            documentation_url: None,
            icon_url: None,
            security_schemes: None,
            security_requirements: None,
            signatures: None,
        }
    }

    /// 起一个真实的 a2a-server-lf 服务，按请求文本决定完赛还是断流。
    async fn spawn_stub_server() -> (AgentCard, Arc<StubState>, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let card = stub_card(&format!("http://{addr}"));
        let executor = StubExecutor {
            state: Arc::new(StubState {
                cancel_calls: AtomicUsize::new(0),
                requests: Mutex::new(Vec::new()),
            }),
        };
        let handler = DefaultRequestHandler::new(executor.clone(), InMemoryTaskStore::new())
            .with_capabilities(card.capabilities.clone());
        let handler = Arc::new(handler);
        let app = axum::Router::new()
            .nest("/jsonrpc", jsonrpc_router(Arc::clone(&handler)))
            .merge(agent_card_router(Arc::new(StaticAgentCard::new(
                card.clone(),
            ))));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (card, Arc::clone(&executor.state), handle)
    }

    async fn client_for(card: &AgentCard) -> Arc<A2AClient<Box<dyn Transport>>> {
        Arc::new(client_from_card(card, None).await.unwrap())
    }

    fn user_message(text: &str) -> Message {
        Message::new(Role::User, vec![Part::text(text.to_string())])
    }

    #[tokio::test]
    async fn 流在终态前断开报_incomplete() {
        let (card, state, handle) = spawn_stub_server().await;
        let client = client_for(&card).await;
        let request = Call::new(user_message("断流")).streaming(true);
        let mut events = 0;
        let error = call(&client, request, |_| events += 1).await.unwrap_err();
        assert!(
            matches!(error, CallError::Incomplete),
            "流在终态前断开应报 Incomplete：{error:?}"
        );
        assert!(error.to_string().contains("中止"), "实际: {error}");
        assert_eq!(events, 1, "只应收到工作状态那一条事件");
        assert_eq!(state.requests.lock().unwrap().as_slice(), ["断流"]);
        handle.abort();
    }

    #[tokio::test]
    async fn 正常完成不发_cancel_task() {
        let (card, state, handle) = spawn_stub_server().await;
        let client = client_for(&card).await;
        let request = Call::new(user_message("你好")).streaming(true);
        let reply = call(&client, request, |_| {}).await.unwrap();
        assert_eq!(reply.text(), "完成");
        assert_eq!(reply.state, Some(TaskState::Completed));
        // 正常收尾时取消守护已解除：等一会也不该补发 CancelTask。
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            state.cancel_calls.load(Ordering::SeqCst),
            0,
            "正常完成不应取消远端任务"
        );
        handle.abort();
    }

    /// UDS HTTP 客户端不跟随重定向：拿回 302 原响应，不向跳转目标发第二次请求。
    #[cfg(unix)]
    #[tokio::test]
    async fn uds_客户端不跟随重定向() {
        use std::os::unix::net::UnixListener as StdUnixListener;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "the-iris-core-a2a-redirect-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s.sock");
        let listener = StdUnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::UnixListener::from_std(listener).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let server_hits = Arc::clone(&hits);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                server_hits.fetch_add(1, Ordering::SeqCst);
                let mut request = vec![0u8; 1024];
                let _ = stream.read(&mut request).await;
                let response = "HTTP/1.1 302 Found\r\nLocation: http://localhost/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let client = unix_socket_client(&socket).unwrap();
        let response = client
            .get("http://localhost/start")
            .send()
            .await
            .expect("请求应经 UDS 到达桩服务");
        assert_eq!(response.status().as_u16(), 302, "重定向应原样返回，不跟随");
        assert_eq!(
            response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok()),
            Some("http://localhost/other")
        );
        // 给可能的第二次连接留点时间再断言只连过一次。
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1, "不应连接重定向目标");
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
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
