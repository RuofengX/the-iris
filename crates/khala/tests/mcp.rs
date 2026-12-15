//! `khala` 二进制的端到端测试：读/写两个 MCP 端点分离、秘密图 id 与工具调用。
//!
//! 用 rmcp 自己的客户端，不手写 JSON-RPC；节点推理不调用真实 infer。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use iris_core::config::Config;
use rmcp::RoleClient;
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
    Implementation,
};
use rmcp::service::RunningService;
use rmcp::transport::TokioChildProcess;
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

fn write_config(dir: &Path, socket: &Path) -> PathBuf {
    let path = dir.join("config.toml");
    let mut config = Config::default();
    config.daemon.socket_path = socket.display().to_string();
    config.daemon.graphs_dir = dir.join("graphs").display().to_string();
    let db_dir = dir.join("db");
    let sock_dir = dir.join("node-sockets");
    let text = format!(
        "{}\n[khala]\ndb_dir = {:?}\nnode_socket_dir = {:?}\n",
        config.to_toml().unwrap(),
        db_dir.display().to_string(),
        sock_dir.display().to_string()
    );
    std::fs::write(&path, text).unwrap();
    path
}

async fn start_serve(config: &Path, socket: &Path) -> Child {
    let mut serve = Command::new(env!("CARGO_BIN_EXE_khala"))
        .arg("--config")
        .arg(config)
        .arg("serve")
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

async fn connect(config: &Path, extra: &[&str]) -> RunningService<RoleClient, ClientConfig> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_khala"));
    command.arg("--config").arg(config).arg("mcp").args(extra);
    let transport = TokioChildProcess::new(command).expect("启动 khala mcp 失败");
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("the-iris-test", "0.1.0"),
    );
    tokio::time::timeout(Duration::from_secs(10), client.serve(transport))
        .await
        .expect("握手超时")
        .expect("握手失败")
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
    let config = write_config(&dir.0, &socket);
    let serve = start_serve(&config, &socket).await;
    assert!(
        Path::new(&format!("{}.write", socket.display())).exists(),
        "写端点套接字应已创建"
    );

    // 默认连接读端点：只有查询工具。
    let read = connect(&config, &[]).await;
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
    let write = connect(&config, &["--endpoint", "write"]).await;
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
async fn khala_mcp_在守护进程没启动时非零退出并给出提示() {
    let dir = TempDir::new("noserve");
    let socket = dir.0.join("nope.sock");
    let config = write_config(&dir.0, &socket);
    let output = Command::new(env!("CARGO_BIN_EXE_khala"))
        .arg("--config")
        .arg(&config)
        .arg("mcp")
        .stdin(Stdio::null())
        .output()
        .await
        .expect("运行 khala mcp 失败");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("khala serve"), "实际：{stderr}");
}
