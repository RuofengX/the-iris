//! 跨服务端到端测试的共享夹具。
//!
//! 每个场景都起真实的本机服务：Unix 域套接字上的 Streamable HTTP MCP / A2A
//! JSON-RPC，或 TCP 上的对外 HTTP 入口；再经 `infer` 的公开 API（[`Registry`]、
//! [`agents_router`]、`external_router`）串起来。推理模型用 rig 自带的
//! `MockCompletionModel` 按脚本发工具调用，并用它记录的 `CompletionRequest`
//! 看模型第二轮是否真的收到了工具结果。
//!
//! 这里只做夹具：临时目录、服务启动（Drop 时关掉）、UDS 上的 A2A 调用与从
//! 模型请求里读工具结果；协议与工具类型都直接用上游，不自造同名类型。

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use a2a::{Message, Part, Role};
use axum::Router;
use core::SessionStore;
use core::daemon::{SocketOptions, bind_unix_with};
use infer::cards::{ModelFactory, RegistryOptions};
use infer::config::InferAgent;
use infer::{Registry, Shared, agents_router};
use rig_core::DynModel;
use rig_core::completion::message::{Message as RigMessage, UserContent};
use rig_core::completion::{CompletionRequest, Usage};
use rig_core::operation::Completion;
use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
use rig_core::tool::DynamicTool;
use serde_json::{Value, json};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// 测试用临时目录；`Drop` 时递归删除。
///
/// 固定放在 `/tmp`（不用 `$TMPDIR`）：Unix 域套接字路径受 `SUN_LEN` 限制，
/// 临时目录名太长会把套接字路径顶出去。
pub struct TempDir(PathBuf);

