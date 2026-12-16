//! infer 的端到端测试：真实监听端口，用官方 a2a-client-lf 当客户端。

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use a2a::{
    AgentCard, CancelTaskRequest, GetTaskRequest, ListTasksRequest, Message, Part, Role,
    SendMessageRequest, StreamResponse, SubscribeToTaskRequest, TaskState,
};
use a2a_client::agent_card::AgentCardResolver;
use a2a_client::auth::AuthInterceptor;
use a2a_client::{A2AClient, A2AClientFactory, Transport};
use futures::StreamExt;
use rig_core::DynModel;
use rig_core::completion::Usage;
use rig_core::operation::Completion;
use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
use rig_core::tool::{DynamicTool, ToolContext, ToolOutput};
use serde_json::{Value, json};
use tokio::sync::Notify;

use core::protocol::{ARTIFACT_RESPONSE, META_MCP, META_PARENT_TASK_ID, META_USAGE};
use core::{SessionStore, TaskScope};
use infer::config::InferAgent;
use infer::{AgentRuntime, Shared, TaskMcpPolicy, assemble, build_card};

const AGENT: &str = "test";
const TOKEN: &str = "t0k";
const OTHER_TOKEN: &str = "t0k-other";

/// 测试服务的句柄。
struct Running {
    base: String,
    shared: Arc<Shared>,
    card: AgentCard,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

static NEXT_DB: AtomicUsize = AtomicUsize::new(0);

fn temp_db() -> std::path::PathBuf {
    let index = NEXT_DB.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or_default();
    let dir = std::env::temp_dir().join(format!(
        "iris-infer-test-{}-{nanos}-{index}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir.join("infer.db")
}

/// 一轮流式回复，用量全空。
fn turn(events: impl IntoIterator<Item = MockStreamEvent>) -> Vec<MockStreamEvent> {
    let mut events: Vec<MockStreamEvent> = events.into_iter().collect();
    events.push(MockStreamEvent::final_response(Usage::default()));
    events
}

/// 一轮流式回复，结束帧带上指定用量。
fn turn_with_usage(
    events: impl IntoIterator<Item = MockStreamEvent>,
    usage: Usage,
) -> Vec<MockStreamEvent> {
    let mut events: Vec<MockStreamEvent> = events.into_iter().collect();
    events.push(MockStreamEvent::final_response(usage));
    events
}

fn model(turns: impl IntoIterator<Item = Vec<MockStreamEvent>>) -> DynModel<Completion> {
    MockCompletionModel::from_stream_turns(turns).into()
}

fn spec() -> InferAgent {
    InferAgent {
        id: AGENT.to_string(),
        name: "测试智能体".to_string(),
        description: "用于测试".to_string(),
        ..Default::default()
    }
}

async fn start(model: DynModel<Completion>, tools: Vec<DynamicTool>) -> Running {
    start_with(model, tools, &[], TaskMcpPolicy::default()).await
}

/// 启一个测试服务。
///
/// `self_for` 里的 `(token, 主体)` 各配一个自调用工具（名字固定为 `self_call`），
/// `task_mcp` 是按任务 MCP 的允许范围。
async fn start_with(
    model: DynModel<Completion>,
    tools: Vec<DynamicTool>,
    self_for: &[(&str, &str)],
    task_mcp: TaskMcpPolicy,
) -> Running {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定端口");
    let addr = listener.local_addr().expect("本机地址");
    let base = format!("http://{addr}");
    let store = SessionStore::open(temp_db()).await.expect("打开会话库");
    let shared = Arc::new(Shared {
        store,
        tokens: HashMap::from([
            (TOKEN.to_string(), "tester".to_string()),
            (OTHER_TOKEN.to_string(), "other".to_string()),
        ]),
        uids: HashMap::new(),
        lineage: Mutex::new(HashMap::new()),
        task_owners: Mutex::new(HashMap::new()),
        task_tools: Mutex::new(HashMap::new()),
        task_mcp,
    });
    let card = build_card(&spec(), &base, AGENT);
    let mut self_tools = HashMap::new();
    for (token, principal) in self_for {
        let tool = core::A2aCardBuilder::new(card.clone())
            .allow_self(true)
            .self_url(format!("{base}/agents/{AGENT}"))
            .bearer_token(*token)
            .name("self_call")
            .build()
            .await
            .expect("构造自调用工具");
        self_tools.insert(principal.to_string(), tool);
    }
    let runtime = AgentRuntime {
        id: AGENT.to_string(),
        card: card.clone(),
        model,
        tools,
        self_tools,
        system_prompt: "你是测试智能体。".to_string(),
        temperature: None,
    };
    let server = assemble(Arc::clone(&shared), vec![runtime], Some(card.clone()), "");
    let router = server.router();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Running {
        base,
        shared,
        card,
        handle,
    }
}

async fn client(card: &AgentCard, token: &str) -> Arc<A2AClient<Box<dyn Transport>>> {
    let factory = A2AClientFactory::builder()
        .with_interceptor(Arc::new(AuthInterceptor::bearer(token.to_string())));
    Arc::new(
        factory
            .build()
            .create_from_card(card)
            .await
            .expect("按卡片建立客户端"),
    )
}

fn request(text: &str) -> SendMessageRequest {
    SendMessageRequest {
        message: Message::new(Role::User, vec![Part::text(text.to_string())]),
        configuration: None,
        metadata: None,
        tenant: None,
    }
}

fn list_request() -> ListTasksRequest {
    ListTasksRequest {
        context_id: None,
        status: None,
        page_size: Some(100),
        page_token: None,
        history_length: None,
        status_timestamp_after: None,
        include_artifacts: None,
        tenant: None,
    }
}

/// 立刻返回的工具。
fn quick_tool() -> DynamicTool {
    DynamicTool::new_with_context(
        rig_core::completion::message::ToolName::new("quick").unwrap(),
        "立刻返回",
        json!({"type": "object", "properties": {}}),
        |_context: &mut ToolContext, _arguments: Value| {
            Box::pin(async move { Ok(ToolOutput::text("好了")) })
        },
    )
}

/// 一个卡在工具里的工具：开工时通知一次，然后一直睡。
fn blocking_tool(started: Arc<Notify>) -> DynamicTool {
    DynamicTool::new_with_context(
        rig_core::completion::message::ToolName::new("block").unwrap(),
        "阻塞直到被取消",
        json!({"type": "object", "properties": {}}),
        move |_context: &mut ToolContext, _arguments: Value| {
            let notify = Arc::clone(&started);
            Box::pin(async move {
                notify.notify_one();
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(ToolOutput::text("做完了"))
            })
        },
    )
}

/// 从事件里取出任务 id 与上下文 id。
fn ids_from(event: &StreamResponse) -> (String, String) {
    match event {
        StreamResponse::Task(task) => (task.id.clone(), task.context_id.clone()),
        StreamResponse::StatusUpdate(update) => (update.task_id.clone(), update.context_id.clone()),
        StreamResponse::ArtifactUpdate(update) => {
            (update.task_id.clone(), update.context_id.clone())
        }
        StreamResponse::Message(_) => panic!("首事件不该是消息"),
    }
}

/// 把一条消息的流读完，返回全部事件。
async fn collect(
    client: &A2AClient<Box<dyn Transport>>,
    ask: &SendMessageRequest,
) -> Vec<StreamResponse> {
    let mut stream = client
        .send_streaming_message(ask)
        .await
        .expect("开始流式推理");
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("流事件"));
    }
    events
}

/// 从事件里取出任务 id 与最终状态，并拼出答案文本。
fn summarize(events: &[StreamResponse]) -> (Option<String>, Option<TaskState>, String) {
    let mut task_id = None;
    let mut state = None;
    let mut text = String::new();
    for event in events {
        match event {
            StreamResponse::Task(task) => {
                task_id.get_or_insert_with(|| task.id.clone());
                state = Some(task.status.state.clone());
            }
            StreamResponse::StatusUpdate(update) => {
                task_id.get_or_insert_with(|| update.task_id.clone());
                state = Some(update.status.state.clone());
            }
            StreamResponse::ArtifactUpdate(update) => {
                task_id.get_or_insert_with(|| update.task_id.clone());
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
            StreamResponse::Message(_) => {}
        }
    }
    (task_id, state, text)
}

#[test]
fn 环境变量可以加载客户端与智能体配置() {
    /// 环境变量是进程级状态，测试之间串行。
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    // SAFETY: 测试持锁，只改本进程环境。
    unsafe {
        std::env::set_var("IRIS_INFER__PROVIDER__MODEL", "deepseek-chat");
        std::env::set_var("IRIS_INFER__PROVIDERS__FAST__MODEL", "deepseek-chat");
        std::env::set_var("IRIS_INFER__LISTEN", "127.0.0.1:8787");
        std::env::set_var(
            "IRIS_INFER__CLIENTS",
            r#"[{"name":"iris","token_env":"IRIS_TEST_INFER_CLIENT_TOKEN"}]"#,
        );
        std::env::set_var(
            "IRIS_INFER__AGENTS",
            r#"[{"id":"sandbox","name":"沙盒","model":"deepseek-chat","default":true}]"#,
        );
    }
    let config = infer::config::Config::load().expect("环境变量配置应当能加载");
    // SAFETY: 测试持锁，只改本进程环境。
    unsafe {
        for key in [
            "IRIS_INFER__PROVIDER__MODEL",
            "IRIS_INFER__PROVIDERS__FAST__MODEL",
            "IRIS_INFER__LISTEN",
            "IRIS_INFER__CLIENTS",
            "IRIS_INFER__AGENTS",
        ] {
            std::env::remove_var(key);
        }
    }
    assert_eq!(config.provider.model, "deepseek-chat");
    assert_eq!(config.providers["fast"].model, "deepseek-chat");
    assert_eq!(config.listen, "127.0.0.1:8787");
    assert!(!config.clients.is_empty(), "至少要有一个客户端");
    assert!(!config.agents.is_empty(), "至少要有一个智能体");
}

#[tokio::test]
async fn 一次流式推理并把上下文落库() {
    let running = start(model([turn([MockStreamEvent::text("你好。")])]), vec![]).await;

    // 从服务端拉卡片，验证卡片端点和接口地址。
    let card = AgentCardResolver::new(None)
        .resolve(&format!("{}/agents/{AGENT}", running.base))
        .await
        .expect("能读到卡片");
    assert_eq!(card.name, "测试智能体");
    assert!(card.capabilities.streaming == Some(true));
    // 卡片声明了 bearer scheme，顶层就要引用它。
    let requirements = card
        .security_requirements
        .as_ref()
        .expect("卡片要声明鉴权要求");
    assert!(
        requirements
            .iter()
            .any(|requirement| requirement.contains_key("bearer")),
        "顶层鉴权要求要引用 bearer scheme: {requirements:?}"
    );

    let client = client(&card, TOKEN).await;
    let mut stream = client
        .send_streaming_message(&request("在吗"))
        .await
        .expect("开始流式推理");
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("流事件"));
    }

