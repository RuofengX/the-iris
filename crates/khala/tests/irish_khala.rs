//! irish 接入 khala 的端到端测试。
//!
//! 用 irish 使用的同一套 `McpServer::connect` 连真实子进程 `khala mcp`，
//! 再经 stdio 代理到真实 `khala serve`。不调用真实模型。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use iris_core::config::Config;
use iris_core::tool::{McpConfig, McpServer};
use rig_core::tool::ToolExecutionError;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// 每个测试独立的临时目录，结束时清掉。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "the-iris-irish-khala-{}-{label}-{id}",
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

/// 写一份配置，把套接字与图目录指向测试目录。
fn write_config(dir: &Path, socket: &Path) -> PathBuf {
    let path = dir.join("config.toml");
    let mut config = Config::default();
    config.daemon.socket_path = socket.display().to_string();
    config.daemon.graphs_dir = dir.join("graphs").display().to_string();
    std::fs::write(&path, config.to_toml().unwrap()).unwrap();
    path
}

/// 启动 `khala --config ... serve`，等到监听日志出现。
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
    assert!(socket.exists(), "套接字文件应当已创建");
    // 继续排空 stderr，避免子进程写已关闭的管道。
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

#[tokio::test]
async fn irish_的_mcp_客户端连到真实_khala_并调用图工具() {
    let dir = TempDir::new("e2e");
    let socket = dir.0.join("khala.sock");
    let config_path = write_config(&dir.0, &socket);
    let serve = start_serve(&config_path, &socket).await;

    // 与 irish 的 [[mcp.servers]] 条目等价：起 khala mcp 子进程，走 stdio。
    let mcp_config = McpConfig {
        name: "khala".to_string(),
        command: env!("CARGO_BIN_EXE_khala").to_string(),
        args: vec![
            "--config".to_string(),
            config_path.display().to_string(),
            "mcp".to_string(),
        ],
        ..McpConfig::default()
    };
    let server = tokio::time::timeout(Duration::from_secs(10), McpServer::connect(mcp_config))
        .await
        .expect("连接 khala mcp 超时")
        .expect("连接 khala mcp 失败");
    let tools = tokio::time::timeout(Duration::from_secs(10), server.tools(false))
        .await
        .expect("取工具列表超时")
        .expect("取工具列表失败");
    let names: Vec<&str> = tools.iter().map(|tool| tool.name().as_str()).collect();
    assert_eq!(names, ["graphs", "graph"]);

    let graphs = tools
        .iter()
        .find(|tool| tool.name().as_str() == "graphs")
        .expect("应有 graphs 工具");
    let graph = tools
        .iter()
        .find(|tool| tool.name().as_str() == "graph")
        .expect("应有 graph 工具");

    let created = tokio::time::timeout(
        Duration::from_secs(10),
        graphs.run(json!({
            "op": "create",
            "args": { "id": "guide", "goal": "编写 khala 用户指南", "criteria": "文档与代码一致" }
        })),
    )
    .await
    .expect("调用 graphs create 超时")
    .expect("graphs create 失败");
    let created: Value = serde_json::from_str(created.as_text().expect("create 返回文本"))
        .expect("create 返回 JSON");
    assert_eq!(created["id"], "guide");
    assert_eq!(created["rev"], 2);

    let got = tokio::time::timeout(
        Duration::from_secs(10),
        graph.run(json!({ "op": "get", "args": { "graph": "guide" } })),
    )
    .await
    .expect("调用 graph get 超时")
    .expect("graph get 失败");
    let got: Value =
        serde_json::from_str(got.as_text().expect("get 返回文本")).expect("get 返回 JSON");
    assert_eq!(got["id"], "guide");
    assert_eq!(got["rev"], 2);
    assert_eq!(got["nodes"][0]["id"], "goal");
    assert_eq!(got["nodes"][0]["agent"], "planner");
    assert_eq!(got["agents"][0]["id"], "planner");

    let listed = tokio::time::timeout(
        Duration::from_secs(10),
        graphs.run(json!({ "op": "list", "args": {} })),
    )
    .await
    .expect("调用 graphs list 超时")
    .expect("graphs list 失败");
    let listed: Value =
        serde_json::from_str(listed.as_text().expect("list 返回文本")).expect("list 返回 JSON");
    assert_eq!(listed["graphs"][0]["id"], "guide");
    assert_eq!(listed["graphs"][0]["rev"], 2);

    // 错误是工具结果里的错误码与文本，不是协议错误。
    let conflict = tokio::time::timeout(
        Duration::from_secs(10),
        graph.run(json!({
            "op": "add_node",
            "args": { "graph": "guide", "rev": 0, "id": "task", "agent": "planner" }
        })),
    )
    .await
    .expect("调用 add_node 超时");
    let error = error_json(&conflict.expect_err("旧 rev 应当返回工具错误"));
    assert_eq!(error["error"], "rev_conflict");
    assert_eq!(error["rev"], 2);

    let missing = tokio::time::timeout(
        Duration::from_secs(10),
        graph.run(json!({ "op": "get", "args": { "graph": "missing" } })),
    )
    .await
    .expect("调用 graph get 超时");
    let error = error_json(&missing.expect_err("不存在的图应当返回工具错误"));
    assert_eq!(error["error"], "graph_not_found");

    // 清理：释放工具与连接（关掉 khala mcp 子进程），再停掉 serve。
    drop(tools);
    let shutdown = tokio::time::timeout(Duration::from_secs(5), server.shutdown()).await;
    assert!(shutdown.is_ok(), "关闭 MCP 连接超时");
    stop_serve(serve).await;
}

#[test]
fn 示例配置可由_config_load_解析() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples/khala.toml");
    let config = Config::load(&path).expect("示例配置应当能加载");

    assert_eq!(config.provider.model, "deepseek-chat");
    assert_eq!(config.provider.api_key_env, "DEEPSEEK_API_KEY");
    assert_eq!(
        config.provider.base_url.as_deref(),
        Some("https://api.deepseek.com/v1")
    );
    assert_eq!(config.providers["fast"].model, "deepseek-chat");
    assert_eq!(config.providers["fast"].api_key_env, "DEEPSEEK_API_KEY");
    assert_eq!(config.agent.retries, 3);
    assert_eq!(config.daemon.socket_path, "~/.agents/khala.sock");
    assert_eq!(config.daemon.graphs_dir, "~/.agents/graphs");
    assert_eq!(config.daemon.max_graphs, 16);
    assert_eq!(config.daemon.max_parallel_nodes, 4);
    assert_eq!(config.daemon.model_concurrency, 8);

    assert_eq!(config.mcp.servers.len(), 1);
    let server = &config.mcp.servers[0];
    assert_eq!(server.name, "fs");
    assert_eq!(server.command, "npx");
    assert_eq!(server.args.len(), 3);
    assert!(server.prefix_tools);
    assert!(!server.is_http());
}

#[test]
fn irish_配置里的_khala_条目能加载为_mcp_服务器() {
    let dir = TempDir::new("irish-config");
    let path = dir.0.join("config.toml");
    std::fs::write(
        &path,
        r#"
[[mcp.servers]]
name = "khala"
command = "khala"
args = ["mcp"]
prefix_tools = false
"#,
    )
    .unwrap();

    let config = Config::load(&path).expect("irish 配置片段应当能加载");
    assert_eq!(config.mcp.servers.len(), 1);
    let server = &config.mcp.servers[0];
    assert_eq!(server.name, "khala");
    assert_eq!(server.command, "khala");
    assert_eq!(server.args, vec!["mcp"]);
    assert!(!server.prefix_tools);
    assert!(!server.is_http());
}