impl TempDir {
    /// 建一个本轮唯一的空目录。
    pub fn new(label: &str) -> Self {
        let index = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir =
            PathBuf::from("/tmp").join(format!("iris-e2e-{}-{index}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录失败");
        Self(dir)
    }

    /// 目录路径。
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 后台服务任务的 `Drop` 守卫：drop 时中止任务（等价于关掉监听）。
pub struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl AbortOnDrop {
    /// 把 future 放到当前运行时里跑，返回守卫。
    pub fn spawn<F>(future: F) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        Self(tokio::spawn(future))
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 一个脚本回合的流式事件：给出的片段加上收尾的 `final_response`。
pub fn turn(events: impl IntoIterator<Item = MockStreamEvent>) -> Vec<MockStreamEvent> {
    let mut events: Vec<MockStreamEvent> = events.into_iter().collect();
    events.push(MockStreamEvent::final_response(Usage::default()));
    events
}

/// 按脚本流式回答的 mock 模型；返回给 infer 用的句柄与可事后查请求的原句柄。
///
/// `MockCompletionModel` 的克隆共享脚本与已记录的请求，所以模型工厂每次
/// `clone()` 出去的句柄，与这里留下的句柄读到的是同一份请求记录。
pub fn mock_model(
    turns: impl IntoIterator<Item = Vec<MockStreamEvent>>,
) -> (DynModel<Completion>, MockCompletionModel) {
    let model = MockCompletionModel::from_stream_turns(turns);
    (model.clone().into(), model)
}

/// 一个端到端测试卡片（智能体）。
pub fn agent(id: &str) -> InferAgent {
    InferAgent {
        id: id.to_string(),
        name: format!("智能体 {id}"),
        description: "跨服务端到端测试".to_string(),
        ..Default::default()
    }
}

/// 请求 metadata 里的 `iris.mcp`：一串指向 UDS 上 `/mcp` 的 HTTP MCP。
pub fn mcp_metadata(name: &str, socket: &Path) -> HashMap<String, Value> {
    HashMap::from([(
        core::protocol::META_MCP.to_string(),
        json!([json!({
            "name": name,
            "url": "http://localhost/mcp",
            "socket": socket.display().to_string(),
        })]),
    )])
}

/// 从一次模型请求里读出的工具结果：工具名、拼接后的文本、是否错误。
pub fn tool_results(request: &CompletionRequest) -> Vec<(String, String, bool)> {
    request
        .chat_history
        .iter()
        .flat_map(|message| match message.as_ref() {
            RigMessage::User { content } => content
                .iter()
                .filter_map(|item| {
                    let UserContent::ToolResult(result) = item else {
                        return None;
                    };
                    let text = result
                        .content
                        .iter()
                        .map(|content| content.to_text("[图片]"))
                        .collect::<Vec<_>>()
                        .join("");
                    Some((result.name.to_string(), text, result.is_error))
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect()
}

/// 打开的卡片注册表与会话状态，供需要自己排布入口的测试使用。
pub struct OpenRegistry {
    /// 卡片注册表。
    pub registry: Arc<Registry>,
    /// 各卡片共享的会话状态。
    pub shared: Arc<Shared>,
}

/// 在 `dir` 下开会话库、卡片库并补种 `seed`；模型固定用 `model`。
pub async fn open_registry(
    dir: &Path,
    model: DynModel<Completion>,
    seed: Vec<InferAgent>,
    tools: Vec<DynamicTool>,
) -> OpenRegistry {
    let store = SessionStore::open(dir.join("infer.db"))
        .await
        .expect("打开会话库失败");
    let shared = Arc::new(Shared {
        store,
        lineage: Mutex::new(HashMap::new()),
        task_owners: Mutex::new(HashMap::new()),
        terminal_task_limit: Some(256),
    });
    let factory: ModelFactory = Arc::new(move |_reference: &str| Ok(model.clone()));
    let registry = Registry::open(RegistryOptions {
        store_path: dir.join("cards.db"),
        seed,
        base: "http://localhost".to_string(),
        socket: dir.join("infer.sock"),
        tools,
        model: factory,
        shared: Arc::clone(&shared),
    })
    .await
    .expect("打开卡片注册表失败");
    OpenRegistry { registry, shared }
}

/// 进程内的 infer 本机 UDS 入口（`agents_router`，没挂主体中间件）。
pub struct RunningInfer {
    /// 本机 Unix 域套接字路径。
    pub socket: PathBuf,
    /// 各卡片共享的会话状态。
    pub shared: Arc<Shared>,
    /// 服务任务守卫：Drop 时一并关掉监听。
    _task: AbortOnDrop,
}

impl RunningInfer {
    /// 在 `dir/infer.sock` 上起一个只跑本机 A2A 路由的 infer。
    pub async fn start(
        dir: &Path,
        model: DynModel<Completion>,
        seed: Vec<InferAgent>,
        tools: Vec<DynamicTool>,
    ) -> Self {
        let opened = open_registry(dir, model, seed, tools).await;
        let socket = dir.join("infer.sock");
        let router = agents_router(Arc::clone(&opened.registry))
            .route("/healthz", axum::routing::get(|| async { "ok" }));
        let listener = bind_unix_with(
            &socket,
            SocketOptions {
                mode: 0o660,
                group: None,
            },
        )
        .await
        .expect("绑定 infer 套接字失败");
        let task = AbortOnDrop::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self {
            socket,
            shared: opened.shared,
            _task: task,
        }
    }
}

/// 经 UDS 上的 A2A 调一次指定卡片，直到任务收尾。
///
/// 卡片先用 `core::a2a::resolve_card_over_socket` 取，再按卡片建走该套接字的
/// 官方客户端；取消、事件合并与收尾全部交给 `core::a2a::call`。
pub async fn ask_over_uds(
    socket: &Path,
    agent_id: &str,
    text: &str,
    context_id: Option<&str>,
    metadata: Option<HashMap<String, Value>>,
) -> core::a2a::Reply {
    let base = format!("http://localhost/agents/{agent_id}");
    let card = core::a2a::resolve_card_over_socket(&base, socket)
        .await
        .expect("取卡片失败");
    let client = Arc::new(
        core::a2a::client_from_card_over_socket(&card, socket)
            .await
            .expect("建立 A2A 客户端失败"),
    );
    let mut message = Message::new(Role::User, vec![Part::text(text.to_string())]);
    message.context_id = context_id.map(str::to_string);
    let call = core::a2a::Call::new(message)
        .streaming(true)
        .metadata(metadata);
    core::a2a::call(&client, call, |_| {})
        .await
        .expect("A2A 调用失败")
}

/// 在本机随机端口上起一个 TCP 路由服务；返回基地址与 Drop 守卫。
pub async fn serve_tcp(router: Router) -> (String, AbortOnDrop) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定本机端口失败");
    let addr = listener.local_addr().expect("取本机地址失败");
    let task = AbortOnDrop::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), task)
}

/// 等会话落库完成：答案与终态先发给客户端，落库在之后完成。
pub async fn wait_saved(shared: &Shared, key: &str, expected: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let stored = shared.store.load(key).await.expect("读回上下文失败");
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