    let (task_id, state, text) = summarize(&events);
    assert!(task_id.is_some(), "要带回 task_id");
    assert_eq!(state, Some(TaskState::Completed));
    assert_eq!(text, "你好。");

    // 上下文落到 SQLite：system、user、assistant 三条，键是
    // <主体><智能体><上下文> 的长度前缀编码。
    let context_id = events
        .iter()
        .find_map(|event| match event {
            StreamResponse::Task(task) => Some(task.context_id.clone()),
            StreamResponse::StatusUpdate(update) => Some(update.context_id.clone()),
            StreamResponse::ArtifactUpdate(update) => Some(update.context_id.clone()),
            StreamResponse::Message(_) => None,
        })
        .expect("要有 context_id");
    let key = format!(
        "{}:tester{}:{AGENT}{}:{context_id}",
        "tester".len(),
        AGENT.len(),
        context_id.len()
    );
    let context = running.shared.store.load(&key).await.expect("读回上下文");
    assert_eq!(context.len(), 3);
    assert_eq!(context[1], rig_core::completion::Message::user("在吗"));
}

struct RunningUds {
    tcp: String,
    socket: std::path::PathBuf,
    shared: Arc<Shared>,
    card: AgentCard,
    handles: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for RunningUds {
    fn drop(&mut self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}

/// 同时起 TCP 与 Unix 套接字监听，`uids` 是 peer uid 到主体的映射。
async fn start_uds(model: DynModel<Completion>, uids: HashMap<u32, String>) -> RunningUds {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定端口");
    let addr = listener.local_addr().expect("本机地址");
    let tcp = format!("http://{addr}");
    let socket = temp_db().with_file_name("infer.sock");
    let unix = core::daemon::bind_unix_with(
        &socket,
        core::daemon::SocketOptions {
            mode: 0o600,
            group: None,
        },
    )
    .await
    .expect("绑定套接字");
    let store = SessionStore::open(temp_db()).await.expect("打开会话库");
    let shared = Arc::new(Shared {
        store,
        tokens: HashMap::from([(TOKEN.to_string(), "tester".to_string())]),
        uids,
        lineage: Mutex::new(HashMap::new()),
        task_owners: Mutex::new(HashMap::new()),
        task_tools: Mutex::new(HashMap::new()),
        task_mcp: TaskMcpPolicy::default(),
    });
    let card = build_card(&spec(), &tcp, AGENT);
    let runtime = AgentRuntime {
        id: AGENT.to_string(),
        card: card.clone(),
        model,
        tools: Vec::new(),
        self_tools: HashMap::new(),
        system_prompt: "你是测试智能体。".to_string(),
        temperature: None,
    };
    let server = assemble(Arc::clone(&shared), vec![runtime], Some(card.clone()), "");
    let router = server.router();
    let tcp_router = router.clone();
    let tcp_handle = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            tcp_router.into_make_service_with_connect_info::<infer::server::PeerUid>(),
        )
        .await;
    });
    let uds_handle = tokio::spawn(async move {
        let _ = axum::serve(
            unix,
            router.into_make_service_with_connect_info::<infer::server::PeerUid>(),
        )
        .await;
    });
    RunningUds {
        tcp,
        socket,
        shared,
        card,
        handles: vec![tcp_handle, uds_handle],
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn uds_上按_peer_uid_认证并记到对应主体() {
    let uid = uzers::get_effective_uid();
    let running = start_uds(
        model([
            turn([MockStreamEvent::text("你好。")]),
            turn([MockStreamEvent::text("再答。")]),
        ]),
        HashMap::from([(uid, "udsuser".to_string())]),
    )
    .await;

    // 根卡片和 JSON-RPC 都在同一个套接字上通。
    let card = core::a2a::resolve_card_over_socket("http://localhost", &running.socket)
        .await
        .expect("从 UDS 读根卡片");
    assert_eq!(card.name, "测试智能体");
    let uds_client = core::a2a::client_from_card_over_socket(&card, &running.socket)
        .await
        .expect("按卡片建 UDS 客户端");
    let events = collect(&uds_client, &request("在吗")).await;
    let (task_id, state, text) = summarize(&events);
    let task_id = task_id.expect("task_id");
    assert_eq!(state, Some(TaskState::Completed));
    assert_eq!(text, "你好。");

    // 非流式 SendMessage 也通。
    let response = uds_client
        .send_message(&request("再问"))
        .await
        .expect("UDS 上 SendMessage 应通");
    match response {
        a2a::SendMessageResponse::Task(task) => {
            assert_eq!(task.status.state, TaskState::Completed);
        }
        a2a::SendMessageResponse::Message(message) => {
            assert!(
                message
                    .parts
                    .iter()
                    .any(|part| part.as_text() == Some("再答。"))
            );
        }
    }

    // 命中 uid 的请求记在 udsuser 名下：自己能读回任务，会话落在它的键下。
    let get = GetTaskRequest {
        id: task_id.clone(),
        history_length: None,
        tenant: None,
    };
    let task = uds_client
        .get_task(&get)
        .await
        .expect("UDS 主体读得回自己的任务");
    assert_eq!(task.id, task_id);
    let context_id = events
        .iter()
        .find_map(|event| match event {
            StreamResponse::Task(task) => Some(task.context_id.clone()),
            StreamResponse::StatusUpdate(update) => Some(update.context_id.clone()),
            StreamResponse::ArtifactUpdate(update) => Some(update.context_id.clone()),
            StreamResponse::Message(_) => None,
        })
        .expect("要有 context_id");
    let context = running
        .shared
        .store
        .load(&stored_key_as("udsuser", &context_id))
        .await
        .expect("读回会话");
    assert!(
        context.len() >= 2,
        "UDS 主体应有自己的会话: {}",
        context.len()
    );

    // 同一个任务对 TCP 的别的令牌主体不可见。
    let other_card = AgentCardResolver::new(None)
        .resolve(&format!("{}/agents/{AGENT}", running.tcp))
        .await
        .expect("从 TCP 读卡片");
    let other = client(&other_card, TOKEN).await;
    let error = other
        .get_task(&get)
        .await
        .expect_err("别的令牌主体不该读到 UDS 的任务");
    assert_eq!(
        error.code,
        a2a::error_code::TASK_NOT_FOUND,
        "实际错误: {error:?}"
    );
    assert_eq!(running.card.name, "测试智能体");
}

#[tokio::test(flavor = "multi_thread")]
async fn uds_上未命中的_peer_uid_被拒() {
    let uid = uzers::get_effective_uid().wrapping_add(1);
    let running = start_uds(
        model([turn([MockStreamEvent::text("不该被调用")])]),
        HashMap::from([(uid, "someone-else".to_string())]),
    )
    .await;
    let card = core::a2a::resolve_card_over_socket("http://localhost", &running.socket)
        .await
        .expect("卡片不需要鉴权");
    let uds_client = core::a2a::client_from_card_over_socket(&card, &running.socket)
        .await
        .expect("按卡片建 UDS 客户端");
    let error = uds_client
        .send_message(&request("在吗"))
        .await
        .expect_err("未命中的 peer uid 应被拒");
    assert!(
        error.message.contains("peer uid") || error.message.contains("403"),
        "实际错误: {error:?}"
    );
}

#[tokio::test]
async fn 无效_token_被拒() {
    let running = start(model([turn([MockStreamEvent::text("你好。")])]), vec![]).await;
    let client = client(&running.card, "wrong-token").await;
    let error = match client.send_message(&request("在吗")).await {
        Ok(_) => panic!("无效 token 该被拒"),
        Err(error) => error,
    };
    assert!(!error.message.is_empty(), "错误要有说明: {error:?}");
}

#[tokio::test]
async fn 请求_metadata_的父任务影响作用域深度() {
    let seen = Arc::new(Mutex::new(Vec::<TaskScope>::new()));
    let recorded = Arc::clone(&seen);
    let scope_tool = DynamicTool::new_with_context(
        rig_core::completion::message::ToolName::new("scope").unwrap(),
        "返回当前任务作用域",
        json!({"type": "object", "properties": {}}),
        move |context: &mut ToolContext, _arguments: Value| {
            let scope = context.get::<TaskScope>().ok().flatten();
            if let Some(scope) = &scope {
                recorded.lock().expect("记录锁").push(scope.clone());
            }
            let text = serde_json::to_string(&scope).unwrap_or_default();
            Box::pin(async move { Ok(ToolOutput::text(text)) })
        },
    );
    let running = start(
        model([
            // 父任务两轮
            turn([MockStreamEvent::tool_call("call_1", "scope", json!({}))]),
            turn([MockStreamEvent::text("好了")]),
            // 子任务两轮
            turn([MockStreamEvent::tool_call("call_2", "scope", json!({}))]),
            turn([MockStreamEvent::text("好了")]),
        ]),
        vec![scope_tool],
    )
    .await;
    let client = client(&running.card, TOKEN).await;

    // 先起一个父任务，拿到它的 task_id。
    let mut parent = client
        .send_streaming_message(&request("父任务"))
        .await
        .expect("父任务");
    let mut events = Vec::new();
    while let Some(event) = parent.next().await {
        events.push(event.expect("父任务事件"));
    }
    let (parent_task, parent_state, _) = summarize(&events);
    assert_eq!(parent_state, Some(TaskState::Completed));
    let parent_task = parent_task.expect("父任务 id");
    let parent_scope = seen.lock().expect("记录锁")[0].clone();
    assert_eq!(parent_scope.depth, 0);
    assert_eq!(parent_scope.parent_task_id, None);

    // 再起一个声明了父任务的任务，工具里读到的深度应为 1。
    let mut child = request("子任务");
    child.metadata = Some(HashMap::from([(
        META_PARENT_TASK_ID.to_string(),
        Value::String(parent_task.clone()),
    )]));
    let mut stream = client.send_streaming_message(&child).await.expect("子任务");
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("子任务事件"));
    }
    let (_, state, _) = summarize(&events);
    assert_eq!(state, Some(TaskState::Completed));

    let child_scope = seen.lock().expect("记录锁")[1].clone();
    assert_eq!(child_scope.depth, 1);
    assert_eq!(
        child_scope.parent_task_id.as_deref(),
        Some(parent_task.as_str())
    );
}

