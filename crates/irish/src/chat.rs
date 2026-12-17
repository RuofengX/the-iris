//! AI 聊天：通过 A2A 调 infer，irish 自己不跑模型。
//!
//! irish 不持模型密钥、不建模型客户端：这些是 infer 那边的事。irish 只按引导符
//! 准备本轮要交给 infer 的 MCP 配置（`:` 沙盒走 boxes，`::` 本机把当前 shell 包装成
//! MCP），把问题与 MCP 配置发过去，并把流里的增量交给界面；Ctrl-C 时向远端发
//! `CancelTask`。
//!
//! 协议客户端、传输协商与 SSE 全部复用官方 SDK：卡片从 infer 的本机 UDS 取，
//! 流式/非流式收敛与取消守护复用
//! [`core::a2a::call`]，事件累积（artifact 合并、答案取舍、思考分离）复用
//! [`core::a2a::Assembly`]；这里只把事件折成界面的增量与最终回答。
//!
//! 不复用 `core::tool::a2a`：那边是给模型用的「卡片即工具」，一次调用结束后才把
//! 结果拼成一个 `ToolOutput`，中间过程不对外暴露，也没有「继续同一对话」外的流式
//! 界面语义；irish 要的是把增量文本实时画到终端、按 Ctrl-C 后立刻回到提示符。

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use ::a2a::{
    A2AError, AgentCard, Message, Part, Role, StreamResponse, TaskArtifactUpdateEvent, TaskState,
    TaskStatus,
};
use a2a_client::{A2AClient, Transport};
use core::Cancel;
use core::a2a::{Assembly, Call, client_from_card_over_socket, parts_text};
use core::protocol::{ARTIFACT_REASONING, META_MCP};
use core::tool::McpConfig;
use thiserror::Error;

use crate::config::{A2a, Boxes};
use crate::route::Guide;

/// 聊天出错。
#[derive(Debug, Error)]
pub enum ChatError {
    /// 找不到 infer 的本机 UDS 套接字。
    #[error(
        "找不到 infer 套接字：请检查 IRIS_IRISH__A2A__SOCKET（默认 /run/iris/sockets/infer.sock）"
    )]
    MissingSocket {
        /// 调用方引导符（仅用于界面提示定位）。
        guide: Guide,
    },
    /// 远端或传输层出错。
    #[error("A2A 请求失败：{0}")]
    Remote(String),
    /// 用户取消了这一轮，远端已确认任务中断。
    #[error("已中断")]
    Cancelled,
    /// 取消没能确认：任务可能还在远端跑。
    #[error("取消没能确认，任务可能还在远端跑：{0}")]
    CancelUnconfirmed(String),
    /// 准备本轮 MCP 配置失败。
    #[error("{0}")]
    McpSetup(String),
}

/// 流式更新。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    /// 回答文本的新增片段（追加）。
    Text(String),
    /// 用整段文本替掉当前显示的内容（服务端重发 artifact 或收尾时定稿）。
    Replace(String),
    /// 思考文本的新增片段（追加）。
    Reasoning(String),
    /// 用整段文字替掉当前思考内容（服务端重发思考 artifact）。
    ReplaceReasoning(String),
    /// 服务端正在干活的状态说明。
    Progress(String),
}

/// 一轮聊天的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    /// 最终回答文本（只取 `response` 等非思考 artifact，或直接的 `Message`）。
    pub text: String,
    /// 思考通道的文本（`reasoning` artifact），与回答分开。
    pub reasoning: String,
    /// 终止状态；服务端直接回 `Message` 时为 `None`。
    pub state: Option<TaskState>,
    /// 本次任务所属的 A2A 上下文。
    pub context_id: Option<String>,
    /// 本次任务的 id。
    pub task_id: Option<String>,
}

impl Turn {
    /// 是不是正常结束：完成状态，或者服务端直接回了 `Message`。
    pub fn completed(&self) -> bool {
        matches!(self.state, None | Some(TaskState::Completed))
    }

    /// 下一句要续接的任务 id：只有服务端在等更多输入时才给。
    fn continuation(&self) -> Option<String> {
        match &self.state {
            Some(TaskState::InputRequired | TaskState::AuthRequired) => self.task_id.clone(),
            _ => None,
        }
    }
}

/// AI 聊天客户端。每侧一个会话（连接与上下文），用到时才连。
pub struct Chat {
    cfg: A2a,
    sessions: BTreeMap<Guide, Session>,
}

struct Session {
    client: Arc<A2AClient<Box<dyn Transport>>>,
    /// 卡片是否支持流式；不支持就退回 `SendMessage` 加 `GetTask` 轮询。
    streaming: bool,
    /// 当前对话的 A2A 上下文；服务端给了才存，没给时保留上一次的。
    context_id: Option<String>,
    /// 非终态任务，下一句带 `task_id` 续接。
    task_id: Option<String>,
}

impl Chat {
    /// 用配置建一个聊天客户端；此时不联网。
    pub fn new(cfg: A2a) -> Self {
        Self {
            cfg,
            sessions: BTreeMap::new(),
        }
    }

    /// 套接字文件是否存在。给界面提前报错用，不联网。
    pub fn check(&self, guide: Guide) -> Result<(), ChatError> {
        if self.cfg.socket_path().exists() {
            Ok(())
        } else {
            Err(ChatError::MissingSocket { guide })
        }
    }

    /// 问一句，把增量交给 `on`，返回这一轮的结果。
    pub async fn ask<F>(
        &mut self,
        guide: Guide,
        text: &str,
        cancel: &Cancel,
        on: F,
    ) -> Result<Turn, ChatError>
    where
        F: FnMut(Update) + Send,
    {
        self.ask_with_mcp(guide, text, &[], cancel, on).await
    }

