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
use khala::config::KhalaConfig;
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

fn write_config(dir: &Path, socket: &Path) -> PathBuf {
    let path = dir.join("config.toml");
    let mut config = Config::default();
    config.daemon.socket_path = socket.display().to_string();
    config.daemon.graphs_dir = dir.join("graphs").display().to_string();
    let text = format!(
        "{}\n[khala]\ndb_dir = {:?}\nnode_socket_dir = {:?}\n",
        config.to_toml().unwrap(),
        dir.join("db").display().to_string(),
        dir.join("node-sockets").display().to_string()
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

async fn connect(config: &Path, args: &[&str]) -> McpServer {
    let mcp_config = McpConfig {
        name: "khala".to_string(),
        command: env!("CARGO_BIN_EXE_khala").to_string(),
        args: {
            let mut all = vec!["--config".to_string(), config.display().to_string()];
            all.extend(args.iter().map(|arg| arg.to_string()));
            all
        },
        ..McpConfig::default()
    };
    tokio::time::timeout(Duration::from_secs(10), McpServer::connect(mcp_config))
        .await
        .expect("连接 khala mcp 超时")
        .expect("连接 khala mcp 失败")
}

#[tokio::test]
async fn irish_的_mcp_客户端连到真实_khala_并调用读与写端点() {
    let dir = TempDir::new("e2e");
    let socket = dir.0.join("khala.sock");
    let config_path = write_config(&dir.0, &socket);
    let serve = start_serve(&config_path, &socket).await;

    // 读端点：irish 默认加载这个端点，只有查询工具。
    let read = connect(&config_path, &["mcp"]).await;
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
    let write = connect(&config_path, &["mcp", "--endpoint", "write"]).await;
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

    // 清理：释放工具与连接（关掉 khala mcp 子进程），再停掉 serve。
    drop(write_tools);
    drop(read_tools);
    let shutdown = tokio::time::timeout(Duration::from_secs(5), write.shutdown()).await;
    assert!(shutdown.is_ok(), "关闭写 MCP 连接超时");
    let shutdown = tokio::time::timeout(Duration::from_secs(5), read.shutdown()).await;
    assert!(shutdown.is_ok(), "关闭读 MCP 连接超时");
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
    assert_eq!(config.agent.retries, 3);
    assert_eq!(config.daemon.socket_path, "~/.agents/khala.sock");
    assert_eq!(config.daemon.graphs_dir, "~/.agents/graphs");
    assert_eq!(config.daemon.max_graphs, 16);
    assert_eq!(config.daemon.max_parallel_nodes, 4);
    assert_eq!(config.daemon.model_concurrency, 8);

    let khala = KhalaConfig::load(&path).expect("示例配置里的 [khala] 段应当能加载");
    assert_eq!(khala.db_dir, "~/.agents/khala");
    assert_eq!(khala.node_socket_dir, "");
    assert_eq!(khala.a2a.card_url, "http://127.0.0.1:8080");
    assert_eq!(khala.a2a.bearer_token_env, "IRIS_KHALA_A2A_TOKEN");
    assert!(khala.a2a.bearer_token_file.is_empty());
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

[[mcp.servers]]
name = "khala-write"
command = "khala"
args = ["mcp", "--endpoint", "write"]
prefix_tools = false
"#,
    )
    .unwrap();

    let config = Config::load(&path).expect("irish 配置片段应当能加载");
    assert_eq!(config.mcp.servers.len(), 2);
    let read = &config.mcp.servers[0];
    assert_eq!(read.name, "khala");
    assert_eq!(read.command, "khala");
    assert_eq!(read.args, vec!["mcp"]);
    assert!(!read.prefix_tools);
    assert!(!read.is_http());
    let write = &config.mcp.servers[1];
    assert_eq!(write.args, vec!["mcp", "--endpoint", "write"]);
}