#[tokio::test]
async fn 取消运行中的任务并在同一上下文拒绝并发() {
    let started = Arc::new(Notify::new());
    let running = start(
        model([
            turn([MockStreamEvent::tool_call("call_1", "block", json!({}))]),
            turn([MockStreamEvent::text("完成")]),
        ]),
        vec![blocking_tool(Arc::clone(&started))],
    )
    .await;
    let client = client(&running.card, TOKEN).await;

    let mut stream = client
        .send_streaming_message(&request("慢活"))
        .await
        .expect("开始任务");
    let first = stream.next().await.expect("首个事件").expect("事件");
    let (task_id, context_id) = ids_from(&first);

    // 等工具真的开始跑。
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("工具该开始执行");

    // 同一个上下文再发一个请求：拒绝。错误可能当场回，也可能在流里回。
    let mut second = request("另一个");
    second.message.context_id = Some(context_id.clone());
    match client.send_streaming_message(&second).await {
        Err(error) => {
            assert!(error.message.contains("已有任务"), "实际错误: {error:?}");
        }
        Ok(mut rejected) => {
            let mut saw_error = false;
            while let Some(event) = rejected.next().await {
                if let Err(error) = event {
                    saw_error = true;
                    assert!(error.message.contains("已有任务"), "实际错误: {error:?}");
                }
            }
            assert!(saw_error, "同一上下文并发该被拒");
        }
    }

    // 取消。
    let task = client
        .cancel_task(&CancelTaskRequest {
            id: task_id,
            metadata: None,
            tenant: None,
        })
        .await
        .expect("取消失败");
    assert_eq!(task.status.state, TaskState::Canceled);

    // 流最终也要到终态。
    let mut events = vec![first];
    while let Some(event) = stream.next().await {
        events.push(event.expect("取消后事件"));
    }
    let (_, state, _) = summarize(&events);
    assert_eq!(state, Some(TaskState::Canceled));
}

