//! khala 作为 A2A 客户端的节点派发：流式与非流式卡片两条路径。
//!
//! 用官方 `a2a-server-lf` 在 Unix 套接字上起假 infer，用真实的 `A2aDispatcher`
//! （[`App::from_config`] 自己建的那个）走完整的「调度 → 取卡片 → 发任务 →
//! 结果与用量写回图」。协议类型、传输与服务端全部复用上游，不手写 JSON-RPC。
//!
//! 整个文件只在 Unix 上编译：假 infer 挂在 Unix 域套接字上（Windows 没有 UDS）。
#![cfg(unix)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ::a2a::{
    A2AError, AgentCapabilities, AgentCard, AgentInterface, AgentSkill, Artifact, Part,
    StreamResponse, TRANSPORT_PROTOCOL_JSONRPC, Task, TaskArtifactUpdateEvent, TaskState,
    TaskStatus, TaskStatusUpdateEvent,
};
use a2a_server::agent_card::agent_card_router;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::{
    AgentExecutor, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore, StaticAgentCard,
};
use core::protocol::{ARTIFACT_RESPONSE, META_USAGE};
use futures::stream::{self, BoxStream};
use khala::config::{A2aConfig, KhalaConfig};
use khala::daemon::{App, GraphView};
use khala::graph::NodeStatus;
use rig_core::completion::Usage;
use serde_json::Value;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!(
            "/tmp/khala-a2a-{}-{label}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn usage() -> Usage {
    Usage::new()
        .input_tokens(7)
        .output_tokens(3)
        .total_tokens(10)
}

fn usage_metadata() -> HashMap<String, Value> {
    HashMap::from([(
        META_USAGE.to_string(),
        serde_json::to_value(usage()).expect("用量能序列化"),
    )])
}

/// 假 infer 的卡片；`streaming` 决定 khala 走流式还是非流式派发。
fn agent_card(streaming: bool) -> AgentCard {
    AgentCard {
        name: "fake-infer".to_string(),
        description: "假 infer".to_string(),
        version: "1.0".to_string(),
        supported_interfaces: vec![AgentInterface::new(
            "http://localhost/jsonrpc",
            TRANSPORT_PROTOCOL_JSONRPC,
        )],
        capabilities: AgentCapabilities {
            streaming: Some(streaming),
            ..Default::default()
        },
        default_input_modes: vec!["text/plain".to_string()],
        default_output_modes: vec!["text/plain".to_string()],
        skills: vec![AgentSkill {
            id: "chat".to_string(),
            name: "聊天".to_string(),
            description: "给出答案".to_string(),
            tags: vec!["chat".to_string()],
            examples: None,
            input_modes: None,
            output_modes: None,
            security_requirements: None,
        }],
        provider: None,
        documentation_url: None,
        icon_url: None,
        security_schemes: None,
        security_requirements: None,
        signatures: None,
    }
}

fn answer_artifact(text: &str) -> Artifact {
    Artifact {
        artifact_id: ARTIFACT_RESPONSE.to_string(),
        name: None,
        description: None,
        parts: vec![Part::text(text)],
        metadata: Some(usage_metadata()),
        extensions: None,
    }
}

fn canceled_task(task_id: String, context_id: String) -> StreamResponse {
    StreamResponse::Task(Task {
        id: task_id,
        context_id,
        status: TaskStatus {
            state: TaskState::Canceled,
            message: None,
            timestamp: None,
        },
        artifacts: None,
        history: None,
        metadata: None,
    })
}

/// 流式卡片：一条事件流里给出 Working → 答案 artifact → Completed。
#[derive(Clone, Copy)]
struct StreamingAnswer;

impl AgentExecutor for StreamingAnswer {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let task_id = ctx.task_id;
        let context_id = ctx.context_id;
        let events = vec![
            Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id: task_id.clone(),
                context_id: context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Working,
                    message: None,
                    timestamp: None,
                },
                metadata: None,
            })),
            Ok(StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                task_id: task_id.clone(),
                context_id: context_id.clone(),
                artifact: answer_artifact("流式答案"),
                append: Some(false),
                last_chunk: Some(true),
                metadata: None,
            })),
            Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id,
                context_id,
                status: TaskStatus {
                    state: TaskState::Completed,
                    message: None,
                    timestamp: None,
                },
                metadata: Some(usage_metadata()),
            })),
        ];
        Box::pin(stream::iter(events))
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(stream::once(async move {
            Ok(canceled_task(ctx.task_id, ctx.context_id))
        }))
    }
}

/// 非流式卡片：先给一个 Working 任务快照（`returnImmediately` 会在这里截断），
/// 稍后才把任务收尾成带答案 artifact 的 Completed，khala 必须靠 `GetTask` 轮询
/// 才能拿到终态与用量。
#[derive(Clone, Copy)]
struct PolledAnswer;

