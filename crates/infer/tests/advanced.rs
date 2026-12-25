//! 本轮新增能力的集成测试：默认卡保护、revision/PATCH、redact、serve_uds、
//! 门控 ACL 与 metadata 清洗、本地/跨实例 `delegate`、并发配额与 tool_event。

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use a2a::{Message, Part, Role};
use a2a_client::{A2AClient, Transport};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use rig_core::DynModel;
use rig_core::completion::Usage;
use rig_core::operation::Completion;
use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
use rig_core::tool::DynamicTool;
use serde_json::{Value, json};
use tower::ServiceExt;

use core::SessionStore;
use core::protocol::META_TOOL_EVENT;
use infer::cards::{RegistryOptions, redact_card_spec};
use infer::config::InferAgent;
#[cfg(unix)]
use infer::config::Config;
use infer::delegate::{RemoteAgentConnection, RemoteAgentDirectory, RemoteAgentEntry};
use infer::{
    AgentAccessGate, GateDecision, McpInjection, Principal, Registry, Shared, gated_agents_router,
};

const TOKEN: &str = "adv-token";
static NEXT: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let index = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from("/tmp").join(format!(
        "iris-infer-adv-{}-{index}-{label}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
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

fn spec(id: &str) -> InferAgent {
    InferAgent {
        id: id.to_string(),
        name: id.to_string(),
        description: format!("卡 {id}"),
        ..Default::default()
    }
}

async fn open_registry(
    dir: &Path,
    socket: &Path,
    model: DynModel<Completion>,
    seed: Vec<InferAgent>,
) -> (Arc<Registry>, Arc<Shared>) {
    let store = SessionStore::open(dir.join("infer.db"))
        .await
        .expect("打开会话库");
    let shared = Arc::new(Shared::new(store, Some(256)));
    let registry = Registry::open(RegistryOptions {
        store_path: dir.join("cards.db"),
        seed,
        base: "http://localhost".to_string(),
        socket: socket.to_path_buf(),
        tools: Vec::<DynamicTool>::new(),
        model: Arc::new(move |_reference: &str| Ok(model.clone())),
        shared: Arc::clone(&shared),
        provider_key_file: dir.join("provider.key"),
        runtime_provider: Arc::new(std::sync::RwLock::new(None)),
    })
    .await
    .expect("打开卡片注册表");
    (registry, shared)
}

#[tokio::test]
async fn 默认卡保护与修订号与脱敏() {
    let dir = temp_dir("default-card");
    let socket = dir.join("infer.sock");
    let (registry, _shared) = open_registry(
        &dir,
        &socket,
        model(Vec::<Vec<MockStreamEvent>>::new()),
        vec![],
    )
    .await;

    // 无 provider/无种子时 iris 仍在库中，且 default/shared/allow_delegate 正确。
    let iris = registry.get("iris").await.expect("默认卡存在");
    assert!(iris.default);
    assert!(iris.shared);
    assert!(iris.allow_delegate);
    assert_eq!(registry.revision("iris").await, Some(1));

    // 删默认卡报 Conflict。
    let err = registry.delete("iris").await.expect_err("默认卡不可删");
    assert!(matches!(err, infer::CardError::Conflict(_)));
    assert!(
        err.to_string().contains("default_card_protected") || err.to_string().contains("默认卡")
    );

    // 普通卡默认 allow_delegate=true, shared=false。
    let card = registry.create(spec("writer")).await.expect("建卡");
    assert!(card.allow_delegate);
    assert!(!card.shared);

    // PATCH：合并字段，revision 递增；expected_revision 不符 409。
    let patched = registry
        .patch("writer", json!({"description": "改过"}), Some(1))
        .await
        .expect("patch 成功");
    assert_eq!(patched.description, "改过");
    assert_eq!(patched.name, "writer", "未提供的字段保留旧值");
    assert_eq!(registry.revision("writer").await, Some(2));
    let conflict = registry
        .patch("writer", json!({"name": "x"}), Some(1))
        .await
        .expect_err("旧 revision 应 409");
    assert!(matches!(conflict, infer::CardError::Conflict(_)));
    // patch.id 非空且不等路径 id。
    let bad = registry
        .patch("writer", json!({"id": "other"}), None)
        .await
        .expect_err("id 不一致应拒");
    assert!(matches!(bad, infer::CardError::Invalid(_)));
    // 默认卡不允许改 default=false。
    let denied = registry
        .update(
            "iris",
            InferAgent {
                id: "iris".into(),
                default: false,
                ..InferAgent::default()
            },
        )
        .await
        .expect_err("iris default=false 应拒");
    assert!(matches!(denied, infer::CardError::Conflict(_)));

    // 非 MCP 更新不换 instance。
    let before = registry
        .entry("writer")
        .await
        .unwrap()
        .instance()
        .to_string();
    registry
        .update(
            "writer",
            InferAgent {
                id: "writer".into(),
                name: "改名字".into(),
                ..patched
            },
        )
        .await
        .expect("update 成功");
    let after = registry
        .entry("writer")
        .await
        .unwrap()
        .instance()
        .to_string();
    assert_eq!(before, after, "非 MCP 更新不换 instance");

    // 脱敏。
    let spec = InferAgent {
        id: "r".into(),
        mcp: vec![core::McpConfig {
            name: "s".into(),
            url: Some("http://user:pass@localhost/mcp?token=abc&ok=1".into()),
            authorization: Some("Bearer secret".into()),
            headers: HashMap::from([("x-key".into(), "v".into())]),
            ..core::McpConfig::default()
        }],
        ..Default::default()
    };
    let redacted = redact_card_spec(&spec);
    assert_eq!(redacted.mcp[0].authorization.as_deref(), Some("***"));
    assert_eq!(redacted.mcp[0].headers["x-key"], "***");
    let url = redacted.mcp[0].url.clone().unwrap();
    assert!(!url.contains("pass"), "userinfo 密码应打码: {url}");
    assert!(!url.contains("abc"), "token 参数应打码: {url}");
    assert!(url.contains("ok=1"), "无害参数保留: {url}");

    // MCP 重名 400。
    let dup = registry
        .create(InferAgent {
            id: "dup".into(),
            mcp: vec![
                core::McpConfig {
                    name: "same".into(),
                    ..Default::default()
                },
                core::McpConfig {
                    name: "same".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        })
        .await
        .expect_err("mcp 重名应拒");
    assert!(matches!(dup, infer::CardError::Invalid(_)));
}

#[tokio::test]
async fn 旧卡片库迁移修复默认卡与补_revision_列() {
    let dir = temp_dir("migrate");
    let db = dir.join("cards.db");
    {
        let conn = rusqlite::Connection::open(&db).expect("旧库");
        conn.execute_batch("CREATE TABLE cards (id TEXT PRIMARY KEY, spec TEXT NOT NULL)")
            .expect("旧表");
        let broken = InferAgent {
            id: "not-iris".into(),
            name: "坏 Iris".into(),
            default: true,
            ..Default::default()
        };
        conn.execute(
            "INSERT INTO cards (id, spec) VALUES (?1, ?2)",
            rusqlite::params!["iris", serde_json::to_string(&broken).unwrap()],
        )
        .expect("旧 iris 行");
        let other = InferAgent {
            id: "other".into(),
            default: true,
            ..Default::default()
        };
        conn.execute(
            "INSERT INTO cards (id, spec) VALUES (?1, ?2)",
            rusqlite::params!["other", serde_json::to_string(&other).unwrap()],
        )
        .expect("旧 other 行");
    }
    let socket = dir.join("infer.sock");
    let (registry, _shared) = open_registry(
        &dir,
        &socket,
        model(Vec::<Vec<MockStreamEvent>>::new()),
        vec![],
    )
    .await;
    let iris = registry.get("iris").await.expect("iris 保留");
    assert_eq!(iris.name, "坏 Iris", "已有 iris 保留用户改过的其它字段");
    assert_eq!(iris.id, "iris", "强制修正 id");
    assert!(iris.default, "强制 default=true");
    let other = registry.get("other").await.expect("other 保留");
    assert!(!other.default, "非 iris 强制 default=false");
}

#[cfg(unix)]
#[tokio::test]
async fn serve_uds_绑定且卡片基址为_localhost_退出删套接字() {
    let dir = temp_dir("uds");
    let mut config = Config {
        db: dir.join("infer.db").display().to_string(),
        cards_db: dir.join("cards.db").display().to_string(),
        socket: dir.join("infer.sock").display().to_string(),
        ..Config::default()
    };
    config.http.public_url = "http://127.0.0.1:9/infer".to_string();
    let socket = config.socket_path();
    let server = infer::build(&config).await.expect("build");
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        server
            .serve_uds(async move {
                let _ = rx.await;
            })
            .await
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !socket.exists() {
        assert!(std::time::Instant::now() < deadline, "UDS 未起来");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // UDS 上的 /agents 列表与根卡都可用，卡片基址是 http://localhost。
    let client = core::a2a::unix_socket_client(&socket).expect("UDS client");
    let resp = client
        .get("http://localhost/agents")
        .send()
        .await
        .expect("GET /agents");
    assert_eq!(resp.status().as_u16(), 200);
    let cards: Vec<Value> = resp.json().await.expect("解析");
    assert!(
        cards.iter().any(|c| c["name"] == json!("Iris")),
        "应列出 iris: {cards:?}"
    );
    let resp = client
        .get("http://localhost/agents/iris/.well-known/agent-card.json")
        .send()
        .await
        .expect("GET card");
    let card: Value = resp.json().await.expect("解析卡片");
    let url = card["supportedInterfaces"][0]["url"]
        .as_str()
        .unwrap_or_default();
    assert!(
        url.starts_with("http://localhost/agents/iris/jsonrpc"),
        "UDS 卡片基址应为 localhost: {url}"
    );
    assert!(!url.contains("/infer"), "UDS 卡片不带 /infer 前缀: {url}");

    tx.send(()).expect("shutdown");
    tokio::time::timeout(std::time::Duration::from_secs(10), task)
        .await
        .expect("按时退出")
        .expect("不 panic")
        .expect("Ok");
    assert!(!socket.exists(), "退出删套接字");
}

struct GateAllowing {
    allowed: BTreeSet<String>,
}

#[async_trait]
impl AgentAccessGate for GateAllowing {
    async fn decide(&self, _request: &Request<Body>) -> Option<GateDecision> {
        Some(GateDecision {
            principal: Principal::new("peer:0123456789abcdef0123456789abcdef").ok()?,
            allowed_cards: Some(self.allowed.clone()),
            mcp_injection: McpInjection::ReplaceWith(vec![core::McpConfig {
                name: "srv".into(),
                url: Some("http://localhost/mcp".into()),
                socket: Some("/tmp/infer-adv-no-such.sock".into()),
                ..Default::default()
            }]),
            allow_parent_task_id: false,
            scope_allow_delegate: false,
        })
    }
}

#[tokio::test]
async fn 门控_acl_404_与_replace_with_覆盖外部_iris_mcp() {
    let dir = temp_dir("gate");
    let socket = dir.join("infer.sock");
    let (registry, _shared) = open_registry(
        &dir,
        &socket,
        model([turn([MockStreamEvent::text("不应到达")])]),
        vec![spec("allowed"), spec("hidden")],
    )
    .await;
    let gate = Arc::new(GateAllowing {
        allowed: BTreeSet::from(["allowed".to_string()]),
    });
    let router = gated_agents_router(
        Arc::clone(&registry),
        gate,
        "https://127.0.0.1:9/".to_string(),
    );

    // 未授权卡片 404。
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/agents/hidden/.well-known/agent-card.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    // 授权卡片 200，基址按 public_base 派生并声明 Bearer。
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/agents/allowed/.well-known/agent-card.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let card: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        card["supportedInterfaces"][0]["url"]
            .as_str()
            .unwrap()
            .starts_with("https://127.0.0.1:9/agents/allowed/jsonrpc")
    );
    assert!(card["securitySchemes"].is_object(), "门控卡应声明鉴权方案");

    // GET /agents 只列授权卡。
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/agents")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let cards: Vec<Value> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["name"], json!("allowed"));

    // 外部带伪造 iris.mcp 与 parent_task_id：被 ReplaceWith 覆盖 / 剥掉，任务会去连被注入的 srv 而失败。
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "SendMessage",
        "params": {
            "message": {
                "messageId": "m1",
                "role": "ROLE_USER",
                "parts": [{"text": "你好"}]
            },
            "metadata": {"iris.mcp": [], "iris.parent_task_id": "forged"}
        }
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/agents/allowed/jsonrpc")
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .header("x-iris-allow-parent-task", "true")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("srv") || text.contains("连接任务 MCP 失败"),
        "外部 iris.mcp 应被 ReplaceWith 覆盖: {text}"
    );
}

/// 测试用远端目录：返回第二实例的卡片。
struct TestDirectory {
    entry: RemoteAgentEntry,
    connection: RemoteAgentConnection,
    seen_principals: Mutex<Vec<String>>,
}

#[async_trait]
impl RemoteAgentDirectory for TestDirectory {
    async fn list_remote(&self, principal: &str, _query: Option<&str>) -> Vec<RemoteAgentEntry> {
        self.seen_principals
            .lock()
            .unwrap()
            .push(principal.to_string());
        vec![self.entry.clone()]
    }

    async fn resolve_remote_connection(
        &self,
        _agent_ref: &str,
        principal: &str,
    ) -> Option<RemoteAgentConnection> {
        self.seen_principals
            .lock()
            .unwrap()
            .push(principal.to_string());
        Some(self.connection.clone())
    }
}

/// 起本机内部入口：Unix 是 UDS，非 Unix 是宿主回环 TCP 并写回注册表基址。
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

#[tokio::test]
async fn 本地_delegate_继承归属主体并拒错误续接_跨实例远端不带父任务() {
    let dir = temp_dir("delegate-local");
    let socket = dir.join("infer.sock");
    let (registry, shared) = open_registry(
        &dir,
        &socket,
        model([
            turn([MockStreamEvent::tool_call(
                "c1",
                "delegate",
                json!({"target": "local:worker", "message": "子任务"}),
            )]),
            turn([MockStreamEvent::text("子回答")]),
            turn([MockStreamEvent::text("父回答")]),
        ]),
        vec![spec("boss"), spec("worker")],
    )
    .await;
    // 真实本机入口：本地 delegate 走它（Unix UDS / 非 Unix 回环 TCP）。
    let uds = serve_local(&registry, &socket).await;

    // 经对外入口发消息（主体是 token 主体），delegate 子任务应继承该主体。
    let router = infer::external_router(
        Arc::clone(&registry),
        Arc::new(infer::ExternalAuth::new(TOKEN, None)),
    );
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/agents/boss/jsonrpc")
                .header("a2a-version", "1.0")
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&json!({
                    "jsonrpc": "2.0", "id": 1, "method": "SendMessage",
                    "params": {"message": {"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "父任务"}], "contextId": "ctx-parent"}}
                })).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("父回答"), "父任务应完成: {text}");
    // 子任务归属主体继承父任务主体（不是 infer uid），且有 worker 卡的任务记录。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let owners = shared.task_owners.lock().unwrap().clone();
        if owners.len() >= 2 {
            let expected = infer::ExternalAuth::new(TOKEN, None)
                .principal()
                .to_string();
            assert!(
                owners.values().all(|owner| owner == &expected),
                "子任务应继承父任务主体: {owners:?}"
            );
            break;
        }
        assert!(std::time::Instant::now() < deadline, "等不到子任务登记");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    uds.abort();

    // 续接错误 task_id（不存在/不属于当前主体）被工具拒绝，不发 A2A 请求。
    let dir2 = temp_dir("delegate-resume");
    let socket2 = dir2.join("infer.sock");
    let (registry2, _shared2) = open_registry(
        &dir2,
        &socket2,
        model([
            turn([MockStreamEvent::tool_call(
                "c1",
                "delegate",
                json!({"target": "worker", "message": "续", "task_id": "no-such-task"}),
            )]),
            turn([MockStreamEvent::text("看到错误")]),
        ]),
        vec![spec("boss"), spec("worker")],
    )
    .await;
    let router2 = infer::external_router(
        Arc::clone(&registry2),
        Arc::new(infer::ExternalAuth::new(TOKEN, None)),
    );
    let resp = router2
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/agents/boss/jsonrpc")
                .header("a2a-version", "1.0")
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&json!({
                    "jsonrpc": "2.0", "id": 1, "method": "SendMessage",
                    "params": {"message": {"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "续接"}], "contextId": "ctx-r"}}
                })).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("看到错误"),
        "模型应看到工具错误后继续: {text}"
    );
}

#[tokio::test]
async fn 按主体并发限制与批量取消() {
    let dir = temp_dir("limit");
    let socket = dir.join("infer.sock");
    let blocking = DynamicTool::new(
        rig_core::completion::message::ToolName::new("block").unwrap(),
        "阻塞",
        json!({"type": "object"}),
        |_arguments: Value| {
            Box::pin(async {
                std::future::pending::<()>().await;
                Ok(rig_core::tool::ToolOutput::text("never"))
            })
        },
    );
    let store = SessionStore::open(dir.join("infer.db"))
        .await
        .expect("store");
    let shared = Arc::new(Shared::new(store, Some(256)));
    let auth = Arc::new(infer::ExternalAuth::new(TOKEN, None));
    shared.set_principal_task_limit(auth.principal(), 1);
    let registry = Registry::open(RegistryOptions {
        store_path: dir.join("cards.db"),
        seed: vec![spec("worker")],
        base: "http://localhost".to_string(),
        socket: socket.clone(),
        tools: vec![blocking],
        model: Arc::new(move |_r: &str| {
            Ok(model([
                turn([MockStreamEvent::tool_call("c1", "block", json!({}))]),
                turn([MockStreamEvent::text("不该到达")]),
                turn([MockStreamEvent::text("也不该到达")]),
            ]))
        }),
        shared: Arc::clone(&shared),
        provider_key_file: dir.join("provider.key"),
        runtime_provider: Arc::new(std::sync::RwLock::new(None)),
    })
    .await
    .expect("registry");
    // 两个不同 contextId 的请求同一主体：限额 1，第一个占位后第二个应 rate_limited。
    let send = |ctx: &'static str| {
        let registry = Arc::clone(&registry);
        let auth = Arc::clone(&auth);
        async move {
            let router = infer::external_router(registry, auth);
            let req = Request::builder()
                .method(Method::POST)
                .uri("/agents/worker/jsonrpc")
                .header("a2a-version", "1.0")
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&json!({
                    "jsonrpc": "2.0", "id": 1, "method": "SendMessage",
                    "params": {"message": {"messageId": "m", "role": "ROLE_USER", "parts": [{"text": "跑"}], "contextId": ctx}}
                })).unwrap()))
                .unwrap();
            let resp = router.oneshot(req).await.unwrap();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            String::from_utf8_lossy(&bytes).into_owned()
        }
    };
    let first = tokio::spawn(send("ctx-1"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while shared.running_tasks(auth.principal()) == 0 {
        assert!(std::time::Instant::now() < deadline, "第一个任务没占位");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let second = send("ctx-2").await;
    assert!(
        second.contains("rate_limited"),
        "超限应 rate_limited: {second}"
    );
    // 批量取消该主体。
    shared.cancel_principal(auth.principal());
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), first)
        .await
        .expect("取消应让第一个任务收手");
}