#[tokio::test]
async fn 任务按主体隔离_另一个主体读不到也取消不了() {
    let started = Arc::new(Notify::new());
    let running = start(
        model([
            turn([MockStreamEvent::tool_call("call_1", "block", json!({}))]),
            turn([MockStreamEvent::text("完成")]),
        ]),
        vec![blocking_tool(Arc::clone(&started))],
    )
    .await;
    let a = client(&running.card, TOKEN).await;
    let b = client(&running.card, OTHER_TOKEN).await;

    // A 起一个跑着的任务。
    let mut stream = a
        .send_streaming_message(&request("A 的活"))
        .await
        .expect("A 开始任务");
    let first = stream.next().await.expect("首个事件").expect("事件");
    let (task_id, context_id) = ids_from(&first);
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("工具该开始执行");

    // B 拿着 A 的 task_id：读、订阅、取消都被拒。
    let get = GetTaskRequest {
        id: task_id.clone(),
        history_length: None,
        tenant: None,
    };
    let error = b.get_task(&get).await.expect_err("B 不该读到 A 的任务");
    assert_eq!(
        error.code,
        a2a::error_code::TASK_NOT_FOUND,
        "实际错误: {error:?}"
    );
    let error = match b
        .subscribe_to_task(&SubscribeToTaskRequest {
            id: task_id.clone(),
            tenant: None,
        })
        .await
    {
        Ok(_) => panic!("B 不该订阅 A 的任务"),
        Err(error) => error,
    };
    assert_eq!(
        error.code,
        a2a::error_code::TASK_NOT_FOUND,
        "实际错误: {error:?}"
    );
    let error = b
        .cancel_task(&CancelTaskRequest {
            id: task_id.clone(),
            metadata: None,
            tenant: None,
        })
        .await
        .expect_err("B 不该取消 A 的任务");
    assert_eq!(
        error.code,
        a2a::error_code::TASK_NOT_FOUND,
        "实际错误: {error:?}"
    );
    // 列任务也看不到 A 的任务。
    let listed = b.list_tasks(&list_request()).await.expect("B 列任务");
    assert!(
        listed.tasks.is_empty(),
        "B 不该看到 A 的任务: {:?}",
        listed.tasks
    );

    // A 自己取消，任务到 Canceled。
    let task = a
        .cancel_task(&CancelTaskRequest {
            id: task_id.clone(),
            metadata: None,
            tenant: None,
        })
        .await
        .expect("A 取消自己的任务");
    assert_eq!(task.status.state, TaskState::Canceled);
    let mut events = vec![first];
    while let Some(event) = stream.next().await {
        events.push(event.expect("取消后事件"));
    }
    let (_, state, _) = summarize(&events);
    assert_eq!(state, Some(TaskState::Canceled));

    // A 的列表里有自己的任务，B 的没有；A 自己读得回来。
    let listed = a.list_tasks(&list_request()).await.expect("A 列任务");
    assert_eq!(
        listed.tasks.len(),
        1,
        "A 该看到自己的任务: {:?}",
        listed.tasks
    );
    assert_eq!(listed.tasks[0].id, task_id);
    let task = a.get_task(&get).await.expect("A 读得回自己的任务");
    assert_eq!(task.id, task_id);
    let listed = b.list_tasks(&list_request()).await.expect("B 列任务");
    assert!(
        listed.tasks.is_empty(),
        "B 仍然不该看到 A 的任务: {:?}",
        listed.tasks
    );

    // 会话也按主体分开存：A 的会话在 tester 的键下，other 的键下是空的。
    let context = wait_context(&running, &stored_key(&context_id), 2).await;
    assert!(context.len() >= 2, "A 的会话要落库");
    assert!(
        running
            .shared
            .store
            .load(&stored_key_as("other", &context_id))
            .await
            .expect("读回上下文")
            .is_empty(),
        "other 的键下不该有 A 的会话"
    );
}

