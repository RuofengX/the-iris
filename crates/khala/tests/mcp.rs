//! `khala` 二进制的端到端测试：读/写两个 MCP 端点分离、秘密图 id 与工具调用。
//!
//! 用 rmcp 自己的 Streamable HTTP 客户端经 Unix 域套接字连真实 `khala serve`，
//! 不手写 JSON-RPC；节点推理不调用真实 infer。
//!
//! 整个文件只在 Unix 上编译：`khala serve` 子进程的读/写端点是 Unix 域套接字。
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ::a2a::{
    A2AError, AgentCapabilities, AgentCard, AgentInterface, AgentSkill, StreamResponse,
    TRANSPORT_PROTOCOL_JSONRPC, Task, TaskState, TaskStatus,
};
use a2a_server::agent_card::agent_card_router;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::{
    AgentExecutor, DefaultRequestHandler, ExecutorContext, InMemoryTaskStore, StaticAgentCard,
};
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use futures::stream::BoxStream;
use rmcp::RoleClient;
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
    Implementation,
};
use rmcp::service::RunningService;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, UnixSocketHttpClient};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!(
            "/tmp/khala-mcp-{}-{label}-{id}",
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

/// khala 子进程的环境变量：套接字、数据库与节点套接字目录都在临时目录下。
fn khala_env(dir: &Path, socket: &Path) -> Vec<(String, String)> {
    vec![
        (
            "IRIS_KHALA__SOCKET".to_string(),
            socket.display().to_string(),
        ),
        (
            "IRIS_KHALA__DB_DIR".to_string(),
            dir.join("db").display().to_string(),
        ),
        (
            "IRIS_KHALA__NODE_SOCKET_DIR".to_string(),
            dir.join("node-sockets").display().to_string(),
        ),
    ]
}

async fn start_serve(env: &[(String, String)], socket: &Path) -> Child {
    let mut serve = Command::new(env!("CARGO_BIN_EXE_khala"))
        .arg("serve")
        .envs(env.iter().cloned())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("启动 khala serve 失败");
    let stderr = serve.stderr.take().expect("stderr 管道");
    let mut lines = BufReader::new(stderr).lines();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(line) = lines.next_line().await.expect("读 khala serve stderr 失败") {
            if line.contains("正在监听") {
                return;
            }
        }
        panic!("khala serve 提前退出");
    })
    .await
    .expect("等 khala serve 启动超时");
    assert!(socket.exists(), "读端点套接字应已创建");
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    serve
}

async fn stop_serve(mut serve: Child) {
    serve.kill().await.ok();
    let _ = serve.wait().await;
}

/// 从环境变量里取出读端点套接字路径，并推出写端点路径。
fn control_socket(env: &[(String, String)]) -> (PathBuf, PathBuf) {
    let read = env
        .iter()
        .find(|(key, _)| key == "IRIS_KHALA__SOCKET")
        .map(|(_, value)| PathBuf::from(value))
        .expect("环境里应有读端点套接字");
    let write = khala::daemon::write_socket_path(&read);
    (read, write)
}

/// 用 Streamable HTTP 客户端经 Unix 域套接字连 `khala serve` 的 `/mcp`。
async fn try_connect(
    socket: &Path,
    token: Option<&str>,
) -> Result<RunningService<RoleClient, ClientConfig>, String> {
    let url = "http://localhost/mcp";
    let mut config = StreamableHttpClientTransportConfig::with_uri(url);
    if let Some(token) = token {
        config = config.auth_header(token);
    }
    let transport = StreamableHttpClientTransport::with_client(
        UnixSocketHttpClient::new(&socket.to_string_lossy(), url),
        config,
    );
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("the-iris-test", "0.1.0"),
    );
    match tokio::time::timeout(Duration::from_secs(10), client.serve(transport)).await {
        Ok(Ok(client)) => Ok(client),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("握手超时".to_string()),
    }
}

async fn connect(socket: &Path) -> RunningService<RoleClient, ClientConfig> {
    try_connect(socket, None)
        .await
        .unwrap_or_else(|error| panic!("连接 {} 失败：{error}", socket.display()))
}