    /// 问一句，并把本轮 MCP 配置写进 A2A 请求 metadata 的 `iris.mcp`。
    ///
    /// 取消只置位 `cancel`；流在 `select!` 里收手后向远端发 `CancelTask`。
    /// 上下文在成功后记入会话，下一句接着聊；服务端没给 `contextId` 时保留上一次的
    /// 会话上下文，不把它清掉。
    pub async fn ask_with_mcp<F>(
        &mut self,
        guide: Guide,
        text: &str,
        mcps: &[McpConfig],
        cancel: &Cancel,
        mut on: F,
    ) -> Result<Turn, ChatError>
    where
        F: FnMut(Update) + Send,
    {
        if !self.sessions.contains_key(&guide) {
            let session = connect(guide, &self.cfg, cancel).await?;
            self.sessions.insert(guide, session);
        }
        let session = self.sessions.get_mut(&guide).expect("刚确认过会话存在");
        let client = Arc::clone(&session.client);
        let streaming = session.streaming;
        let request_metadata = metadata_for(mcps);
        let call = Call::new(build_message(session, text))
            .metadata(request_metadata)
            .streaming(streaming)
            .cancel(cancel.clone());
        let mut emitter = Emitter::new(streaming, &mut on);
        let reply = core::a2a::call(&client, call, |event| emitter.apply(event))
            .await
            .map_err(call_error)?;
        // 收尾对齐：流里少发的内容在这里补齐（已在流里发过的不重复发）。
        emitter.finish(&reply);
        let text = reply.text();
        let turn = Turn {
            text,
            reasoning: reply.reasoning,
            state: reply.state,
            context_id: reply.context_id,
            task_id: reply.task_id,
        };
        // 服务端没给 contextId（极少见）时保留上一次的会话上下文，不要清掉。
        remember_turn(&mut session.context_id, &mut session.task_id, &turn);
        Ok(turn)
    }
}

/// 把一轮的结果记进会话。
///
/// `contextId` 只在服务端给了才覆盖：没给时保留上一次的会话，不把本地上下文清掉。
/// 任务续接同理，只有服务端还要更多输入时才记 `taskId`。
fn remember_turn(context_id: &mut Option<String>, task_id: &mut Option<String>, turn: &Turn) {
    if let Some(next) = turn.context_id.clone() {
        *context_id = Some(next);
    }
    *task_id = turn.continuation();
}

/// 从 infer 的本机 UDS 取卡片并建立客户端；infer 不做鉴权、不监听网络。
async fn connect(guide: Guide, cfg: &A2a, cancel: &Cancel) -> Result<Session, ChatError> {
    let socket = cfg.socket_path();
    if !socket.exists() {
        return Err(ChatError::MissingSocket { guide });
    }
    let base = "http://localhost";
    let card: AgentCard = cancel
        .run_until_cancelled(core::a2a::resolve_card_over_socket(base, &socket))
        .await
        .ok_or(ChatError::Cancelled)?
        .map_err(remote)?;
    let streaming = card.capabilities.streaming == Some(true);
    let client = cancel
        .run_until_cancelled(client_from_card_over_socket(&card, &socket))
        .await
        .ok_or(ChatError::Cancelled)?
        .map_err(remote)?;
    Ok(Session {
        client: Arc::new(client),
        streaming,
        context_id: None,
        task_id: None,
    })
}

fn build_message(session: &Session, text: &str) -> Message {
    let mut message = Message::new(Role::User, vec![Part::text(text.to_string())]);
    message.context_id = session.context_id.clone();
    message.task_id = session.task_id.clone();
    // `iris.mcp` 只放在本轮请求顶层 metadata；不写进 Message.metadata，
    // 否则会随 Task.history 回传给调用方（可能含本机套接字路径等本地配置）。
    message
}

/// 本轮 MCP 列表组成的 metadata（`iris.mcp` 键）；没有 MCP 时不设 metadata。
fn metadata_for(mcps: &[McpConfig]) -> Option<HashMap<String, serde_json::Value>> {
    if mcps.is_empty() {
        return None;
    }
    let value = serde_json::to_value(mcps).expect("McpConfig 应当可以序列化");
    let mut metadata = HashMap::new();
    metadata.insert(META_MCP.to_string(), value);
    Some(metadata)
}

/// 单冒号沙盒的 boxes HTTP MCP 配置；套接字不存在时明确报错，不静默降级。
pub fn sandbox_mcp(boxes: &Boxes) -> Result<McpConfig, ChatError> {
    let socket = boxes.socket_path();
    if !socket.exists() {
        return Err(ChatError::McpSetup(format!(
            "找不到 boxes 套接字 {}：请检查 IRIS_IRISH__BOXES__SOCKET 或 iris-boxes 服务是否已启动",
            socket.display()
        )));
    }
    let tenant = boxes.tenant.trim();
    Ok(McpConfig {
        name: "boxes".to_string(),
        transport: core::tool::mcp::Transport::Http,
        url: Some(format!("http://localhost/tenants/{tenant}/mcp")),
        socket: Some(socket.to_string_lossy().into_owned()),
        prefix_tools: false,
        ..McpConfig::default()
    })
}

/// 双冒号本机的 irish HTTP MCP 配置：infer 直接连本机服务在随机 UDS 上开的
/// streamable HTTP 端点。
pub fn local_mcp(socket: &Path) -> Result<McpConfig, ChatError> {
    Ok(McpConfig {
        name: "irish".to_string(),
        transport: core::tool::mcp::Transport::Http,
        url: Some("http://localhost/mcp".to_string()),
        socket: Some(socket.to_string_lossy().into_owned()),
        prefix_tools: false,
        ..McpConfig::default()
    })
}