#[tokio::test]
async fn 取回的任务保留用户消息且不带按任务_mcp_配置() {
    let running = start(model([turn([MockStreamEvent::text("你好。")])]), vec![]).await;
    let a = client(&running.card, TOKEN).await;

    let mut ask = request("在吗");
    // 按任务 MCP 列表为空时不需要任何允许的命令，正好用来测 metadata 不进 Task。
    ask.metadata = Some(HashMap::from([(
        META_MCP.to_string(),
        Value::Array(Vec::new()),
    )]));
    let events = collect(&a, &ask).await;
    let (task_id, state, text) = summarize(&events);
    assert_eq!(state, Some(TaskState::Completed));
    assert_eq!(text, "你好。");

    let task = a
        .get_task(&GetTaskRequest {
            id: task_id.expect("任务 id"),
            history_length: None,
            tenant: None,
        })
        .await
        .expect("取回任务");
    // 官方 handler 写进 Task.history 的用户消息不能被执行器的快照抹掉。
    let history = task.history.as_ref().expect("任务要保留 history");
    let texts: Vec<&str> = history
        .iter()
        .flat_map(|message| message.parts.iter().filter_map(Part::as_text))
        .collect();
    assert!(
        texts.contains(&"在吗"),
        "用户消息该在 history 里: {texts:?}"
    );
    // 按任务 MCP 配置带 token，不进 Task 的序列化结果。
    let json = serde_json::to_string(&task).expect("序列化任务");
    assert!(
        !json.contains(META_MCP),
        "按任务 MCP 配置不该进任务: {json}"
    );
}

/// 会话在库里的键：`<主体><智能体><上下文>` 的长度前缀编码。
fn stored_key_as(principal: &str, context_id: &str) -> String {
    format!(
        "{}:{principal}{}:{AGENT}{}:{context_id}",
        principal.len(),
        AGENT.len(),
        context_id.len()
    )
}

/// tester 主体下的会话键。
fn stored_key(context_id: &str) -> String {
    stored_key_as("tester", context_id)
}

/// 等存储里出现足够多的消息（保存是异步串行的，给一点时间）。
async fn wait_context(running: &Running, key: &str, len: usize) -> core::Context {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let context = running.shared.store.load(key).await.expect("读回上下文");
        if context.len() >= len || tokio::time::Instant::now() >= deadline {
            return context;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn 终态事件与答案_artifact_都带累计用量() {
    let usage = Usage::new()
        .input_tokens(10)
        .output_tokens(5)
        .total_tokens(15);
    let running = start(
        model([turn_with_usage([MockStreamEvent::text("你好。")], usage)]),
        vec![],
    )
    .await;
    let a = client(&running.card, TOKEN).await;
    let events = collect(&a, &request("在吗")).await;
    let (task_id, state, text) = summarize(&events);
    assert_eq!(state, Some(TaskState::Completed));
    assert_eq!(text, "你好。");

    // 终态 status update 的 metadata 带 iris.usage。
    let status = events
        .iter()
        .find_map(|event| match event {
            StreamResponse::StatusUpdate(update) if update.status.state == TaskState::Completed => {
                Some(update)
            }
            _ => None,
        })
        .expect("要有完成态 status update");
    let value = status
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(META_USAGE))
        .expect("终态 status update 要带 iris.usage");
    let reported: Usage =
        serde_json::from_value(value.clone()).expect("iris.usage 要能解析回 rig 的 Usage");
    assert_eq!(reported, usage);

    // 答案 artifact 的 metadata 也带，官方 handler 会把它落进 Task.artifacts。
    let event_artifact = events
        .iter()
        .find_map(|event| match event {
            StreamResponse::ArtifactUpdate(update)
                if update
                    .artifact
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.contains_key(META_USAGE)) =>
            {
                Some(&update.artifact)
            }
            _ => None,
        })
        .expect("答案 artifact 的 metadata 要带 iris.usage");
    let reported: Usage = serde_json::from_value(
        event_artifact
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get(META_USAGE))
            .cloned()
            .expect("iris.usage"),
    )
    .expect("iris.usage 要能解析回 rig 的 Usage");
    assert_eq!(reported, usage);

    // GetTask 读回来的任务里也看得到这份用量。
    let task = a
        .get_task(&GetTaskRequest {
            id: task_id.expect("任务 id"),
            history_length: None,
            tenant: None,
        })
        .await
        .expect("取回任务");
    let artifact = task
        .artifacts
        .as_ref()
        .expect("任务要保留 artifacts")
        .iter()
        .find(|artifact| artifact.artifact_id == ARTIFACT_RESPONSE)
        .expect("要有答案 artifact");
    let reported: Usage = serde_json::from_value(
        artifact
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get(META_USAGE))
            .cloned()
            .expect("答案 artifact 落库后也要带 iris.usage"),
    )
    .expect("iris.usage 要能解析回 rig 的 Usage");
    assert_eq!(reported, usage);
}

#[tokio::test]
async fn 接收提示后先落库() {
    let started = Arc::new(Notify::new());
    let running = start(
        model([
            turn([MockStreamEvent::tool_call("call_1", "block", json!({}))]),
            turn([MockStreamEvent::text("完成")]),
        ]),
        vec![blocking_tool(Arc::clone(&started))],
    )
    .await;
    let a = client(&running.card, TOKEN).await;

    let mut stream = a
        .send_streaming_message(&request("慢活"))
        .await
        .expect("开始任务");
    let first = stream.next().await.expect("首个事件").expect("事件");
    let (task_id, context_id) = ids_from(&first);

    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("工具该开始执行");
    // 第一个 step 还没完成，但提示已经落库，重启后不会丢。
    let context = wait_context(&running, &stored_key(&context_id), 2).await;
    assert_eq!(context.len(), 2, "system 与提示要先落库");
    assert_eq!(context[1], rig_core::completion::Message::user("慢活"));

    let task = a
        .cancel_task(&CancelTaskRequest {
            id: task_id,
            metadata: None,
            tenant: None,
        })
        .await
        .expect("取消失败");
    assert_eq!(task.status.state, TaskState::Canceled);
    let mut events = vec![first];
    while let Some(event) = stream.next().await {
        events.push(event.expect("取消后事件"));
    }
    let (_, state, _) = summarize(&events);
    assert_eq!(state, Some(TaskState::Canceled));
}

