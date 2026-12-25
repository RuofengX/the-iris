//! khala 库级集成测试：用假的 A2A 派发器，不碰真实网络。
//!
//! 覆盖：建图→加节点→调度→节点结果回写→查询；节点作用域凭据越权被拒；
//! A2A 节点执行与取消（假 executor 监听 Cancel）；SQLite 独立库落盘与重启读回。
//!
//! 整个文件只在 Unix 上编译：节点作用域端点用 Unix 套接字路径与权限，测试里
//! 按 Unix 权限/套接字断言。
#![cfg(unix)]

use std::collections::HashMap;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use khala::config::{A2aConfig, KhalaConfig};
use khala::daemon::{self, App};
use khala::graph::{
    Actor, Agent, DispatchOutcome, Graph, GraphError, NodeDispatcher, NodeStatus, NodeTask, Role,
    WriteOp,
};
use khala::store::{ExperienceInput, ExperienceQuery, Scope};
use rig_core::completion::Usage;
use rmcp::RoleClient;
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
    Implementation,
};
use rmcp::service::RunningService;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, UnixSocketHttpClient};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, Notify};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);
static NEXT_SOCKET: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        // 节点 MCP 走文件系统 Unix 套接字，路径受 SUN_LEN（约 108 字节）限制；
        // 测试目录放在短路径 /tmp 下，并带上标签避免并行冲突。
        let dir = PathBuf::from(format!("/tmp/khala2-{}-{label}-{id}", std::process::id()));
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

fn base_config(dir: &Path) -> KhalaConfig {
    KhalaConfig {
        socket: dir.join("khala.sock").display().to_string(),
        db_dir: dir.join("db").display().to_string(),
        node_socket_dir: dir.join("node-sockets").display().to_string(),
        retries: 0,
        a2a: A2aConfig::default(),
        ..KhalaConfig::default()
    }
}

fn base_khala(dir: &Path) -> KhalaConfig {
    base_config(dir)
}

/// 工具结果里的错误 JSON。
#[derive(Debug)]
struct ToolFailure {
    value: Value,
}

impl ToolFailure {
    fn code(&self) -> &str {
        self.value["error"].as_str().unwrap_or_default()
    }

    fn current_rev(&self) -> Option<u64> {
        self.value["rev"].as_u64()
    }
}

impl std::fmt::Display for ToolFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.value)
    }
}

fn result_json(result: &CallToolResult) -> Value {
    serde_json::from_str(result_text(result))
        .unwrap_or_else(|error| panic!("结果不是 JSON：{error}：{}", result_text(result)))
}

