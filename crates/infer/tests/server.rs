//! infer 的端到端测试：用官方 a2a-client-lf 调本机路由（测试用临时 TCP，
//! 产品运行时只监听 UDS、不做鉴权）。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use a2a::{
    AgentCard, GetTaskRequest, Message, Part, Role, SendMessageRequest, StreamResponse, TaskState,
};
use a2a_client::agent_card::AgentCardResolver;
use a2a_client::{A2AClient, A2AClientFactory, Transport};
use futures::StreamExt;
use rig_core::DynModel;
use rig_core::completion::Usage;
use rig_core::operation::Completion;
use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
use serde_json::json;

use core::SessionStore;
use core::protocol::META_MCP;
use infer::config::InferAgent;
use infer::{AgentRuntime, Shared, assemble, build_card};

const AGENT: &str = "test";
static NEXT_DB: AtomicUsize = AtomicUsize::new(0);

fn temp_db() -> PathBuf {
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
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start(model: DynModel<Completion>, tools: Vec<rig_core::tool::DynamicTool>) -> Running {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定端口");
    let addr = listener.local_addr().expect("本机地址");
    let base = format!("http://{addr}");
    let store = SessionStore::open(temp_db()).await.expect("打开会话库");
    let shared = Arc::new(Shared {
        store,
        lineage: Mutex::new(HashMap::new()),
        task_owners: Mutex::new(HashSet::new()),
        terminal_task_limit: Some(256),
    });
    let card = build_card(&spec(), &base, AGENT);
    let runtime = AgentRuntime {
        id: AGENT.to_string(),
        card: card.clone(),
        model,
        tools,
        self_tool: None,
        system_prompt: "你是测试智能体。".to_string(),
        temperature: None,
    };
    let server = assemble(
        Arc::clone(&shared),
        vec![runtime],
        Some(card.clone()),
        PathBuf::from("/tmp/unused-infer.sock"),
    );
    let router = server.router();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Running {
        base,
        shared,
        handle,
    }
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
    // 会话键是 <agent><context_id> 两段长度前缀编码。
    let key = format!("{}:{AGENT}{}:{context_id}", AGENT.len(), context_id.len());
    let context = running.shared.store.load(&key).await.expect("读回上下文");
    assert_eq!(context.len(), 3);
    assert_eq!(context[1], rig_core::completion::Message::user("在吗"));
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
