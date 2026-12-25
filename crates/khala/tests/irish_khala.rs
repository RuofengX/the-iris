//! irish 接入 khala 的端到端测试。
//!
//! 用 irish 使用的同一套 `McpServer::connect` 经 Unix 域套接字连真实
//! `khala serve` 的 Streamable HTTP `/mcp` 端点。不调用真实模型。
//!
//! 整个文件只在 Unix 上编译：`khala serve` 子进程的读/写端点是 Unix 域套接字。
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use core::tool::{McpConfig, McpServer};
use rig_core::tool::ToolExecutionError;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!(
            "/tmp/khala-irish-{}-{label}-{id}",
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
    assert!(socket.exists(), "套接字文件应当已创建");
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    serve
}

async fn stop_serve(mut serve: Child) {
    serve.kill().await.ok();
    let _ = serve.wait().await;
}

fn error_json(error: &ToolExecutionError) -> Value {
    let text = error.model_feedback().expect("错误输出应当是一段文本");
    serde_json::from_str(text).expect("错误输出应当是 JSON")
}

fn control_socket(env: &[(String, String)]) -> PathBuf {
    env.iter()
        .find(|(key, _)| key == "IRIS_KHALA__SOCKET")
        .map(|(_, value)| PathBuf::from(value))
        .expect("环境里应有读端点套接字")
}

async fn connect(socket: &Path) -> McpServer {
    let mcp_config = McpConfig {
        name: "khala".to_string(),
        url: Some("http://localhost/mcp".to_string()),
        socket: Some(socket.to_string_lossy().into_owned()),
        ..McpConfig::default()
    };
    tokio::time::timeout(Duration::from_secs(10), McpServer::connect(mcp_config))
        .await
        .expect("连接 khala 超时")
        .expect("连接 khala 失败")
}

#[tokio::test]
async fn irish_的_mcp_客户端连到真实_khala_并调用读与写端点() {
    let dir = TempDir::new("e2e");
    let socket = dir.0.join("khala.sock");
    let env = khala_env(&dir.0, &socket);
    let serve = start_serve(&env, &socket).await;

    // 读端点：irish 默认加载这个端点，只有查询工具。
    let read_socket = control_socket(&env);
    let write_socket = khala::daemon::write_socket_path(&read_socket);
    let read = connect(&read_socket).await;
    let read_tools = tokio::time::timeout(Duration::from_secs(10), read.tools(false))
        .await
        .expect("取读工具列表超时")
        .expect("取读工具列表失败");
    let read_names: Vec<&str> = read_tools.iter().map(|tool| tool.name().as_str()).collect();
    assert!(read_names.contains(&"list_graphs"));
    assert!(read_names.contains(&"get_graph"));
    assert!(!read_names.contains(&"create_graph"));
    assert!(!read_names.contains(&"add_node"));

    // 写端点：显式连接，只有写工具。
    let write = connect(&write_socket).await;
    let write_tools = tokio::time::timeout(Duration::from_secs(10), write.tools(false))
        .await
        .expect("取写工具列表超时")
        .expect("取写工具列表失败");
    let write_names: Vec<&str> = write_tools
        .iter()
        .map(|tool| tool.name().as_str())
        .collect();
    assert!(write_names.contains(&"create_graph"));
    assert!(write_names.contains(&"add_node"));
    assert!(!write_names.contains(&"list_graphs"));

    let create = write_tools
        .iter()
        .find(|tool| tool.name().as_str() == "create_graph")
        .expect("应有 create_graph 工具");
    let created = tokio::time::timeout(
        Duration::from_secs(10),
        create.run(json!({"goal": "编写 khala 用户指南", "criteria": "文档与代码一致"})),
    )
    .await
    .expect("调用 create_graph 超时")
    .expect("create_graph 失败");
    let created: Value = serde_json::from_str(created.as_text().expect("create 返回文本"))
        .expect("create 返回 JSON");
    let graph = created["graph"]
        .as_str()
        .expect("应有 graph id")
        .to_string();
    assert_eq!(graph.len(), 32, "秘密图 id 长度：{graph}");
    assert_eq!(created["rev"], 2);

    let get_graph = read_tools
        .iter()
        .find(|tool| tool.name().as_str() == "get_graph")
        .expect("应有 get_graph 工具");
    let got = tokio::time::timeout(
        Duration::from_secs(10),
        get_graph.run(json!({"graph": graph})),
    )
    .await
    .expect("调用 get_graph 超时")
    .expect("get_graph 失败");
    let got: Value =
        serde_json::from_str(got.as_text().expect("get 返回文本")).expect("get 返回 JSON");
    assert_eq!(got["id"], graph);
    assert_eq!(got["rev"], 2);
    assert_eq!(got["nodes"][0]["id"], "goal");
    assert_eq!(got["nodes"][0]["agent"], "planner");
    assert_eq!(got["agents"][0]["id"], "planner");

    let add_node = write_tools
        .iter()
        .find(|tool| tool.name().as_str() == "add_node")
        .expect("应有 add_node 工具");
    // 错误是工具结果里的错误码与文本，不是协议错误。
    let conflict = tokio::time::timeout(
        Duration::from_secs(10),
        add_node.run(json!({"graph": graph, "rev": 0, "id": "task", "agent": "planner"})),
    )
    .await
    .expect("调用 add_node 超时");
    let error = error_json(&conflict.expect_err("旧 rev 应当返回工具错误"));
    assert_eq!(error["error"], "rev_conflict");
    assert_eq!(error["rev"], 2);

    let missing = tokio::time::timeout(
        Duration::from_secs(10),
        get_graph.run(json!({"graph": "missing"})),
    )
    .await
    .expect("调用 get_graph 超时");
    let error = error_json(&missing.expect_err("不存在的图应当返回工具错误"));
    assert_eq!(error["error"], "graph_not_found");

    // 清理：释放工具与连接（关闭 HTTP 会话），再停掉 serve。
    drop(write_tools);
    drop(read_tools);
    let shutdown = tokio::time::timeout(Duration::from_secs(5), write.shutdown()).await;
    assert!(shutdown.is_ok(), "关闭写 MCP 连接超时");
    let shutdown = tokio::time::timeout(Duration::from_secs(5), read.shutdown()).await;
    assert!(shutdown.is_ok(), "关闭读 MCP 连接超时");
    stop_serve(serve).await;
}
