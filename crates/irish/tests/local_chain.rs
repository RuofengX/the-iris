//! 本机智能体（`::` / `--local -p`）全链路集成测试：
//! irish 起本机 shell MCP → 假 infer 收到请求的 `iris.mcp` 指向该本机 MCP 套接字 →
//! 假 infer 通过该 MCP 调一次 `shell` 工具 → 返回答案。
//!
//! 假 infer 用官方 `a2a-server-lf` 起在 Unix 套接字上，自己用 `rmcp` 客户端连
//! irish 的本机 MCP，不手写 JSON-RPC。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ::a2a::{
    A2AError, AgentCapabilities, AgentCard, AgentInterface, Artifact, Message, Part, Role,
    StreamResponse, TRANSPORT_PROTOCOL_JSONRPC, Task, TaskArtifactUpdateEvent, TaskState,
    TaskStatus, TaskStatusUpdateEvent,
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

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// 短的临时目录（Unix 套接字路径有长度上限）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from("/tmp").join(format!("i{}-{label}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 假 infer 的可观测状态：收到的 `iris.mcp` 与 `shell` 工具结果。
#[derive(Default)]
struct FakeState {
    mcp: Mutex<Option<Vec<core::McpConfig>>>,
    tool_output: Mutex<Option<String>>,
}

/// 假 infer 执行器：从请求 metadata 里拿 irish 的本机 MCP，调一次 `shell` 后回答案。
#[derive(Clone)]
struct FakeExecutor {
    state: Arc<FakeState>,
}

fn artifact_event(task_id: &str, context_id: &str, text: &str) -> StreamResponse {
    StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
        task_id: task_id.to_string(),
        context_id: context_id.to_string(),
        artifact: Artifact {
            artifact_id: core::protocol::ARTIFACT_RESPONSE.into(),
            name: None,
            description: None,
            parts: vec![Part::text(text)],
            metadata: None,
            extensions: None,
        },
        append: Some(false),
        last_chunk: Some(true),
        metadata: None,
    })
}

fn completed_event(task_id: &str, context_id: &str) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
        task_id: task_id.to_string(),
        context_id: context_id.to_string(),
        status: TaskStatus {
            state: TaskState::Completed,
            message: None,
            timestamp: None,
        },
        metadata: None,
    })
}

impl AgentExecutor for FakeExecutor {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let state = Arc::clone(&self.state);
        let task_id = ctx.task_id.clone();
        let context_id = ctx.context_id.clone();
        let metadata = ctx.metadata.clone();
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
            let configs: Vec<core::McpConfig> = metadata
                .as_ref()
                .and_then(|metadata| metadata.get(core::protocol::META_MCP))
                .cloned()
                .map(|value| serde_json::from_value(value).expect("iris.mcp 应是 McpConfig 列表"))
                .unwrap_or_default();
            *state.mcp.lock().unwrap() = Some(configs.clone());
            let Some(config) = configs.iter().find(|config| config.name == "irish") else {
                // 单冒号（沙盒）请求：不调本机工具，直接回进度、思考与最终回答。
                let _ = sender.send(Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                    task_id: task_id.clone(),
                    context_id: context_id.clone(),
                    status: TaskStatus {
                        state: TaskState::Working,
                        message: Some(Message::new(Role::Agent, vec![Part::text("正在跑")])),
                        timestamp: None,
                    },
                    metadata: None,
                })));
                let _ = sender.send(Ok(StreamResponse::ArtifactUpdate(
                    TaskArtifactUpdateEvent {
                        task_id: task_id.clone(),
                        context_id: context_id.clone(),
                        artifact: Artifact {
                            artifact_id: core::protocol::ARTIFACT_REASONING.into(),
                            name: None,
                            description: None,
                            parts: vec![Part::text("先想一下")],
                            metadata: None,
                            extensions: None,
                        },
                        append: Some(false),
                        last_chunk: Some(true),
                        metadata: None,
                    },
                )));
                let _ = sender.send(Ok(artifact_event(&task_id, &context_id, "沙盒最终回答")));
                let _ = sender.send(Ok(completed_event(&task_id, &context_id)));
                return;
            };
            let socket = config.socket.clone().expect("本机 MCP 应有套接字路径");
            let url = config.url.clone().expect("本机 MCP 应有 URL");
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
            let arguments = json!({"command": "printf 本机命令输出标记"});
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
            *state.tool_output.lock().unwrap() = Some(output);
            let _ = client.cancel().await;
            let _ = sender.send(Ok(artifact_event(&task_id, &context_id, "本机链路完成。")));
            let _ = sender.send(Ok(completed_event(&task_id, &context_id)));
        });
        Box::pin(futures::stream::unfold(
            receiver,
            |mut receiver| async move { receiver.recv().await.map(|item| (item, receiver)) },
        ))
    }

    fn cancel(
        &self,
        _ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        Box::pin(futures::stream::empty())
    }
}