impl AgentExecutor for PolledAnswer {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let task_id = ctx.task_id;
        let context_id = ctx.context_id;
        let (sender, receiver) =
            tokio::sync::mpsc::unbounded_channel::<Result<StreamResponse, A2AError>>();
        tokio::spawn(async move {
            let _ = sender.send(Ok(StreamResponse::Task(Task {
                id: task_id.clone(),
                context_id: context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Working,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            })));
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = sender.send(Ok(StreamResponse::Task(Task {
                id: task_id,
                context_id,
                status: TaskStatus {
                    state: TaskState::Completed,
                    message: None,
                    timestamp: None,
                },
                artifacts: Some(vec![answer_artifact("轮询答案")]),
                history: None,
                metadata: None,
            })));
        });
        Box::pin(stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|item| (item, receiver))
        }))
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(stream::once(async move {
            Ok(canceled_task(ctx.task_id, ctx.context_id))
        }))
    }
}

/// 记假 infer 收到的 HTTP 请求数：卡片 GET + 每个 JSON-RPC 请求各算一次。
async fn count_requests(
    axum::extract::State(count): axum::extract::State<Arc<AtomicUsize>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    count.fetch_add(1, Ordering::SeqCst);
    next.run(request).await
}

/// 在 Unix 套接字上起一个官方假 A2A 服务端，返回监听任务与请求计数器。
async fn start_fake_infer(
    socket: &Path,
    streaming: bool,
    executor: impl AgentExecutor,
) -> (tokio::task::JoinHandle<()>, Arc<AtomicUsize>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let card = agent_card(streaming);
    let handler = DefaultRequestHandler::new(executor, InMemoryTaskStore::new())
        .with_capabilities(card.capabilities.clone());
    let handler = Arc::new(handler);
    let app = axum::Router::new()
        .nest("/jsonrpc", jsonrpc_router(handler))
        .merge(agent_card_router(Arc::new(StaticAgentCard::new(card))))
        .layer(axum::middleware::from_fn_with_state(
            requests.clone(),
            count_requests,
        ));
    let _ = std::fs::remove_file(socket);
    let listener = tokio::net::UnixListener::bind(socket).expect("绑定假 infer 套接字失败");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (handle, requests)
}

fn khala_config(dir: &Path, infer_socket: &Path) -> KhalaConfig {
    let a2a = A2aConfig {
        socket: infer_socket.display().to_string(),
        ..A2aConfig::default()
    };
    KhalaConfig {
        socket: dir.join("khala.sock").display().to_string(),
        db_dir: dir.join("db").display().to_string(),
        node_socket_dir: dir.join("node-sockets").display().to_string(),
        retries: 0,
        a2a,
        ..KhalaConfig::default()
    }
}

/// 等图上的 goal 节点静止（不再 running），返回当时的快照。
async fn wait_settled(app: &Arc<App>, graph: &str) -> GraphView {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let view = app.snapshot(graph).await.expect("读图快照失败");
            let goal = view.graph.node("goal").expect("图里应有 goal 节点");
            if !matches!(goal.status, NodeStatus::Pending | NodeStatus::Running)
                && view.in_flight == 0
            {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("等节点收尾超时")
}

#[tokio::test]
async fn 流式与非流式卡片的节点派发都把答案与用量写回图() {
    // 流式卡片：一条 SendStreamingMessage 的事件流直接给出答案与用量，不需要轮询。
    let dir = TempDir::new("stream");
    let infer_socket = dir.0.join("infer.sock");
    let (server, requests) = start_fake_infer(&infer_socket, true, StreamingAnswer).await;
    let app = Arc::new(
        App::from_config(khala_config(&dir.0, &infer_socket))
            .await
            .expect("构造 App 失败"),
    );
    let graph = app
        .create_graph("流式派发", "", "", "", "")
        .await
        .expect("建图失败")
        .id;
    app.handle(&graph)
        .expect("取图句柄失败")
        .run()
        .await
        .expect("run 失败");
    let view = wait_settled(&app, &graph).await;
    let goal = view.graph.node("goal").unwrap();
    assert_eq!(
        goal.status,
        NodeStatus::Done,
        "{}: {:?}",
        goal.status,
        goal.note
    );
    assert_eq!(goal.result.as_deref(), Some("流式答案"));
    assert_eq!(goal.usage, usage(), "流式终态 metadata 里的用量要写回");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "流式路径只应有卡片 GET + 一次 SendStreamingMessage"
    );
    app.shutdown_all().await;
    server.abort();

    // 非流式卡片：returnImmediately 先拿到 Working 任务，再靠 GetTask 轮询到终态。
    let dir = TempDir::new("polled");
    let infer_socket = dir.0.join("infer.sock");
    let (server, requests) = start_fake_infer(&infer_socket, false, PolledAnswer).await;
    let app = Arc::new(
        App::from_config(khala_config(&dir.0, &infer_socket))
            .await
            .expect("构造 App 失败"),
    );
    let graph = app
        .create_graph("非流式派发", "", "", "", "")
        .await
        .expect("建图失败")
        .id;
    app.handle(&graph)
        .expect("取图句柄失败")
        .run()
        .await
        .expect("run 失败");
    let view = wait_settled(&app, &graph).await;
    let goal = view.graph.node("goal").unwrap();
    assert_eq!(
        goal.status,
        NodeStatus::Done,
        "{}: {:?}",
        goal.status,
        goal.note
    );
    assert_eq!(goal.result.as_deref(), Some("轮询答案"));
    assert_eq!(
        goal.usage,
        usage(),
        "非流式路径从 artifact metadata 里的 iris.usage 读回用量"
    );
    assert!(
        requests.load(Ordering::SeqCst) >= 3,
        "非流式路径应有卡片 GET + SendMessage + 至少一次 GetTask，实际 {}",
        requests.load(Ordering::SeqCst)
    );
    app.shutdown_all().await;
    server.abort();
}

