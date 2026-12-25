//! infer 的端到端测试：用官方 a2a-client-lf 调本机路由，并验证对外 HTTP 入口的
//! 鉴权、卡片增删改查与 boxes 注入（测试用临时 TCP，产品运行时本机入口只监听
//! UDS、不做鉴权）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use a2a::{
    AgentCard, GetTaskRequest, Message, Part, Role, SendMessageRequest, StreamResponse,
    TRANSPORT_PROTOCOL_HTTP_JSON, TRANSPORT_PROTOCOL_JSONRPC, TaskState,
};
use a2a_client::agent_card::AgentCardResolver;
use a2a_client::auth::AuthInterceptor;
use a2a_client::{A2AClient, A2AClientFactory, Transport};
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use futures::StreamExt;
use rig_core::DynModel;
use rig_core::completion::Usage;
use rig_core::completion::message::ToolName;
use rig_core::operation::Completion;
use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
use rig_core::tool::{DynamicTool, ToolOutput};
use serde_json::{Value, json};
use tower::ServiceExt;

use core::SessionStore;
use core::protocol::META_MCP;
use infer::cards::RegistryOptions;
use infer::config::InferAgent;
use infer::executor::{NO_PRINCIPAL, session_key};
use infer::{ExternalAuth, Registry, Shared, agents_router, external_router};