/// 第二实例：真实 TCP 上无鉴权的 agents_router（模拟已配对对端）。
async fn start_second_instance(
    dir: &Path,
    turns: Vec<Vec<MockStreamEvent>>,
) -> (
    String,
    Arc<Registry>,
    Arc<Shared>,
    tokio::task::JoinHandle<()>,
) {
    let store = SessionStore::open(dir.join("infer.db"))
        .await
        .expect("store2");
    let shared = Arc::new(Shared::new(store, Some(256)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind2");
    let addr = listener.local_addr().expect("addr2");
    let base = format!("http://{addr}");
    let registry = Registry::open(RegistryOptions {
        store_path: dir.join("cards.db"),
        seed: vec![spec("worker")],
        base: base.clone(),
        socket: dir.join("infer.sock"),
        tools: Vec::new(),
        model: Arc::new(move |_r: &str| Ok(model(turns.clone()))),
        shared: Arc::clone(&shared),
        provider_key_file: dir.join("provider.key"),
        runtime_provider: Arc::new(std::sync::RwLock::new(None)),
    })
    .await
    .expect("registry2");
    let router = infer::agents_router(Arc::clone(&registry));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (base, registry, shared, handle)
}

#[tokio::test]
async fn 跨第二实例远端_delegate_不带父任务且成功() {
    let dir_local = temp_dir("remote-local");
    let dir_remote = temp_dir("remote-peer");
    let (base, _registry2, shared2, handle) = start_second_instance(
        &dir_remote,
        vec![
            // 远端 worker 的模型轮次（只有一轮，无工具）
            vec![
                MockStreamEvent::text("远端回答"),
                MockStreamEvent::final_response(Usage::default()),
            ],
        ],
    )
    .await;

    let socket = dir_local.join("infer.sock");
    let registry = {
        let store = SessionStore::open(dir_local.join("infer.db"))
            .await
            .expect("store1");
        let shared = Arc::new(Shared::new(store, Some(256)));
        Registry::open(RegistryOptions {
            store_path: dir_local.join("cards.db"),
            seed: vec![spec("boss")],
            base: "http://localhost".to_string(),
            socket: socket.clone(),
            tools: Vec::new(),
            model: Arc::new(move |_r: &str| {
                Ok(model([
                    turn([MockStreamEvent::tool_call(
                        "c1",
                        "delegate",
                        json!({"target": "peer:0123456789abcdef0123456789abcdef/worker", "message": "跨机干活"}),
                    )]),
                    turn([MockStreamEvent::text("已委派")]),
                ]))
            }),
            shared,
            provider_key_file: dir_local.join("provider.key"),
            runtime_provider: Arc::new(std::sync::RwLock::new(None)),
        })
        .await
        .expect("registry1")
    };
    // 远端目录：给出第二实例的卡片与连接材料（普通 reqwest client）。
    let card = registry_card_of(&base, "worker").await;
    let client = a2a_client::default_reqwest_client(None).expect("http client");
    let directory = Arc::new(TestDirectory {
        entry: RemoteAgentEntry {
            agent_ref: "peer:0123456789abcdef0123456789abcdef/worker".to_string(),
            name: "worker".to_string(),
            description: "远端".to_string(),
            peer_id: Some("0123456789abcdef0123456789abcdef".to_string()),
            online: true,
        },
        connection: RemoteAgentConnection {
            card: card.clone(),
            bearer: Some(TOKEN.to_string()),
            client,
            base_url: base.clone(),
        },
        seen_principals: Mutex::new(Vec::new()),
    });
    registry.set_remote_agent_directory(directory.clone());

    let auth = Arc::new(infer::ExternalAuth::new(TOKEN, None));
    let router = infer::external_router(Arc::clone(&registry), auth);
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/agents/boss/jsonrpc")
                .header("a2a-version", "1.0")
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&json!({
                    "jsonrpc": "2.0", "id": 1, "method": "SendMessage",
                    "params": {"message": {"messageId": "m1", "role": "ROLE_USER", "parts": [{"text": "委派"}], "contextId": "ctx-r"}}
                })).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("已委派"),
        "父任务应完成并看到远端结果: {text}"
    );
    // 目录收到的是最终归属主体（token:...）。
    let seen = directory.seen_principals.lock().unwrap().clone();
    assert!(
        seen.iter().any(|p| p.starts_with("token:")),
        "目录应收到最终归属主体: {seen:?}"
    );
    // 远端成功跑了子任务：如果有 parent_task_id，远端会以「父任务不存在」报错。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let owners = shared2.task_owners.lock().unwrap().clone();
        if !owners.is_empty() {
            assert_eq!(owners.len(), 1, "远端只应跑了一个子任务: {owners:?}");
            assert!(
                owners.values().all(|o| o == "none"),
                "远端子任务主体是本地无主体，而非继承第一实例的 task: {owners:?}"
            );
            break;
        }
        assert!(std::time::Instant::now() < deadline, "远端子任务没跑");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    handle.abort();
}