async fn connect_with_token(
    socket: &Path,
    token: &str,
) -> RunningService<RoleClient, ClientConfig> {
    try_connect(socket, Some(token))
        .await
        .unwrap_or_else(|error| panic!("带凭据连接 {} 失败：{error}", socket.display()))
}

async fn call(
    client: &RunningService<RoleClient, ClientConfig>,
    tool: &str,
    arguments: Value,
) -> CallToolResult {
    client
        .peer()
        .call_tool(
            CallToolRequestParams::new(tool.to_string())
                .with_arguments(arguments.as_object().cloned().unwrap_or_default()),
        )
        .await
        .expect("工具调用不应抛协议错误")
}

fn result_text(result: &CallToolResult) -> &str {
    result
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .map(|text| text.text.as_str())
        .unwrap_or_default()
}

fn result_json(result: &CallToolResult) -> Value {
    serde_json::from_str(result_text(result))
        .unwrap_or_else(|error| panic!("结果不是 JSON：{error}：{}", result_text(result)))
}

async fn tool_names(client: &RunningService<RoleClient, ClientConfig>) -> Vec<String> {
    let tools = client.peer().list_tools(None).await.expect("列工具失败");
    tools
        .tools
        .iter()
        .map(|tool| tool.name.as_ref().to_string())
        .collect()
}