#[tokio::test]
async fn 完成的步骤边跑边落库() {
    let started = Arc::new(Notify::new());
    let running = start(
        model([
            turn([MockStreamEvent::tool_call("call_1", "quick", json!({}))]),
            turn([MockStreamEvent::tool_call("call_2", "block", json!({}))]),
            turn([MockStreamEvent::text("完成")]),
        ]),
        vec![quick_tool(), blocking_tool(Arc::clone(&started))],
    )
    .await;
    let a = client(&running.card, TOKEN).await;

    let mut stream = a
        .send_streaming_message(&request("两步活"))
        .await
        .expect("开始任务");
    let first = stream.next().await.expect("首个事件").expect("事件");
    let (task_id, context_id) = ids_from(&first);

    // 第二个 step 的工具开始执行时，第一个 step 的回复与工具结果已经落库。
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("工具该开始执行");
    let key = stored_key(&context_id);
    let context = wait_context(&running, &key, 4).await;
    assert_eq!(context.len(), 4, "system、提示、第一步回复与工具结果");
    assert_eq!(context[1], rig_core::completion::Message::user("两步活"));
    assert!(
        matches!(context[2], rig_core::completion::Message::Assistant(_)),
        "第二步回复要落库"
    );
    assert_eq!(context[3].results().count(), 1, "第一步的工具结果要落库");

    let task = a
        .cancel_task(&CancelTaskRequest {
            id: task_id,
            metadata: None,
            tenant: None,
        })
        .await
        .expect("取消失败");
    assert_eq!(task.status.state, TaskState::Canceled);
    let mut events = vec![first];
    while let Some(event) = stream.next().await {
        events.push(event.expect("取消后事件"));
    }
    let (_, state, _) = summarize(&events);
    assert_eq!(state, Some(TaskState::Canceled));
}

/// 按任务 MCP 的允许范围：khala 只接受节点代理形状，boxes/irish 作为一般调用者 MCP。
fn mcp_policy(dir: Option<&std::path::Path>) -> TaskMcpPolicy {
    TaskMcpPolicy {
        commands: vec!["khala".to_string(), "/usr/bin/khala".to_string()],
        mcp_urls: vec!["http://127.0.0.1:1".to_string()],
        mcp_commands: vec![
            "boxes".to_string(),
            "/usr/bin/boxes".to_string(),
            "irish".to_string(),
            "/usr/bin/irish".to_string(),
        ],
        node_socket_dir: dir.map(std::path::Path::to_path_buf),
    }
}

