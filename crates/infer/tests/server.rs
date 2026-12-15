//! infer 的端到端测试：真实监听端口，用官方 a2a-client-lf 当客户端。

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use a2a::{
    AgentCard, CancelTaskRequest, Message, Part, Role, SendMessageRequest, StreamResponse,
    TaskState,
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

use infer::{AgentRuntime, METADATA_PARENT, Shared, assemble, build_card};
use core::config::InferAgent;
use core::{SessionStore, TaskScope};

const AGENT: &str = "test";
const TOKEN: &str = "t0k";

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
    let dir = std::env::temp_dir().join(format!("iris-infer-test-{}-{nanos}-{index}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir.join("infer.db")
}

/// 一轮流式回复，用量全空。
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

async fn start(model: DynModel<Completion>, tools: Vec<DynamicTool>) -> Running {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定端口");
    let addr = listener.local_addr().expect("本机地址");
    let base = format!("http://{addr}");
    let store = SessionStore::open(temp_db()).await.expect("打开会话库");
    let shared = Arc::new(Shared {
        store,
        tokens: HashMap::from([(TOKEN.to_string(), "tester".to_string())]),
        lineage: Mutex::new(HashMap::new()),
        task_mcp_commands: Vec::new(),
    });
    let card = build_card(&spec(), &base, AGENT);
    let runtime = AgentRuntime {
        id: AGENT.to_string(),
        card: card.clone(),
        model,
        tools,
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

    // 上下文落到 SQLite：system、user、assistant 三条，键是主体/智能体/上下文。
    let context_id = events
        .iter()
        .find_map(|event| match event {
            StreamResponse::Task(task) => Some(task.context_id.clone()),
            StreamResponse::StatusUpdate(update) => Some(update.context_id.clone()),
            StreamResponse::ArtifactUpdate(update) => Some(update.context_id.clone()),
            StreamResponse::Message(_) => None,
        })
        .expect("要有 context_id");
    let key = format!("tester:{AGENT}:{context_id}");
    let context = running.shared.store.load(&key).await.expect("读回上下文");
    assert_eq!(context.len(), 3);
    assert_eq!(context[1], rig_core::completion::Message::user("在吗"));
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
        METADATA_PARENT.to_string(),
        Value::String(parent_task.clone()),
    )]));
    let mut stream = client
        .send_streaming_message(&child)
        .await
        .expect("子任务");
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("子任务事件"));
    }
    let (_, state, _) = summarize(&events);
    assert_eq!(state, Some(TaskState::Completed));

    let child_scope = seen.lock().expect("记录锁")[1].clone();
    assert_eq!(child_scope.depth, 1);
    assert_eq!(child_scope.parent_task_id.as_deref(), Some(parent_task.as_str()));
}

#[tokio::test]
async fn 取消运行中的任务并在同一上下文拒绝并发() {
    let started = Arc::new(Notify::new());
    let notify = Arc::clone(&started);
    let blocking = DynamicTool::new_with_context(
        rig_core::completion::message::ToolName::new("block").unwrap(),
        "阻塞直到被取消",
        json!({"type": "object", "properties": {}}),
        move |_context: &mut ToolContext, _arguments: Value| {
            let notify = Arc::clone(&notify);
            Box::pin(async move {
                notify.notify_one();
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(ToolOutput::text("做完了"))
            })
        },
    );
    let running = start(
        model([
            turn([MockStreamEvent::tool_call("call_1", "block", json!({}))]),
            turn([MockStreamEvent::text("完成")]),
        ]),
        vec![blocking],
    )
    .await;
    let client = client(&running.card, TOKEN).await;

    let mut stream = client
        .send_streaming_message(&request("慢活"))
        .await
        .expect("开始任务");
    let first = stream.next().await.expect("首个事件").expect("事件");
    let task_id = match &first {
        StreamResponse::Task(task) => task.id.clone(),
        StreamResponse::StatusUpdate(update) => update.task_id.clone(),
        StreamResponse::ArtifactUpdate(update) => update.task_id.clone(),
        StreamResponse::Message(_) => panic!("首事件不该是消息"),
    };
    let context_id = match &first {
        StreamResponse::Task(task) => task.context_id.clone(),
        StreamResponse::StatusUpdate(update) => update.context_id.clone(),
        StreamResponse::ArtifactUpdate(update) => update.context_id.clone(),
        StreamResponse::Message(_) => unreachable!(),
    };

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
