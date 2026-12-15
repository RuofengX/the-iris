//! `khala` 二进制的端到端测试。
//!
//! 用 rmcp 自己的客户端与服务端，不手写 JSON-RPC。

use std::os::unix::fs::PermissionsExt;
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
use tokio::io::{AsyncBufReadExt, BufReader};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// 每个测试独立的临时目录，结束时清掉。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "the-iris-khala-{}-{label}-{id}",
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

/// 写一份配置，把守护进程套接字与图目录指向测试目录。
fn write_config(dir: &Path, socket: &Path) -> PathBuf {
    let path = dir.join("config.toml");
    let mut config = Config::default();
    config.daemon.socket_path = socket.display().to_string();
    config.daemon.graphs_dir = dir.join("graphs").display().to_string();
    std::fs::write(&path, config.to_toml().unwrap()).unwrap();
    path
}

/// 调一次工具；工具错误应当是工具结果里的文本，不是协议错误。
async fn call_tool(
    client: &RunningService<RoleClient, ClientConfig>,
    tool: &str,
    arguments: serde_json::Value,
) -> CallToolResult {
    client
        .peer()
        .call_tool(
            CallToolRequestParams::new(tool.to_string())
                .with_arguments(arguments.as_object().unwrap().clone()),
        )
        .await
        .expect("工具调用不应抛协议错误")
}

/// 工具结果里的文本。
fn result_text(result: &CallToolResult) -> &str {
    result
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .map(|text| text.text.as_str())
        .unwrap_or_default()
}

#[tokio::test]
async fn khala_mcp_通过套接字连到_khala_serve() {
    let dir = TempDir::new("e2e");
    let socket = dir.0.join("khala.sock");
    let config = write_config(&dir.0, &socket);

    let mut serve = tokio::process::Command::new(env!("CARGO_BIN_EXE_khala"))
        .arg("--config")
        .arg(&config)
        .arg("serve")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 khala serve 失败");
    let mut lines = BufReader::new(serve.stderr.take().unwrap()).lines();
    let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("等 khala serve 启动超时")
        .expect("读 stderr 失败")
        .expect("khala serve 提前退出");
    assert!(line.contains("正在监听"), "实际: {line}");

    let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // 客户端只连 khala mcp 的 stdio，代理把消息转到套接字上的 khala serve。
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_khala"));
    command.arg("--config").arg(&config).arg("mcp");
    let transport = TokioChildProcess::new(command).expect("启动 khala mcp 失败");
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("the-iris-test", "0.1.0"),
    );
    let client = tokio::time::timeout(Duration::from_secs(5), client.serve(transport))
        .await
        .expect("握手超时")
        .expect("握手失败");

    let tools = tokio::time::timeout(Duration::from_secs(5), client.peer().list_tools(None))
        .await
        .expect("列工具超时")
        .expect("列工具失败");
    let names: Vec<&str> = tools.tools.iter().map(|tool| tool.name.as_ref()).collect();
    assert_eq!(names, ["graphs", "graph"]);

    // 经 stdio 代理到守护进程调用工具：成功返回 JSON 文本。
    let created = call_tool(
        &client,
        "graphs",
        serde_json::json!({
            "op": "create",
            "args": { "id": "g1", "goal": "完成计划", "criteria": "测试通过" }
        }),
    )
    .await;
    assert_ne!(
        created.is_error,
        Some(true),
        "实际：{}",
        result_text(&created)
    );
    let created: serde_json::Value =
        serde_json::from_str(result_text(&created)).expect("create 返回 JSON");
    assert_eq!(created["id"], "g1");
    assert_eq!(created["rev"], 2);

    let got = call_tool(
        &client,
        "graph",
        serde_json::json!({ "op": "get", "args": { "graph": "g1" } }),
    )
    .await;
    assert_ne!(got.is_error, Some(true), "实际：{}", result_text(&got));
    let graph: serde_json::Value = serde_json::from_str(result_text(&got)).expect("get 返回 JSON");
    assert_eq!(graph["id"], "g1");
    assert_eq!(graph["rev"], 2);
    assert_eq!(graph["nodes"][0]["id"], "goal");

    let listed = call_tool(
        &client,
        "graphs",
        serde_json::json!({ "op": "list", "args": {} }),
    )
    .await;
    let listed: serde_json::Value =
        serde_json::from_str(result_text(&listed)).expect("list 返回 JSON");
    assert_eq!(listed["graphs"][0]["id"], "g1");

    // 版本冲突：错误是工具结果文本里的错误码，且带当前 rev。
    let conflict = call_tool(
        &client,
        "graph",
        serde_json::json!({
            "op": "add_node",
            "args": { "graph": "g1", "rev": 0, "id": "t1", "agent": "planner" }
        }),
    )
    .await;
    assert_eq!(conflict.is_error, Some(true));
    let error: serde_json::Value =
        serde_json::from_str(result_text(&conflict)).expect("错误返回 JSON");
    assert_eq!(error["error"], "rev_conflict");
    assert_eq!(error["rev"], 2);

    // 图不存在也是工具结果错误。
    let missing = call_tool(
        &client,
        "graph",
        serde_json::json!({ "op": "get", "args": { "graph": "nope" } }),
    )
    .await;
    assert_eq!(missing.is_error, Some(true));
    let error: serde_json::Value = serde_json::from_str(result_text(&missing)).unwrap();
    assert_eq!(error["error"], "graph_not_found");

    client.cancel().await.unwrap();
    serve.kill().await.ok();
    let _ = serve.wait().await;
    drop(lines);
}

#[tokio::test]
async fn khala_mcp_在守护进程没启动时非零退出并给出提示() {
    let dir = TempDir::new("down");
    let socket = dir.0.join("not-running.sock");
    let config = write_config(&dir.0, &socket);

    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_khala"))
            .arg("--config")
            .arg(&config)
            .arg("mcp")
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .expect("khala mcp 超时")
    .expect("启动 khala mcp 失败");

    assert!(!output.status.success(), "应当非零退出");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("连不上 khala"), "实际: {stderr}");
    assert!(stderr.contains("khala serve"), "实际: {stderr}");
}

#[tokio::test]
async fn khala_serve_mcp_连不上只警告不崩() {
    let dir = TempDir::new("mcp-fail");
    let socket = dir.0.join("khala.sock");
    let mut config = Config::default();
    config.daemon.socket_path = socket.display().to_string();
    config.daemon.graphs_dir = dir.0.join("graphs").display().to_string();
    config.mcp.servers.push(iris_core::tool::McpConfig {
        name: "bad".to_string(),
        command: "/nonexistent/khala-test-mcp".to_string(),
        ..Default::default()
    });
    let config_path = dir.0.join("config.toml");
    std::fs::write(&config_path, config.to_toml().unwrap()).unwrap();

    let mut serve = tokio::process::Command::new(env!("CARGO_BIN_EXE_khala"))
        .arg("--config")
        .arg(&config_path)
        .arg("serve")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 khala serve 失败");
    let mut lines = BufReader::new(serve.stderr.take().unwrap()).lines();
    let mut saw_warning = false;
    let mut saw_listening = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(line) = lines.next_line().await.expect("读 stderr 失败") {
            if line.contains("警告") && line.contains("bad") {
                saw_warning = true;
            }
            if line.contains("正在监听") {
                saw_listening = true;
                break;
            }
        }
    })
    .await
    .expect("等 khala serve 启动超时");
    assert!(saw_warning, "应输出 MCP 连接失败的警告");
    assert!(saw_listening, "MCP 连不上不应阻止启动");
    assert!(socket.exists());

    serve.kill().await.ok();
    let _ = serve.wait().await;
}