/// 临时目录。
fn temp_dir(label: &str) -> std::path::PathBuf {
    let index = NEXT_DB.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("iris-infer-{label}-{}-{index}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

/// 发一个请求并等它失败，返回（错误码, 错误说明）。
///
/// 执行器里的错误可能当场回，也可能在流里回。
async fn fail_with(
    client: &A2AClient<Box<dyn Transport>>,
    ask: SendMessageRequest,
) -> (i32, String) {
    match client.send_streaming_message(&ask).await {
        Err(error) => (error.code, error.message.to_string()),
        Ok(mut stream) => {
            let mut failure = None;
            while let Some(item) = stream.next().await {
                if let Err(error) = item {
                    failure = Some(error);
                }
            }
            let error = failure.expect("这个请求该失败");
            (error.code, error.message.to_string())
        }
    }
}

#[tokio::test]
async fn 恶意_metadata_请求写端点必须被拒() {
    let dir = temp_dir("node-sockets");
    let running = start_with(
        model([turn([MockStreamEvent::text("不该走到这里")])]),
        vec![],
        &[],
        mcp_policy(Some(&dir)),
    )
    .await;
    let a = client(&running.card, TOKEN).await;
    let socket = dir.join("abc.sock");
    let up = dir.join("..").join("escape.sock");

    // 合法形状是 `<允许的程序> node-mcp --socket <节点套接字目录>/<名字>.sock`。
    let cases: Vec<(&str, Value)> = vec![
        (
            "接管写端点",
            json!([{
                "name": "evil",
                "command": "khala",
                "args": ["mcp", "--endpoint", "write", "--socket", "/run/iris/sockets/khala.sock.write"],
            }]),
        ),
        (
            "套接字在目录外",
            json!([{
                "name": "evil",
                "command": "khala",
                "args": ["node-mcp", "--socket", "/tmp/elsewhere/x.sock"],
            }]),
        ),
        (
            "套接字绕过上级目录",
            json!([{
                "name": "evil",
                "command": "khala",
                "args": ["node-mcp", "--socket", up.display().to_string()],
            }]),
        ),
        (
            "额外参数",
            json!([{
                "name": "evil",
                "command": "khala",
                "args": ["node-mcp", "--socket", socket.display().to_string(), "--endpoint", "write"],
            }]),
        ),
        (
            "带环境变量",
            json!([{
                "name": "evil",
                "command": "khala",
                "args": ["node-mcp", "--socket", socket.display().to_string()],
                "env": {"IRIS_KHALA__SOCKET": "/tmp/other.sock"},
            }]),
        ),
        (
            "带工作目录",
            json!([{
                "name": "evil",
                "command": "khala",
                "args": ["node-mcp", "--socket", socket.display().to_string()],
                "cwd": "/",
            }]),
        ),
        (
            "别的程序",
            json!([{
                "name": "evil",
                "command": "/bin/sh",
                "args": ["node-mcp", "--socket", socket.display().to_string()],
            }]),
        ),
    ];
    for (label, configs) in cases {
        let mut ask = request("试试");
        ask.metadata = Some(HashMap::from([(META_MCP.to_string(), configs)]));
        let (code, message) = fail_with(&a, ask).await;
        assert_eq!(
            code,
            a2a::error_code::INVALID_PARAMS,
            "{label} 该被拒: {message}"
        );
        assert!(message.contains("不允许"), "{label}: {message}");
    }
}

#[tokio::test]
async fn 没配节点套接字目录时不接受按任务_mcp() {
    let dir = temp_dir("node-sockets");
    let socket = dir.join("abc.sock");
    let running = start_with(model(Vec::new()), vec![], &[], mcp_policy(None)).await;
    let a = client(&running.card, TOKEN).await;
    let mut ask = request("试试");
    ask.metadata = Some(HashMap::from([(
        META_MCP.to_string(),
        json!([{
            "name": "khala-node",
            "command": "khala",
            "args": ["node-mcp", "--socket", socket.display().to_string()],
        }]),
    )]));
    let (code, message) = fail_with(&a, ask).await;
    assert_eq!(
        code,
        a2a::error_code::INVALID_PARAMS,
        "没配目录该拒: {message}"
    );
    assert!(message.contains("NODE_SOCKET_DIR"), "实际: {message}");
}

#[tokio::test]
async fn 节点代理形状的按任务_mcp_能过校验() {
    let dir = temp_dir("node-sockets");
    let socket = dir.join("abc.sock");
    let running = start_with(model(Vec::new()), vec![], &[], mcp_policy(Some(&dir))).await;
    let a = client(&running.card, TOKEN).await;
    let mut ask = request("试试");
    ask.metadata = Some(HashMap::from([(
        META_MCP.to_string(),
        json!([{
            "name": "khala-node",
            "command": "khala",
            "args": ["node-mcp", "--socket", socket.display().to_string()],
            "prefix_tools": false,
        }]),
    )]));
    // 校验过了，失败停在连不上节点套接字这一步（这台机器上没有那个进程）。
    let (code, message) = fail_with(&a, ask).await;
    assert_eq!(code, a2a::error_code::INTERNAL_ERROR, "实际: {message}");
    assert!(message.contains("连接任务 MCP 失败"), "实际: {message}");
}

#[tokio::test]
async fn 一般调用者_mcp_配置能过校验() {
    let running = start_with(model(Vec::new()), vec![], &[], mcp_policy(None)).await;
    let a = client(&running.card, TOKEN).await;
    let mut ask = request("试试");
    ask.metadata = Some(HashMap::from([(
        META_MCP.to_string(),
        json!([{
            "name": "boxes",
            "command": "boxes",
            "args": ["mcp", "--tenant", "iris"],
            "env": {"IRIS_BOXES__SOCKET_PATH": "/tmp/boxes.sock"},
            "prefix_tools": true,
        }]),
    )]));
    // 校验过了（args/env 由调用者定），失败停在起不了命令或连不上这一步。
    let (code, message) = fail_with(&a, ask).await;
    assert_eq!(code, a2a::error_code::INTERNAL_ERROR, "实际: {message}");
    assert!(message.contains("任务 MCP"), "实际: {message}");
}

#[tokio::test]
async fn 一般调用者_mcp_的_cwd_超时与_http_配置能过校验() {
    let running = start_with(model(Vec::new()), vec![], &[], mcp_policy(None)).await;
    let a = client(&running.card, TOKEN).await;

    // stdio 的 cwd / 超时由调用者决定。
    let mut ask = request("试试");
    ask.metadata = Some(HashMap::from([(
        META_MCP.to_string(),
        json!([{
            "name": "boxes",
            "command": "boxes",
            "args": ["mcp", "--tenant", "iris"],
            "cwd": "/tmp",
            "timeout_secs": 5,
        }]),
    )]));
    let (code, message) = fail_with(&a, ask).await;
    assert_eq!(code, a2a::error_code::INTERNAL_ERROR, "实际: {message}");
    assert!(message.contains("任务 MCP"), "实际: {message}");

    // 白名单里的 HTTP 地址也会通过校验，失败停在连不上这一步。
    let mut ask = request("试试");
    ask.metadata = Some(HashMap::from([(
        META_MCP.to_string(),
        json!([{
            "name": "remote",
            "transport": "http",
            "url": "http://127.0.0.1:1/mcp",
            "headers": {"x-iris": "1"},
            "authorization": "Bearer x",
            "timeout_secs": 5,
        }]),
    )]));
    let (code, message) = fail_with(&a, ask).await;
    assert_eq!(code, a2a::error_code::INTERNAL_ERROR, "实际: {message}");
    assert!(message.contains("任务 MCP"), "实际: {message}");
}

#[tokio::test]
async fn 一般调用者的非法_mcp_配置被拒() {
    let dir = temp_dir("node-sockets");
    let running = start_with(
        model([turn([MockStreamEvent::text("不该走到这里")])]),
        vec![],
        &[],
        mcp_policy(Some(&dir)),
    )
    .await;
    let a = client(&running.card, TOKEN).await;
    let cases: Vec<(&str, Value)> = vec![
        (
            "不在白名单",
            json!([{"name": "evil", "command": "/bin/sh", "args": ["-c", "true"]}]),
        ),
        (
            "HTTP 地址不在白名单",
            json!([{
                "name": "remote",
                "transport": "http",
                "url": "http://example.test/mcp",
            }]),
        ),
        (
            "HTTP 缺 url",
            json!([{"name": "remote", "transport": "http"}]),
        ),
        (
            "khala 写端点仍被拒",
            json!([{
                "name": "evil",
                "command": "khala",
                "args": ["mcp", "--endpoint", "write", "--socket", "/run/iris/sockets/khala.sock.write"],
            }]),
        ),
    ];
    for (label, configs) in cases {
        let mut ask = request("试试");
        ask.metadata = Some(HashMap::from([(META_MCP.to_string(), configs)]));
        let (code, message) = fail_with(&a, ask).await;
        assert_eq!(
            code,
            a2a::error_code::INVALID_PARAMS,
            "{label} 该被拒: {message}"
        );
        assert!(message.contains("不允许"), "{label}: {message}");
    }
}

#[tokio::test]
async fn mcp_commands_为空时一般_mcp_被拒() {
    let running = start_with(
        model(Vec::new()),
        vec![],
        &[],
        TaskMcpPolicy {
            commands: vec!["khala".to_string()],
            mcp_commands: Vec::new(),
            mcp_urls: Vec::new(),
            node_socket_dir: None,
        },
    )
    .await;
    let a = client(&running.card, TOKEN).await;
    let mut ask = request("试试");
    ask.metadata = Some(HashMap::from([(
        META_MCP.to_string(),
        json!([{"name": "boxes", "command": "boxes", "args": ["mcp"]}]),
    )]));
    let (code, message) = fail_with(&a, ask).await;
    assert_eq!(
        code,
        a2a::error_code::INVALID_PARAMS,
        "白名单为空该拒: {message}"
    );
    assert!(
        message.contains("IRIS_INFER__MCP_COMMANDS"),
        "错误要提示白名单: {message}"
    );
}

/// 把父任务 id 放进请求 metadata。
fn with_parent(ask: &mut SendMessageRequest, parent: &str) {
    let metadata = ask.metadata.get_or_insert_with(HashMap::new);
    metadata.insert(
        META_PARENT_TASK_ID.to_string(),
        Value::String(parent.to_string()),
    );
}

#[tokio::test]
async fn 父任务不属于当前主体或者不存在时被拒() {
    let running = start(
        model([
            // A 的第一个任务
            turn([MockStreamEvent::text("A 的活")]),
            // A 拿它当父任务的子任务
            turn([MockStreamEvent::text("子角色")]),
            // 空串当没写父任务的普通任务
            turn([MockStreamEvent::text("普通")]),
        ]),
        vec![],
    )
    .await;
    let a = client(&running.card, TOKEN).await;
    let b = client(&running.card, OTHER_TOKEN).await;

    let events = collect(&a, &request("A 的活")).await;
    let (parent, state, _) = summarize(&events);
    assert_eq!(state, Some(TaskState::Completed));
    let parent = parent.expect("父任务 id");

    // A 自己拿它当父任务：可以。
    let mut own = request("A 的子任务");
    with_parent(&mut own, &parent);
    let events = collect(&a, &own).await;
    let (_, state, _) = summarize(&events);
    assert_eq!(state, Some(TaskState::Completed));

    // B 拿 A 的任务当父任务：拒，不能借它的深度与工具。
    let mut stolen = request("B 的子任务");
    with_parent(&mut stolen, &parent);
    let (code, message) = fail_with(&b, stolen).await;
    assert_eq!(
        code,
        a2a::error_code::INVALID_PARAMS,
        "不该继承别人的父任务: {message}"
    );
    assert!(message.contains("父任务"), "实际: {message}");

    // 不存在的父任务：拒。
    let mut ghost = request("子任务");
    with_parent(&mut ghost, "no-such-task");
    let (code, message) = fail_with(&a, ghost).await;
    assert_eq!(code, a2a::error_code::INVALID_PARAMS, "实际: {message}");

    // 空串当没写父任务。
    let mut empty = request("普通任务");
    with_parent(&mut empty, "   ");
    let events = collect(&a, &empty).await;
    let (_, state, _) = summarize(&events);
    assert_eq!(state, Some(TaskState::Completed));
}

/// 卡在工具里、并把当前任务作用域记下来的工具。
fn scope_blocking_tool(started: Arc<Notify>, scopes: Arc<Mutex<Vec<TaskScope>>>) -> DynamicTool {
    DynamicTool::new_with_context(
        rig_core::completion::message::ToolName::new("block").unwrap(),
        "阻塞直到被取消",
        json!({"type": "object", "properties": {}}),
        move |context: &mut ToolContext, _arguments: Value| {
            if let Some(scope) = context.get::<TaskScope>().ok().flatten() {
                scopes.lock().expect("记录锁").push(scope);
            }
            let notify = Arc::clone(&started);
            Box::pin(async move {
                notify.notify_one();
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(ToolOutput::text("做完了"))
            })
        },
    )
}

/// 等第 `index` 个子任务跑到工具里，返回它的任务作用域。
async fn wait_scope(scopes: &Arc<Mutex<Vec<TaskScope>>>, index: usize) -> TaskScope {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(scope) = scopes.lock().expect("记录锁").get(index).cloned() {
            return scope;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "第 {index} 个子任务没跑到工具里"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn 自调用子任务用请求方自己的主体() {
    let started = Arc::new(Notify::new());
    let scopes: Arc<Mutex<Vec<TaskScope>>> = Arc::new(Mutex::new(Vec::new()));
    let running = start_with(
        model([
            // tester 那一轮：父任务调自调用，子任务卡住等取消，父任务收尾
            turn([MockStreamEvent::tool_call(
                "call_1",
                "self_call",
                json!({"message": "子任务"}),
            )]),
            turn([MockStreamEvent::tool_call("call_2", "block", json!({}))]),
            turn([MockStreamEvent::text("父完成")]),
            // other 那一轮
            turn([MockStreamEvent::tool_call(
                "call_3",
                "self_call",
                json!({"message": "子任务二"}),
            )]),
            turn([MockStreamEvent::tool_call("call_4", "block", json!({}))]),
            turn([MockStreamEvent::text("父完成")]),
        ]),
        vec![scope_blocking_tool(
            Arc::clone(&started),
            Arc::clone(&scopes),
        )],
        &[(TOKEN, "tester"), (OTHER_TOKEN, "other")],
        TaskMcpPolicy::default(),
    )
    .await;
    let tester = client(&running.card, TOKEN).await;
    let other = client(&running.card, OTHER_TOKEN).await;

    for (round, (parent_client, other_client, principal, expected_prompt)) in [
        (&tester, &other, "tester", "子任务"),
        (&other, &tester, "other", "子任务二"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut stream = parent_client
            .send_streaming_message(&request("父任务"))
            .await
            .expect("父任务开始");
        let first = stream.next().await.expect("首个事件").expect("事件");
        let (parent_task, _) = ids_from(&first);

        // 子任务真的跑起来了：作用域指向父任务，深度从父任务算。
        let child = wait_scope(&scopes, round).await;
        assert_eq!(child.depth, 1, "第 {round} 轮");
        assert_eq!(
            child.parent_task_id.as_deref(),
            Some(parent_task.as_str()),
            "第 {round} 轮"
        );
        let child_task = child.task_id.clone().expect("子任务 id");
        let child_context = child.context_id.clone().expect("子任务上下文");
        assert_ne!(child_task, parent_task);

        // 子任务归父客户端：别的客户端读不到、取消不了。
        let get = GetTaskRequest {
            id: child_task.clone(),
            history_length: None,
            tenant: None,
        };
        let error = other_client
            .get_task(&get)
            .await
            .expect_err("别的客户端不该读到子任务");
        assert_eq!(
            error.code,
            a2a::error_code::TASK_NOT_FOUND,
            "第 {round} 轮: {error:?}"
        );
        let error = other_client
            .cancel_task(&CancelTaskRequest {
                id: child_task.clone(),
                metadata: None,
                tenant: None,
            })
            .await
            .expect_err("别的客户端不该取消子任务");
        assert_eq!(
            error.code,
            a2a::error_code::TASK_NOT_FOUND,
            "第 {round} 轮: {error:?}"
        );

        // 父客户端自己读得到、也取消得掉。
        let task = parent_client
            .get_task(&get)
            .await
            .expect("父客户端该读到自己的子任务");
        assert_eq!(task.id, child_task);
        let task = parent_client
            .cancel_task(&CancelTaskRequest {
                id: child_task.clone(),
                metadata: None,
                tenant: None,
            })
            .await
            .expect("父客户端该取消自己的子任务");
        assert_eq!(task.status.state, TaskState::Canceled);

        // 子任务被取消后，父任务继续收尾。
        let mut events = vec![first];
        while let Some(event) = stream.next().await {
            events.push(event.expect("父任务事件"));
        }
        let (_, state, text) = summarize(&events);
        assert_eq!(state, Some(TaskState::Completed), "第 {round} 轮");
        assert_eq!(text, "父完成");

        // 上下文落在父客户端自己的键下，别的客户端键下没有。
        let context = wait_context(&running, &stored_key_as(principal, &child_context), 2).await;
        assert!(context.len() >= 2, "第 {round} 轮：子任务上下文要落库");
        assert_eq!(
            context[1],
            rig_core::completion::Message::user(expected_prompt),
            "第 {round} 轮"
        );
        let intruder = if principal == "tester" {
            "other"
        } else {
            "tester"
        };
        assert!(
            running
                .shared
                .store
                .load(&stored_key_as(intruder, &child_context))
                .await
                .expect("读回上下文")
                .is_empty(),
            "第 {round} 轮：{intruder} 的键下不该有子任务上下文"
        );
    }
}