#[tokio::test]
async fn 读端点与写端点分离且能建图编辑查询() {
    let dir = TempDir::new("e2e");
    let socket = dir.0.join("khala.sock");
    let env = khala_env(&dir.0, &socket);
    let serve = start_serve(&env, &socket).await;
    assert!(
        Path::new(&format!("{}.write", socket.display())).exists(),
        "写端点套接字应已创建"
    );

    // 默认连接读端点：只有查询工具。
    let (read_socket, write_socket) = control_socket(&env);
    // 两个控制端点套接字的权限固定 0660，不可配置。
    assert_eq!(
        std::fs::metadata(&read_socket)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o660,
        "读端点套接字权限应为 0660"
    );
    assert_eq!(
        std::fs::metadata(&write_socket)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o660,
        "写端点套接字权限应为 0660"
    );
    let read = connect(&read_socket).await;
    let read_names = tool_names(&read).await;
    let expected_read: Vec<String> = khala::daemon::read_tool_definitions()
        .into_iter()
        .map(|tool| tool.name.as_ref().to_string())
        .collect();
    assert_eq!(read_names, expected_read);
    assert!(!read_names.contains(&"create_graph".to_string()));
    assert!(!read_names.contains(&"add_node".to_string()));
    assert!(read_names.contains(&"list_graphs".to_string()));

    // 显式写端点：只有写工具。
    let write = connect(&write_socket).await;
    let write_names = tool_names(&write).await;
    let expected_write: Vec<String> = khala::daemon::write_tool_definitions()
        .into_iter()
        .map(|tool| tool.name.as_ref().to_string())
        .collect();
    assert_eq!(write_names, expected_write);
    assert!(!write_names.contains(&"list_graphs".to_string()));
    assert!(write_names.contains(&"create_graph".to_string()));

    // 建图返回秘密图 id（随机十六进制，不可枚举）。
    let created = call(
        &write,
        "create_graph",
        serde_json::json!({"goal": "编写指南", "criteria": "文档一致"}),
    )
    .await;
    assert_ne!(created.is_error, Some(true), "{}", result_text(&created));
    let created = result_json(&created);
    let graph = created["graph"].as_str().unwrap().to_string();
    assert_eq!(graph.len(), 32, "秘密图 id 长度：{graph}");
    assert!(graph.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let rev = created["rev"].as_u64().unwrap();
    let second = call(
        &write,
        "create_graph",
        serde_json::json!({"goal": "另一个"}),
    )
    .await;
    let second = result_json(&second);
    assert_ne!(second["graph"].as_str().unwrap(), graph);

    // 写端点加节点，读端点查图。
    let added = call(
        &write,
        "add_node",
        serde_json::json!({"graph": graph, "rev": rev, "id": "task", "agent": "planner", "payload": "做任务", "needs": ["goal"]}),
    )
    .await;
    assert_ne!(added.is_error, Some(true), "{}", result_text(&added));
    let added = result_json(&added);
    let rev = added["rev"].as_u64().unwrap();
    let got = call(&read, "get_graph", serde_json::json!({"graph": graph})).await;
    assert_ne!(got.is_error, Some(true), "{}", result_text(&got));
    let got = result_json(&got);
    assert_eq!(got["rev"], rev);
    let nodes = got["nodes"].as_array().unwrap();
    assert!(nodes.iter().any(|node| node["id"] == "task"));
    assert_eq!(nodes[0]["id"], "goal");

    let listed = call(&read, "list_graphs", serde_json::json!({})).await;
    let listed = result_json(&listed);
    assert!(
        listed["graphs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == graph)
    );

    // 版本冲突是工具结果里的错误码与当前 rev。
    let conflict = call(
        &write,
        "add_node",
        serde_json::json!({"graph": graph, "rev": 0, "id": "bad", "agent": "planner"}),
    )
    .await;
    assert_eq!(conflict.is_error, Some(true));
    let error = result_json(&conflict);
    assert_eq!(error["error"], "rev_conflict");
    assert_eq!(error["rev"], rev);

    // 图不存在也是工具结果错误。
    let missing = call(&read, "get_graph", serde_json::json!({"graph": "missing"})).await;
    assert_eq!(missing.is_error, Some(true));
    let error = result_json(&missing);
    assert_eq!(error["error"], "graph_not_found");

    // 参数缺失仍是 bad_args 结构化错误（宏反序列化错误会被换回原来的错误码）。
    let bad_args = call(&write, "create_graph", serde_json::json!({})).await;
    assert_eq!(bad_args.is_error, Some(true));
    let error = result_json(&bad_args);
    assert_eq!(error["error"], "bad_args", "实际：{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap_or_default()
            .contains("goal"),
        "实际：{error}"
    );

    // 经验与方法工具也在同一套端点里。
    let exp = call(
        &write,
        "write_experience",
        serde_json::json!({"question": "如何配置", "answer": "写 [khala] 段", "evidence": ["docs"]}),
    )
    .await;
    assert_ne!(exp.is_error, Some(true), "{}", result_text(&exp));
    let found = call(
        &read,
        "search_experiences",
        serde_json::json!({"question": "配置"}),
    )
    .await;
    let found = result_json(&found);
    assert_eq!(found["experiences"].as_array().unwrap().len(), 1);
    let method = call(&write, "create_method", serde_json::json!({"name": "调查"})).await;
    assert_ne!(method.is_error, Some(true), "{}", result_text(&method));
    let listed = call(&read, "list_methods", serde_json::json!({})).await;
    let listed = result_json(&listed);
    assert_eq!(listed["methods"].as_array().unwrap().len(), 1);

    read.cancel().await.unwrap();
    write.cancel().await.unwrap();
    stop_serve(serve).await;
}

#[tokio::test]
async fn 写端点要求独立写凭据而读端点不能写() {
    let dir = TempDir::new("write-auth");
    let socket = dir.0.join("khala.sock");
    let token_path = dir.0.join("write-token");
    std::fs::write(&token_path, "write-secret\n").unwrap();
    std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut env = khala_env(&dir.0, &socket);
    env.push((
        "IRIS_KHALA__WRITE_TOKEN_FILE".to_string(),
        token_path.display().to_string(),
    ));
    let serve = start_serve(&env, &socket).await;
    let (read_socket, write_socket) = control_socket(&env);

    // 只读端点不需要写凭据，但永远没有写工具。
    let read = connect(&read_socket).await;
    let read_names = tool_names(&read).await;
    assert!(!read_names.contains(&"create_graph".to_string()));
    let listed = call(&read, "list_graphs", serde_json::json!({})).await;
    assert_ne!(listed.is_error, Some(true), "{}", result_text(&listed));

    // 写端点：无凭据与错凭据都不能建立会话；正确凭据可以建图。
    assert!(
        try_connect(&write_socket, None).await.is_err(),
        "无写凭据访问写端点应被拒"
    );
    assert!(
        try_connect(&write_socket, Some("wrong-token"))
            .await
            .is_err(),
        "错写凭据访问写端点应被拒"
    );
    let write = connect_with_token(&write_socket, "write-secret").await;
    let created = call(
        &write,
        "create_graph",
        serde_json::json!({"goal": "凭据隔离"}),
    )
    .await;
    assert_ne!(created.is_error, Some(true), "{}", result_text(&created));
    let created = result_json(&created);
    let graph = created["graph"].as_str().unwrap().to_string();

    // 读端点即使知道图 id 也调不到写工具（unknown_tool）。
    let denied = call(
        &read,
        "create_graph",
        serde_json::json!({"goal": "读端点不能写"}),
    )
    .await;
    assert_eq!(denied.is_error, Some(true));
    assert_eq!(result_json(&denied)["error"], "unknown_tool");
    let got = call(&read, "get_graph", serde_json::json!({"graph": graph})).await;
    assert_ne!(got.is_error, Some(true), "{}", result_text(&got));

    read.cancel().await.ok();
    write.cancel().await.ok();
    stop_serve(serve).await;
}

#[tokio::test]
async fn 写凭据文件权限过宽时_serve_启动失败() {
    let dir = TempDir::new("bad-token");
    let socket = dir.0.join("khala.sock");
    let token_path = dir.0.join("write-token");
    std::fs::write(&token_path, "write-secret\n").unwrap();
    std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut env = khala_env(&dir.0, &socket);
    env.push((
        "IRIS_KHALA__WRITE_TOKEN_FILE".to_string(),
        token_path.display().to_string(),
    ));
    let output = Command::new(env!("CARGO_BIN_EXE_khala"))
        .arg("serve")
        .envs(env.iter().cloned())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("运行 khala serve 失败");
    assert!(!output.status.success(), "配置错误时 serve 不应启动成功");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("凭据文件") && stderr.contains("不安全"),
        "实际：{stderr}"
    );
    assert!(!socket.exists(), "配置错误时不应绑定套接字");
}

#[tokio::test]
async fn 旧_stdio_桥接子命令已移除() {
    let dir = TempDir::new("removed");
    let socket = dir.0.join("nope.sock");
    let env = khala_env(&dir.0, &socket);
    let help = Command::new(env!("CARGO_BIN_EXE_khala"))
        .arg("--help")
        .envs(env.iter().cloned())
        .output()
        .await
        .expect("运行 khala --help 失败");
    assert!(help.status.success());
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(help.contains("serve"), "实际：{help}");
    assert!(!help.contains("node-mcp"), "实际：{help}");

    for args in [vec!["mcp"], vec!["node-mcp", "--socket", "/tmp/x.sock"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_khala"))
            .args(&args)
            .envs(env.iter().cloned())
            .stdin(Stdio::null())
            .output()
            .await
            .expect("运行 khala 失败");
        assert!(!output.status.success(), "旧子命令 {args:?} 应被拒");
    }

    // 守护进程没启动时，HTTP 客户端连不上套接字。
    let url = "http://localhost/mcp";
    let unix = UnixSocketHttpClient::new(&socket.to_string_lossy(), url);
    let transport = StreamableHttpClientTransport::with_client(
        unix,
        StreamableHttpClientTransportConfig::with_uri(url),
    );
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("the-iris-test", "0.1.0"),
    );
    let result = tokio::time::timeout(Duration::from_secs(5), client.serve(transport)).await;
    assert!(
        result.is_err() || result.unwrap().is_err(),
        "没有服务就不应连上"
    );
}

#[test]
fn 工具面与参数_schema_由宏生成且保持不变() {
    fn tool<'a>(tools: &'a [rmcp::model::Tool], name: &str) -> &'a rmcp::model::Tool {
        tools
            .iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("缺少工具 {name}"))
    }
    fn required(tool: &rmcp::model::Tool) -> Vec<&str> {
        let mut names: Vec<&str> = tool
            .input_schema
            .get("required")
            .and_then(|value| value.as_array())
            .map(|items| items.iter().filter_map(|item| item.as_str()).collect())
            .unwrap_or_default();
        names.sort_unstable();
        names
    }

    let read = khala::daemon::read_tool_definitions();
    let write = khala::daemon::write_tool_definitions();
    assert_eq!(read.len(), 15, "读工具集合不变");
    assert_eq!(write.len(), 26, "写工具集合不变");
    assert!(read.iter().all(|tool| tool.name != "create_graph"));
    assert!(write.iter().all(|tool| tool.name != "list_graphs"));

    let get_graph = tool(&read, "get_graph").input_schema.clone();
    assert_eq!(required(tool(&read, "get_graph")), ["graph"]);
    assert_eq!(get_graph["additionalProperties"], false);
    assert_eq!(get_graph["properties"]["graph"]["type"], "string");

    assert_eq!(required(tool(&write, "create_graph")), ["goal"]);
    let create_graph = &tool(&write, "create_graph").input_schema;
    assert!(create_graph["properties"].get("method_id").is_some());
    assert!(create_graph["properties"].get("method_version").is_some());
    assert_eq!(create_graph["additionalProperties"], false);
    assert_eq!(required(tool(&read, "get_replay")), ["graph"]);
    assert_eq!(required(tool(&write, "export_replay")), ["graph"]);
    assert_eq!(
        required(tool(&write, "expand_method")),
        ["graph", "method_id", "rev"]
    );

    let add_agent = tool(&write, "add_agent").input_schema.clone();
    assert_eq!(
        required(tool(&write, "add_agent")),
        ["graph", "id", "rev", "role"]
    );
    assert_eq!(
        add_agent["$defs"]["RoleArg"]["enum"],
        serde_json::json!(["planner", "scout", "worker", "deliverer"])
    );
    assert_eq!(
        required(tool(&write, "write_experience")),
        ["answer", "question"]
    );
    let revise = tool(&write, "revise_node").input_schema.clone();
    assert_eq!(
        revise["$defs"]["ReplacementParam"]["required"],
        serde_json::json!(["id", "agent"])
    );

    let node = khala::daemon::attempts::node_tool_definitions();
    let mut names: Vec<&str> = node.iter().map(|tool| tool.name.as_ref()).collect();
    names.sort_unstable();
    assert_eq!(names, ["cancel", "fail", "submit"]);
    assert_eq!(required(tool(&node, "submit")), ["result"]);
    assert_eq!(required(tool(&node, "fail")), Vec::<&str>::new());
    assert!(
        tool(&node, "submit")
            .input_schema
            .get("additionalProperties")
            .is_none(),
        "节点端点忽略额外 graph/node 字段"
    );
}