fn remote(error: A2AError) -> ChatError {
    ChatError::Remote(format!("{}（code {}）", error.message, error.code))
}

fn call_error(error: core::a2a::CallError) -> ChatError {
    match error {
        core::a2a::CallError::Cancelled => ChatError::Cancelled,
        core::a2a::CallError::CancelUnconfirmed(reason) => ChatError::CancelUnconfirmed(reason),
        core::a2a::CallError::Remote(error) => remote(error),
        core::a2a::CallError::Incomplete => {
            ChatError::Remote("A2A 流在任务结束前中止（连接断开或被拒绝）".into())
        }
    }
}

/// 把调用助手交出来的事件折成界面增量，并记住已经发出去的内容。
///
/// 事件累积用 [`Assembly`]（只在非流式路径用）：artifact 合并、答案取舍与思考
/// 分离都和 [`core::a2a::call`] 的最终回答同一套规则；这里只把它折成界面增量。
///
/// 流式路径不重算整段：服务端的分片本来就是增量，直接发新增的部分，每来一个分片
/// 不再把已收到的全部文本重新拼一遍（那是 O(n²)）。
struct Emitter<'a, F> {
    on: &'a mut F,
    /// 卡片支持流式：内容来自增量事件。
    streaming: bool,
    assembly: Assembly,
    /// 已经通过 [`Update::Text`] 发出去的那段回答文本。
    emitted: String,
    /// 已经通过 [`Update::Reasoning`] 发出去的思考文本。
    emitted_reasoning: String,
}