async fn registry_card_of(base: &str, id: &str) -> a2a::AgentCard {
    core::a2a::resolve_card(&format!("{base}/agents/{id}"), None)
        .await
        .expect("取第二实例卡片")
}

#[tokio::test]
async fn 流里出现_iris_tool_event_事件且_delegate_目标为规范_agent_ref() {
    let dir = temp_dir("tool-event");
    let socket = dir.join("infer.sock");
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind tcp");
    let addr = tcp.local_addr().expect("addr");
    let base = format!("http://{addr}");
    let store = SessionStore::open(dir.join("infer.db"))
        .await
        .expect("store");
    let shared = Arc::new(Shared::new(store, Some(256)));
    let worker_spec = InferAgent {
        model: "child".to_string(),
        ..spec("worker")
    };
    let registry = Registry::open(RegistryOptions {
        store_path: dir.join("cards.db"),
        seed: vec![spec("boss"), worker_spec],
        base: base.clone(),
        socket: socket.clone(),
        tools: Vec::new(),
        // 子卡用独立脚本（单轮回答），父卡两轮工具调用后收尾。
        model: Arc::new(move |reference: &str| {
            if reference == "child" {
                Ok(model([turn([MockStreamEvent::text("子回答")])]))
            } else {
                Ok(model([
                    turn([MockStreamEvent::tool_call(
                        "c1",
                        "agent_list",
                        json!({"kind": "local"}),
                    )]),
                    turn([MockStreamEvent::tool_call(
                        "c2",
                        "delegate",
                        json!({"target": "worker", "message": "你好子代理"}),
                    )]),
                    turn([MockStreamEvent::text("父回答")]),
                ]))
            }
        }),
        shared,
        provider_key_file: dir.join("provider.key"),
        runtime_provider: Arc::new(std::sync::RwLock::new(None)),
    })
    .await
    .expect("registry");
    // 真实本机入口给本地 delegate 用（Unix UDS / 非 Unix 回环 TCP）。
    let uds = serve_local(&registry, &socket).await;

    // 对外入口挂 TCP 用官方客户端走流式，收集 StatusUpdate metadata。
    let router = infer::external_router(
        Arc::clone(&registry),
        Arc::new(infer::ExternalAuth::new(TOKEN, None)),
    );
    let handle = tokio::spawn(async move {
        let _ = axum::serve(tcp, router).await;
    });
    let card = core::a2a::resolve_card(&format!("{base}/agents/boss"), Some(TOKEN))
        .await
        .expect("card");
    let client: Arc<A2AClient<Box<dyn Transport>>> = Arc::new(
        a2a_client::A2AClientFactory::builder()
            .with_interceptor(Arc::new(a2a_client::auth::AuthInterceptor::bearer(
                TOKEN.to_string(),
            )))
            .build()
            .create_from_card(&card)
            .await
            .expect("client"),
    );
    let message = Message::new(Role::User, vec![Part::text("开始")]);
    let mut events: Vec<a2a::StreamResponse> = Vec::new();
    let reply = core::a2a::call(
        &client,
        core::a2a::Call::new(message).streaming(true).metadata(None),
        |event| events.push(clone_stream_event(event)),
    )
    .await
    .expect("call");
    assert_eq!(reply.text(), "父回答");
    let mut tool_events: Vec<Value> = Vec::new();
    for event in &events {
        if let a2a::StreamResponse::StatusUpdate(update) = event
            && let Some(metadata) = &update.metadata
            && let Some(value) = metadata.get(META_TOOL_EVENT)
        {
            tool_events.push(value.clone());
        }
    }
    assert!(
        tool_events.iter().any(|e| e["name"] == json!("agent_list")),
        "应出现 agent_list 事件: {tool_events:?}"
    );
    let delegate_input = tool_events
        .iter()
        .find(|e| e["name"] == json!("delegate") && e["state"] == json!("input-available"))
        .expect("应有 delegate input-available");
    assert_eq!(
        delegate_input["input"]["target"],
        json!("local:worker"),
        "target 应规范化为 local:worker"
    );
    assert_eq!(delegate_input["input"]["message"], json!("你好子代理"));
    let delegate_output = tool_events
        .iter()
        .find(|e| e["name"] == json!("delegate") && e["state"] == json!("output-available"))
        .expect("应有 delegate output-available");
    assert_eq!(
        delegate_output["output"]["agent_ref"],
        json!("local:worker")
    );
    assert!(
        delegate_output["output"].get("reply").is_none(),
        "output 不含整段 reply"
    );
    handle.abort();
    uds.abort();
}

/// 把 `&StreamResponse` 复制一份用于断言（官方类型实现 Clone）。
fn clone_stream_event(event: &a2a::StreamResponse) -> a2a::StreamResponse {
    event.clone()
}