/// 假 infer 的卡片：不流式，JSON-RPC 入口。
fn hanging_card() -> AgentCard {
    AgentCard {
        name: "hanging".to_string(),
        description: "不回应取消的假 infer".to_string(),
        version: "1.0".to_string(),
        supported_interfaces: vec![AgentInterface::new(
            "http://localhost/jsonrpc",
            TRANSPORT_PROTOCOL_JSONRPC,
        )],
        capabilities: AgentCapabilities {
            streaming: Some(false),
            ..Default::default()
        },
        default_input_modes: vec!["text/plain".to_string()],
        default_output_modes: vec!["text/plain".to_string()],
        skills: vec![AgentSkill {
            id: "chat".to_string(),
            name: "聊天".to_string(),
            description: "挂着不结束".to_string(),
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

/// 假 infer 执行器：任务一直停在 `working`，收到 `CancelTask` 也不回任何事件。
#[derive(Clone, Copy)]
struct HangingExecutor;

impl AgentExecutor for HangingExecutor {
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
                id: task_id,
                context_id,
                status: TaskStatus {
                    state: TaskState::Working,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            })));
            // 不发终态：任务一直跑着。
            std::future::pending::<()>().await;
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
        // 收到 CancelTask 但不回任何事件：HTTP 响应永远不完成，模拟远端不回应。
        Box::pin(futures::stream::pending())
    }
}