impl<F: FnMut(Update)> Emitter<'_, F> {
    fn new(streaming: bool, on: &mut F) -> Emitter<'_, F> {
        Emitter {
            on,
            streaming,
            assembly: Assembly::default(),
            emitted: String::new(),
            emitted_reasoning: String::new(),
        }
    }

    /// 吃进一个流事件，把能显示的增量发出去。
    fn apply(&mut self, event: &StreamResponse) {
        match event {
            StreamResponse::Task(task) => {
                self.progress(&task.status);
                // 流式路径的内容来自增量事件：任务快照只是服务端当前状态，可能
                // 带上一轮的旧 artifact，不能当本轮的输出。非流式路径轮询到的
                // 任务才是内容来源。
                if self.streaming {
                    return;
                }
            }
            // 流式路径：状态事件只当进度，分片直接当增量发，都不问 Assembly 要整段。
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
    ///
    /// 流式路径里本结构忽略了任务快照，所以服务端只把内容放在快照里时，最终结果
    /// 会比发出的多；已经发过的部分不重复发。
    fn finish(&mut self, reply: &core::a2a::Reply) {
        let text = reply.text();
        if text != self.emitted {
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
        if reply.reasoning != self.emitted_reasoning {
            match reply
                .reasoning
                .strip_prefix(self.emitted_reasoning.as_str())
            {
                Some(suffix) => {
                    let suffix = suffix.to_string();
                    if !suffix.is_empty() {
                        (self.on)(Update::Reasoning(suffix));
                    }
                }
                None => (self.on)(Update::ReplaceReasoning(reply.reasoning.clone())),
            }
            self.emitted_reasoning.clone_from(&reply.reasoning);
        }
    }

    /// 工作态的消息当进度；其它状态的消息进最终文本（由 [`Assembly`] 给出）。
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

    /// 把当前文本与已发出的对比：思考走独立的 [`Update::Reasoning`]，
    /// 回答走增量或整段替换。
    fn emit(&mut self) {
        let reply = self.assembly.current();
        self.set_text(reply.text());
        self.set_reasoning(reply.reasoning);
    }

    /// 回答文本新增一段（追加）。
    fn add_text(&mut self, delta: &str) {
        (self.on)(Update::Text(delta.to_string()));
        self.emitted.push_str(delta);
    }

    /// 回答文本整段更新：是已发内容的延伸就只发差额，否则整段替掉。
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

    /// 思考文本新增一段（追加）。
    fn add_reasoning(&mut self, delta: &str) {
        (self.on)(Update::Reasoning(delta.to_string()));
        self.emitted_reasoning.push_str(delta);
    }

    /// 思考文本整段更新：是已发内容的延伸就只发差额，否则整段替掉。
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

#[cfg(test)]
pub(crate) mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use ::a2a::{
        AgentCapabilities, AgentInterface, Artifact, TRANSPORT_PROTOCOL_JSONRPC, Task,
        TaskArtifactUpdateEvent, TaskStatus, TaskStatusUpdateEvent,
    };
    use a2a_server::agent_card::agent_card_router;
    use a2a_server::jsonrpc::jsonrpc_router;
    use a2a_server::{
        AgentExecutor, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore, StaticAgentCard,
    };
    use futures::stream::BoxStream;
    use rmcp::ServiceExt;
    use rmcp::model::{
        CallToolRequestParams, ClientCapabilities, ClientConfig, ContentBlock, Implementation,
    };
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use rmcp::transport::{StreamableHttpClientTransport, UnixSocketHttpClient};
    use serde_json::json;
    use tokio::sync::{Notify, mpsc, watch};
    use tokio::task::JoinHandle;

    use super::*;

    /// 服务端收到的消息：context_id、父任务 id 与文本。
    type Received = Vec<(Option<String>, Option<String>, String)>;

    /// 服务端记下的东西：收到的 CancelTask、收到的消息、上下文与任务 id。
    ///
    /// 交互循环测试也复用这套假 infer（见 `crate::interactive::tests`）。
    pub(crate) struct MockState {
        pub(crate) cancel_calls: AtomicUsize,
        pub(crate) started: Notify,
        pub(crate) cancelled: watch::Sender<bool>,
        pub(crate) received: StdMutex<Received>,
        pub(crate) message_metadata: StdMutex<Vec<Option<HashMap<String, serde_json::Value>>>>,
        pub(crate) request_metadata: StdMutex<Vec<Option<HashMap<String, serde_json::Value>>>>,
        /// 假模型经 `iris.mcp` 调 `shell` 工具拿到的输出。
        pub(crate) tool_outputs: StdMutex<Vec<String>>,
    }

    #[derive(Clone)]
    pub(crate) struct MockExecutor {
        state: Arc<MockState>,
    }

    impl MockExecutor {
        pub(crate) fn new() -> Self {
            let (cancelled, _receiver) = watch::channel(false);
            Self {
                state: Arc::new(MockState {
                    cancel_calls: AtomicUsize::new(0),
                    started: Notify::new(),
                    cancelled,
                    received: StdMutex::new(Vec::new()),
                    message_metadata: StdMutex::new(Vec::new()),
                    request_metadata: StdMutex::new(Vec::new()),
                    tool_outputs: StdMutex::new(Vec::new()),
                }),
            }
        }
    }

    /// 测试服务端的流式响应：发送端与流端。
    type EventSender = mpsc::UnboundedSender<Result<StreamResponse, A2AError>>;
    type EventStream = BoxStream<'static, Result<StreamResponse, A2AError>>;

    fn channel_stream() -> (EventSender, EventStream) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let stream = futures::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|item| (item, receiver))
        });
        (sender, Box::pin(stream))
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

    fn artifact_event(task_id: &str, context_id: &str, text: &str, append: bool) -> StreamResponse {
        artifact_event_with_id(
            task_id,
            context_id,
            core::protocol::ARTIFACT_RESPONSE,
            text,
            append,
        )
    }

    fn artifact_event_with_id(
        task_id: &str,
        context_id: &str,
        artifact_id: &str,
        text: &str,
        append: bool,
    ) -> StreamResponse {
        StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
            task_id: task_id.to_string(),
            context_id: context_id.to_string(),
            artifact: Artifact {
                artifact_id: artifact_id.into(),
                name: None,
                description: None,
                parts: vec![Part::text(text)],
                metadata: None,
                extensions: None,
            },
            append: Some(append),
            last_chunk: Some(false),
            metadata: None,
        })
    }

    /// 任务快照；`artifacts` 是任务库里已有的内容（可能来自上一轮）。
    fn task_snapshot(
        task_id: &str,
        context_id: &str,
        state: TaskState,
        old_text: Option<&str>,
    ) -> StreamResponse {
        StreamResponse::Task(Task {
            id: task_id.to_string(),
            context_id: context_id.to_string(),
            status: TaskStatus {
                state,
                message: None,
                timestamp: None,
            },
            artifacts: old_text.map(|text| {
                vec![Artifact {
                    artifact_id: core::protocol::ARTIFACT_RESPONSE.into(),
                    name: None,
                    description: None,
                    parts: vec![Part::text(text)],
                    metadata: None,
                    extensions: None,
                }]
            }),
            history: None,
            metadata: None,
        })
    }

    impl AgentExecutor for MockExecutor {
        fn execute(
            &self,
            ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            let state = Arc::clone(&self.state);
            let text = ctx
                .message
                .as_ref()
                .and_then(Message::text)
                .unwrap_or_default()
                .to_string();
            let continued = ctx
                .message
                .as_ref()
                .and_then(|message| message.task_id.clone())
                .is_some();
            let task_id = ctx.task_id;
            let context_id = ctx.context_id;
            let mcp_configs: Vec<core::tool::McpConfig> = ctx
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get(core::protocol::META_MCP))
                .cloned()
                .map(|value| serde_json::from_value(value).expect("iris.mcp 应是 McpConfig 列表"))
                .unwrap_or_default();
            state.message_metadata.lock().unwrap().push(
                ctx.message
                    .as_ref()
                    .and_then(|message| message.metadata.clone()),
            );
            state
                .request_metadata
                .lock()
                .unwrap()
                .push(ctx.metadata.clone());
            state.received.lock().unwrap().push((
                Some(context_id.clone()),
                ctx.message
                    .as_ref()
                    .and_then(|message| message.task_id.clone()),
                text.clone(),
            ));
            let (sender, stream) = channel_stream();

            tokio::spawn(async move {
                // “旧快照”与“服务端取消”两类用例的任务库里已经有上一轮的旧内容。
                let old_text = (text.contains("旧快照") || text.contains("服务端取消"))
                    .then_some("上一轮的回答");
                let initial = task_snapshot(&task_id, &context_id, TaskState::Working, old_text);
                let _ = sender.send(Ok(initial));

                if text.contains("慢") {
                    let _ = sender.send(Ok(status_event(
                        &task_id,
                        &context_id,
                        TaskState::Working,
                        Some("正在跑"),
                    )));
                    state.started.notify_one();
                    let mut cancelled = state.cancelled.subscribe();
                    tokio::select! {
                        _ = async {
                            while !*cancelled.borrow() {
                                if cancelled.changed().await.is_err() {
                                    break;
                                }
                            }
                        } => {
                            let _ = sender.send(Ok(status_event(
                                &task_id,
                                &context_id,
                                TaskState::Canceled,
                                None,
                            )));
                        }
                        _ = tokio::time::sleep(Duration::from_secs(20)) => {
                            let _ = sender.send(Ok(status_event(
                                &task_id,
                                &context_id,
                                TaskState::Completed,
                                None,
                            )));
                        }
                    }
                    return;
                }

                if text.contains("失败") {
                    let _ = sender.send(Ok(status_event(
                        &task_id,
                        &context_id,
                        TaskState::Failed,
                        Some("远端失败原因"),
                    )));
                    return;
                }

                if text.contains("要输入") {
                    let _ = sender.send(Ok(status_event(
                        &task_id,
                        &context_id,
                        TaskState::InputRequired,
                        Some("还需要补充"),
                    )));
                    return;
                }

                if text.contains("进度") {
                    let _ = sender.send(Ok(status_event(
                        &task_id,
                        &context_id,
                        TaskState::Working,
                        Some("正在跑命令"),
                    )));
                }

                if text.contains("思考") {
                    let _ = sender.send(Ok(artifact_event_with_id(
                        &task_id,
                        &context_id,
                        core::protocol::ARTIFACT_REASONING,
                        "先想一下",
                        false,
                    )));
                    let _ = sender.send(Ok(artifact_event_with_id(
                        &task_id,
                        &context_id,
                        core::protocol::ARTIFACT_REASONING,
                        "，再想一下",
                        true,
                    )));
                    let _ = sender.send(Ok(artifact_event(&task_id, &context_id, "答案", false)));
                    let _ = sender.send(Ok(status_event(
                        &task_id,
                        &context_id,
                        TaskState::Completed,
                        None,
                    )));
                    return;
                }

                if text.contains("旧快照") {
                    // 快照里有上一轮的旧内容，本轮只发新回答。
                    let _ = sender.send(Ok(artifact_event(&task_id, &context_id, "新回答", false)));
                    let _ = sender.send(Ok(status_event(
                        &task_id,
                        &context_id,
                        TaskState::Completed,
                        None,
                    )));
                    return;
                }

                if text.contains("服务端取消") {
                    // 流了一半就被服务端取消：快照里的旧内容不能覆盖已流出的文本。
                    let _ = sender.send(Ok(artifact_event(&task_id, &context_id, "半截", false)));
                    let _ = sender.send(Ok(status_event(
                        &task_id,
                        &context_id,
                        TaskState::Canceled,
                        None,
                    )));
                    return;
                }

                if text.contains("调本机工具") {
                    // 交互循环测试用：像真 infer 一样经请求里的 `iris.mcp` 调
                    // irish 本机 shell 工具，把结果记下来再回答案。
                    let config = mcp_configs
                        .iter()
                        .find(|config| config.name == "irish")
                        .expect("请求应带 irish 本机 MCP");
                    let socket = config.socket.clone().expect("本机 MCP 应有套接字路径");
                    let url = config.url.clone().expect("本机 MCP 应有 URL");
                    let command = if text.contains("切目录") {
                        "cd /tmp"
                    } else {
                        "printf 本机输出-%s 标记"
                    };
                    let transport = StreamableHttpClientTransport::with_client(
                        UnixSocketHttpClient::new(&socket, &url),
                        StreamableHttpClientTransportConfig::with_uri(url.as_str()),
                    );
                    let client = ClientConfig::new(
                        ClientCapabilities::default(),
                        Implementation::new("fake-infer", "0.1.0"),
                    );
                    let client = client
                        .serve(transport)
                        .await
                        .expect("连 irish 本机 MCP 失败");
                    let arguments = json!({"command": command});
                    let result = client
                        .peer()
                        .call_tool(
                            CallToolRequestParams::new("shell".to_string())
                                .with_arguments(arguments.as_object().cloned().unwrap_or_default()),
                        )
                        .await
                        .expect("调用 shell 工具失败");
                    let output = result
                        .content
                        .first()
                        .and_then(ContentBlock::as_text)
                        .map(|text| text.text.clone())
                        .unwrap_or_default();
                    state.tool_outputs.lock().unwrap().push(output);
                    let _ = client.cancel().await;
                    let _ = sender.send(Ok(artifact_event(
                        &task_id,
                        &context_id,
                        "本机工具完成。",
                        false,
                    )));
                    let _ = sender.send(Ok(status_event(
                        &task_id,
                        &context_id,
                        TaskState::Completed,
                        None,
                    )));
                    return;
                }

                if continued {
                    let _ =
                        sender.send(Ok(artifact_event(&task_id, &context_id, "续接完成", false)));
                } else {
                    // 两个分片：先发头，再追加正文，界面能看到增量。
                    let _ = sender.send(Ok(artifact_event(&task_id, &context_id, "回声：", false)));
                    let _ = sender.send(Ok(artifact_event(&task_id, &context_id, &text, true)));
                }
                let _ = sender.send(Ok(status_event(
                    &task_id,
                    &context_id,
                    TaskState::Completed,
                    None,
                )));
            });

            stream
        }

        fn cancel(
            &self,
            _ctx: ExecutorContext,
        ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
            self.state.cancel_calls.fetch_add(1, Ordering::SeqCst);
            self.state.cancelled.send_replace(true);
            let (_sender, stream) = channel_stream();
            stream
        }
    }

    fn test_card(base: &str, streaming: bool) -> AgentCard {
        AgentCard {
            name: "mock".into(),
            description: "本地测试智能体".into(),
            version: "1.0".into(),
            supported_interfaces: vec![AgentInterface::new(
                format!("{base}/jsonrpc"),
                TRANSPORT_PROTOCOL_JSONRPC,
            )],
            capabilities: AgentCapabilities {
                streaming: Some(streaming),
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

    /// 在 `dir` 下启动一个真实的 a2a-server-lf 服务（本机 UDS），返回套接字
    /// 路径与可观测状态。
    ///
    /// 交互循环测试也复用这个夹具（见 `crate::interactive::tests`）。
    pub(crate) async fn spawn_uds_server_in(
        dir: &Path,
        executor: MockExecutor,
        streaming: bool,
    ) -> (PathBuf, Arc<MockState>, JoinHandle<()>) {
        let path = dir.join("infer.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let base = "http://localhost";
        let card = test_card(base, streaming);
        let handler = DefaultRequestHandler::new(executor.clone(), InMemoryTaskStore::new())
            .with_capabilities(card.capabilities.clone());
        let handler = Arc::new(handler);
        let app = axum::Router::new()
            .nest("/jsonrpc", jsonrpc_router(Arc::clone(&handler)))
            .merge(agent_card_router(Arc::new(StaticAgentCard::new(card))));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (path, Arc::clone(&executor.state), handle)
    }

    /// 启动一个真实的 a2a-server-lf 服务（本机 UDS），返回套接字路径与可观测状态。
    async fn spawn_server(
        executor: MockExecutor,
        streaming: bool,
    ) -> (String, Arc<MockState>, JoinHandle<()>) {
        let dir = PathBuf::from("/tmp").join(format!(
            "irish-uds-{}-{:?}-{}",
            std::process::id(),
            std::thread::current().id(),
            NEXT_TEST.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (path, state, handle) = spawn_uds_server_in(&dir, executor, streaming).await;
        (path.to_string_lossy().into_owned(), state, handle)
    }

    static NEXT_TEST: AtomicUsize = AtomicUsize::new(0);

    /// 会话指向给定的测试套接字。
    fn chat_for(socket: &str) -> Chat {
        Chat::new(A2a {
            socket: socket.to_string(),
        })
    }

    async fn spawn_uds_server(
        executor: MockExecutor,
        streaming: bool,
    ) -> (PathBuf, Arc<MockState>, JoinHandle<()>) {
        let (socket, state, handle) = spawn_server(executor, streaming).await;
        (PathBuf::from(socket), state, handle)
    }

    fn texts(updates: &[Update]) -> Vec<String> {
        updates
            .iter()
            .filter_map(|update| match update {
                Update::Text(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 流式聊天把增量交给界面并给出最终回答() {
        let (base, state, handle) = spawn_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&base);
        let cancel = Cancel::new();
        let mut updates = Vec::new();

        let turn = chat
            .ask(Guide::Sandbox, "你好", &cancel, |update| {
                updates.push(update)
            })
            .await
            .unwrap();

        assert_eq!(turn.text, "回声：你好");
        assert_eq!(turn.state, Some(TaskState::Completed));
        assert!(turn.completed());
        // 两个 artifact 分片变成两条增量，界面能看到东西在长。
        assert_eq!(texts(&updates), ["回声：", "你好"]);
        let received = state.received.lock().unwrap().clone();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].2, "你好");
        assert!(
            !received[0].0.as_deref().unwrap_or_default().is_empty(),
            "服务端应给出上下文 id"
        );
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 服务端进度会发成进度更新() {
        let (base, _state, handle) = spawn_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&base);
        let mut updates = Vec::new();
        chat.ask(Guide::Sandbox, "看进度", &Cancel::new(), |update| {
            updates.push(update)
        })
        .await
        .unwrap();
        assert!(
            updates
                .iter()
                .any(|update| matches!(update, Update::Progress(text) if text == "正在跑命令")),
            "实际: {updates:?}"
        );
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 思考_artifact_走独立通道不进答案() {
        let (base, _state, handle) = spawn_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&base);
        let mut updates = Vec::new();
        let turn = chat
            .ask(Guide::Sandbox, "思考", &Cancel::new(), |update| {
                updates.push(update)
            })
            .await
            .unwrap();
        // 最终答案只取 response，思考单独成字段。
        assert_eq!(turn.text, "答案");
        assert_eq!(turn.reasoning, "先想一下，再想一下");
        assert_eq!(texts(&updates), ["答案"]);
        // 思考走增量通道：片段拼起来就是整段，不每个事件重发整段。
        let reasoning: String = updates
            .iter()
            .filter_map(|update| match update {
                Update::Reasoning(delta) => Some(delta.as_str()),
                Update::ReplaceReasoning(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, "先想一下，再想一下", "实际: {updates:?}");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 旧快照的_artifact_不覆盖本轮流出的文本() {
        let (base, _state, handle) = spawn_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&base);
        let mut updates = Vec::new();
        let turn = chat
            .ask(Guide::Sandbox, "旧快照", &Cancel::new(), |update| {
                updates.push(update)
            })
            .await
            .unwrap();
        assert_eq!(turn.text, "新回答");
        assert_eq!(texts(&updates), ["新回答"]);
        assert!(
            !format!("{updates:?}").contains("上一轮的回答"),
            "任务库里的旧内容不应进入本轮输出：{updates:?}"
        );
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 服务端取消时旧快照不覆盖已流出的文本() {
        let (base, _state, handle) = spawn_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&base);
        let mut updates = Vec::new();
        let turn = chat
            .ask(Guide::Sandbox, "服务端取消", &Cancel::new(), |update| {
                updates.push(update)
            })
            .await
            .unwrap();
        assert_eq!(turn.state, Some(TaskState::Canceled));
        assert!(!turn.completed());
        assert_eq!(turn.text, "半截");
        assert!(
            !format!("{updates:?}").contains("上一轮的回答"),
            "取消时不应把旧内容发出去：{updates:?}"
        );
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 第二问带上上下文继续同一对话() {
        let (base, state, handle) = spawn_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&base);

        let first = chat
            .ask(Guide::Sandbox, "第一问", &Cancel::new(), |_| {})
            .await
            .unwrap();
        let second = chat
            .ask(Guide::Sandbox, "第二问", &Cancel::new(), |_| {})
            .await
            .unwrap();

        assert_eq!(
            first.context_id, second.context_id,
            "同一对话该复用 context_id"
        );
        let received = state.received.lock().unwrap().clone();
        assert_eq!(received.len(), 2);
        assert_eq!(
            received[0].0, received[1].0,
            "服务端两次看到同一个 context_id"
        );
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 取消时向远端发_cancel_task_并尽快返回() {
        let (base, state, handle) = spawn_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&base);
        let cancel = Cancel::new();
        let trigger = cancel.clone();
        let wait_state = Arc::clone(&state);
        let canceller = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(5), wait_state.started.notified())
                .await
                .expect("远端应启动任务");
            tokio::time::sleep(Duration::from_millis(200)).await;
            trigger.cancel();
        });

        let started = Instant::now();
        let error = chat
            .ask(Guide::Sandbox, "慢", &cancel, |_| {})
            .await
            .unwrap_err();
        assert!(matches!(error, ChatError::Cancelled), "实际: {error:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "取消应尽快返回，耗时 {:?}",
            started.elapsed()
        );
        canceller.await.unwrap();

        let mut seen = 0;
        for _ in 0..100 {
            seen = state.cancel_calls.load(Ordering::SeqCst);
            if seen > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(seen > 0, "远端应收到 CancelTask");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 失败状态把远端说明当回答() {
        let (base, _state, handle) = spawn_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&base);
        let turn = chat
            .ask(Guide::Sandbox, "失败", &Cancel::new(), |_| {})
            .await
            .unwrap();
        assert_eq!(turn.state, Some(TaskState::Failed));
        assert!(!turn.completed());
        assert_eq!(turn.text, "远端失败原因");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 要输入时下一句带_task_id_续接() {
        let (base, state, handle) = spawn_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&base);

        let first = chat
            .ask(Guide::Sandbox, "要输入", &Cancel::new(), |_| {})
            .await
            .unwrap();
        assert_eq!(first.state, Some(TaskState::InputRequired));
        let task_id = first.task_id.clone().expect("应带回 task_id");

        let second = chat
            .ask(Guide::Sandbox, "继续", &Cancel::new(), |_| {})
            .await
            .unwrap();
        assert_eq!(second.state, Some(TaskState::Completed));
        assert_eq!(second.text, "续接完成");
        let received = state.received.lock().unwrap().clone();
        assert_eq!(received.len(), 2);
        assert_eq!(
            received[1].1.as_deref(),
            Some(task_id.as_str()),
            "续接要带 task_id"
        );
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 非流式卡片用_return_immediately_与轮询() {
        let (base, _state, handle) = spawn_server(MockExecutor::new(), false).await;
        let mut chat = chat_for(&base);
        let turn = chat
            .ask(Guide::Sandbox, "你好", &Cancel::new(), |_| {})
            .await
            .unwrap();
        // 非流式路径拿到的是任务快照：服务端把两个分片存成两个文本 part，
        // 文本之间按统一约定用换行拼起来。
        assert_eq!(turn.text.replace('\n', ""), "回声：你好");
        assert_eq!(turn.state, Some(TaskState::Completed));
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 套接字存在时直接走_uds_问答() {
        let (socket, state, handle) = spawn_uds_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&socket.to_string_lossy());
        let mut updates = Vec::new();
        let turn = chat
            .ask(Guide::Sandbox, "你好", &Cancel::new(), |update| {
                updates.push(update)
            })
            .await
            .unwrap();
        assert_eq!(turn.text, "回声：你好");
        assert_eq!(turn.state, Some(TaskState::Completed));
        assert_eq!(texts(&updates), ["回声：", "你好"]);
        let received = state.received.lock().unwrap().clone();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].2, "你好");
        handle.abort();
        if let Some(dir) = socket.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 套接字不存在时给出明确错误() {
        let mut chat = Chat::new(A2a {
            socket: "/tmp/irish-no-such-infer.sock".to_string(),
        });
        let error = chat.check(Guide::Local).unwrap_err();
        assert!(matches!(
            error,
            ChatError::MissingSocket {
                guide: Guide::Local
            }
        ));
        assert!(
            error.to_string().contains("IRIS_IRISH__A2A__SOCKET"),
            "实际: {error}"
        );

        let error = chat
            .ask(Guide::Sandbox, "问", &Cancel::new(), |_| {})
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ChatError::MissingSocket {
                guide: Guide::Sandbox
            }
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 远端断开时给出远端错误() {
        let (socket, _state, handle) = spawn_server(MockExecutor::new(), true).await;
        handle.abort();
        let _ = std::fs::remove_file(&socket);
        let mut chat = chat_for(&socket);
        let error = chat
            .ask(Guide::Sandbox, "问", &Cancel::new(), |_| {})
            .await
            .unwrap_err();
        assert!(
            matches!(error, ChatError::MissingSocket { .. }),
            "实际: {error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 单冒号请求只在请求顶层带_boxes_mcp_metadata() {
        let (base, state, handle) = spawn_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&base);
        let dir = PathBuf::from("/tmp").join(format!(
            "irish-boxes-sock-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("boxes.sock");
        std::fs::write(&socket, b"").unwrap();
        let boxes = Boxes {
            socket: socket.to_string_lossy().into_owned(),
            tenant: "iris".to_string(),
        };
        let mcp = sandbox_mcp(&boxes).unwrap();
        chat.ask_with_mcp(Guide::Sandbox, "你好", &[mcp], &Cancel::new(), |_| {})
            .await
            .unwrap();

        assert!(
            state
                .message_metadata
                .lock()
                .unwrap()
                .pop()
                .expect("收到请求")
                .is_none(),
            "iris.mcp 不应写进 Message.metadata，避免随 Task.history 回传"
        );
        let request_metadata = state
            .request_metadata
            .lock()
            .unwrap()
            .pop()
            .expect("收到请求")
            .expect("请求 metadata 应带 iris.mcp");
        let servers = request_metadata
            .get(META_MCP)
            .and_then(serde_json::Value::as_array)
            .expect("iris.mcp 应是 JSON 数组");
        assert_eq!(servers.len(), 1, "实际: {servers:?}");
        let server = &servers[0];
        assert_eq!(server["name"], "boxes");
        assert_eq!(server["transport"], "http");
        assert_eq!(server["url"], "http://localhost/tenants/iris/mcp");
        assert_eq!(server["socket"], socket.to_string_lossy().as_ref());
        assert_eq!(server["prefix_tools"], false);
        assert!(server.get("command").is_none());
        assert!(server.get("args").is_none());
        assert!(server.get("env").is_none());
        handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 双冒号请求只在请求顶层带_irish_本机_mcp_metadata() {
        let (base, state, handle) = spawn_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&base);
        let socket = Path::new("/run/iris/sockets/irish-4f2a9c0d/2b8e71a3.sock");
        let mcp = local_mcp(socket).unwrap();
        chat.ask_with_mcp(Guide::Local, "你好", &[mcp], &Cancel::new(), |_| {})
            .await
            .unwrap();

        assert!(
            state
                .message_metadata
                .lock()
                .unwrap()
                .pop()
                .expect("收到请求")
                .is_none(),
            "iris.mcp 不应写进 Message.metadata，避免随 Task.history 回传"
        );
        let request_metadata = state
            .request_metadata
            .lock()
            .unwrap()
            .pop()
            .expect("收到请求")
            .expect("请求 metadata 应带 iris.mcp");
        let servers = request_metadata
            .get(META_MCP)
            .and_then(serde_json::Value::as_array)
            .expect("iris.mcp 应是 JSON 数组");
        assert_eq!(servers.len(), 1, "实际: {servers:?}");
        let server = &servers[0];
        assert_eq!(server["name"], "irish");
        assert_eq!(server["transport"], "http");
        assert_eq!(server["url"], "http://localhost/mcp");
        assert_eq!(
            server["socket"],
            "/run/iris/sockets/irish-4f2a9c0d/2b8e71a3.sock"
        );
        assert_eq!(server["prefix_tools"], false);
        assert!(server.get("command").is_none());
        assert!(server.get("args").is_none());
        assert!(server.get("env").is_none());
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 没有_mcp_时不设_metadata() {
        let (base, state, handle) = spawn_server(MockExecutor::new(), true).await;
        let mut chat = chat_for(&base);
        chat.ask(Guide::Sandbox, "你好", &Cancel::new(), |_| {})
            .await
            .unwrap();
        assert!(
            state
                .message_metadata
                .lock()
                .unwrap()
                .pop()
                .unwrap()
                .is_none(),
            "没有 MCP 时 Message.metadata 不应出现"
        );
        assert!(
            state
                .request_metadata
                .lock()
                .unwrap()
                .pop()
                .unwrap()
                .is_none(),
            "没有 MCP 时请求 metadata 不应出现"
        );
        handle.abort();
    }

    #[test]
    fn boxes_套接字缺失时给出明确错误() {
        let boxes = Boxes {
            socket: "/nonexistent/boxes-irish-test.sock".to_string(),
            tenant: "iris".to_string(),
        };
        let error = sandbox_mcp(&boxes).unwrap_err().to_string();
        assert!(error.contains("IRIS_IRISH__BOXES__SOCKET"), "实际: {error}");
        assert!(error.contains("iris-boxes"), "实际: {error}");
    }

    #[test]
    fn 服务端不给_context_id_时保留上一次的会话上下文() {
        let mut context_id = Some("ctx-1".to_string());
        let mut task_id = Some("task-1".to_string());
        let turn = Turn {
            text: "好".to_string(),
            reasoning: String::new(),
            state: Some(TaskState::Completed),
            context_id: None,
            task_id: Some("task-2".to_string()),
        };
        remember_turn(&mut context_id, &mut task_id, &turn);
        assert_eq!(
            context_id.as_deref(),
            Some("ctx-1"),
            "缺 contextId 不该把本地会话清掉"
        );
        assert_eq!(task_id, None, "已完成的任务不再续接");

        let turn = Turn {
            context_id: Some("ctx-2".to_string()),
            ..turn
        };
        remember_turn(&mut context_id, &mut task_id, &turn);
        assert_eq!(context_id.as_deref(), Some("ctx-2"));
    }

    /// 流式路径每来一片就发新增的部分，不重发整段（C-17）。
    #[test]
    fn 分片按增量发出不重发整段() {
        let mut emitter_updates = Vec::new();
        {
            let mut on = |update| emitter_updates.push(update);
            let mut emitter = Emitter::new(true, &mut on);
            let events = vec![
                artifact_event("t", "c", "一", false),
                artifact_event("t", "c", "二", true),
                artifact_event("t", "c", "三", true),
            ];
            for event in &events {
                emitter.apply(event);
            }
            // 收尾与流里发的一致：不再补发。
            let reply = core::a2a::Reply {
                parts: vec![Part::text("一二三")],
                ..Default::default()
            };
            emitter.finish(&reply);
        }
        assert_eq!(
            emitter_updates,
            vec![
                Update::Text("一".to_string()),
                Update::Text("二".to_string()),
                Update::Text("三".to_string()),
            ]
        );

        // 服务端整段重发时改成替换，不让旧内容留在屏幕上。
        let mut replaced = Vec::new();
        {
            let mut on = |update| replaced.push(update);
            let mut emitter = Emitter::new(true, &mut on);
            emitter.apply(&artifact_event("t", "c", "半截", false));
            emitter.apply(&artifact_event("t", "c", "另一段", false));
        }
        assert_eq!(
            replaced,
            vec![
                Update::Text("半截".to_string()),
                Update::Replace("另一段".to_string()),
            ]
        );
    }
}