#[tokio::test]
async fn 连不上_infer_时节点落_failed_并保留失败原因() {
    let dir = TempDir::new("noinfer");
    // 没有任何服务在监听这个路径：取卡片就失败，不做重试（retries=0）。
    let infer_socket = dir.0.join("missing.sock");
    let app = Arc::new(
        App::from_config(khala_config(&dir.0, &infer_socket))
            .await
            .expect("构造 App 失败"),
    );
    let graph = app
        .create_graph("连不上 infer", "", "", "", "")
        .await
        .expect("建图失败")
        .id;
    app.handle(&graph)
        .expect("取图句柄失败")
        .run()
        .await
        .expect("run 失败");
    let view = wait_settled(&app, &graph).await;
    let goal = view.graph.node("goal").unwrap();
    assert_eq!(goal.status, NodeStatus::Failed);
    let note = goal.note.as_deref().unwrap_or_default();
    assert!(
        note.contains("获取 AgentCard 失败"),
        "失败原因要落到节点备注：{note}"
    );
    assert!(goal.result.is_none());
    app.shutdown_all().await;
}

#[tokio::test]
async fn 节点派发的_a2a_请求把节点作用域端点交给远端() {
    // 不需要真的完成推理：只要确认请求里的 metadata 带着本次尝试的节点端点与凭据。
    let dir = TempDir::new("meta");
    let infer_socket = dir.0.join("infer.sock");
    let seen: Arc<tokio::sync::Mutex<Vec<Value>>> = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let (server, _requests) =
        start_fake_infer(&infer_socket, true, CaptureAnswer { seen: seen.clone() }).await;
    let app = Arc::new(
        App::from_config(khala_config(&dir.0, &infer_socket))
            .await
            .expect("构造 App 失败"),
    );
    let graph = app
        .create_graph("带元数据", "", "", "", "")
        .await
        .expect("建图失败")
        .id;
    app.handle(&graph)
        .expect("取图句柄失败")
        .run()
        .await
        .expect("run 失败");
    let view = wait_settled(&app, &graph).await;
    assert_eq!(
        view.graph.node("goal").unwrap().status,
        NodeStatus::Done,
        "假 infer 应完成推理"
    );
    let requests = seen.lock().await.clone();
    let metadata = requests.first().expect("应收到一次节点派发").clone();
    let servers = metadata["iris.mcp"].as_array().expect("iris.mcp 数组");
    assert_eq!(servers[0]["name"], "khala-node");
    assert_eq!(servers[0]["transport"], "http");
    assert_eq!(servers[0]["url"], "http://localhost/mcp");
    let socket = servers[0]["socket"].as_str().expect("节点端点 socket");
    assert!(socket.starts_with(&dir.0.join("node-sockets").display().to_string()));
    assert_eq!(metadata["khala.node_id"], "goal");
    assert_eq!(
        metadata["khala.graph_token"].as_str(),
        Some(
            metadata["khala.node_mcp"]["token"]
                .as_str()
                .unwrap_or_default()
        ),
        "凭据要同时出现在 khala.graph_token 与 khala.node_mcp"
    );
    let text = serde_json::to_string(&metadata).unwrap();
    assert!(
        !text.contains(&graph),
        "请求 metadata 不得携带图 id：{text}"
    );
    app.shutdown_all().await;
    server.abort();
}

/// 把假 infer 收到的请求 metadata 记下来，然后把任务收尾成 `Completed`。
#[derive(Clone)]
struct CaptureAnswer {
    seen: Arc<tokio::sync::Mutex<Vec<Value>>>,
}

impl AgentExecutor for CaptureAnswer {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let seen = self.seen.clone();
        let metadata = ctx.metadata.clone();
        let task_id = ctx.task_id;
        let context_id = ctx.context_id;
        let (sender, receiver) =
            tokio::sync::mpsc::unbounded_channel::<Result<StreamResponse, A2AError>>();
        tokio::spawn(async move {
            let recorded = metadata.unwrap_or_default();
            seen.lock()
                .await
                .push(serde_json::to_value(&recorded).expect("metadata 能序列化"));
            let _ = sender.send(Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id: task_id.clone(),
                context_id: context_id.clone(),
                status: TaskStatus {
                    state: TaskState::Completed,
                    message: None,
                    timestamp: None,
                },
                metadata: None,
            })));
        });
        Box::pin(stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|item| (item, receiver))
        }))
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(stream::once(async move {
            Ok(canceled_task(ctx.task_id, ctx.context_id))
        }))
    }
}