/// 记录假 infer 收到的请求数：卡片 GET + SendMessage + 轮询 GetTask。
async fn count_requests(
    State(count): State<Arc<AtomicUsize>>,
    request: Request,
    next: Next,
) -> Response {
    count.fetch_add(1, Ordering::SeqCst);
    next.run(request).await
}

/// 在 Unix 套接字上起一个官方的假 A2A 服务端，并返回请求计数器。
async fn start_fake_infer(socket: &Path) -> (tokio::task::JoinHandle<()>, Arc<AtomicUsize>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let card = hanging_card();
    let handler = DefaultRequestHandler::new(HangingExecutor, InMemoryTaskStore::new())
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

#[tokio::test]
async fn 远端不回应_cancel_task_时_sigterm_仍能退出() {
    let dir = TempDir::new("sigterm");
    let infer_socket = dir.0.join("infer.sock");
    let (fake_infer, requests) = start_fake_infer(&infer_socket).await;
    let socket = dir.0.join("khala.sock");
    let mut env = khala_env(&dir.0, &socket);
    env.push((
        "IRIS_KHALA__A2A__SOCKET".to_string(),
        infer_socket.display().to_string(),
    ));
    let mut serve = start_serve(&env, &socket).await;
    let pid = serve.id().expect("khala serve 进程 id");
    let (read_socket, write_socket) = control_socket(&env);
    let read = connect(&read_socket).await;
    let write = connect(&write_socket).await;

    let created = call(
        &write,
        "create_graph",
        serde_json::json!({"goal": "取消挂起"}),
    )
    .await;
    assert_ne!(created.is_error, Some(true), "{}", result_text(&created));
    let created = result_json(&created);
    let graph = created["graph"].as_str().unwrap().to_string();

    let run = call(&write, "run_graph", serde_json::json!({"graph": graph})).await;
    assert_ne!(run.is_error, Some(true), "{}", result_text(&run));

    // 等假 infer 收到卡片 GET、SendMessage 与至少一次 GetTask 轮询：此时
    // khala 已经登记了 task id，取消会真的向远端发 CancelTask（而假 infer 不回应）。
    tokio::time::timeout(Duration::from_secs(10), async {
        while requests.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("节点应完成首轮派发并开始轮询");

    // 发 SIGTERM：进程不能等远端回应 CancelTask，必须及时退出。
    let kill = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .await
        .expect("运行 kill 失败");
    assert!(kill.success(), "发送 SIGTERM 失败");
    let status = tokio::time::timeout(Duration::from_secs(10), serve.wait())
        .await
        .expect("SIGTERM 后 khala serve 应退出，不能等远端 CancelTask 回应")
        .expect("等待 khala serve 退出失败");
    assert!(status.success(), "khala serve 应以成功状态退出：{status}");

    // 退出时读/写两个控制端点套接字文件都要被删掉。
    for socket in [&read_socket, &write_socket] {
        assert!(
            !socket.exists(),
            "SIGTERM 退出后应删除套接字文件 {}",
            socket.display()
        );
    }

    // 图数据已落盘：关闭时先把在飞节点写回 cancelled，不依赖远端回应。
    let db = dir.0.join("db").join("graphs.db");
    let store = khala::store::GraphStore::open(&db).await.expect("读图谱库");
    let saved = store.load(&graph).await.expect("读图").expect("图应已落盘");
    let node = saved.node("goal").expect("应有 goal 节点");
    assert_eq!(node.status, khala::graph::NodeStatus::Cancelled);
    assert_eq!(node.note.as_deref(), Some("图已关闭，在飞节点取消"));

    read.cancel().await.ok();
    write.cancel().await.ok();
    fake_infer.abort();
}

/// 对外 HTTP（loopback TCP）读写端点：必须带对应 Bearer 凭据，复用同一套 MCP 路由。
/// Windows 桌面端经 WSL2 本机端口转发直连的就是这两个端点。
#[tokio::test]
async fn 对外_http_读写端点要求_bearer_凭据并复用同一套_mcp_路由() {
    let dir = TempDir::new("http");
    let socket = dir.0.join("khala.sock");
    let read_token_path = dir.0.join("read.token");
    let write_token_path = dir.0.join("write.token");
    std::fs::write(&read_token_path, "read-secret\n").unwrap();
    std::fs::set_permissions(&read_token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&write_token_path, "write-secret\n").unwrap();
    std::fs::set_permissions(&write_token_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }
    let read_port = free_port();
    let write_port = free_port();

    let mut env = khala_env(&dir.0, &socket);
    env.push((
        "IRIS_KHALA__HTTP__LISTEN".to_string(),
        format!("127.0.0.1:{read_port}"),
    ));
    env.push((
        "IRIS_KHALA__HTTP__WRITE_LISTEN".to_string(),
        format!("127.0.0.1:{write_port}"),
    ));
    env.push((
        "IRIS_KHALA__HTTP__READ_TOKEN_FILE".to_string(),
        read_token_path.display().to_string(),
    ));
    env.push((
        "IRIS_KHALA__WRITE_TOKEN_FILE".to_string(),
        write_token_path.display().to_string(),
    ));
    let serve = start_serve(&env, &socket).await;

    let read_url = format!("http://127.0.0.1:{read_port}/mcp");
    let write_url = format!("http://127.0.0.1:{write_port}/mcp");

    let refused = core::McpServer::connect(core::McpConfig {
        name: "khala-read".to_string(),
        url: Some(read_url.clone()),
        ..core::McpConfig::default()
    })
    .await;
    assert!(refused.is_err(), "没有凭据不应完成握手");

    let read = core::McpServer::connect(core::McpConfig {
        name: "khala-read".to_string(),
        url: Some(read_url.clone()),
        authorization: Some("Bearer read-secret".to_string()),
        ..core::McpConfig::default()
    })
    .await
    .expect("带读凭据应完成握手");
    let tools = read.tools(false).await.expect("读端点应能列工具");
    let names: Vec<String> = tools
        .iter()
        .map(|tool| tool.name().as_str().to_string())
        .collect();
    assert!(
        names.iter().any(|name| name == "list_graphs"),
        "实际: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "create_graph"),
        "读端点不应有写工具: {names:?}"
    );

    let wrong = core::McpServer::connect(core::McpConfig {
        name: "khala-write".to_string(),
        url: Some(write_url.clone()),
        authorization: Some("Bearer read-secret".to_string()),
        ..core::McpConfig::default()
    })
    .await;
    assert!(wrong.is_err(), "读凭据不应打开写端点");

    let write = core::McpServer::connect(core::McpConfig {
        name: "khala-write".to_string(),
        url: Some(write_url.clone()),
        authorization: Some("Bearer write-secret".to_string()),
        ..core::McpConfig::default()
    })
    .await
    .expect("带写凭据应完成握手");
    let created = write
        .call_tool(
            "create_graph",
            serde_json::json!({"goal": "对外 HTTP 建的图"}),
        )
        .await
        .expect("建图调用不应抛协议错误");
    assert_ne!(
        created.is_error,
        Some(true),
        "建图不应失败：{:?}",
        created.content
    );

    let listed = read
        .call_tool("list_graphs", serde_json::json!({}))
        .await
        .expect("列图调用不应抛协议错误");
    let value = result_json(&listed);
    assert_eq!(
        value["graphs"].as_array().map(Vec::len),
        Some(1),
        "读端点应能看到刚通过 HTTP 建出的图：{value}"
    );

    read.shutdown().await;
    write.shutdown().await;
    stop_serve(serve).await;
}