const AGENT: &str = "test";
const TOKEN: &str = "s3cret-token";
static NEXT_DB: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let index = NEXT_DB.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or_default();
    let dir = std::path::PathBuf::from("/tmp").join(format!(
        "iris-infer-test-{}-{nanos}-{index}-{label}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

fn turn(events: impl IntoIterator<Item = MockStreamEvent>) -> Vec<MockStreamEvent> {
    let mut events: Vec<MockStreamEvent> = events.into_iter().collect();
    events.push(MockStreamEvent::final_response(Usage::default()));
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

struct Running {
    base: String,
    shared: Arc<Shared>,
    router: Router,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// 用 mock 模型建一个卡片注册表；`seed` 是初始补种的卡片。
async fn open_registry(
    dir: &Path,
    base: &str,
    model: DynModel<Completion>,
    tools: Vec<DynamicTool>,
    seed: Vec<InferAgent>,
) -> (Arc<Registry>, Arc<Shared>) {
    open_registry_with_socket(
        dir,
        base,
        Path::new("/tmp/unused-infer.sock"),
        model,
        tools,
        seed,
    )
    .await
}

/// 同 [`open_registry`]，但把本机 UDS 路径交给卡片（`allow_self` 的自调用工具走它）。
async fn open_registry_with_socket(
    dir: &Path,
    base: &str,
    socket: &Path,
    model: DynModel<Completion>,
    tools: Vec<DynamicTool>,
    seed: Vec<InferAgent>,
) -> (Arc<Registry>, Arc<Shared>) {
    let store = SessionStore::open(dir.join("infer.db"))
        .await
        .expect("打开会话库");
    let shared = Arc::new(Shared::new(store, Some(256)));
    let model = Arc::new(move |_reference: &str| Ok(model.clone()));
    let registry = Registry::open(RegistryOptions {
        store_path: dir.join("cards.db"),
        seed,
        base: base.to_string(),
        socket: socket.to_path_buf(),
        tools,
        model,
        shared: Arc::clone(&shared),
        provider_key_file: dir.join("provider.key"),
        runtime_provider: Arc::new(std::sync::RwLock::new(None)),
    })
    .await
    .expect("打开卡片注册表");
    (registry, shared)
}

/// 起一个只跑本机路由（无鉴权、无卡片 CRUD）的 TCP 服务。
async fn start(model: DynModel<Completion>, tools: Vec<DynamicTool>) -> Running {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定端口");
    let addr = listener.local_addr().expect("本机地址");
    let base = format!("http://{addr}");
    let dir = temp_dir("local");
    let (registry, shared) = open_registry(&dir, &base, model, tools, vec![spec()]).await;
    let router = agents_router(registry).route("/healthz", axum::routing::get(|| async { "ok" }));
    let served = router.clone();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, served).await;
    });
    Running {
        base,
        shared,
        router,
        handle,
    }
}

/// 发一个 HTTP 请求到路由（不经过监听端口），返回状态码与响应体文本。
async fn http(
    router: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        // 官方 JSON-RPC 绑定要求协议版本头，客户端平时会自己带。
        .header("a2a-version", "1.0");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let request = match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).expect("序列化请求体")))
            .expect("构造请求"),
        None => builder.body(Body::empty()).expect("构造请求"),
    };
    let response = router.clone().oneshot(request).await.expect("发请求");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("读响应体");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn client(card: &AgentCard) -> Arc<A2AClient<Box<dyn Transport>>> {
    Arc::new(
        A2AClientFactory::builder()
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

#[tokio::test]
async fn 一次流式推理并把上下文落库() {
    let running = start(model([turn([MockStreamEvent::text("你好。")])]), vec![]).await;
    let card = AgentCardResolver::new(None)
        .resolve(&format!("{}/agents/{AGENT}", running.base))
        .await
        .expect("能读到卡片");
    assert_eq!(card.name, "测试智能体");
    assert!(card.capabilities.streaming == Some(true));
    assert!(card.security_schemes.is_none(), "本机 UDS 不做鉴权");
    assert_eq!(card.supported_interfaces.len(), 2);
    assert_eq!(
        card.supported_interfaces[0].protocol_binding, TRANSPORT_PROTOCOL_JSONRPC,
        "JSONRPC 保持在第 0 位"
    );
    assert_eq!(
        card.supported_interfaces[1].protocol_binding, TRANSPORT_PROTOCOL_HTTP_JSON,
        "追加官方 HTTP+JSON 绑定"
    );
    assert!(
        card.supported_interfaces[1]
            .url
            .ends_with(&format!("/agents/{AGENT}/rest")),
        "REST 接口地址: {}",
        card.supported_interfaces[1].url
    );

    let client = client(&card).await;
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

    let context_id = events
        .iter()
        .find_map(|event| match event {
            StreamResponse::Task(task) => Some(task.context_id.clone()),
            StreamResponse::StatusUpdate(update) => Some(update.context_id.clone()),
            StreamResponse::ArtifactUpdate(update) => Some(update.context_id.clone()),
            StreamResponse::Message(_) => None,
        })
        .expect("要有 context_id");
    // 这个测试直挂 `agents_router`（不经过入口中间件）：主体是 `NO_PRINCIPAL`。
    let key = session_key(NO_PRINCIPAL, AGENT, &context_id);
    wait_saved(&running.shared, &key, 3).await;
    let context = running.shared.store.load(&key).await.expect("读回上下文");
    assert_eq!(context.len(), 3);
    assert_eq!(context[1], rig_core::completion::Message::user("在吗"));
}

/// 高频逐 token 文本增量不能把流式订阅者挤出上游的 32 条广播缓冲。
/// 旧实现每个 chunk 发一条事件，消费者稍慢就会收到
/// `subscription fell behind active execution`（客户端只看到 Internal error）。
#[tokio::test]
async fn 高频文本增量不会让流式订阅者落后() {
    let chunks = (0..200).map(|_| MockStreamEvent::text("字"));
    let running = start(model([turn(chunks)]), vec![]).await;
    let card = AgentCardResolver::new(None)
        .resolve(&format!("{}/agents/{AGENT}", running.base))
        .await
        .expect("能读到卡片");
    let client = client(&card).await;
    let mut stream = client
        .send_streaming_message(&request("说很多"))
        .await
        .expect("开始流式推理");
    // 拉一项（任务快照）后故意停顿，让服务端把整轮事件都产完；旧实现下
    // 200 条逐 token 事件会把接收端落下 32 条以上。
    let first = stream.next().await.expect("应有事件").expect("首个事件");
    assert!(
        matches!(first, StreamResponse::Task(_)),
        "首个事件应是任务快照"
    );
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let mut events = vec![first];
    while let Some(event) = stream.next().await {
        events.push(event.expect("停顿后不应收到落后错误"));
    }
    let (_, state, text) = summarize(&events);
    assert_eq!(state, Some(TaskState::Completed));
    assert_eq!(text, "字".repeat(200));
}

/// 等会话落库完成：答案与终态先发给客户端，落库在之后完成。
async fn wait_saved(shared: &Shared, key: &str, expected: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let stored = shared.store.load(key).await.expect("读回上下文");
        if stored.len() == expected {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "等太久了：会话里只有 {} 条消息",
            stored.len()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn 任务_history_不返回敏感_mcp_metadata() {
    let running = start(model([turn([MockStreamEvent::text("好")])]), vec![]).await;
    let card = AgentCardResolver::new(None)
        .resolve(&format!("{}/agents/{AGENT}", running.base))
        .await
        .expect("能读到卡片");
    let client = client(&card).await;

    let mut ask = request("你好");
    ask.message.metadata = Some(HashMap::from([(
        "iris.mcp".to_string(),
        json!([{
            "name": "remote",
            "url": "http://localhost/mcp",
            "socket": "/tmp/infer-test-no-such-mcp.sock",
            "authorization": "Bearer super-secret"
        }]),
    )]));
    let mut stream = client.send_streaming_message(&ask).await.expect("开始");
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("流事件"));
    }
    let task_id = summarize(&events).0.expect("task_id");
    let task = client
        .get_task(&GetTaskRequest {
            id: task_id,
            history_length: None,
            tenant: None,
        })
        .await
        .expect("读回任务");
    let encoded = serde_json::to_string(&task).expect("序列化任务");
    assert!(
        !encoded.contains(META_MCP),
        "history 不应带 iris.mcp: {encoded}"
    );
    assert!(
        !encoded.contains("super-secret"),
        "history 不应带凭据: {encoded}"
    );
    assert!(
        task.history
            .as_ref()
            .is_some_and(|history| history.iter().any(|message| message.text() == Some("你好"))),
        "用户消息仍应保留"
    );
}

/// 一个只拿来测卡片 CRUD 的空注册表。
async fn card_router(label: &str) -> (Arc<Registry>, Router, PathBuf) {
    let dir = temp_dir(label);
    let (registry, _shared) = open_registry(
        &dir,
        "http://localhost",
        model([turn([MockStreamEvent::text("你好。")])]),
        vec![],
        vec![],
    )
    .await;
    let router = external_router(
        Arc::clone(&registry),
        Arc::new(ExternalAuth::new(TOKEN, None)),
    );
    (registry, router, dir)
}

#[tokio::test]
async fn 对外入口要_bearer_token_但健康检查不鉴权() {
    let (_registry, router, _dir) = card_router("auth").await;

    let (status, _) = http(&router, Method::GET, "/cards", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = http(&router, Method::GET, "/cards", Some("wrong"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = http(&router, Method::GET, "/cards", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    // 默认卡 `iris` 始终存在（模型未配置也在库里）。
    let listed: Vec<Value> = serde_json::from_str(&body).expect("卡片列表");
    assert_eq!(listed.len(), 1, "空卡片库只有默认卡 iris: {body}");
    assert_eq!(listed[0]["id"], json!("iris"));
    assert_eq!(listed[0]["default"], json!(true));

    let (status, body) = http(&router, Method::GET, "/healthz", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "ok");
}

#[tokio::test]
async fn 卡片可增删改查并落盘() {
    let (registry, router, dir) = card_router("cards").await;

    // 新建。
    let (status, body) = http(
        &router,
        Method::POST,
        "/cards",
        Some(TOKEN),
        Some(json!({"id": "alpha", "name": "甲", "description": "测试卡片"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "创建应成功: {body}");
    assert!(body.contains("alpha"), "响应应回卡片: {body}");

    // 重复 id 与非法 id。
    let (status, body) = http(
        &router,
        Method::POST,
        "/cards",
        Some(TOKEN),
        Some(json!({"id": "alpha", "name": "重复"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "重复 id 应 409: {body}");
    let (status, body) = http(
        &router,
        Method::POST,
        "/cards",
        Some(TOKEN),
        Some(json!({"id": "Bad Id", "name": "非法"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "非法 id 应 400: {body}");

    // 查单张与列表。
    let (status, body) = http(&router, Method::GET, "/cards/alpha", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("甲"), "应返回卡片内容: {body}");
    let (status, body) = http(&router, Method::GET, "/cards", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("alpha"), "列表应包含新卡片: {body}");

    // 改卡片，A2A 卡片端点立即跟着变。
    let (status, body) = http(
        &router,
        Method::PUT,
        "/cards/alpha",
        Some(TOKEN),
        Some(json!({"name": "乙"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "更新应成功: {body}");
    let agents = agents_router(Arc::clone(&registry));
    let (status, body) = http(
        &agents,
        Method::GET,
        "/agents/alpha/.well-known/agent-card.json",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "卡片端点应可用: {body}");
    assert!(body.contains("乙"), "卡片名应已更新: {body}");

    // 只有默认卡 `iris` 能标 default = true：普通卡建卡带 default 返回 409。
    let (status, body) = http(
        &router,
        Method::POST,
        "/cards",
        Some(TOKEN),
        Some(json!({"id": "first", "default": true})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "普通卡 default=true 应 409: {body}"
    );
    let (status, _) = http(
        &router,
        Method::POST,
        "/cards",
        Some(TOKEN),
        Some(json!({"id": "first", "name": "第一张"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // 删卡片。
    let (status, _) = http(&router, Method::DELETE, "/cards/alpha", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = http(&router, Method::GET, "/cards/alpha", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = http(
        &agents,
        Method::GET,
        "/agents/alpha/.well-known/agent-card.json",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "删掉后该智能体不再响应");

    // 重新打开卡片库：库里还有的卡片能装回来。
    let (reopened, _shared) = open_registry(
        &dir,
        "http://localhost",
        model([turn([MockStreamEvent::text("你好。")])]),
        vec![],
        vec![],
    )
    .await;
    let specs = reopened.list().await;
    assert_eq!(specs.len(), 2, "只剩默认卡 iris 与 first: {specs:?}");
    assert_eq!(specs[0].id, "first");
    assert_eq!(specs[1].id, "iris");
    // 原注册表里删掉的 alpha 不会再被种子捕回。
    assert!(registry.get("alpha").await.is_none());
}

#[tokio::test]
async fn 新建的卡片立即能跑_a2a() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定端口");
    let addr = listener.local_addr().expect("本机地址");
    let base = format!("http://{addr}");
    let dir = temp_dir("dynamic-a2a");
    let (registry, _shared) = open_registry(
        &dir,
        &base,
        model([turn([MockStreamEvent::text("来自新卡片。")])]),
        vec![],
        vec![],
    )
    .await;
    let router = external_router(
        Arc::clone(&registry),
        Arc::new(ExternalAuth::new(TOKEN, None)),
    );
    let server = router.clone();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, server).await;
    });

    let (status, body) = http(
        &router,
        Method::POST,
        "/cards",
        Some(TOKEN),
        Some(json!({"id": "dyn", "name": "动态卡片"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "创建应成功: {body}");

    // 从对外入口取卡片（带 token），再用官方客户端走 TCP 发消息。
    let (status, card_json) = http(
        &router,
        Method::GET,
        "/agents/dyn/.well-known/agent-card.json",
        Some(TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "应能取到卡片: {card_json}");
    let card: AgentCard = serde_json::from_str(&card_json).expect("卡片应是合法的 AgentCard");
    assert_eq!(card.name, "动态卡片");
    assert!(
        card.supported_interfaces[0]
            .url
            .starts_with(&format!("{base}/agents/dyn/jsonrpc")),
        "接口地址应指向外部入口: {}",
        card.supported_interfaces[0].url
    );

    let client: Arc<A2AClient<Box<dyn Transport>>> = Arc::new(
        A2AClientFactory::builder()
            .with_interceptor(Arc::new(AuthInterceptor::bearer(TOKEN.to_string())))
            .build()
            .create_from_card(&card)
            .await
            .expect("带 token 建客户端"),
    );
    let mut stream = client
        .send_streaming_message(&request("你好"))
        .await
        .expect("开始流式推理");
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("流事件"));
    }
    let (_, state, text) = summarize(&events);
    assert_eq!(state, Some(TaskState::Completed));
    assert_eq!(text, "来自新卡片。");
    handle.abort();
}

#[tokio::test]
async fn 对外入口给没带_iris_mcp_的请求注入_boxes() {
    let dir = temp_dir("boxes");
    let (registry, _shared) = open_registry(
        &dir,
        "http://localhost",
        model([
            turn([MockStreamEvent::text("回答。")]),
            turn([MockStreamEvent::text("回答。")]),
        ]),
        vec![],
        vec![spec()],
    )
    .await;
    let boxes = core::McpConfig {
        name: "boxes".to_string(),
        url: Some("http://localhost/tenants/iris/mcp".to_string()),
        socket: Some("/tmp/infer-test-no-such-boxes.sock".to_string()),
        ..core::McpConfig::default()
    };
    let router = external_router(
        Arc::clone(&registry),
        Arc::new(ExternalAuth::new(TOKEN, Some(boxes))),
    );

    let send = |metadata: Option<Value>| {
        let mut params = json!({
            "message": {
                "messageId": "m1",
                "role": "ROLE_USER",
                "parts": [{"text": "你好"}]
            }
        });
        if let Some(metadata) = metadata {
            params["metadata"] = metadata;
        }
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "SendMessage",
            "params": params
        })
    };

    // 不自带 iris.mcp：注入 boxes，连不上 boxes 套接字，任务拿不到回答。
    let (status, body) = http(
        &router,
        Method::POST,
        &format!("/agents/{AGENT}/jsonrpc"),
        Some(TOKEN),
        Some(send(None)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "JSON-RPC 响应状态码仍是 200: {body}"
    );
    assert!(
        !body.contains("回答。"),
        "注入 boxes 后不应直接回答: {body}"
    );
    assert!(
        body.contains("连接任务 MCP 失败") || body.contains("boxes"),
        "错误里应能看出是 boxes MCP 连不上: {body}"
    );

    // 自带 iris.mcp（空数组）：不注入，正常答题。
    let (status, body) = http(
        &router,
        Method::POST,
        &format!("/agents/{AGENT}/jsonrpc"),
        Some(TOKEN),
        Some(send(Some(json!({"iris.mcp": []})))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("回答。"),
        "自带 iris.mcp 时不应被注入 boxes，应正常得到答案: {body}"
    );
}

/// 发一个 JSON-RPC `SendMessage`（非流式）到指定路由，可带任意请求头。
async fn send_message(
    router: &Router,
    headers: &[(&str, &str)],
    context_id: &str,
    text: &str,
) -> (StatusCode, String) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "SendMessage",
        "params": {
            "message": {
                "messageId": format!("m-{text}"),
                "role": "ROLE_USER",
                "parts": [{"text": text}],
                "contextId": context_id,
            }
        }
    });
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(format!("/agents/{AGENT}/jsonrpc"))
        .header("a2a-version", "1.0")
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder
        .body(Body::from(serde_json::to_vec(&body).expect("序列化请求体")))
        .expect("构造请求");
    let response = router.clone().oneshot(request).await.expect("发请求");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("读响应体");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// 客户端自己送的 `x-iris-principal` 在转发前就被清掉：直接挂本机路由时全落到
/// 没主体的那一格，伪造的头不会把会话分到别处。
#[tokio::test]
async fn 本机路由忽略客户端伪造的主体头() {
    let running = start(model([turn([MockStreamEvent::text("答一")])]), vec![]).await;

    let (status, body) = send_message(
        &running.router,
        &[("x-iris-principal", "uid:999")],
        "ctx-spoof",
        "第一问",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("答一"), "{body}");
    // 会话只能落在没主体的那一格：客户端送的主体头在转发前就被清掉了。
    let key = session_key(NO_PRINCIPAL, AGENT, "ctx-spoof");
    wait_saved(&running.shared, &key, 3).await;
    assert!(
        running
            .shared
            .store
            .load(&session_key("uid:999", AGENT, "ctx-spoof"))
            .await
            .expect("读回上下文")
            .is_empty(),
        "伪造的主体头不该凭空开一个会话"
    );
}

/// 对外入口的主体是 token 摘要：会话落在它名下，且伪造的头不起作用。
#[tokio::test]
async fn 对外入口的会话记在_token_主体下() {
    let dir = temp_dir("principal-http");
    let (registry, shared) = open_registry(
        &dir,
        "http://localhost",
        model([turn([MockStreamEvent::text("答")])]),
        vec![],
        vec![spec()],
    )
    .await;
    let auth = Arc::new(ExternalAuth::new(TOKEN, None));
    let router = external_router(registry, Arc::clone(&auth));
    let bearer = format!("Bearer {TOKEN}");
    let (status, body) = send_message(
        &router,
        &[
            ("authorization", bearer.as_str()),
            ("x-iris-principal", "uid:999"),
        ],
        "ctx-http",
        "在吗",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("答"), "{body}");

    let key = session_key(auth.principal(), AGENT, "ctx-http");
    wait_saved(&shared, &key, 3).await;
    let stored = shared.store.load(&key).await.expect("读回上下文");
    assert_eq!(stored.len(), 3, "会话应记在 token 主体下");
}

/// 测试用的 HTTP MCP 桩：只提供一个 `echo` 工具，并把收到的参数记下来。
#[derive(Clone)]
struct EchoMcp {
    calls: Arc<Mutex<Vec<String>>>,
}

/// 本机起的 echo HTTP MCP 桩与它收到的参数。
struct EchoServer {
    addr: std::net::SocketAddr,
    calls: Arc<Mutex<Vec<String>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for EchoServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl EchoServer {
    fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

/// 用官方 rmcp 服务端起一个只提供 `echo` 的本机 HTTP MCP 桩。
async fn start_echo_mcp() -> EchoServer {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let service = rmcp::transport::streamable_http_server::StreamableHttpService::new(
        {
            let calls = Arc::clone(&calls);
            move || {
                Ok(EchoMcp {
                    calls: Arc::clone(&calls),
                })
            }
        },
        Arc::new(
            rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
        ),
        rmcp::transport::streamable_http_server::StreamableHttpServerConfig::default(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定 MCP 桩");
    let addr = listener.local_addr().expect("MCP 桩地址");
    let router = Router::new().route_service("/mcp", service);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    EchoServer {
        addr,
        calls,
        handle,
    }
}

impl rmcp::ServerHandler for EchoMcp {
    fn get_info(&self) -> rmcp::model::ServerConfig {
        rmcp::model::ServerConfig::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build(),
        )
    }

    fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::ListToolsResult, rmcp::ErrorData>>
    + Send
    + '_ {
        let schema = json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        });
        std::future::ready(Ok(rmcp::model::ListToolsResult::with_all_items(vec![
            rmcp::model::Tool::new(
                "echo",
                "回声",
                Arc::new(schema.as_object().cloned().unwrap_or_default()),
            ),
        ])))
    }

    fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::CallToolResponse, rmcp::ErrorData>>
    + Send
    + '_ {
        let text = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(text.clone());
        std::future::ready(Ok(rmcp::model::CallToolResponse::Complete(
            rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(format!(
                "回声: {text}"
            ))]),
        )))
    }
}

/// 按请求 `iris.mcp` 的成功路径：连上调用方给的 HTTP MCP，工具真的被调到。
#[tokio::test]
async fn 按请求_iris_mcp_能调用远端工具() {
    let echo = start_echo_mcp().await;
    let running = start(
        model([
            turn([MockStreamEvent::tool_call(
                "call_1",
                "echo",
                json!({"text": "喂"}),
            )]),
            turn([MockStreamEvent::text("调过了")]),
        ]),
        vec![],
    )
    .await;
    let card = AgentCardResolver::new(None)
        .resolve(&format!("{}/agents/{AGENT}", running.base))
        .await
        .expect("能读到卡片");
    let client = client(&card).await;

    let mut ask = request("用工具");
    ask.metadata = Some(HashMap::from([(
        META_MCP.to_string(),
        json!([{"name": "remote", "url": echo.url()}]),
    )]));
    let mut stream = client.send_streaming_message(&ask).await.expect("开始");
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("流事件"));
    }
    let (_, state, text) = summarize(&events);
    assert_eq!(state, Some(TaskState::Completed));
    assert_eq!(text, "调过了");
    assert_eq!(
        echo.calls(),
        vec!["喂".to_string()],
        "模型要求调用的工具应真的打到调用方给的 MCP"
    );
}

/// 卡片自带的 MCP 在建卡时就连上，工具直接成为该卡片的任务可用工具。
#[tokio::test]
async fn 卡片自带的_mcp_工具建卡时连上并能被任务调用() {
    let echo = start_echo_mcp().await;
    let dir = temp_dir("card-mcp");
    let (registry, _shared) = open_registry(
        &dir,
        "http://localhost",
        model([
            turn([MockStreamEvent::tool_call(
                "call_1",
                "echo",
                json!({"text": "卡片喂"}),
            )]),
            turn([MockStreamEvent::text("卡片调过了")]),
        ]),
        vec![],
        vec![],
    )
    .await;
    let router = external_router(
        Arc::clone(&registry),
        Arc::new(ExternalAuth::new(TOKEN, None)),
    );

    let (status, body) = http(
        &router,
        Method::POST,
        "/cards",
        Some(TOKEN),
        Some(json!({
            "id": "with-mcp",
            "name": "带 MCP 的卡片",
            "mcp": [{"name": "remote", "url": echo.url()}],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "建卡应成功: {body}");

    // 请求不带 iris.mcp：工具只能来自卡片自带的 mcp。
    let (status, body) = http(
        &router,
        Method::POST,
        "/agents/with-mcp/jsonrpc",
        Some(TOKEN),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "SendMessage",
            "params": {
                "message": {
                    "messageId": "m1",
                    "role": "ROLE_USER",
                    "parts": [{"text": "用卡片工具"}]
                }
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "推理应完成: {body}");
    assert!(
        body.contains("卡片调过了"),
        "回答里应有模型在工具调用之后的文本: {body}"
    );
    assert_eq!(
        echo.calls(),
        vec!["卡片喂".to_string()],
        "模型调用的应是卡片自带 MCP 的工具"
    );
}

/// 卡片 MCP 连不上时建卡失败（[/cards] 返回 400），错误文案指明是卡片 `mcp`。
#[tokio::test]
async fn 卡片_mcp_连不上时建卡返回_400() {
    let (_registry, router, _dir) = card_router("card-mcp-fail").await;
    let (status, body) = http(
        &router,
        Method::POST,
        "/cards",
        Some(TOKEN),
        Some(json!({
            "id": "broken",
            "name": "坏的",
            "mcp": [{
                "name": "broken",
                "url": "http://localhost/mcp",
                "socket": "/tmp/infer-test-no-such-card-mcp.sock"
            }]
        })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "卡片 MCP 连不上应 400: {body}"
    );
    assert!(
        body.contains("卡片 mcp") && body.contains("连接失败"),
        "错误文案应说明是卡片 mcp 的连接失败: {body}"
    );
    // 建卡失败不落库，也不留在内存里。
    let (status, _) = http(&router, Method::GET, "/cards/broken", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// 官方 HTTP+JSON（REST）绑定：`POST /agents/<id>/rest/message:send` 能完成一次推理。
#[tokio::test]
async fn 经_rest_绑定能发送消息并拿到回答() {
    let running = start(
        model([turn([MockStreamEvent::text("经 rest 回答。")])]),
        vec![],
    )
    .await;
    let (status, body) = http(
        &running.router,
        Method::POST,
        &format!("/agents/{AGENT}/rest/message:send"),
        None,
        Some(json!({
            "message": {
                "messageId": "rest-1",
                "role": "ROLE_USER",
                "parts": [{"text": "经 rest 问"}]
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "REST SendMessage 应成功: {body}");
    assert!(body.contains("经 rest 回答。"), "响应里应有回答: {body}");
    let parsed: Value = serde_json::from_str(&body).expect("响应应是 JSON");
    assert!(
        parsed.get("task").is_some_and(Value::is_object)
            || parsed.get("message").is_some_and(Value::is_object),
        "send_message 应返回 task 或 message: {parsed}"
    );
}

/// 转发到内层路由时保留原始百分号编码：不能拿 axum `Path` 解码过的捕获重建
/// URI，否则 `%20` 会让 `Uri` 解析失败（400 路径不合法），`%2F` 会变成路径
/// 分隔符而匹配不上内层路由。两种编码都应该原样落到内层 REST 的
/// `/tasks/{id}`，得到 A2A 自己的 `TASK_NOT_FOUND`。
#[tokio::test]
async fn 转发时保留路径里的百分号编码() {
    let running = start(model([turn([MockStreamEvent::text("不该作答")])]), vec![]).await;
    for encoded in ["a%20b", "a%2Fb"] {
        let (status, body) = http(
            &running.router,
            Method::GET,
            &format!("/agents/{AGENT}/rest/tasks/{encoded}"),
            None,
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "编码 {encoded} 应落到内层 A2A 路由: {body}"
        );
        assert!(
            body.contains("TASK_NOT_FOUND"),
            "编码 {encoded} 应用 TASK_NOT_FOUND，而不是 400 路径不合法: {body}"
        );
    }
}

/// 第二个对外入口主体的 token。
const TOKEN_B: &str = "another-secret-token";

/// 带 Bearer token 往某张卡片的 JSON-RPC 端点发一个请求，返回状态码与响应文本。
async fn rpc(
    router: &Router,
    agent: &str,
    token: &str,
    method: &str,
    params: Value,
) -> (StatusCode, String) {
    http(
        router,
        Method::POST,
        &format!("/agents/{agent}/jsonrpc"),
        Some(token),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        })),
    )
    .await
}

/// SendMessage 的参数：一条用户文本消息。
fn send_params(context_id: &str, text: &str) -> Value {
    json!({
        "message": {
            "messageId": format!("m-{text}"),
            "role": "ROLE_USER",
            "parts": [{"text": text}],
            "contextId": context_id,
        }
    })
}

/// JSON-RPC 响应体里的 `result`；出错直接 panic。
fn rpc_result(body: &str) -> Value {
    let value: Value = serde_json::from_str(body).expect("响应应是 JSON");
    assert!(value.get("error").is_none(), "不该出错: {body}");
    value.get("result").cloned().unwrap_or(Value::Null)
}

/// JSON-RPC 错误响应的 `error.code`。
fn rpc_error_code(body: &str) -> i32 {
    let value: Value = serde_json::from_str(body).expect("响应应是 JSON");
    value
        .pointer("/error/code")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok())
        .unwrap_or_else(|| panic!("该是错误响应: {body}"))
}

/// 一个会阻塞到任务被取消的工具。
fn blocking_tool(name: &str) -> DynamicTool {
    DynamicTool::new(
        ToolName::new(name).unwrap(),
        "阻塞到任务被取消",
        json!({"type": "object"}),
        |_arguments: Value| {
            Box::pin(async {
                std::future::pending::<()>().await;
                Ok(ToolOutput::text("永不到达"))
            })
        },
    )
}

/// 等一个后台任务条件成立（不是等推理完成）。
async fn wait_for(mut done: impl FnMut() -> bool, what: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "等太久：{what}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// 等任务状态变成 `expected`，返回读到的那份任务。
async fn wait_task_state(
    router: &Router,
    agent: &str,
    token: &str,
    task_id: &str,
    expected: &str,
) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let (_, body) = rpc(router, agent, token, "GetTask", json!({"id": task_id})).await;
        let task = rpc_result(&body);
        if task["status"]["state"].as_str() == Some(expected) {
            return task;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "等太久：任务状态没到 {expected}: {task}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// 跨主体访问任务：`GetTask` / `CancelTask` / `SubscribeToTask` 一律按「任务不
/// 存在」拒掉，也不改任务状态；`ListTasks` 只返回本主体任务；本主体一切正常。
#[tokio::test]
async fn 跨主体不能读取或取消别人的任务() {
    let dir = temp_dir("task-isolation");
    let (registry, _shared) = open_registry(
        &dir,
        "http://localhost",
        model([
            turn([MockStreamEvent::tool_call("call_block", "block", json!({}))]),
            turn([MockStreamEvent::text("B 的答案")]),
        ]),
        vec![blocking_tool("block")],
        vec![spec()],
    )
    .await;
    let auth_a = Arc::new(ExternalAuth::new(TOKEN, None));
    let router_a = external_router(Arc::clone(&registry), Arc::clone(&auth_a));
    let router_b = external_router(
        Arc::clone(&registry),
        Arc::new(ExternalAuth::new(TOKEN_B, None)),
    );

    // 主体 A 开一个卡在工具里的任务：`returnImmediately` 拿到 task_id 就返回，
    // 后台任务继续跑。
    let mut params = send_params("ctx-long", "长任务");
    params["configuration"] = json!({"returnImmediately": true});
    let (status, body) = rpc(&router_a, AGENT, TOKEN, "SendMessage", params).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task_id = rpc_result(&body)["task"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("应回到 task: {body}"))
        .to_string();
    wait_task_state(&router_a, AGENT, TOKEN, &task_id, "TASK_STATE_WORKING").await;

    // 主体 B 的逐个任务请求都被按「任务不存在」拒掉。
    for (method, params) in [
        ("GetTask", json!({"id": task_id})),
        ("CancelTask", json!({"id": task_id})),
        ("SubscribeToTask", json!({"id": task_id})),
    ] {
        let (status, body) = rpc(&router_b, AGENT, TOKEN_B, method, params).await;
        assert_eq!(status, StatusCode::OK, "{method} 走 JSON-RPC 层: {body}");
        assert_eq!(
            rpc_error_code(&body),
            a2a::error_code::TASK_NOT_FOUND,
            "{method} 应报任务不存在: {body}"
        );
    }
    // 任务状态没被 B 改动：还是运行中。
    let (_, body) = rpc(&router_a, AGENT, TOKEN, "GetTask", json!({"id": task_id})).await;
    let task = rpc_result(&body);
    assert_eq!(
        task["status"]["state"].as_str(),
        Some("TASK_STATE_WORKING"),
        "B 的取消不该把 A 的任务改成已取消: {task}"
    );

    // 主体 A 自己取消正常生效。
    let (_, body) = rpc(
        &router_a,
        AGENT,
        TOKEN,
        "CancelTask",
        json!({"id": task_id}),
    )
    .await;
    let task = rpc_result(&body);
    assert_eq!(
        task["status"]["state"].as_str(),
        Some("TASK_STATE_CANCELED"),
        "主体 A 应能取消自己的任务: {task}"
    );

    // 同主体读已结束的任务正常；订阅已终态任务是「不支持」而不是「任务不存在」，
    // 说明鉴权过了。
    wait_task_state(&router_a, AGENT, TOKEN, &task_id, "TASK_STATE_CANCELED").await;
    let (_, body) = rpc(
        &router_a,
        AGENT,
        TOKEN,
        "SubscribeToTask",
        json!({"id": task_id}),
    )
    .await;
    assert_eq!(
        rpc_error_code(&body),
        a2a::error_code::UNSUPPORTED_OPERATION,
        "同主体订阅终态任务应是 UNSUPPORTED_OPERATION: {body}"
    );

    // 主体 B 再跑一个任务：`ListTasks` 各看各的。
    let (status, body) = rpc(
        &router_b,
        AGENT,
        TOKEN_B,
        "SendMessage",
        send_params("ctx-b", "B 的问题"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("B 的答案"), "{body}");
    let b_task_id = rpc_result(&body)["task"]["id"]
        .as_str()
        .expect("B 的任务 id")
        .to_string();

    let list_ids = |body: &str| -> Vec<String> {
        rpc_result(body)["tasks"]
            .as_array()
            .map(|tasks| {
                tasks
                    .iter()
                    .filter_map(|task| task["id"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let (_, body) = rpc(&router_a, AGENT, TOKEN, "ListTasks", json!({})).await;
    assert_eq!(
        list_ids(&body),
        vec![task_id.clone()],
        "A 只能看到自己的任务: {body}"
    );
    let (_, body) = rpc(&router_b, AGENT, TOKEN_B, "ListTasks", json!({})).await;
    assert_eq!(
        list_ids(&body),
        vec![b_task_id],
        "B 只能看到自己的任务: {body}"
    );
}

/// 起本机内部入口：Unix 是 UDS（peer uid 即本进程 euid），非 Unix 是宿主回环
/// TCP 并写回注册表基址。
async fn serve_local(
    registry: &Arc<Registry>,
    socket: &Path,
) -> tokio::task::JoinHandle<()> {
    let service = infer::server::uds_router(Arc::clone(registry));
    #[cfg(unix)]
    {
        let listener = tokio::net::UnixListener::bind(socket).expect("绑定 UDS");
        let service = service.into_make_service_with_connect_info::<infer::server::PeerUid>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, service).await;
        })
    }
    #[cfg(not(unix))]
    {
        let _ = socket;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑回环端口");
        let addr = listener.local_addr().expect("本机地址");
        registry.set_local_tcp_url(format!("http://{addr}"));
        let service = service.into_make_service_with_connect_info::<infer::server::PeerUid>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, service).await;
        })
    }
}

/// `allow_self` 自调用：调用方是外部 token 主体 A（不是 infer 自己的 uid），子
/// 任务
/// 仍能跑通且主体继承父任务主体；B 读不到 A 的任务。
#[tokio::test]
async fn 自调用子任务继承父任务主体() {
    let dir = temp_dir("self-call");
    let socket = dir.join("infer.sock");
    let base = "http://127.0.0.1:1".to_string();
    let spec = InferAgent {
        id: "selfy".to_string(),
        name: "selfy".to_string(),
        description: "自调用测试".to_string(),
        allow_self: true,
        ..Default::default()
    };
    let (registry, shared) = open_registry_with_socket(
        &dir,
        &base,
        &socket,
        model([
            turn([MockStreamEvent::tool_call(
                "call_self",
                "a2a_selfy",
                json!({"message": "子问题"}),
            )]),
            turn([MockStreamEvent::text("子回答")]),
            turn([MockStreamEvent::text("父回答")]),
        ]),
        vec![],
        vec![spec],
    )
    .await;

    // 本机入口：Unix 是真实 UDS（peer uid 就是本进程的 uid，对执行器是「内部调用」）；
    // 非 Unix 是宿主回环 TCP 并写回基址。
    let uds = serve_local(&registry, &socket).await;

    // 对外 HTTP 入口：A 有自己的 token，B 是另一个 token 主体。
    let auth_a = Arc::new(ExternalAuth::new(TOKEN, None));
    let router_a = external_router(Arc::clone(&registry), Arc::clone(&auth_a));
    let router_b = external_router(
        Arc::clone(&registry),
        Arc::new(ExternalAuth::new(TOKEN_B, None)),
    );

    let (status, body) = rpc(
        &router_a,
        "selfy",
        TOKEN,
        "SendMessage",
        send_params("ctx-parent", "父问题"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("父回答"), "自调用应跑通并回到父回答: {body}");
    let parent_id = rpc_result(&body)["task"]["id"]
        .as_str()
        .expect("父任务 id")
        .to_string();

    // 父任务与自调用子任务都归属 A（token 主体），不是 infer 自己的 uid 主体。
    wait_for(
        || shared.task_owners.lock().unwrap().len() == 2,
        "父与子两个任务登记",
    )
    .await;
    let owners = shared.task_owners.lock().unwrap().clone();
    assert_eq!(
        owners.get(&parent_id).map(String::as_str),
        Some(auth_a.principal())
    );
    assert!(
        owners.values().all(|owner| owner == auth_a.principal()),
        "子任务主体应继承父任务主体，而不是 infer 的 uid: {owners:?}"
    );
    let child_id = owners
        .keys()
        .find(|id| *id != &parent_id)
        .expect("应有自调用子任务")
        .clone();

    // A 能读子任务，子任务会话也落在 A 名下。
    let (_, body) = rpc(
        &router_a,
        "selfy",
        TOKEN,
        "GetTask",
        json!({"id": child_id}),
    )
    .await;
    let child = rpc_result(&body);
    assert_eq!(
        child["status"]["state"].as_str(),
        Some("TASK_STATE_COMPLETED"),
        "子任务应跑完: {child}"
    );
    let child_context = child["contextId"].as_str().expect("子任务 contextId");
    wait_saved(
        &shared,
        &session_key(auth_a.principal(), "selfy", child_context),
        3,
    )
    .await;

    // B 读不到 A 的父任务与子任务，也取消不了；`ListTasks` 也看不到。
    for task_id in [&parent_id, &child_id] {
        for (method, params) in [
            ("GetTask", json!({"id": task_id})),
            ("CancelTask", json!({"id": task_id})),
        ] {
            let (_, body) = rpc(&router_b, "selfy", TOKEN_B, method, params).await;
            assert_eq!(
                rpc_error_code(&body),
                a2a::error_code::TASK_NOT_FOUND,
                "B 不该访问 A 的任务（{method}）: {body}"
            );
        }
    }
    let (_, body) = rpc(&router_b, "selfy", TOKEN_B, "ListTasks", json!({})).await;
    assert!(
        rpc_result(&body)["tasks"]
            .as_array()
            .is_none_or(|tasks| tasks.is_empty()),
        "B 的 ListTasks 不该看到 A 的任务: {body}"
    );
    let (_, body) = rpc(&router_a, "selfy", TOKEN, "ListTasks", json!({})).await;
    let ids: Vec<String> = rpc_result(&body)["tasks"]
        .as_array()
        .map(|tasks| {
            tasks
                .iter()
                .filter_map(|task| task["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        ids.contains(&parent_id) && ids.contains(&child_id),
        "A 应能看到父子两个任务: {ids:?}"
    );

    uds.abort();
}

/// 重启后（重新 `Registry::open` + 新 handler）任务记录仍可从任务库读回，
/// `ListTasks` 的分页字段正确；跨主体依旧被拒，完成的任务仍保留（未到 256 条回收）。
#[tokio::test]
async fn 重启后任务记录仍可查且按主体过滤分页() {
    let dir = temp_dir("task-restart");
    let turns = || turn([MockStreamEvent::text("答")]);
    let (registry, shared) = open_registry(
        &dir,
        "http://localhost",
        model([turns(), turns(), turns()]),
        vec![],
        vec![spec()],
    )
    .await;
    let router_a = external_router(
        Arc::clone(&registry),
        Arc::new(ExternalAuth::new(TOKEN, None)),
    );
    let router_b = external_router(
        Arc::clone(&registry),
        Arc::new(ExternalAuth::new(TOKEN_B, None)),
    );

    let send = |router: &Router, token: &str, context_id: &str, text: &str| {
        let router = router.clone();
        let token = token.to_string();
        let params = send_params(context_id, text);
        async move {
            let (status, body) = rpc(&router, AGENT, &token, "SendMessage", params).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            rpc_result(&body)["task"]["id"]
                .as_str()
                .expect("应回到 task id")
                .to_string()
        }
    };
    let a1 = send(&router_a, TOKEN, "ctx-a1", "甲一").await;
    let a2 = send(&router_a, TOKEN, "ctx-a2", "甲二").await;
    let b1 = send(&router_b, TOKEN_B, "ctx-b1", "乙一").await;
    assert_ne!(a1, a2);
    drop(router_a);
    drop(router_b);
    drop(registry);
    drop(shared);

    // 同一 cards_db + tasks_db 重新打开：新 Shared、新 handler。
    let (reopened, _shared) = open_registry(
        &dir,
        "http://localhost",
        model(Vec::<Vec<MockStreamEvent>>::new()),
        vec![],
        vec![],
    )
    .await;
    let router_a = external_router(
        Arc::clone(&reopened),
        Arc::new(ExternalAuth::new(TOKEN, None)),
    );
    let router_b = external_router(
        Arc::clone(&reopened),
        Arc::new(ExternalAuth::new(TOKEN_B, None)),
    );

    // 同主体能读自己的任务，终态记录跨重启保留。
    for (id, context) in [(&a1, "ctx-a1"), (&a2, "ctx-a2")] {
        let (_, body) = rpc(&router_a, AGENT, TOKEN, "GetTask", json!({"id": id})).await;
        let task = rpc_result(&body);
        assert_eq!(task["id"].as_str(), Some(id.as_str()));
        assert_eq!(task["contextId"].as_str(), Some(context));
        assert_eq!(
            task["status"]["state"].as_str(),
            Some("TASK_STATE_COMPLETED")
        );
    }
    // 跨主体依旧按任务不存在拒掉，且不改任务状态。
    for (method, params) in [
        ("GetTask", json!({"id": a1})),
        ("CancelTask", json!({"id": a1})),
        ("SubscribeToTask", json!({"id": a1})),
    ] {
        let (_, body) = rpc(&router_b, AGENT, TOKEN_B, method, params).await;
        assert_eq!(
            rpc_error_code(&body),
            a2a::error_code::TASK_NOT_FOUND,
            "{method} 应报任务不存在: {body}"
        );
    }
    // 同主体取消已完成的终态任务仍按不可取消报错（说明授权过了）。
    let (_, body) = rpc(&router_a, AGENT, TOKEN, "CancelTask", json!({"id": a1})).await;
    assert_eq!(
        rpc_error_code(&body),
        a2a::error_code::TASK_NOT_CANCELABLE,
        "{body}"
    );

    // ListTasks：B 只看得到自己的任务；A 分页字段重算正确。
    let (_, body) = rpc(&router_b, AGENT, TOKEN_B, "ListTasks", json!({})).await;
    let b_tasks = rpc_result(&body);
    assert_eq!(b_tasks["totalSize"].as_i64(), Some(1), "{b_tasks}");
    assert_eq!(
        b_tasks["tasks"][0]["id"].as_str(),
        Some(b1.as_str()),
        "{b_tasks}"
    );

    let (_, body) = rpc(&router_a, AGENT, TOKEN, "ListTasks", json!({"pageSize": 1})).await;
    let first = rpc_result(&body);
    assert_eq!(first["pageSize"].as_i64(), Some(1), "{first}");
    assert_eq!(first["totalSize"].as_i64(), Some(2), "{first}");
    let first_tasks = first["tasks"].as_array().expect("tasks 数组");
    assert_eq!(first_tasks.len(), 1, "{first}");
    let token = first["nextPageToken"].as_str().expect("下一页 token");
    assert!(!token.is_empty(), "还有下一页时不该给空 token: {first}");
    let first_id = first_tasks[0]["id"].as_str().expect("任务 id").to_string();

    let (_, body) = rpc(
        &router_a,
        AGENT,
        TOKEN,
        "ListTasks",
        json!({"pageSize": 1, "pageToken": token}),
    )
    .await;
    let second = rpc_result(&body);
    assert_eq!(second["pageSize"].as_i64(), Some(1), "{second}");
    assert_eq!(second["totalSize"].as_i64(), Some(2), "{second}");
    assert_eq!(second["nextPageToken"].as_str(), Some(""), "{second}");
    let second_tasks = second["tasks"].as_array().expect("tasks 数组");
    assert_eq!(second_tasks.len(), 1, "{second}");
    let second_id = second_tasks[0]["id"].as_str().expect("任务 id").to_string();
    let mut seen = vec![first_id, second_id];
    seen.sort();
    let mut expected = vec![a1, a2];
    expected.sort();
    assert_eq!(seen, expected, "两页应不重不漏地列出 A 的两个任务");
}

/// 卡片被覆盖或被删除后，旧实例的任务记录对新卡片不可见（`GetTask` 按任务不存在、
/// `ListTasks` 为空）；重新打开卡片库后仍看不到。
#[tokio::test]
async fn 改卡片或删后重建都看不到旧任务记录() {
    let dir = temp_dir("task-card-replace");
    let (registry, _shared) = open_registry(
        &dir,
        "http://localhost",
        model([
            turn([MockStreamEvent::text("旧卡答")]),
            turn([MockStreamEvent::text("新卡答")]),
        ]),
        vec![],
        vec![spec()],
    )
    .await;
    let router = external_router(
        Arc::clone(&registry),
        Arc::new(ExternalAuth::new(TOKEN, None)),
    );

    let (status, body) = rpc(
        &router,
        AGENT,
        TOKEN,
        "SendMessage",
        send_params("ctx-old", "旧卡问题"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let old_task = rpc_result(&body)["task"]["id"]
        .as_str()
        .expect("旧任务 id")
        .to_string();

    // 只改名字/描述（mcp 未变）：不换 instance，旧任务仍可查。
    let (status, body) = http(
        &router,
        Method::PUT,
        "/cards/test",
        Some(TOKEN),
        Some(json!({"name": "替换后的卡"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "改卡应成功: {body}");
    let (_, body) = rpc(&router, AGENT, TOKEN, "GetTask", json!({"id": old_task})).await;
    assert!(
        rpc_result(&body)["id"].as_str() == Some(old_task.as_str()),
        "非 MCP 更新不该换 instance，旧任务应仍可见: {body}"
    );
    let (_, body) = rpc(&router, AGENT, TOKEN, "ListTasks", json!({})).await;
    assert_eq!(
        rpc_result(&body)["totalSize"].as_i64(),
        Some(1),
        "非 MCP 更新后旧任务应仍在列表: {body}"
    );

    let (status, body) = rpc(
        &router,
        AGENT,
        TOKEN,
        "SendMessage",
        send_params("ctx-new", "新卡问题"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let new_task = rpc_result(&body)["task"]["id"]
        .as_str()
        .expect("新任务 id")
        .to_string();

    // 删除并从库里重建同 id 卡片：又是新实例，上一实例的任务同样看不到。
    let (status, _) = http(&router, Method::DELETE, "/cards/test", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = http(
        &router,
        Method::POST,
        "/cards",
        Some(TOKEN),
        Some(json!({"id": "test", "name": "重建的卡"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "重建卡片应成功: {body}");
    let (_, body) = rpc(&router, AGENT, TOKEN, "GetTask", json!({"id": new_task})).await;
    assert_eq!(
        rpc_error_code(&body),
        a2a::error_code::TASK_NOT_FOUND,
        "删除重建后旧实例任务应不可见: {body}"
    );
    let (_, body) = rpc(&router, AGENT, TOKEN, "ListTasks", json!({})).await;
    assert_eq!(rpc_result(&body)["totalSize"].as_i64(), Some(0));

    // 重新打开卡片库：新实例的卡片留下，孤立任务记录在启动装载时清理，列表仍空。
    drop(router);
    drop(registry);
    let (reopened, _shared) = open_registry(
        &dir,
        "http://localhost",
        model(Vec::<Vec<MockStreamEvent>>::new()),
        vec![],
        vec![],
    )
    .await;
    let router = external_router(
        Arc::clone(&reopened),
        Arc::new(ExternalAuth::new(TOKEN, None)),
    );
    let (_, body) = rpc(&router, AGENT, TOKEN, "ListTasks", json!({})).await;
    assert_eq!(rpc_result(&body)["totalSize"].as_i64(), Some(0), "{body}");
    let (_, body) = rpc(&router, AGENT, TOKEN, "GetTask", json!({"id": new_task})).await;
    assert_eq!(rpc_error_code(&body), a2a::error_code::TASK_NOT_FOUND);
}