/// 假 infer 的卡片：流式、JSON-RPC 入口。
fn fake_card() -> AgentCard {
    AgentCard {
        name: "fake".into(),
        description: "本机链路假 infer".into(),
        version: "1.0".into(),
        supported_interfaces: vec![AgentInterface::new(
            "http://localhost/jsonrpc",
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

struct FakeInfer {
    socket: PathBuf,
    state: Arc<FakeState>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for FakeInfer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// 在 Unix 套接字上起一个最小的假 infer。
async fn start_fake_infer(dir: &Path) -> FakeInfer {
    let socket = dir.join("infer.sock");
    let state = Arc::new(FakeState::default());
    let card = fake_card();
    let handler = Arc::new(
        DefaultRequestHandler::new(
            FakeExecutor {
                state: Arc::clone(&state),
            },
            InMemoryTaskStore::new(),
        )
        .with_capabilities(card.capabilities.clone()),
    );
    let app = axum::Router::new()
        .nest("/jsonrpc", jsonrpc_router(handler))
        .merge(agent_card_router(Arc::new(StaticAgentCard::new(card))));
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket).expect("绑定假 infer 套接字失败");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    FakeInfer {
        socket,
        state,
        handle,
    }
}

/// `::` 走的本机链路：irish 起本机 shell MCP，假 infer 用它调了一次 `shell` 工具。
#[tokio::test(flavor = "multi_thread")]
async fn 本机链路经本机_mcp_执行_shell_工具并回答案() {
    let dir = TempDir::new("chain");
    let infer = start_fake_infer(&dir.0).await;

    let settings = irish::shell::Settings::new(false, "irish-test", Vec::new());
    let shell = irish::shell::build(settings, false)
        .await
        .expect("建 shell");
    let shell: brush_interactive::ShellRef = Arc::new(tokio::sync::Mutex::new(shell));
    let sockets = dir.0.join("sockets");
    std::fs::create_dir_all(&sockets).expect("建套接字目录");
    let host_config = irish::config::Host {
        socket_dir: sockets.display().to_string(),
    };
    let captured = Arc::new(Mutex::new(Vec::new()));
    let line = irish::stream::LineWriter::with_sink({
        let captured = Arc::clone(&captured);
        move |bytes| {
            captured
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .extend_from_slice(bytes);
        }
    });
    let host = irish::host_mcp::HostMcp::start(Arc::clone(&shell), &host_config, line)
        .await
        .expect("启动本机 MCP 失败");
    let socket = host.socket_path().to_path_buf();
    let mcps = vec![irish::chat::local_mcp(&socket).expect("本机 MCP 配置")];

    let mut chat = irish::chat::Chat::new(irish::config::A2a {
        socket: infer.socket.display().to_string(),
    });
    let cancel = core::Cancel::new();
    let mut streamed = String::new();
    let turn = chat
        .ask_with_mcp(
            irish::route::Guide::Local,
            "用 shell 看一下",
            &mcps,
            &cancel,
            |update| {
                if let irish::chat::Update::Text(delta) = update {
                    streamed.push_str(&delta);
                }
            },
        )
        .await
        .expect("本机问答应成功");
    assert_eq!(turn.text, "本机链路完成。");
    assert_eq!(streamed, "本机链路完成。");
    assert!(turn.completed());

    // 假 infer 收到的 iris.mcp 指向 irish 实际启动的本机 MCP 套接字。
    let seen = infer
        .state
        .mcp
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .expect("假 infer 应收到 iris.mcp");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].name, "irish");
    assert_eq!(seen[0].url.as_deref(), Some("http://localhost/mcp"));
    let socket_text = socket.to_string_lossy().into_owned();
    assert_eq!(
        seen[0].socket.as_deref(),
        Some(socket_text.as_str()),
        "iris.mcp 的套接字应指向本机 MCP"
    );

    // 工具真的被调到，工具结果里带命令输出与退出码。
    let output = infer
        .state
        .tool_output
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .expect("假 infer 应调过 shell 工具");
    assert!(output.contains("本机命令输出标记"), "工具结果：{output}");
    assert!(output.contains("退出码: 0"), "工具结果：{output}");

    // 交互路径下，命令回显与命令输出同写到传给本机 MCP 的 LineWriter。
    let printed = String::from_utf8(
        captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone(),
    )
    .expect("终端捕获应为 UTF-8");
    assert!(
        printed.contains("printf 本机命令输出标记"),
        "应回显命令：{printed}"
    );
    assert!(
        printed.contains("本机命令输出标记"),
        "应输出命令结果：{printed}"
    );

    drop(host);
}

/// `--local -p`：stdout 只有最终回答，命令回显与命令输出不进 stdout。
#[tokio::test(flavor = "multi_thread")]
async fn 本机_p_模式的标准输出只有最终回答() {
    let dir = TempDir::new("print");
    let infer = start_fake_infer(&dir.0).await;
    let home = dir.0.join("home");
    std::fs::create_dir_all(&home).expect("建家目录");
    let sockets = dir.0.join("sockets");
    std::fs::create_dir_all(&sockets).expect("建套接字目录");

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_irish"))
        .args(["--local", "-p", "用 shell 看一下"])
        .current_dir(&home)
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("cfg"))
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("USER", "irish-test")
        .env("TERM", "dumb")
        .env(
            "IRIS_IRISH__A2A__SOCKET",
            infer.socket.display().to_string(),
        )
        .env(
            "IRIS_IRISH__HOST__SOCKET_DIR",
            sockets.display().to_string(),
        )
        .stdin(Stdio::null())
        .output()
        .await
        .expect("启动 irish 失败");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(
        stdout.trim(),
        "本机链路完成。",
        "stdout 只应有最终回答: {stdout:?}"
    );
    assert!(
        !stdout.contains("本机命令输出标记"),
        "stdout 不应含命令输出: {stdout:?}"
    );
    assert!(
        !stdout.contains("printf 本机命令输出标记"),
        "stdout 不应含命令回显: {stdout:?}"
    );
    // 命令回显与输出改走 stderr。
    assert!(
        stderr.contains("本机命令输出标记"),
        "stderr 应保留命令回显/输出: {stderr:?}"
    );

    let tool_output = infer
        .state
        .tool_output
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .expect("假 infer 应调过 shell 工具");
    assert!(
        tool_output.contains("本机命令输出标记"),
        "工具结果：{tool_output}"
    );
}

/// 单冒号 `-p`：标准输出只有最终回答，思考与进度不混进去，且请求带 boxes MCP。
#[tokio::test(flavor = "multi_thread")]
async fn 单冒号_p_的标准输出只有最终回答() {
    let dir = TempDir::new("ask-sandbox");
    let infer = start_fake_infer(&dir.0).await;
    let home = dir.0.join("home");
    std::fs::create_dir_all(&home).expect("建家目录");
    let boxes = dir.0.join("boxes.sock");
    std::fs::write(&boxes, b"").expect("建占位 boxes 套接字");

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_irish"))
        .args(["-p", "看下磁盘"])
        .current_dir(&home)
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("cfg"))
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("USER", "irish-test")
        .env("TERM", "dumb")
        .env(
            "IRIS_IRISH__A2A__SOCKET",
            infer.socket.display().to_string(),
        )
        .env("IRIS_IRISH__BOXES__SOCKET", boxes.display().to_string())
        .env("IRIS_IRISH__BOXES__TENANT", "iris")
        .stdin(Stdio::null())
        .output()
        .await
        .expect("启动 irish 失败");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(
        stdout.trim(),
        "沙盒最终回答",
        "stdout 只应有最终回答: {stdout:?}"
    );
    assert!(
        !stdout.contains("先想一下"),
        "思考不该写 stdout: {stdout:?}"
    );
    assert!(!stdout.contains("正在跑"), "进度不该写 stdout: {stdout:?}");

    let seen = infer
        .state
        .mcp
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .expect("假 infer 应收到 iris.mcp");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].name, "boxes");
    assert_eq!(
        seen[0].url.as_deref(),
        Some("http://localhost/tenants/iris/mcp")
    );
    let expected = boxes.to_string_lossy().into_owned();
    assert_eq!(seen[0].socket.as_deref(), Some(expected.as_str()));
}