fn json_args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// 建一个本次调用专用的临时套接字路径。
fn temp_socket(label: &str) -> PathBuf {
    let id = NEXT_SOCKET.fetch_add(1, Ordering::Relaxed);
    let path =
        PathBuf::from("/tmp").join(format!("khala-{}-{label}-{id}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

/// 在临时 Unix 套接字上起一个 `/mcp` 端点并返回已握手的 HTTP 客户端。
async fn serve_and_connect<H>(socket: &Path, handler: H) -> RunningService<RoleClient, ClientConfig>
where
    H: rmcp::ServerHandler + Clone + Send + Sync + 'static,
{
    let listener = core::daemon::bind_unix(socket)
        .await
        .expect("绑定测试套接字失败");
    let server_socket = socket.to_path_buf();
    tokio::spawn(async move {
        let _ = daemon::serve_mcp(listener, handler).await;
        let _ = std::fs::remove_file(&server_socket);
    });
    connect_http(socket).await
}

/// 在进程内用 Streamable HTTP 客户端经 Unix 套接字调一次工具。
async fn call_surface(
    app: &Arc<App>,
    surface: daemon::Surface,
    tool: &str,
    arguments: Value,
) -> CallToolResult {
    let socket = temp_socket("surface");
    let handler = daemon::Handler::new(app.clone(), surface);
    let client = serve_and_connect(&socket, handler).await;
    let result = mcp_call(&client, tool, Value::Object(json_args(arguments))).await;
    client.cancel().await.unwrap();
    let _ = std::fs::remove_file(&socket);
    result
}

/// 在进程内用 Streamable HTTP 客户端经 Unix 套接字调一次节点作用域端点。
async fn call_node_scoped(
    registry: Arc<daemon::AttemptRegistry>,
    token: &str,
    tool: &str,
    arguments: Value,
) -> CallToolResult {
    let socket = temp_socket("node");
    let handler = daemon::NodeScopedHandler::new(registry, token.to_string());
    let client = serve_and_connect(&socket, handler).await;
    let result = mcp_call(&client, tool, Value::Object(json_args(arguments))).await;
    client.cancel().await.unwrap();
    let _ = std::fs::remove_file(&socket);
    result
}

async fn wr(app: &Arc<App>, tool: &str, value: Value) -> Value {
    let result = call_surface(app, daemon::Surface::Write, tool, value).await;
    if result.is_error == Some(true) {
        panic!("写工具 {tool} 失败：{}", result_text(&result));
    }
    result_json(&result)
}

async fn wr_err(app: &Arc<App>, tool: &str, value: Value) -> ToolFailure {
    let result = call_surface(app, daemon::Surface::Write, tool, value).await;
    if result.is_error != Some(true) {
        panic!("写工具 {tool} 应失败却成功：{}", result_text(&result));
    }
    ToolFailure {
        value: result_json(&result),
    }
}

async fn rd(app: &Arc<App>, tool: &str, value: Value) -> Value {
    let result = call_surface(app, daemon::Surface::Read, tool, value).await;
    if result.is_error == Some(true) {
        panic!("读工具 {tool} 失败：{}", result_text(&result));
    }
    result_json(&result)
}

async fn rd_err(app: &Arc<App>, tool: &str, value: Value) -> ToolFailure {
    let result = call_surface(app, daemon::Surface::Read, tool, value).await;
    if result.is_error != Some(true) {
        panic!("读工具 {tool} 应失败却成功：{}", result_text(&result));
    }
    ToolFailure {
        value: result_json(&result),
    }
}

/// 等某个图的某个节点进入派发（拿到节点作用域端点与 token）。
async fn wait_record(recorded: &Arc<Mutex<Vec<Recorded>>>, graph: &str, node: &str) -> Recorded {
    let recorded = recorded.clone();
    let graph = graph.to_string();
    let node = node.to_string();
    wait_for("节点尝试记录", move || {
        let recorded = recorded.clone();
        let graph = graph.clone();
        let node = node.clone();
        async move {
            recorded
                .lock()
                .await
                .iter()
                .find(|record| record.graph == graph && record.node == node)
                .cloned()
        }
    })
    .await
}

async fn wait_for<T, F, Fut>(label: &str, mut attempt: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(value) = attempt().await {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("等待超时：{label}"))
}

#[derive(Clone, Debug)]
struct Recorded {
    graph: String,
    node: String,
    attempt: u64,
    token: String,
    endpoint: Value,
    input: String,
}

fn record_task(task: &NodeTask) -> Recorded {
    Recorded {
        graph: task.graph_id.clone(),
        node: task.node.id.clone(),
        attempt: task.attempt,
        token: task.token.clone(),
        endpoint: task.endpoint.clone(),
        input: task.input.clone(),
    }
}

fn immediate_dispatcher(recorded: Arc<Mutex<Vec<Recorded>>>) -> NodeDispatcher {
    Arc::new(move |task| {
        let recorded = recorded.clone();
        Box::pin(async move {
            recorded.lock().await.push(record_task(&task));
            DispatchOutcome::Done {
                result: format!("结果 {}", task.node.id),
                usage: Usage::new()
                    .input_tokens(1)
                    .output_tokens(1)
                    .total_tokens(2),
            }
        })
    })
}

async fn connect_http(socket: &Path) -> RunningService<RoleClient, ClientConfig> {
    let url = "http://localhost/mcp";
    let transport = StreamableHttpClientTransport::with_client(
        UnixSocketHttpClient::new(&socket.to_string_lossy(), url),
        StreamableHttpClientTransportConfig::with_uri(url),
    );
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("the-iris-test", "0.1.0"),
    );
    match tokio::time::timeout(Duration::from_secs(10), client.serve(transport)).await {
        Ok(Ok(client)) => client,
        Ok(Err(error)) => panic!("连接 {} 握手失败：{error}", socket.display()),
        Err(_) => panic!("连接 {} 握手超时", socket.display()),
    }
}

async fn mcp_call(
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

fn is_hex_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[tokio::test]
async fn 建图加节点调度回写查询() {
    let dir = TempDir::new("flow");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(base_khala(&dir.0), immediate_dispatcher(recorded.clone()))
            .await
            .expect("构造 App 失败"),
    );

    let created = wr(
        &app,
        "create_graph",
        json!({"goal": "做测试", "criteria": "全部完成"}),
    )
    .await;
    let graph = created["graph"].as_str().unwrap().to_string();
    let mut rev = created["rev"].as_u64().unwrap();
    assert!(is_hex_id(&graph), "图 id 应当是秘密随机 id：{graph}");
    let second = wr(&app, "create_graph", json!({"goal": "另一个图"})).await;
    assert_ne!(second["graph"].as_str().unwrap(), graph);

    let added = wr(
        &app,
        "add_node",
        json!({"graph": graph, "rev": rev, "id": "t1", "title": "子任务", "agent": "planner", "payload": "做 t1", "needs": ["goal"]}),
    )
    .await;
    rev = added["rev"].as_u64().unwrap();
    let added = wr(
        &app,
        "add_node",
        json!({"graph": graph, "rev": rev, "id": "t2", "agent": "planner", "payload": "做 t2"}),
    )
    .await;
    rev = added["rev"].as_u64().unwrap();
    let linked = wr(
        &app,
        "link_nodes",
        json!({"graph": graph, "rev": rev, "from": "goal", "to": "t2", "kind": "joins"}),
    )
    .await;
    rev = linked["rev"].as_u64().unwrap();

    // 写条目（同文去重）。
    let entry = wr(
        &app,
        "write_entry",
        json!({"graph": graph, "rev": rev, "id": "e1", "owner": "t1", "text": "材料一", "kind": "note"}),
    )
    .await;
    rev = entry["rev"].as_u64().unwrap();
    let again = wr(
        &app,
        "write_entry",
        json!({"graph": graph, "rev": rev, "id": "e2", "owner": "t1", "text": "材料一"}),
    )
    .await;
    assert_eq!(again["id"], "e1", "同文复用已有条目");
    assert!(again["rev"].as_u64().unwrap() > rev);

    // 跑图：假派发器立即完成；等到全部节点 done 且自动推进停下。
    wr(&app, "run_graph", json!({"graph": graph})).await;
    let id = graph.clone();
    let view = wait_for("所有节点完成", || {
        let app = &app;
        let id = id.clone();
        async move {
            let view = app.snapshot(&id).await.ok()?;
            let all_done = !view.graph.nodes.is_empty()
                && view
                    .graph
                    .nodes
                    .iter()
                    .all(|node| node.status == NodeStatus::Done);
            (all_done && view.in_flight == 0 && !view.running).then_some(view)
        }
    })
    .await;
    assert_eq!(
        view.graph.node("goal").unwrap().result.as_deref(),
        Some("结果 goal")
    );
    assert_eq!(
        view.graph.node("t1").unwrap().result.as_deref(),
        Some("结果 t1")
    );
    assert_eq!(
        view.graph.node("t2").unwrap().result.as_deref(),
        Some("结果 t2")
    );
    let usage = view.graph.node("goal").unwrap().usage;
    assert!(usage.is_reported(), "用量写回节点");

    // 节点输入材料：不截断，含目标、条目与直接上游结果。
    let records = recorded.lock().await.clone();
    assert!(records.len() >= 3, "三个节点都应派发过：{}", records.len());
    assert!(
        records.iter().all(|record| record.graph == graph),
        "记录属于这张图"
    );
    let t1 = records.iter().find(|record| record.node == "t1").unwrap();
    assert!(t1.input.contains("目标："));
    assert!(t1.input.contains("材料一"));
    assert!(t1.input.contains("结果 goal"), "直接上游继承");

    // 查询工具。
    let got = rd(&app, "get_graph", json!({"graph": graph})).await;
    assert_eq!(got["id"], graph);
    assert_eq!(got["nodes"].as_array().unwrap().len(), 3);
    let tree = rd(&app, "graph_tree", json!({"graph": graph})).await;
    assert_eq!(tree["order"].as_array().unwrap().len(), 3);
    let node = rd(&app, "get_node", json!({"graph": graph, "node": "t1"})).await;
    assert_eq!(node["status"], "done");
    let context = rd(&app, "graph_context", json!({"graph": graph, "node": "t1"})).await;
    assert_eq!(context["entries"].as_array().unwrap().len(), 1);
    let stats = rd(&app, "graph_stats", json!({"graph": graph})).await;
    assert_eq!(stats["nodes"]["done"], 3);
    let ready = rd(&app, "graph_ready", json!({"graph": graph})).await;
    assert_eq!(ready["ready"].as_array().unwrap().len(), 0);
    let log = rd(&app, "graph_log", json!({"graph": graph, "since": 0})).await;
    assert!(!log["log"].as_array().unwrap().is_empty());
    let listed = rd(&app, "list_graphs", json!({})).await;
    let ids: Vec<&str> = listed["graphs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|graph| graph["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&graph.as_str()));

    // 版本冲突与图不存在错误码。
    let conflict = wr_err(
        &app,
        "add_node",
        json!({"graph": graph, "rev": 0, "id": "bad", "agent": "planner"}),
    )
    .await;
    assert_eq!(conflict.code(), "rev_conflict");
    assert!(conflict.current_rev().is_some());
    let missing = rd_err(&app, "get_graph", json!({"graph": "nope"})).await;
    assert_eq!(missing.code(), "graph_not_found");

    app.shutdown_all().await;
}

#[tokio::test]
async fn 节点作用域凭据只能写本次尝试() {
    let dir = TempDir::new("scope");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let cancelled_count = Arc::new(AtomicUsize::new(0));
    let dispatch: NodeDispatcher = {
        let recorded = recorded.clone();
        let calls = calls.clone();
        let cancelled_count = cancelled_count.clone();
        Arc::new(move |task| {
            let recorded = recorded.clone();
            let calls = calls.clone();
            let cancelled_count = cancelled_count.clone();
            Box::pin(async move {
                recorded.lock().await.push(record_task(&task));
                let count = {
                    let mut map = calls.lock().await;
                    let entry = map.entry(task.node.id.clone()).or_insert(0);
                    *entry += 1;
                    *entry
                };
                if task.node.id == "a" && count == 1 {
                    return DispatchOutcome::Failed {
                        note: "第一次失败".to_string(),
                        usage: Usage::default(),
                    };
                }
                if task.node.id == "a" || task.node.id == "b" || task.node.id == "c" {
                    tokio::select! {
                        _ = task.cancel.cancelled() => {
                            cancelled_count.fetch_add(1, Ordering::SeqCst);
                            DispatchOutcome::Cancelled { usage: Usage::default() }
                        }
                        _ = std::future::pending::<()>() => unreachable!(),
                    }
                } else {
                    DispatchOutcome::Done {
                        result: format!("结果 {}", task.node.id),
                        usage: Usage::default(),
                    }
                }
            })
        })
    };
    let mut config = base_khala(&dir.0);
    config.retries = 1;
    let app = Arc::new(App::new(config, dispatch).await.expect("构造 App 失败"));

    let created = wr(&app, "create_graph", json!({"goal": "作用域测试"})).await;
    let graph = created["graph"].as_str().unwrap().to_string();
    let rev = created["rev"].as_u64().unwrap();
    // 把 goal 取代掉，只调度 a、b 两个独立节点。
    let mut rev = wr(
        &app,
        "supersede_node",
        json!({"graph": graph, "rev": rev, "node": "goal", "note": "不跑 goal"}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();
    for node in ["a", "b"] {
        rev = wr(
            &app,
            "add_node",
            json!({"graph": graph, "rev": rev, "id": node, "agent": "planner", "payload": format!("做 {node}")}),
        )
        .await["rev"]
            .as_u64()
            .unwrap();
    }
    wr(&app, "run_graph", json!({"graph": graph})).await;

    let (a_attempts, b_record) = {
        let recorded = recorded.clone();
        wait_for("a 两次尝试与 b 一次尝试", move || {
            let recorded = recorded.clone();
            async move {
                let list = recorded.lock().await.clone();
                let mut a: Vec<Recorded> = list.iter().filter(|r| r.node == "a").cloned().collect();
                a.sort_by_key(|r| r.attempt);
                let b = list.iter().find(|r| r.node == "b").cloned();
                (a.len() >= 2 && b.is_some()).then(|| (a, b.unwrap()))
            }
        })
        .await
    };
    let a_first = &a_attempts[0];
    let a_second = &a_attempts[1];
    assert!(a_second.attempt > a_first.attempt);
    assert_ne!(a_first.token, a_second.token, "每次尝试凭据不同");

    // 旧尝试（第一次失败后已结束）的端点已撤销，旧 token 也被服务端拒绝。
    let old_socket = a_first.endpoint["socket"].as_str().unwrap().to_string();
    assert!(
        !Path::new(&old_socket).exists(),
        "旧尝试的节点端点应已撤销：{old_socket}"
    );
    let denied = call_node_scoped(
        app.attempts().clone(),
        &a_first.token,
        "submit",
        json!({"result": "旧尝试"}),
    )
    .await;
    assert_eq!(denied.is_error, Some(true), "旧尝试凭据应被拒");
    let denied = ToolFailure {
        value: result_json(&denied),
    };
    assert_eq!(denied.code(), "attempt_invalid");

    // 当前尝试可以提交自己的节点结果。
    let current_socket = a_second.endpoint["socket"].as_str().unwrap().to_string();
    let socket_mode = std::fs::metadata(&current_socket)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(socket_mode, 0o660, "节点套接字默认权限应为 0660");
    let a_client = connect_http(Path::new(&current_socket)).await;
    let tools = a_client.peer().list_tools(None).await.unwrap();
    let mut names: Vec<&str> = tools.tools.iter().map(|tool| tool.name.as_ref()).collect();
    names.sort_unstable();
    assert_eq!(names, ["cancel", "fail", "submit"]);
    let submitted = mcp_call(&a_client, "submit", json!({"result": "a 的结果"})).await;
    assert_ne!(
        submitted.is_error,
        Some(true),
        "提交应成功：{}",
        result_text(&submitted)
    );
    let submitted: Value = serde_json::from_str(result_text(&submitted)).unwrap();
    assert_eq!(submitted["node"], "a");
    assert_eq!(submitted["status"], "done");
    let view = app.snapshot(&graph).await.unwrap();
    assert_eq!(view.graph.node("a").unwrap().status, NodeStatus::Done);
    assert_eq!(
        view.graph.node("a").unwrap().result.as_deref(),
        Some("a 的结果")
    );

    // 另一张图：不能被 b 的凭据或额外参数影响。
    let other = wr(&app, "create_graph", json!({"goal": "另一个图"})).await;
    let other_graph = other["graph"].as_str().unwrap().to_string();

    // b 的凭据只能写 b：即使参数里塞了别的图/节点也会被忽略。
    let b_socket = b_record.endpoint["socket"].as_str().unwrap().to_string();
    let b_client = connect_http(Path::new(&b_socket)).await;
    let submitted = mcp_call(
        &b_client,
        "submit",
        json!({"result": "b 的结果", "graph": other_graph, "node": "goal"}),
    )
    .await;
    assert_ne!(
        submitted.is_error,
        Some(true),
        "{} ",
        result_text(&submitted)
    );
    let submitted: Value = serde_json::from_str(result_text(&submitted)).unwrap();
    assert_eq!(submitted["node"], "b");
    let view = app.snapshot(&graph).await.unwrap();
    assert_eq!(
        view.graph.node("b").unwrap().result.as_deref(),
        Some("b 的结果")
    );
    assert_eq!(
        view.graph.node("a").unwrap().result.as_deref(),
        Some("a 的结果"),
        "a 不被改动"
    );
    let other_view = app.snapshot(&other_graph).await.unwrap();
    assert_eq!(
        other_view.graph.node("goal").unwrap().status,
        NodeStatus::Pending,
        "另一张图不被改动"
    );

    // 节点端点只注册三个工具；试图调图工具被拒。
    let tool = mcp_call(&b_client, "get_graph", json!({"graph": other_graph})).await;
    assert_eq!(tool.is_error, Some(true));
    let error: Value = serde_json::from_str(result_text(&tool)).unwrap();
    assert_eq!(error["error"], "unknown_tool");
    // 已 done 的节点不能再提交。
    let again = mcp_call(&b_client, "submit", json!({"result": "第二次"})).await;
    assert_eq!(again.is_error, Some(true));
    let error: Value = serde_json::from_str(result_text(&again)).unwrap();
    assert_eq!(error["error"], "invalid_transition");
    b_client.cancel().await.unwrap();
    a_client.cancel().await.unwrap();

    // 作用域凭据的取消会通知远端 A2A 任务。
    let created2 = wr(&app, "create_graph", json!({"goal": "节点自己取消"})).await;
    let graph2 = created2["graph"].as_str().unwrap().to_string();
    let rev2 = created2["rev"].as_u64().unwrap();
    let rev2 = wr(
        &app,
        "supersede_node",
        json!({"graph": graph2, "rev": rev2, "node": "goal"}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();
    let rev2 = wr(
        &app,
        "add_node",
        json!({"graph": graph2, "rev": rev2, "id": "c", "agent": "planner"}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();
    let _ = rev2;
    wr(&app, "run_graph", json!({"graph": graph2})).await;
    let c_record = {
        let recorded = recorded.clone();
        wait_for("c 尝试记录", move || {
            let recorded = recorded.clone();
            async move {
                recorded
                    .lock()
                    .await
                    .iter()
                    .find(|r| r.node == "c")
                    .cloned()
            }
        })
        .await
    };
    let c_socket = c_record.endpoint["socket"].as_str().unwrap().to_string();
    let c_client = connect_http(Path::new(&c_socket)).await;
    let cancelled = mcp_call(&c_client, "cancel", json!({"note": "节点自己取消"})).await;
    assert_ne!(
        cancelled.is_error,
        Some(true),
        "取消应成功：{}",
        result_text(&cancelled)
    );
    let view2 = wait_for("c 被取消", || {
        let app = &app;
        let id = graph2.clone();
        async move {
            let view = app.snapshot(&id).await.ok()?;
            (view.graph.node("c").map(|n| n.status) == Some(NodeStatus::Cancelled)).then_some(view)
        }
    })
    .await;
    assert_eq!(
        view2.graph.node("c").unwrap().note.as_deref(),
        Some("节点自己取消")
    );
    wait_for("取消通知到假 A2A 任务", || {
        let cancelled_count = cancelled_count.clone();
        async move { (cancelled_count.load(Ordering::SeqCst) >= 1).then_some(()) }
    })
    .await;
    c_client.cancel().await.unwrap();

    app.shutdown_all().await;
}

#[tokio::test]
async fn 节点作用域_actor_越权被拒() {
    let mut graph = Graph::new("g", "目标", "验收");
    let system = Actor::system();
    let rev = graph.rev;
    graph
        .apply(
            &system,
            rev,
            WriteOp::AddAgent {
                agent: Agent {
                    id: "w".into(),
                    role: Role::Worker,
                    card_url: String::new(),
                },
            },
        )
        .unwrap();
    for id in ["a", "b"] {
        let rev = graph.rev;
        graph
            .apply(
                &system,
                rev,
                WriteOp::AddNode {
                    node: Box::new(khala::graph::Node {
                        id: id.into(),
                        title: id.into(),
                        agent: "w".into(),
                        payload: String::new(),
                        needs: Vec::new(),
                        context: Vec::new(),
                        status: NodeStatus::Pending,
                        result: None,
                        note: None,
                        attempt: 0,
                        attempt_session: String::new(),
                        usage: Usage::default(),
                    }),
                },
            )
            .unwrap();
    }
    // 绑定到 b 的节点作用域不能操作 a 或改图结构。
    let actor_b = Actor::node("w", Role::Worker, "b");
    let rev = graph.rev;
    graph
        .apply(&actor_b, rev, WriteOp::Claim { node: "a".into() })
        .expect_err("不能领取别的节点");
    let rev = graph.rev;
    graph
        .apply(
            &actor_b,
            rev,
            WriteOp::Submit {
                node: "a".into(),
                result: "越权".into(),
                usage: Usage::default(),
                expected_attempt: None,
            },
        )
        .expect_err("不能提交别的节点");
    let rev = graph.rev;
    graph
        .apply(
            &actor_b,
            rev,
            WriteOp::AddNode {
                node: Box::new(khala::graph::Node {
                    id: "x".into(),
                    title: String::new(),
                    agent: "w".into(),
                    payload: String::new(),
                    needs: Vec::new(),
                    context: Vec::new(),
                    status: NodeStatus::Pending,
                    result: None,
                    note: None,
                    attempt: 0,
                    attempt_session: String::new(),
                    usage: Usage::default(),
                }),
            },
        )
        .expect_err("节点作用域不能改图结构");
    // 只带 agent 不绑定节点的发起者也被拒。
    let actor_agent = Actor::agent("w", Role::Worker);
    let rev = graph.rev;
    graph
        .apply(&actor_agent, rev, WriteOp::Claim { node: "b".into() })
        .expect_err("未绑定节点不能写");
}

#[tokio::test]
async fn 外部取消在飞节点会通知_a2a_任务() {
    let dir = TempDir::new("cancel");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let cancelled_count = Arc::new(AtomicUsize::new(0));
    let dispatch: NodeDispatcher = {
        let recorded = recorded.clone();
        let cancelled_count = cancelled_count.clone();
        Arc::new(move |task| {
            let recorded = recorded.clone();
            let cancelled_count = cancelled_count.clone();
            Box::pin(async move {
                recorded.lock().await.push(record_task(&task));
                tokio::select! {
                    _ = task.cancel.cancelled() => {
                        cancelled_count.fetch_add(1, Ordering::SeqCst);
                        DispatchOutcome::Cancelled { usage: Usage::default() }
                    }
                    _ = std::future::pending::<()>() => unreachable!(),
                }
            })
        })
    };
    let app = Arc::new(
        App::new(base_khala(&dir.0), dispatch)
            .await
            .expect("构造 App 失败"),
    );
    let created = wr(&app, "create_graph", json!({"goal": "取消测试"})).await;
    let graph = created["graph"].as_str().unwrap().to_string();
    wr(&app, "run_graph", json!({"graph": graph})).await;
    let recorded_clone = recorded.clone();
    wait_for("节点开始执行", move || {
        let recorded = recorded_clone.clone();
        async move { (!recorded.lock().await.is_empty()).then_some(()) }
    })
    .await;
    let view = app.snapshot(&graph).await.unwrap();
    assert_eq!(view.graph.node("goal").unwrap().status, NodeStatus::Running);
    let rev = view.graph.rev;
    wr(
        &app,
        "cancel_node",
        json!({"graph": graph, "rev": rev, "node": "goal", "note": "手动取消"}),
    )
    .await;
    let view = wait_for("节点被取消", || {
        let app = &app;
        let graph = graph.clone();
        async move {
            let view = app.snapshot(&graph).await.ok()?;
            (view.graph.node("goal").map(|n| n.status) == Some(NodeStatus::Cancelled))
                .then_some(view)
        }
    })
    .await;
    assert_eq!(
        view.graph.node("goal").unwrap().note.as_deref(),
        Some("手动取消")
    );
    let cancelled_count_clone = cancelled_count.clone();
    wait_for("取消通知到假 A2A 任务", move || {
        let cancelled_count = cancelled_count_clone.clone();
        async move { (cancelled_count.load(Ordering::SeqCst) >= 1).then_some(()) }
    })
    .await;
    app.shutdown_all().await;
}

#[tokio::test]
async fn sqlite_独立库落盘与重启读回() {
    let dir = TempDir::new("persist");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let khala_config = base_khala(&dir.0);
    let app = Arc::new(
        App::new(khala_config.clone(), immediate_dispatcher(recorded.clone()))
            .await
            .expect("构造 App 失败"),
    );

    let created = wr(
        &app,
        "create_graph",
        json!({"goal": "持久化", "criteria": "重启后还在"}),
    )
    .await;
    let graph = created["graph"].as_str().unwrap().to_string();
    let rev = created["rev"].as_u64().unwrap();
    let rev = wr(
        &app,
        "add_node",
        json!({"graph": graph, "rev": rev, "id": "t1", "agent": "planner", "needs": ["goal"]}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();
    let _ = rev;
    wr(&app, "run_graph", json!({"graph": graph})).await;
    let graph_id = graph.clone();
    wait_for("节点全部完成", || {
        let app = &app;
        let graph_id = graph_id.clone();
        async move {
            let view = app.snapshot(&graph_id).await.ok()?;
            let all_done = view
                .graph
                .nodes
                .iter()
                .all(|node| node.status == NodeStatus::Done);
            (all_done && view.in_flight == 0 && !view.running).then_some(())
        }
    })
    .await;

    // 经验：CJK 检索、证据降级、追加式验证与关联。
    let without_evidence = wr(
        &app,
        "write_experience",
        json!({"question": "rumor 问题", "answer": "没证据"}),
    )
    .await;
    assert_eq!(without_evidence["kind"], "rumor");
    let experience = wr(
        &app,
        "write_experience",
        json!({
            "question": "如何配置 khala 的数据库",
            "answer": "每个模块一个独立 SQLite 库",
            "evidence": ["docs/research/khala.md"],
            "scope": {"tool": "khala"},
            "tags": ["khala", "sqlite"],
            "confidence": 0.9
        }),
    )
    .await;
    let exp_id = experience["id"].as_str().unwrap().to_string();
    assert_eq!(experience["kind"], "experience");
    let found = rd(
        &app,
        "search_experiences",
        json!({"question": "配置数据库", "tags": ["khala"], "scope": {"tool": "khala"}}),
    )
    .await;
    let hits = found["experiences"].as_array().unwrap();
    assert!(
        hits.iter().any(|exp| exp["id"] == exp_id),
        "CJK 检索应命中：{found}"
    );
    let filtered = rd(
        &app,
        "search_experiences",
        json!({"scope": {"tool": "other"}}),
    )
    .await;
    assert_eq!(filtered["experiences"].as_array().unwrap().len(), 0);
    let verified = wr(
        &app,
        "verify_experience",
        json!({"id": exp_id, "verdict": "corroborate", "note": "复现过"}),
    )
    .await;
    assert_eq!(verified["corroboration_count"], 1);
    let refuted = wr(
        &app,
        "verify_experience",
        json!({"id": exp_id, "verdict": "refute", "note": "旧版本不适用"}),
    )
    .await;
    assert_eq!(refuted["refutation_count"], 1);
    assert_eq!(refuted["status"], "disputed");
    // 带关联的第二条经验，能通过 related_experiences 查到。
    let linked = wr(
        &app,
        "write_experience",
        json!({
            "question": "khala 怎么重启",
            "answer": "重新打开 App 会从 graphs.db 恢复",
            "evidence": ["tests"],
            "links": [{"to": exp_id, "relation": "derived_from"}]
        }),
    )
    .await;
    let linked_id = linked["id"].as_str().unwrap().to_string();
    let related = rd(&app, "related_experiences", json!({"id": exp_id})).await;
    assert!(
        related["related"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["experience"]["id"] == linked_id)
    );

    // 方法图。
    let method = wr(
        &app,
        "create_method",
        json!({"name": "调查方法", "intent": "定位原因", "tags": ["debug"]}),
    )
    .await;
    let method_id = method["id"].as_str().unwrap().to_string();
    let with_node = wr(
        &app,
        "add_method_node",
        json!({"method": method_id, "id": "step1", "does": "看日志", "check": "日志读完了", "op": "generate"}),
    )
    .await;
    assert_eq!(with_node["nodes"].as_array().unwrap().len(), 1);
    wr(
        &app,
        "update_method_status",
        json!({"method": method_id, "status": "active"}),
    )
    .await;
    let searched = rd(
        &app,
        "search_methods",
        json!({"op": "generate", "status": "active"}),
    )
    .await;
    assert!(
        searched["methods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == method_id)
    );

    // 运行图可以引用方法模板；版本缺省取方法当前版本。
    let by_method = wr(
        &app,
        "create_graph",
        json!({"goal": "按方法跑", "method_id": method_id}),
    )
    .await;
    let by_method_graph = by_method["graph"].as_str().unwrap().to_string();
    assert_eq!(by_method["method_id"], method_id);
    assert_eq!(by_method["method_version"], "1");
    let got_by_method = rd(&app, "get_graph", json!({"graph": by_method_graph})).await;
    assert_eq!(got_by_method["method_id"], method_id);
    assert_eq!(got_by_method["method_version"], "1");
    let missing_method = wr_err(
        &app,
        "create_graph",
        json!({"goal": "不存在的模板", "method_id": "nope"}),
    )
    .await;
    assert_eq!(missing_method.code(), "not_found");

    // 三个独立数据库文件应已落盘。
    let db_dir = khala_config.db_dir();
    for name in ["graphs.db", "experiences.db", "methods.db"] {
        assert!(db_dir.join(name).exists(), "缺少数据库文件 {name}");
    }
    app.shutdown_all().await;
    drop(app);

    // 重开 App：图、经验、方法都从各自的 SQLite 库读回。
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(khala_config, immediate_dispatcher(recorded))
            .await
            .expect("重启构造 App 失败"),
    );
    let got = rd(&app, "get_graph", json!({"graph": graph})).await;
    assert_eq!(got["id"], graph);
    let nodes = got["nodes"].as_array().unwrap();
    assert!(nodes.iter().all(|node| node["status"] == "done"));
    assert_eq!(
        nodes.iter().find(|node| node["id"] == "t1").unwrap()["result"],
        "结果 t1"
    );
    let loaded = app
        .stores()
        .experiences
        .get(&exp_id)
        .await
        .unwrap()
        .expect("经验应读回");
    assert_eq!(loaded.corroboration_count, 1);
    assert_eq!(loaded.refutation_count, 1);
    let search = app
        .stores()
        .experiences
        .search(ExperienceQuery {
            question: "配置数据库".to_string(),
            tags: vec!["khala".to_string()],
            scope: Scope {
                tool: "khala".to_string(),
                ..Scope::default()
            },
            limit: None,
        })
        .await
        .unwrap();
    assert!(search.iter().any(|exp| exp.id == exp_id));
    let loaded_method = app
        .stores()
        .methods
        .get(&method_id)
        .await
        .unwrap()
        .expect("方法应读回");
    assert_eq!(loaded_method.nodes.len(), 1);
    assert_eq!(loaded_method.status, khala::store::MethodStatus::Active);
    app.shutdown_all().await;
}

#[tokio::test]
async fn 启动恢复把_running_节点标为_interrupted() {
    let dir = TempDir::new("recover");
    let khala = base_khala(&dir.0);
    let mut graph = Graph::new("g1", "目标", "验收");
    let system = Actor::system();
    let rev = graph.rev;
    graph
        .apply(
            &system,
            rev,
            WriteOp::AddAgent {
                agent: Agent {
                    id: "w".into(),
                    role: Role::Worker,
                    card_url: String::new(),
                },
            },
        )
        .unwrap();
    let rev = graph.rev;
    graph
        .apply(
            &system,
            rev,
            WriteOp::AddNode {
                node: Box::new(khala::graph::Node {
                    id: "a".into(),
                    title: "a".into(),
                    agent: "w".into(),
                    payload: String::new(),
                    needs: Vec::new(),
                    context: Vec::new(),
                    status: NodeStatus::Pending,
                    result: None,
                    note: None,
                    attempt: 0,
                    attempt_session: String::new(),
                    usage: Usage::default(),
                }),
            },
        )
        .unwrap();
    let rev = graph.rev;
    graph
        .apply(&system, rev, WriteOp::Claim { node: "a".into() })
        .unwrap();
    // 被打断前已经开过一次尝试，并记下了会话 id。
    let rev = graph.rev;
    graph
        .apply(
            &system,
            rev,
            WriteOp::BeginAttempt {
                node: "a".into(),
                attempt: 1,
                context_id: "旧会话-id".into(),
            },
        )
        .unwrap();
    let stores = khala::store::Stores::open(&khala.db_dir()).await.unwrap();
    stores.graphs.save(&graph).await.unwrap();
    drop(stores);

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(khala, immediate_dispatcher(recorded.clone()))
            .await
            .expect("构造 App 失败"),
    );
    let view = app.snapshot("g1").await.unwrap();
    let node = view.graph.node("a").unwrap();
    assert_eq!(node.status, NodeStatus::Interrupted);
    assert_eq!(node.note.as_deref(), Some("上次退出时运行被打断"));
    assert_eq!(node.attempt, 1, "恢复不改写已记录的尝试");
    assert_eq!(node.attempt_session, "旧会话-id", "恢复不改写已记录的会话");
    let rev = view.graph.rev;
    wr(
        &app,
        "retry_node",
        json!({"graph": "g1", "rev": rev, "node": "a"}),
    )
    .await;
    let view = app.snapshot("g1").await.unwrap();
    assert_eq!(view.graph.node("a").unwrap().status, NodeStatus::Pending);

    // 重跑起新 attempt，不复用旧会话 id，尝试序号从持久化的 attempt_seq 继续。
    wr(&app, "run_graph", json!({"graph": "g1"})).await;
    let view = wait_for("a 重跑完成", || {
        let app = &app;
        async move {
            let view = app.snapshot("g1").await.ok()?;
            (view.graph.node("a").map(|node| node.status) == Some(NodeStatus::Done)
                && view.in_flight == 0
                && !view.running)
                .then_some(view)
        }
    })
    .await;
    let node = view.graph.node("a").unwrap();
    assert_eq!(node.attempt, 2, "重跑要用新的尝试序号");
    assert!(
        !node.attempt_session.is_empty() && node.attempt_session != "旧会话-id",
        "重跑不能复用旧会话 id：{}",
        node.attempt_session
    );
    assert_eq!(node.result.as_deref(), Some("结果 a"));
    let recorded = recorded.lock().await.clone();
    let rerun = recorded
        .iter()
        .find(|record| record.node == "a")
        .expect("重跑应派发一次");
    assert_eq!(rerun.attempt, 2, "派发给智能体的也是新尝试");
    app.shutdown_all().await;
}

#[test]
fn 节点写操作必须匹配当前尝试() {
    let mut graph = Graph::new("g", "目标", "验收");
    let system = Actor::system();
    graph
        .apply(
            &system,
            graph.rev,
            WriteOp::AddAgent {
                agent: Agent {
                    id: "w".into(),
                    role: Role::Worker,
                    card_url: String::new(),
                },
            },
        )
        .unwrap();
    graph
        .apply(
            &system,
            graph.rev,
            WriteOp::AddNode {
                node: Box::new(khala::graph::Node {
                    id: "n".into(),
                    title: String::new(),
                    agent: "w".into(),
                    payload: String::new(),
                    needs: Vec::new(),
                    context: Vec::new(),
                    status: NodeStatus::Pending,
                    result: None,
                    note: None,
                    attempt: 0,
                    attempt_session: String::new(),
                    usage: Usage::default(),
                }),
            },
        )
        .unwrap();
    graph
        .apply(&system, graph.rev, WriteOp::Claim { node: "n".into() })
        .unwrap();
    graph
        .apply(
            &system,
            graph.rev,
            WriteOp::BeginAttempt {
                node: "n".into(),
                attempt: 1,
                context_id: "session-1".into(),
            },
        )
        .unwrap();
    graph
        .apply(
            &system,
            graph.rev,
            WriteOp::BeginAttempt {
                node: "n".into(),
                attempt: 2,
                context_id: "session-2".into(),
            },
        )
        .unwrap();
    assert_eq!(graph.attempt_seq, 2);
    let error = graph
        .apply(
            &system,
            graph.rev,
            WriteOp::Submit {
                node: "n".into(),
                result: "旧尝试".into(),
                usage: Usage::default(),
                expected_attempt: Some(1),
            },
        )
        .unwrap_err();
    assert!(
        matches!(error, GraphError::AttemptMismatch { actual: 2, .. }),
        "实际：{error}"
    );
    assert_eq!(graph.node("n").unwrap().status, NodeStatus::Running);
    graph
        .apply(
            &system,
            graph.rev,
            WriteOp::Submit {
                node: "n".into(),
                result: "新尝试".into(),
                usage: Usage::default(),
                expected_attempt: Some(2),
            },
        )
        .unwrap();
    assert_eq!(graph.node("n").unwrap().result.as_deref(), Some("新尝试"));
}

#[tokio::test]
async fn 旧尝试的迟到写入在新尝试开始后被拒绝() {
    let dir = TempDir::new("barrier");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let attempt1_ready = Arc::new(Notify::new());
    let attempt2_ready = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let dispatch: NodeDispatcher = {
        let recorded = recorded.clone();
        let attempt1_ready = attempt1_ready.clone();
        let attempt2_ready = attempt2_ready.clone();
        let release_first = release_first.clone();
        Arc::new(move |task| {
            let recorded = recorded.clone();
            let attempt1_ready = attempt1_ready.clone();
            let attempt2_ready = attempt2_ready.clone();
            let release_first = release_first.clone();
            Box::pin(async move {
                recorded.lock().await.push(record_task(&task));
                if task.attempt == 1 {
                    attempt1_ready.notify_one();
                    release_first.notified().await;
                    DispatchOutcome::Failed {
                        note: "第一次失败".to_string(),
                        usage: Usage::default(),
                    }
                } else {
                    attempt2_ready.notify_one();
                    tokio::select! {
                        _ = task.cancel.cancelled() => DispatchOutcome::Cancelled {
                            usage: Usage::default(),
                        },
                        _ = std::future::pending::<()>() => unreachable!(),
                    }
                }
            })
        })
    };
    let mut config = base_khala(&dir.0);
    config.retries = 1;
    let app = Arc::new(App::new(config, dispatch).await.expect("构造 App 失败"));
    let created = wr(&app, "create_graph", json!({"goal": "屏障测试"})).await;
    let graph = created["graph"].as_str().unwrap().to_string();
    let rev = created["rev"].as_u64().unwrap();
    let rev = wr(
        &app,
        "supersede_node",
        json!({"graph": graph, "rev": rev, "node": "goal", "note": "跳过"}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();
    wr(
        &app,
        "add_node",
        json!({"graph": graph, "rev": rev, "id": "a", "agent": "planner"}),
    )
    .await;
    wr(&app, "run_graph", json!({"graph": graph})).await;

    tokio::time::timeout(Duration::from_secs(10), attempt1_ready.notified())
        .await
        .expect("等待第一次尝试超时");
    let first = recorded
        .lock()
        .await
        .iter()
        .find(|record| record.attempt == 1)
        .cloned()
        .expect("第一次尝试已记录");
    // 旧调用在第一次尝试期间已拿到作用域（模拟在飞请求阻塞在写图前）。
    let stale = app
        .attempts()
        .scope(&first.token)
        .expect("第一次尝试应仍在注册表");
    release_first.notify_one();
    tokio::time::timeout(Duration::from_secs(10), attempt2_ready.notified())
        .await
        .expect("等待第二次尝试超时");
    let view = app.snapshot(&graph).await.unwrap();
    assert_eq!(view.graph.node("a").unwrap().attempt, 2);

    // 旧调用恢复：把它当初拿到的旧作用域放回注册表再提交，图会话必须拒绝。
    app.attempts().insert(first.token.clone(), stale);
    let denied = call_node_scoped(
        app.attempts().clone(),
        &first.token,
        "submit",
        json!({"result": "旧尝试结果"}),
    )
    .await;
    assert_eq!(denied.is_error, Some(true), "旧尝试写入应被拒绝");
    let denied = ToolFailure {
        value: result_json(&denied),
    };
    assert_eq!(denied.code(), "attempt_invalid", "实际：{denied}");
    let view = app.snapshot(&graph).await.unwrap();
    let node = view.graph.node("a").unwrap();
    assert_eq!(node.status, NodeStatus::Running);
    assert!(node.result.is_none(), "旧尝试不得写入结果");
    assert_eq!(node.attempt, 2);
    app.attempts().finish(&first.token);
    app.shutdown_all().await;
}

#[tokio::test]
async fn 尝试序号重启后继续递增且会话_id_不泄露图_id() {
    let dir = TempDir::new("attempt-seq");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let dispatch: NodeDispatcher = {
        let recorded = recorded.clone();
        let calls = calls.clone();
        Arc::new(move |task| {
            let recorded = recorded.clone();
            let calls = calls.clone();
            Box::pin(async move {
                recorded.lock().await.push(record_task(&task));
                let count = {
                    let mut map = calls.lock().await;
                    let entry = map.entry(task.node.id.clone()).or_insert(0);
                    *entry += 1;
                    *entry
                };
                if task.node.id == "a" && count == 1 {
                    return DispatchOutcome::Failed {
                        note: "第一次失败".to_string(),
                        usage: Usage::default(),
                    };
                }
                DispatchOutcome::Done {
                    result: format!("结果 {}", task.node.id),
                    usage: Usage::default(),
                }
            })
        })
    };
    let mut config = base_khala(&dir.0);
    config.retries = 1;
    let app = Arc::new(App::new(config, dispatch).await.expect("构造 App 失败"));
    let created = wr(&app, "create_graph", json!({"goal": "尝试序号"})).await;
    let graph = created["graph"].as_str().unwrap().to_string();
    let rev = created["rev"].as_u64().unwrap();
    let rev = wr(
        &app,
        "supersede_node",
        json!({"graph": graph, "rev": rev, "node": "goal", "note": "跳过"}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();
    wr(
        &app,
        "add_node",
        json!({"graph": graph, "rev": rev, "id": "a", "agent": "planner"}),
    )
    .await;
    wr(&app, "run_graph", json!({"graph": graph})).await;
    let id = graph.clone();
    let view = wait_for("a 完成", || {
        let app = &app;
        let id = id.clone();
        async move {
            let view = app.snapshot(&id).await.ok()?;
            (view.graph.node("a").map(|node| node.status) == Some(NodeStatus::Done)
                && view.in_flight == 0
                && !view.running)
                .then_some(view)
        }
    })
    .await;
    let node_a = view.graph.node("a").unwrap();
    assert_eq!(node_a.attempt, 2);
    let session = node_a.attempt_session.clone();
    assert_eq!(session.len(), 32);
    assert!(session.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(!session.contains(&graph), "会话 id 不能由图 id 推出");
    assert_ne!(session, graph);
    app.shutdown_all().await;
    drop(app);

    // 重启后尝试序号从图数据库继续，不复用旧 attempt。
    let recorded_again = Arc::new(Mutex::new(Vec::new()));
    let mut config = base_khala(&dir.0);
    config.retries = 0;
    let app = Arc::new(
        App::new(config, immediate_dispatcher(recorded_again.clone()))
            .await
            .expect("重启构造 App 失败"),
    );
    let view = app.snapshot(&graph).await.unwrap();
    let node_a = view.graph.node("a").unwrap();
    assert_eq!(node_a.attempt, 2);
    assert_eq!(node_a.attempt_session, session, "会话 id 持久化");
    let rev = view.graph.rev;
    wr(
        &app,
        "add_node",
        json!({"graph": graph, "rev": rev, "id": "b", "agent": "planner"}),
    )
    .await;
    wr(&app, "run_graph", json!({"graph": graph})).await;
    let id = graph.clone();
    wait_for("b 完成", || {
        let app = &app;
        let id = id.clone();
        async move {
            let view = app.snapshot(&id).await.ok()?;
            (view.graph.node("b").map(|node| node.status) == Some(NodeStatus::Done)
                && view.in_flight == 0
                && !view.running)
                .then_some(view)
        }
    })
    .await;
    let recorded_again = recorded_again.lock().await.clone();
    let b = recorded_again
        .iter()
        .find(|record| record.node == "b")
        .expect("b 应被派发");
    assert_eq!(b.attempt, 3, "重启后新尝试应为 3 而不是重计为 1");
    app.shutdown_all().await;
}

#[tokio::test]
async fn 经验检索不传_limit_不截断且_limit_0_返回空() {
    let dir = TempDir::new("explimit");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(base_khala(&dir.0), immediate_dispatcher(recorded))
            .await
            .expect("构造 App 失败"),
    );
    for index in 0..25 {
        app.stores()
            .experiences
            .write(ExperienceInput {
                question: format!("问题 {index}"),
                answer: format!("答案 {index}"),
                evidence: vec![json!("tests")],
                ..ExperienceInput::default()
            })
            .await
            .unwrap();
    }
    let all = app
        .stores()
        .experiences
        .search(ExperienceQuery::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 25, "不传 limit 不截断");
    let none = app
        .stores()
        .experiences
        .search(ExperienceQuery {
            limit: Some(0),
            ..ExperienceQuery::default()
        })
        .await
        .unwrap();
    assert!(none.is_empty(), "limit=0 返回空列表");
    let five = app
        .stores()
        .experiences
        .search(ExperienceQuery {
            limit: Some(5),
            ..ExperienceQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(five.len(), 5);
    app.shutdown_all().await;
}

#[tokio::test]
async fn 节点套接字目录_2710_组内不可列目录且已知路径可连() {
    let dir = TempDir::new("nodedirmode");
    let config = base_config(&dir.0);
    let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let seen = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let dispatcher: NodeDispatcher = {
        let captured = captured.clone();
        let seen = seen.clone();
        let release = release.clone();
        Arc::new(move |task| {
            let captured = captured.clone();
            let seen = seen.clone();
            let release = release.clone();
            Box::pin(async move {
                let socket = task.endpoint["socket"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                *captured.lock().await = Some(socket);
                seen.notify_one();
                release.notified().await;
                DispatchOutcome::Done {
                    result: "ok".to_string(),
                    usage: Usage::default(),
                }
            })
        })
    };
    let app = Arc::new(App::new(config, dispatcher).await.expect("构造 App 失败"));
    let created = wr(&app, "create_graph", json!({"goal": "目录权限"})).await;
    let graph = created["graph"].as_str().unwrap().to_string();
    wr(&app, "run_graph", json!({"graph": graph})).await;
    tokio::time::timeout(Duration::from_secs(10), seen.notified())
        .await
        .expect("节点任务该开始");
    let socket = captured.lock().await.clone().expect("节点套接字路径");
    let path = Path::new(&socket);
    let dir_path = path.parent().expect("套接字目录");
    let mode = std::fs::metadata(dir_path)
        .expect("读节点套接字目录")
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(
        mode, 0o2710,
        "节点套接字目录应为 2710（setgid，组内可穿不可列）"
    );
    assert_eq!(mode & 0o040, 0, "组内不该能列目录枚举 attempt token");

    // infer 依然可以按已知具体路径连接并拿到节点工具。
    let client = connect_http(path).await;
    let tools = client.peer().list_tools(None).await.unwrap();
    let mut names: Vec<&str> = tools.tools.iter().map(|tool| tool.name.as_ref()).collect();
    names.sort_unstable();
    assert_eq!(names, ["cancel", "fail", "submit"]);
    client.cancel().await.unwrap();

    release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let got = rd(&app, "get_graph", json!({"graph": graph})).await;
            let goal = got["nodes"]
                .as_array()
                .and_then(|nodes| nodes.iter().find(|node| node["id"] == "goal"))
                .cloned()
                .expect("图里要有 goal 节点");
            if goal["status"] == "done" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("等节点做完超时");
    app.shutdown_all().await;
}

#[tokio::test]
async fn 验收结束删除图与结束后_run_返回明确状态() {
    let dir = TempDir::new("lifecycle");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(base_khala(&dir.0), immediate_dispatcher(recorded))
            .await
            .expect("构造 App 失败"),
    );
    let created = wr(
        &app,
        "create_graph",
        json!({"goal": "验收测试", "criteria": "文档一致"}),
    )
    .await;
    let graph = created["graph"].as_str().unwrap().to_string();
    let rev = created["rev"].as_u64().unwrap();

    // accept_graph：记录通过者；重复通过报 already_accepted。
    let accepted = wr(&app, "accept_graph", json!({"graph": graph, "rev": rev})).await;
    let rev = accepted["rev"].as_u64().unwrap();
    let got = rd(&app, "get_graph", json!({"graph": graph})).await;
    assert_eq!(got["criteria"]["passed"], true);
    assert_eq!(got["criteria"]["by"], "system");
    let again = wr_err(&app, "accept_graph", json!({"graph": graph, "rev": rev})).await;
    assert_eq!(again.code(), "already_accepted");

    // finish_graph：图静止即可结束（goal 还是 pending），验收通过时日志写固定说明。
    let finished = wr(&app, "finish_graph", json!({"graph": graph, "rev": rev})).await;
    let rev = finished["rev"].as_u64().unwrap();
    let got = rd(&app, "get_graph", json!({"graph": graph})).await;
    assert_eq!(got["status"], "finished");
    let last_log = got["log"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last_log["op"], "finish");
    assert_eq!(last_log["detail"], "验收通过后结束");
    let write_after_finish = wr_err(
        &app,
        "add_agent",
        json!({"graph": graph, "rev": rev, "id": "w", "role": "worker"}),
    )
    .await;
    assert_eq!(write_after_finish.code(), "already_finished");

    // C-11：结束后的图 run_graph 直接返回明确状态，auto 不会永久卡在 true。
    let run_after_finish = wr_err(&app, "run_graph", json!({"graph": graph})).await;
    assert_eq!(run_after_finish.code(), "already_finished");
    let ready = rd(&app, "graph_ready", json!({"graph": graph})).await;
    assert_eq!(ready["auto"], false);
    assert_eq!(
        ready["ready"].as_array().unwrap().len(),
        0,
        "已结束的图没有前沿：{ready}"
    );
    let stats = rd(&app, "graph_stats", json!({"graph": graph})).await;
    assert_eq!(stats["status"], "finished");
    assert_eq!(stats["auto"], false);

    // 验收未通过时 finish_graph 也能结束（写端点就是 system），日志记「system 越过验收」。
    let bypass = wr(&app, "create_graph", json!({"goal": "越过验收"})).await;
    let bypass_graph = bypass["graph"].as_str().unwrap().to_string();
    let bypass_rev = bypass["rev"].as_u64().unwrap();
    wr(
        &app,
        "finish_graph",
        json!({"graph": bypass_graph, "rev": bypass_rev}),
    )
    .await;
    let got = rd(&app, "get_graph", json!({"graph": bypass_graph})).await;
    assert_eq!(got["status"], "finished");
    assert_eq!(got["criteria"]["passed"], false);
    let last_log = got["log"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last_log["detail"], "system 越过验收");

    // delete_graph：读不到了，列表里也没有。
    let deleted = wr(&app, "delete_graph", json!({"graph": graph})).await;
    assert_eq!(deleted["deleted"], true);
    let missing = rd_err(&app, "get_graph", json!({"graph": graph})).await;
    assert_eq!(missing.code(), "graph_not_found");
    let listed = rd(&app, "list_graphs", json!({})).await;
    assert!(
        !listed["graphs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == graph)
    );
    app.shutdown_all().await;
}

#[tokio::test]
async fn 修订节点重连下游依赖并被写端点拒绝的情况() {
    let dir = TempDir::new("revise");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(base_khala(&dir.0), immediate_dispatcher(recorded))
            .await
            .expect("构造 App 失败"),
    );
    let created = wr(&app, "create_graph", json!({"goal": "修订测试"})).await;
    let graph = created["graph"].as_str().unwrap().to_string();
    let rev = created["rev"].as_u64().unwrap();
    let rev = wr(
        &app,
        "add_node",
        json!({"graph": graph, "rev": rev, "id": "a", "agent": "planner", "needs": ["goal"]}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();
    let rev = wr(
        &app,
        "add_node",
        json!({"graph": graph, "rev": rev, "id": "b", "agent": "planner", "needs": ["a"]}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();

    let revised = wr(
        &app,
        "revise_node",
        json!({
            "graph": graph,
            "rev": rev,
            "node": "a",
            "replacement": {"id": "a2", "agent": "planner", "needs": ["goal"], "payload": "重做"}
        }),
    )
    .await;
    let rev = revised["rev"].as_u64().unwrap();
    let got = rd(&app, "get_graph", json!({"graph": graph})).await;
    let nodes = got["nodes"].as_array().unwrap();
    let old = nodes.iter().find(|node| node["id"] == "a").unwrap();
    assert_eq!(old["status"], "superseded");
    assert_eq!(old["note"], "被 a2 取代");
    let replacement = nodes.iter().find(|node| node["id"] == "a2").unwrap();
    assert_eq!(replacement["status"], "pending");
    let downstream = nodes.iter().find(|node| node["id"] == "b").unwrap();
    assert_eq!(downstream["needs"], json!(["a2"]));
    let edges = got["edges"].as_array().unwrap();
    assert!(
        edges
            .iter()
            .any(|edge| edge["from"] == "a2" && edge["to"] == "b" && edge["kind"] == "needs")
    );
    assert!(!edges.iter().any(|edge| edge["from"] == "a"));

    // 已 superseded 的节点不能再修订。
    let error = wr_err(
        &app,
        "revise_node",
        json!({"graph": graph, "rev": rev, "node": "a", "replacement": {"id": "a3", "agent": "planner"}}),
    )
    .await;
    assert_eq!(error.code(), "invalid_transition");
    // 有下游 needs 的节点不能 supersede。
    let error = wr_err(
        &app,
        "supersede_node",
        json!({"graph": graph, "rev": rev, "node": "a2", "note": "放弃"}),
    )
    .await;
    assert_eq!(error.code(), "invalid");
    // 替代节点不能依赖被修订的旧节点。
    let error = wr_err(
        &app,
        "revise_node",
        json!({"graph": graph, "rev": rev, "node": "b", "replacement": {"id": "b2", "agent": "planner", "needs": ["b"]}}),
    )
    .await;
    assert_eq!(error.code(), "invalid");
    app.shutdown_all().await;
}

#[tokio::test]
async fn 已存在节点套接字目录权限不符时报错且不改共享目录() {
    let dir = TempDir::new("sharednodesock");
    let nodes_dir = dir.0.join("node-sockets");
    std::fs::create_dir_all(&nodes_dir).unwrap();
    std::fs::set_permissions(&nodes_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(base_khala(&dir.0), immediate_dispatcher(recorded.clone()))
            .await
            .expect("构造 App 失败"),
    );
    let created = wr(&app, "create_graph", json!({"goal": "共享目录"})).await;
    let graph = created["graph"].as_str().unwrap().to_string();
    wr(&app, "run_graph", json!({"graph": graph})).await;
    let view = wait_for("节点准备失败", || {
        let app = &app;
        let graph = graph.clone();
        async move {
            let view = app.snapshot(&graph).await.ok()?;
            (view.graph.node("goal").map(|node| node.status) == Some(NodeStatus::Failed))
                .then_some(view)
        }
    })
    .await;
    let node = view.graph.node("goal").unwrap();
    let note = node.note.as_deref().unwrap_or_default();
    assert!(note.contains("已存在且权限"), "实际：{note}");
    assert!(note.contains("0755"), "实际：{note}");
    assert!(
        recorded.lock().await.is_empty(),
        "准备失败不应派发 A2A 任务"
    );
    let mode = std::fs::metadata(&nodes_dir).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o755, "不能修改已有共享目录的权限");
    app.shutdown_all().await;
}

#[tokio::test]
async fn 重试配置下准备阶段失败只尝试一次() {
    let dir = TempDir::new("preparefail");
    // 节点套接字目录位置放一个普通文件：创建目录失败，尝试停在准备阶段。
    std::fs::write(dir.0.join("node-sockets"), b"not a directory").unwrap();
    let mut config = base_khala(&dir.0);
    config.retries = 2;
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(config, immediate_dispatcher(recorded.clone()))
            .await
            .expect("构造 App 失败"),
    );
    let created = wr(&app, "create_graph", json!({"goal": "准备失败"})).await;
    let graph = created["graph"].as_str().unwrap().to_string();
    wr(&app, "run_graph", json!({"graph": graph})).await;
    let view = wait_for("节点准备失败", || {
        let app = &app;
        let graph = graph.clone();
        async move {
            let view = app.snapshot(&graph).await.ok()?;
            (view.graph.node("goal").map(|node| node.status) == Some(NodeStatus::Failed))
                .then_some(view)
        }
    })
    .await;
    let node = view.graph.node("goal").unwrap();
    let note = node.note.as_deref().unwrap_or_default();
    assert!(note.contains("准备节点作用域 MCP 端点失败"), "实际：{note}");
    assert!(note.contains("不是目录"), "应保留真实失败原因：{note}");
    assert!(
        recorded.lock().await.is_empty(),
        "准备失败不应派发 A2A 任务"
    );
    let attempts = view
        .graph
        .log
        .iter()
        .filter(|entry| entry.op == "begin_attempt")
        .count();
    assert_eq!(
        attempts, 1,
        "准备失败不应重试（RETRIES=2 也只尝试一次）：{:?}",
        view.graph.log
    );
    assert_eq!(view.in_flight, 0);
    app.shutdown_all().await;
}

#[tokio::test]
async fn 方法读端点遮蔽来源运行图_id() {
    let dir = TempDir::new("maskruns");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(base_khala(&dir.0), immediate_dispatcher(recorded))
            .await
            .expect("构造 App 失败"),
    );
    let created = wr(&app, "create_graph", json!({"goal": "来源图"})).await;
    let graph = created["graph"].as_str().unwrap().to_string();
    let method = wr(
        &app,
        "create_method",
        json!({"name": "带来源", "source_runs": [graph.clone()]}),
    )
    .await;
    let method_id = method["id"].as_str().unwrap().to_string();
    assert_eq!(
        method["source_runs"][0], graph,
        "写端点返回调用方刚写的原值"
    );

    let got = rd(&app, "get_method", json!({"id": method_id})).await;
    let masked = got["source_runs"][0].as_str().unwrap();
    assert_ne!(masked, graph, "读端点不能原样给出图 id");
    assert!(
        masked.starts_with(&graph[..4]),
        "应保留可对比前缀：{masked}"
    );
    assert_eq!(masked.chars().count(), 4 + 1 + 8, "实际：{masked}");
    assert!(masked.contains('…'), "实际：{masked}");

    // 遮蔽只作用于读端点输出，库里存的仍是原值。
    let stored = app
        .stores()
        .methods
        .get(&method_id)
        .await
        .unwrap()
        .expect("方法应存在");
    assert_eq!(stored.source_runs, vec![graph]);
    app.shutdown_all().await;
}

#[tokio::test]
async fn 节点作用域端点的_fail_cancel_迁移与越权边界() {
    let dir = TempDir::new("nodestate");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    // 派发器只在被取消时结束：节点留在 running，便于从节点端点逐一发起迁移。
    let dispatch: NodeDispatcher = {
        let recorded = recorded.clone();
        Arc::new(move |task| {
            let recorded = recorded.clone();
            Box::pin(async move {
                recorded.lock().await.push(record_task(&task));
                tokio::select! {
                    _ = task.cancel.cancelled() => DispatchOutcome::Cancelled {
                        usage: Usage::default(),
                    },
                    _ = std::future::pending::<()>() => unreachable!(),
                }
            })
        })
    };
    let app = Arc::new(
        App::new(base_khala(&dir.0), dispatch)
            .await
            .expect("构造 App 失败"),
    );

    // 图 A：两个节点同时在飞；goal 的凭据只能 fail 自己。
    let created = wr(&app, "create_graph", json!({"goal": "失败迁移"})).await;
    let graph_a = created["graph"].as_str().unwrap().to_string();
    let rev = created["rev"].as_u64().unwrap();
    wr(
        &app,
        "add_node",
        json!({"graph": graph_a, "rev": rev, "id": "extra", "agent": "planner"}),
    )
    .await;
    wr(&app, "run_graph", json!({"graph": graph_a})).await;
    let goal = wait_record(&recorded, &graph_a, "goal").await;
    let _extra = wait_record(&recorded, &graph_a, "extra").await;

    let failed = call_node_scoped(
        app.attempts().clone(),
        &goal.token,
        "fail",
        json!({
            "note": "远端失败",
            // node/attempt 不在节点端点参数里：塞进来也不生效。
            "node": "extra",
            "attempt": 99,
            "usage": {"input_tokens": 2, "output_tokens": 3, "total_tokens": 5}
        }),
    )
    .await;
    assert_ne!(failed.is_error, Some(true), "{}", result_text(&failed));
    let failed = result_json(&failed);
    assert_eq!(failed["node"], "goal");
    assert_eq!(failed["attempt"], goal.attempt);
    assert_eq!(failed["status"], "failed");
    assert!(
        failed["rev"].as_u64().is_some(),
        "节点端点要回新版本：{failed}"
    );

    let view = app.snapshot(&graph_a).await.unwrap();
    let node = view.graph.node("goal").unwrap();
    assert_eq!(node.status, NodeStatus::Failed);
    assert_eq!(node.note.as_deref(), Some("远端失败"));
    assert!(node.usage.is_reported(), "fail 的 usage 要写回节点");
    assert_eq!(
        view.graph.node("extra").unwrap().status,
        NodeStatus::Running,
        "同一张图里别的节点不受影响"
    );
    let rev_after_fail = view.graph.rev;

    // failed 之后同一凭据的其它迁移全部被拒。
    for (tool, args) in [
        ("submit", json!({"result": "迟到的结果"})),
        ("fail", json!({"note": "再失败一次"})),
        ("cancel", json!({"note": "再取消"})),
    ] {
        let denied = call_node_scoped(app.attempts().clone(), &goal.token, tool, args).await;
        assert_eq!(denied.is_error, Some(true), "{tool} 应被拒");
        let denied = ToolFailure {
            value: result_json(&denied),
        };
        assert_eq!(denied.code(), "invalid_transition", "{tool}：{denied}");
    }
    let view = app.snapshot(&graph_a).await.unwrap();
    assert_eq!(view.graph.rev, rev_after_fail, "被拒的写不该推进版本");
    assert_eq!(
        view.graph.node("goal").unwrap().note.as_deref(),
        Some("远端失败")
    );

    // 图 B：cancel 迁移；参数里塞别的图与节点也无效。
    let created = wr(&app, "create_graph", json!({"goal": "取消迁移"})).await;
    let graph_b = created["graph"].as_str().unwrap().to_string();
    wr(&app, "run_graph", json!({"graph": graph_b})).await;
    let b = wait_record(&recorded, &graph_b, "goal").await;
    let cancelled = call_node_scoped(
        app.attempts().clone(),
        &b.token,
        "cancel",
        json!({"note": "节点自己取消", "graph": graph_a, "node": "extra", "attempt": 99}),
    )
    .await;
    assert_ne!(
        cancelled.is_error,
        Some(true),
        "{}",
        result_text(&cancelled)
    );
    let cancelled = result_json(&cancelled);
    assert_eq!(cancelled["node"], "goal");
    assert_eq!(cancelled["attempt"], b.attempt);
    assert_eq!(cancelled["status"], "cancelled");
    let view = app.snapshot(&graph_b).await.unwrap();
    let node = view.graph.node("goal").unwrap();
    assert_eq!(node.status, NodeStatus::Cancelled);
    assert_eq!(node.note.as_deref(), Some("节点自己取消"));
    let view_a = app.snapshot(&graph_a).await.unwrap();
    assert_eq!(
        view_a.graph.node("goal").unwrap().status,
        NodeStatus::Failed,
        "另一张图不被参数里的 graph 影响"
    );
    assert!(view_a.graph.node("other").is_none());

    // 取消之后凭据要么已被撤销（attempt_invalid），要么因状态迁移被拒。
    let late = call_node_scoped(
        app.attempts().clone(),
        &b.token,
        "submit",
        json!({"result": "迟到的结果"}),
    )
    .await;
    assert_eq!(late.is_error, Some(true));
    let late = ToolFailure {
        value: result_json(&late),
    };
    assert!(
        matches!(late.code(), "attempt_invalid" | "invalid_transition"),
        "实际：{late}"
    );

    // 从没登记过的凭据一律 attempt_invalid。
    for tool in ["submit", "fail", "cancel"] {
        let unknown = call_node_scoped(
            app.attempts().clone(),
            "这不是一个活动尝试的凭据",
            tool,
            json!({"result": "x", "note": "x"}),
        )
        .await;
        assert_eq!(unknown.is_error, Some(true), "{tool} 应被拒");
        let unknown = ToolFailure {
            value: result_json(&unknown),
        };
        assert_eq!(unknown.code(), "attempt_invalid", "{tool}：{unknown}");
    }
    app.shutdown_all().await;
}

#[tokio::test]
async fn 修订节点在陈旧版本下返回_rev_conflict_且不改图() {
    let dir = TempDir::new("reviserev");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(base_khala(&dir.0), immediate_dispatcher(recorded))
            .await
            .expect("构造 App 失败"),
    );
    let created = wr(&app, "create_graph", json!({"goal": "修订冲突"})).await;
    let graph = created["graph"].as_str().unwrap().to_string();
    let rev = created["rev"].as_u64().unwrap();
    let rev = wr(
        &app,
        "add_node",
        json!({"graph": graph, "rev": rev, "id": "a", "agent": "planner", "needs": ["goal"]}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();
    let stale = rev;
    // 另一次写入把版本推走。
    let rev = wr(
        &app,
        "add_agent",
        json!({"graph": graph, "rev": rev, "id": "w2", "role": "worker"}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();
    assert!(rev > stale);

    let conflict = wr_err(
        &app,
        "revise_node",
        json!({
            "graph": graph,
            "rev": stale,
            "node": "a",
            "replacement": {"id": "a2", "agent": "planner", "needs": ["goal"]}
        }),
    )
    .await;
    assert_eq!(conflict.code(), "rev_conflict");
    assert_eq!(
        conflict.current_rev(),
        Some(rev),
        "错误 JSON 要带当前 rev：{conflict}"
    );
    let got = rd(&app, "get_graph", json!({"graph": graph})).await;
    let nodes = got["nodes"].as_array().unwrap();
    assert!(
        nodes.iter().all(|node| node["id"] != "a2"),
        "版本冲突不能留下替代节点：{got}"
    );
    let old = nodes.iter().find(|node| node["id"] == "a").unwrap();
    assert_eq!(old["status"], "pending");
    assert!(
        old.get("note").is_none_or(Value::is_null),
        "旧节点不该被标 superseded：{old}"
    );

    // 带上当前 rev 后修订成功。
    let revised = wr(
        &app,
        "revise_node",
        json!({
            "graph": graph,
            "rev": rev,
            "node": "a",
            "replacement": {"id": "a2", "agent": "planner", "needs": ["goal"]}
        }),
    )
    .await;
    assert!(revised["rev"].as_u64().unwrap() > rev);
    app.shutdown_all().await;
}

#[tokio::test]
async fn 方法模板展开到新运行图并校验版本与退役状态() {
    let dir = TempDir::new("method-expand-new");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(base_khala(&dir.0), immediate_dispatcher(recorded))
            .await
            .expect("构造 App 失败"),
    );

    let method = wr(
        &app,
        "create_method",
        json!({"name": "调查模板", "intent": "定位原因", "version": "2"}),
    )
    .await;
    let method_id = method["id"].as_str().unwrap().to_string();
    wr(
        &app,
        "add_method_node",
        json!({
            "method": method_id,
            "id": "collect",
            "title": "收集日志",
            "role": "scout",
            "does": "读日志",
            "returns": "问题清单",
            "check": "清单完整",
            "op": "generate",
            "resolve_when": "日志可读"
        }),
    )
    .await;
    wr(
        &app,
        "add_method_node",
        json!({
            "method": method_id,
            "id": "analyze",
            "title": "分析",
            "role": "worker",
            "does": "归纳原因",
            "returns": "结论",
            "check": "结论有证据"
        }),
    )
    .await;
    wr(
        &app,
        "link_method_nodes",
        json!({"method": method_id, "from": "collect", "to": "analyze", "kind": "needs"}),
    )
    .await;
    wr(
        &app,
        "update_method_status",
        json!({"method": method_id, "status": "active"}),
    )
    .await;

    // 版本不匹配被拒。
    let mismatch = wr_err(
        &app,
        "create_graph",
        json!({"goal": "版本不对", "method_id": method_id, "method_version": "1"}),
    )
    .await;
    assert_eq!(mismatch.code(), "invalid");

    let created = wr(
        &app,
        "create_graph",
        json!({"goal": "按模板执行", "method_id": method_id, "method_version": "2"}),
    )
    .await;
    let graph = created["graph"].as_str().unwrap().to_string();
    assert_eq!(created["method_id"], method_id);
    assert_eq!(created["method_version"], "2");
    let got = rd(&app, "get_graph", json!({"graph": graph})).await;
    let nodes = got["nodes"].as_array().unwrap();
    let collect = nodes
        .iter()
        .find(|node| node["id"] == "collect")
        .expect("应有 collect 节点");
    assert_eq!(collect["title"], "收集日志");
    assert_eq!(collect["agent"], "scout");
    let payload = collect["payload"].as_str().unwrap();
    for text in ["读日志", "问题清单", "清单完整", "generate", "日志可读"] {
        assert!(payload.contains(text), "payload 缺少 {text}：{payload}");
    }
    let analyze = nodes
        .iter()
        .find(|node| node["id"] == "analyze")
        .expect("应有 analyze 节点");
    assert_eq!(analyze["agent"], "worker");
    assert_eq!(analyze["needs"], json!(["collect"]));
    let edges = got["edges"].as_array().unwrap();
    assert!(edges.iter().any(|edge| edge["from"] == "collect"
        && edge["to"] == "analyze"
        && edge["kind"] == "needs"));
    let agents = got["agents"].as_array().unwrap();
    assert!(
        agents
            .iter()
            .any(|agent| agent["id"] == "scout" && agent["role"] == "scout")
    );
    assert!(
        agents
            .iter()
            .any(|agent| agent["id"] == "worker" && agent["role"] == "worker")
    );

    // 上下文引用缺失时拒绝，且不留下半截图。
    let bad = wr(&app, "create_method", json!({"name": "缺上下文"})).await;
    let bad_id = bad["id"].as_str().unwrap().to_string();
    wr(
        &app,
        "add_method_node",
        json!({"method": bad_id, "id": "step", "context": ["missing"]}),
    )
    .await;
    wr(
        &app,
        "update_method_status",
        json!({"method": bad_id, "status": "active"}),
    )
    .await;
    let missing_context = wr_err(
        &app,
        "create_graph",
        json!({"goal": "缺条目", "method_id": bad_id}),
    )
    .await;
    assert_eq!(missing_context.code(), "unknown_entry");

    // 已退役的方法不能展开。
    wr(
        &app,
        "update_method_status",
        json!({"method": method_id, "status": "retired"}),
    )
    .await;
    let retired = wr_err(
        &app,
        "create_graph",
        json!({"goal": "退役模板", "method_id": method_id}),
    )
    .await;
    assert_eq!(retired.code(), "invalid");
    app.shutdown_all().await;
}

#[tokio::test]
async fn 方法模板幂等展开到已有图并拒绝冲突节点() {
    let dir = TempDir::new("method-expand-existing");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(base_khala(&dir.0), immediate_dispatcher(recorded))
            .await
            .expect("构造 App 失败"),
    );

    let created = wr(&app, "create_graph", json!({"goal": "已有图"})).await;
    let graph = created["graph"].as_str().unwrap().to_string();
    let rev = created["rev"].as_u64().unwrap();
    let rev = wr(
        &app,
        "write_entry",
        json!({"graph": graph, "rev": rev, "id": "e1", "owner": "goal", "text": "背景材料"}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();

    let method = wr(&app, "create_method", json!({"name": "展开到已有图"})).await;
    let method_id = method["id"].as_str().unwrap().to_string();
    wr(
        &app,
        "add_method_node",
        json!({"method": method_id, "id": "a", "role": "worker", "does": "做 a", "context": ["e1"]}),
    )
    .await;
    wr(
        &app,
        "add_method_node",
        json!({"method": method_id, "id": "b", "role": "worker", "needs": ["a"], "does": "做 b"}),
    )
    .await;
    wr(
        &app,
        "add_method_node",
        json!({"method": method_id, "id": "c", "role": "deliverer", "does": "交付"}),
    )
    .await;
    wr(
        &app,
        "link_method_nodes",
        json!({"method": method_id, "from": "b", "to": "c", "kind": "joins"}),
    )
    .await;
    wr(
        &app,
        "update_method_status",
        json!({"method": method_id, "status": "active"}),
    )
    .await;

    let expanded = wr(
        &app,
        "expand_method",
        json!({"graph": graph, "rev": rev, "method_id": method_id}),
    )
    .await;
    assert_eq!(expanded["method_id"], method_id);
    assert_eq!(expanded["method_version"], "1");
    assert_eq!(expanded["added"], json!(["a", "b", "c"]));
    assert_eq!(expanded["skipped"], json!([]));
    let rev = expanded["rev"].as_u64().unwrap();
    let got = rd(&app, "get_graph", json!({"graph": graph})).await;
    let a = got["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == "a")
        .unwrap();
    assert_eq!(a["context"], json!(["e1"]));
    assert!(
        got["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["from"] == "b" && edge["to"] == "c" && edge["kind"] == "joins")
    );

    // 第二次展开幂等：不新增节点、不推进 rev。
    let again = wr(
        &app,
        "expand_method",
        json!({"graph": graph, "rev": rev, "method_id": method_id}),
    )
    .await;
    assert_eq!(again["rev"], rev);
    assert_eq!(again["added"], json!([]));
    assert_eq!(again["skipped"], json!(["a", "b", "c"]));

    // 同 id 内容不同：拒绝 duplicate_node。
    let created2 = wr(&app, "create_graph", json!({"goal": "冲突图"})).await;
    let graph2 = created2["graph"].as_str().unwrap().to_string();
    let rev2 = created2["rev"].as_u64().unwrap();
    let rev2 = wr(
        &app,
        "write_entry",
        json!({"graph": graph2, "rev": rev2, "id": "e1", "owner": "goal", "text": "背景材料"}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();
    let rev2 = wr(
        &app,
        "add_node",
        json!({"graph": graph2, "rev": rev2, "id": "a", "agent": "planner", "payload": "已有节点"}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();
    let conflict = wr_err(
        &app,
        "expand_method",
        json!({"graph": graph2, "rev": rev2, "method_id": method_id}),
    )
    .await;
    assert_eq!(conflict.code(), "duplicate_node");
    // 失败时图不被半截修改。
    let still = rd(&app, "get_graph", json!({"graph": graph2})).await;
    assert_eq!(still["rev"], rev2);
    assert!(
        !still["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == "b")
    );
    app.shutdown_all().await;
}

#[tokio::test]
async fn 回放导出与读端获取且不泄露敏感信息() {
    let dir = TempDir::new("replay");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(base_khala(&dir.0), immediate_dispatcher(recorded))
            .await
            .expect("构造 App 失败"),
    );

    let created = wr(
        &app,
        "create_graph",
        json!({"goal": "回放测试", "criteria": "可回放"}),
    )
    .await;
    let graph = created["graph"].as_str().unwrap().to_string();
    let rev = created["rev"].as_u64().unwrap();
    let rev = wr(
        &app,
        "add_node",
        json!({"graph": graph, "rev": rev, "id": "t1", "agent": "planner", "needs": ["goal"]}),
    )
    .await["rev"]
        .as_u64()
        .unwrap();
    wr(
        &app,
        "write_entry",
        json!({"graph": graph, "rev": rev, "id": "e1", "owner": "t1", "text": "材料"}),
    )
    .await;
    wr(&app, "run_graph", json!({"graph": graph})).await;
    let graph_id = graph.clone();
    let done_view = wait_for("回放测试的节点全部完成", || {
        let app = &app;
        let graph_id = graph_id.clone();
        async move {
            let view = app.snapshot(&graph_id).await.ok()?;
            let done = !view.graph.nodes.is_empty()
                && view
                    .graph
                    .nodes
                    .iter()
                    .all(|node| node.status == NodeStatus::Done);
            (done && view.in_flight == 0 && !view.running).then_some(view)
        }
    })
    .await;
    assert!(
        done_view.graph.nodes.iter().all(|node| node.attempt > 0),
        "节点应记录了 attempt"
    );

    // 读端点未导出前拿不到回放。
    let missing = rd_err(&app, "get_replay", json!({"graph": graph})).await;
    assert_eq!(missing.code(), "not_found");

    let exported = wr(&app, "export_replay", json!({"graph": graph})).await;
    assert_eq!(exported["format"], "khala.replay.v1");
    assert_ne!(exported["graph"], graph, "回放里的图 id 应遮蔽");
    assert!(
        exported["graph"].as_str().unwrap().contains('…'),
        "遮蔽形式应保留前缀与摘要：{}",
        exported["graph"]
    );
    let nodes = exported["nodes"].as_array().unwrap();
    assert!(nodes.iter().any(|node| {
        node["id"] == "goal"
            && node["status"] == "done"
            && node["attempt"] == 1
            && node["result"].is_string()
    }));
    assert_eq!(exported["edges"].as_array().unwrap().len(), 1);
    assert_eq!(exported["attempts"].as_array().unwrap().len(), 2);
    assert!(exported["usage"]["total_tokens"].as_u64().unwrap() > 0);
    assert!(!exported["log"].as_array().unwrap().is_empty());
    assert_eq!(exported["contexts"].as_array().unwrap().len(), 1);

    let text = exported.to_string();
    assert!(!text.contains(&graph), "回放不能包含原始图 id：{text}");
    for forbidden in [
        "attempt_session",
        "khala.graph_token",
        "khala.node_mcp",
        "iris.mcp",
        "authorization",
    ] {
        assert!(
            !text.contains(forbidden),
            "回放不应包含 {forbidden}：{text}"
        );
    }

    // 读端点能取到与导出一致的回放；未导出的图返回 not_found。
    let fetched = rd(&app, "get_replay", json!({"graph": graph})).await;
    assert_eq!(fetched, exported);
    let other = wr(&app, "create_graph", json!({"goal": "未导出"})).await;
    let other_graph = other["graph"].as_str().unwrap().to_string();
    let none = rd_err(&app, "get_replay", json!({"graph": other_graph})).await;
    assert_eq!(none.code(), "not_found");

    // 删除图同时清掉回放记录。
    wr(&app, "delete_graph", json!({"graph": graph})).await;
    let gone = rd_err(&app, "get_replay", json!({"graph": graph})).await;
    assert_eq!(gone.code(), "graph_not_found");
    app.shutdown_all().await;
}

#[tokio::test]
async fn 经验检索按_scope_与_tags_过滤并按综合分排序() {
    let dir = TempDir::new("expsearch");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(base_khala(&dir.0), immediate_dispatcher(recorded))
            .await
            .expect("构造 App 失败"),
    );
    // 三条同问题、同答案、不同 scope 的经验：FTS 都命中，靠置信度与反驳数分先后。
    let weak = wr(
        &app,
        "write_experience",
        json!({
            "question": "khala 图版本冲突怎么处理",
            "answer": "带着当前 rev 重试",
            "evidence": ["docs/guide/khala.md"],
            "scope": {"os": "arch", "tool": "khala"},
            "tags": ["khala", "graph"],
            "confidence": 0.4
        }),
    )
    .await;
    let strong = wr(
        &app,
        "write_experience",
        json!({
            "question": "khala 图版本冲突怎么处理",
            "answer": "带着当前 rev 重试",
            "evidence": ["docs/guide/khala.md"],
            "scope": {"os": "debian", "tool": "khala"},
            "tags": ["khala", "graph"],
            "confidence": 0.9
        }),
    )
    .await;
    let refuted = wr(
        &app,
        "write_experience",
        json!({
            "question": "khala 图版本冲突怎么处理",
            "answer": "带着当前 rev 重试",
            "evidence": ["docs/guide/khala.md"],
            "scope": {"os": "fedora", "tool": "khala"},
            "tags": ["khala", "graph"],
            "confidence": 0.9
        }),
    )
    .await;
    let refuted_id = refuted["id"].as_str().unwrap().to_string();
    wr(
        &app,
        "verify_experience",
        json!({"id": refuted_id, "verdict": "refute", "note": "新版本不再这样"}),
    )
    .await;
    let other = wr(
        &app,
        "write_experience",
        json!({
            "question": "rust 编译太慢怎么办",
            "answer": "换缓存工具",
            "evidence": ["note"],
            "tags": ["rust"],
            "confidence": 0.9
        }),
    )
    .await;
    let ids = |value: &Value| -> Vec<String> {
        value["experiences"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_string())
            .collect()
    };
    let weak_id = weak["id"].as_str().unwrap().to_string();
    let strong_id = strong["id"].as_str().unwrap().to_string();
    let other_id = other["id"].as_str().unwrap().to_string();
    assert_ne!(weak_id, strong_id, "不同 scope 的同问题经验不合并");

    // FTS 命中：“版本冲突”按 bigram 展开，只命中三条相关经验，并按综合分排序
    // （置信度 0.9 > 被反驳一次的 0.9/(1+0.6) > 置信度 0.4）。
    let hits = rd(&app, "search_experiences", json!({"question": "版本冲突"})).await;
    let found = ids(&hits);
    assert_eq!(found.len(), 3, "只命中三条相关经验：{hits}");
    assert_eq!(found[0], strong_id, "置信度最高的排第一：{hits}");
    assert_eq!(found[1], refuted_id, "被反驳的排在中间：{hits}");
    assert_eq!(found[2], weak_id, "置信度最低的排最后：{hits}");
    assert!(!found.contains(&other_id));

    // 无关词命不中。
    let none = rd(
        &app,
        "search_experiences",
        json!({"question": "完全不相关的关键词"}),
    )
    .await;
    assert!(none["experiences"].as_array().unwrap().is_empty(), "{none}");

    // scope 逐字段过滤。
    let by_scope = rd(
        &app,
        "search_experiences",
        json!({"question": "版本冲突", "scope": {"os": "debian"}}),
    )
    .await;
    assert_eq!(ids(&by_scope), vec![strong_id.clone()], "{by_scope}");
    let by_tool = rd(
        &app,
        "search_experiences",
        json!({"question": "版本冲突", "scope": {"os": "debian", "tool": "khala"}}),
    )
    .await;
    assert_eq!(ids(&by_tool), vec![strong_id.clone()], "{by_tool}");
    let wrong_tool = rd(
        &app,
        "search_experiences",
        json!({"question": "版本冲突", "scope": {"os": "debian", "tool": "other"}}),
    )
    .await;
    assert!(wrong_tool["experiences"].as_array().unwrap().is_empty());

    // tags 必须全部包含。
    let by_tags = rd(
        &app,
        "search_experiences",
        json!({"tags": ["khala", "graph"]}),
    )
    .await;
    let found = ids(&by_tags);
    assert_eq!(found.len(), 3, "三个相关经验都有这两个标签：{by_tags}");
    assert!(!found.contains(&other_id));
    let missing_tag = rd(
        &app,
        "search_experiences",
        json!({"tags": ["khala", "rust"]}),
    )
    .await;
    assert!(
        missing_tag["experiences"].as_array().unwrap().is_empty(),
        "标签必须全部包含：{missing_tag}"
    );

    // limit 在过滤与排序之后截断。
    let top1 = rd(
        &app,
        "search_experiences",
        json!({"question": "版本冲突", "limit": 1}),
    )
    .await;
    assert_eq!(ids(&top1), vec![strong_id.clone()], "{top1}");
    let top2 = rd(
        &app,
        "search_experiences",
        json!({"question": "版本冲突", "limit": 2}),
    )
    .await;
    assert_eq!(ids(&top2), vec![strong_id, refuted_id], "{top2}");
    let top0 = rd(
        &app,
        "search_experiences",
        json!({"question": "版本冲突", "limit": 0}),
    )
    .await;
    assert!(top0["experiences"].as_array().unwrap().is_empty());
    app.shutdown_all().await;
}

#[tokio::test]
async fn 方法检索按_query_tag_op_status_过滤且不泄露来源图_id() {
    let dir = TempDir::new("methodsearch");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Arc::new(
        App::new(base_khala(&dir.0), immediate_dispatcher(recorded))
            .await
            .expect("构造 App 失败"),
    );
    let created = wr(&app, "create_graph", json!({"goal": "来源图"})).await;
    let graph = created["graph"].as_str().unwrap().to_string();
    let alpha = wr(
        &app,
        "create_method",
        json!({
            "name": "调查方法",
            "intent": "定位原因",
            "tags": ["debug", "ops"],
            "source_runs": [graph.clone()]
        }),
    )
    .await;
    let alpha_id = alpha["id"].as_str().unwrap().to_string();
    wr(
        &app,
        "add_method_node",
        json!({"method": alpha_id, "id": "step1", "does": "看日志", "op": "generate"}),
    )
    .await;
    wr(
        &app,
        "update_method_status",
        json!({"method": alpha_id, "status": "active"}),
    )
    .await;
    let beta = wr(
        &app,
        "create_method",
        json!({"name": "清理方法", "intent": "清理缓存", "tags": ["ops"]}),
    )
    .await;
    let beta_id = beta["id"].as_str().unwrap().to_string();
    wr(
        &app,
        "add_method_node",
        json!({"method": beta_id, "id": "step1", "does": "删除缓存", "op": "apply"}),
    )
    .await;
    let ids = |value: &Value| -> Vec<String> {
        value["methods"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_string())
            .collect()
    };

    // list_methods：按状态与标签过滤。
    let all = rd(&app, "list_methods", json!({})).await;
    assert_eq!(all["methods"].as_array().unwrap().len(), 2);
    let active = rd(&app, "list_methods", json!({"status": "active"})).await;
    assert_eq!(ids(&active), vec![alpha_id.clone()]);
    let draft = rd(&app, "list_methods", json!({"status": "draft"})).await;
    assert_eq!(ids(&draft), vec![beta_id.clone()]);
    let debug = rd(&app, "list_methods", json!({"tag": "debug"})).await;
    assert_eq!(ids(&debug), vec![alpha_id.clone()]);
    let ops = rd(&app, "list_methods", json!({"tag": "ops"})).await;
    assert_eq!(ops["methods"].as_array().unwrap().len(), 2);

    // search_methods：query 匹配名称/意图/标签/节点契约，op 匹配节点 op。
    let by_node_does = rd(&app, "search_methods", json!({"query": "日志"})).await;
    assert_eq!(ids(&by_node_does), vec![alpha_id.clone()], "{by_node_does}");
    let by_intent = rd(&app, "search_methods", json!({"query": "缓存"})).await;
    assert_eq!(ids(&by_intent), vec![beta_id.clone()], "{by_intent}");
    let by_name = rd(&app, "search_methods", json!({"query": "调查"})).await;
    assert_eq!(ids(&by_name), vec![alpha_id.clone()]);
    let by_op = rd(&app, "search_methods", json!({"op": "generate"})).await;
    assert_eq!(ids(&by_op), vec![alpha_id.clone()]);
    let by_op_status = rd(
        &app,
        "search_methods",
        json!({"op": "apply", "status": "draft"}),
    )
    .await;
    assert_eq!(ids(&by_op_status), vec![beta_id.clone()]);
    let combined = rd(
        &app,
        "search_methods",
        json!({"tag": "debug", "status": "active"}),
    )
    .await;
    assert_eq!(ids(&combined), vec![alpha_id.clone()]);
    let nothing = rd(
        &app,
        "search_methods",
        json!({"query": "日志", "status": "draft"}),
    )
    .await;
    assert!(
        nothing["methods"].as_array().unwrap().is_empty(),
        "{nothing}"
    );

    // 检索只给 summary，不给 source_runs；原始图 id 不出现在读端点输出里。
    let listed = rd(&app, "search_methods", json!({"query": "调查"})).await;
    let summary = &listed["methods"][0];
    assert!(
        summary.get("source_runs").is_none(),
        "summary 不含 source_runs：{summary}"
    );
    assert!(
        !listed.to_string().contains(&graph),
        "读端点输出不能出现原始图 id：{listed}"
    );
    // get_method 给遮蔽形（前 4 位 + SHA-256 前 8 位），仍不含原值。
    let got = rd(&app, "get_method", json!({"id": alpha_id})).await;
    let masked = got["source_runs"][0].as_str().unwrap();
    assert_ne!(masked, graph);
    assert!(
        !got.to_string().contains(&graph),
        "get_method 输出不能出现原始图 id：{got}"
    );
    assert!(masked.starts_with(&graph[..4]), "{masked}");
    app.shutdown_all().await;
}
