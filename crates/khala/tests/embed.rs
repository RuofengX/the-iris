//! 嵌入模式（[`khala::daemon::serve_embedded`]）的端到端测试：真实回环 TCP。
//!
//! 断言：不绑 UDS 读/写套接字；读/写端点不带 Bearer 得 401；带正确 Bearer 能走
//! MCP（握手、列工具、写端点建图、读端点看到图）；`shutdown` 触发后入口返回。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use khala::config::{A2aConfig, KhalaConfig};
use khala::daemon::{EmbedError, EmbeddedServe, serve_embedded};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        // 节点 MCP 走文件系统 Unix 套接字，路径受 SUN_LEN 限制；目录放短路径 /tmp 下。
        let dir = PathBuf::from(format!(
            "/tmp/khala-embed-{}-{label}-{id}",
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

/// 嵌入模式的配置：不靠环境变量，所有路径在临时目录下。
fn embedded_config(dir: &Path) -> KhalaConfig {
    let a2a = A2aConfig {
        socket: dir.join("infer.sock").display().to_string(),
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

async fn bind_loopback() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定回环端口失败");
    let addr = listener.local_addr().expect("取监听地址失败");
    (listener, addr)
}

/// 手写一次原始 HTTP POST，返回响应状态码（只用于未鉴权的 401 断言）。
async fn raw_post_status(addr: SocketAddr, body: &str) -> u16 {
    let mut stream = TcpStream::connect(addr).await.expect("连回环端口失败");
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("发 HTTP 请求失败");
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut response))
        .await
        .expect("读 HTTP 响应超时")
        .expect("读 HTTP 响应失败");
    let text = String::from_utf8_lossy(&response);
    let status_line = text.lines().next().unwrap_or_default();
    status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("响应行解析失败：{status_line:?}"))
}

async fn connect(url: String, authorization: Option<&str>) -> Result<core::McpServer, String> {
    core::McpServer::connect(core::McpConfig {
        name: "khala-embed".to_string(),
        url: Some(url),
        authorization: authorization.map(str::to_string),
        timeout_secs: Some(10),
        ..core::McpConfig::default()
    })
    .await
    .map_err(|error| error.to_string())
}

async fn tool_names(server: &core::McpServer) -> Vec<String> {
    server
        .tools(false)
        .await
        .expect("列工具失败")
        .iter()
        .map(|tool| tool.name().as_str().to_string())
        .collect()
}

#[tokio::test]
async fn 嵌入模式只开_tcp_且读写端点都要求_bearer() {
    let dir = TempDir::new("serve");
    let config = embedded_config(&dir.0);
    let (read_listener, read_addr) = bind_loopback().await;
    let (write_listener, write_addr) = bind_loopback().await;
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let serve = tokio::spawn(serve_embedded(
        config,
        EmbeddedServe {
            read: read_listener,
            write: write_listener,
            read_token: "read-secret".to_string(),
            write_token: "write-secret".to_string(),
        },
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    let read_url = format!("http://{read_addr}/mcp");
    let write_url = format!("http://{write_addr}/mcp");
    let initialize = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"embed-test","version":"0.1.0"}}}"#;

    // 不带 Bearer：读写端点都直接 401，不进入 MCP 会话。
    assert_eq!(
        raw_post_status(read_addr, initialize).await,
        401,
        "读端点缺凭据应 401"
    );
    assert_eq!(
        raw_post_status(write_addr, initialize).await,
        401,
        "写端点缺凭据应 401"
    );

    // 嵌入模式不绑 UDS 读/写套接字（节点作用域端点另说，此时还没有图）。
    assert!(
        !dir.0.join("khala.sock").exists(),
        "嵌入模式不应创建读端点 UDS"
    );
    assert!(
        !dir.0.join("khala.sock.write").exists(),
        "嵌入模式不应创建写端点 UDS"
    );

    // 读凭据打开读端点：有 list_graphs、没有写工具。
    let read = connect(read_url.clone(), Some("Bearer read-secret"))
        .await
        .expect("带读凭据应完成握手");
    let names = tool_names(&read).await;
    assert!(
        names.iter().any(|name| name == "list_graphs"),
        "实际: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "create_graph"),
        "读端点不应有写工具: {names:?}"
    );

    // 读凭据打不开写端点。
    assert!(
        connect(write_url.clone(), Some("Bearer read-secret"))
            .await
            .is_err(),
        "读凭据不应打开写端点"
    );

    // 写凭据打开写端点：能建图；读端点能看到刚建的图。
    let write = connect(write_url.clone(), Some("Bearer write-secret"))
        .await
        .expect("带写凭据应完成握手");
    let names = tool_names(&write).await;
    assert!(
        names.iter().any(|name| name == "create_graph"),
        "实际: {names:?}"
    );
    let created = write
        .call_tool(
            "create_graph",
            serde_json::json!({"goal": "嵌入模式建的图"}),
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
    let text = listed
        .content
        .first()
        .and_then(|block| block.as_text())
        .map(|text| text.text.as_str())
        .unwrap_or_default();
    let value: serde_json::Value =
        serde_json::from_str(text).unwrap_or_else(|error| panic!("结果不是 JSON：{error}：{text}"));
    assert_eq!(
        value["graphs"].as_array().map(Vec::len),
        Some(1),
        "读端点应能看到刚通过写端点建出的图：{value}"
    );

    read.shutdown().await;
    write.shutdown().await;

    // 触发 shutdown：入口返回 Ok(())，且真的返回了。
    shutdown_tx.send(()).expect("发送退出信号失败");
    let outcome = tokio::time::timeout(Duration::from_secs(10), serve)
        .await
        .expect("shutdown 触发后 serve_embedded 应返回")
        .expect("服务任务不应 panic");
    assert!(
        matches!(outcome, Ok(())),
        "shutdown 后应返回 Ok：{outcome:?}"
    );
}

#[tokio::test]
async fn 嵌入模式的非法_token_在打开存储前就报错() {
    let dir = TempDir::new("token");
    let config = embedded_config(&dir.0);
    let (read_listener, _) = bind_loopback().await;
    let (write_listener, _) = bind_loopback().await;
    let error = serve_embedded(
        config,
        EmbeddedServe {
            read: read_listener,
            write: write_listener,
            read_token: "has space".to_string(),
            write_token: "write-secret".to_string(),
        },
        std::future::pending(),
    )
    .await
    .expect_err("含空白的读凭据应被拒绝");
    assert!(matches!(error, EmbedError::Token(_)), "实际: {error:?}");
    assert!(
        !dir.0.join("db").join("graphs.db").exists(),
        "凭据不合法时不应打开存储"
    );

    let (read_listener, _) = bind_loopback().await;
    let (write_listener, _) = bind_loopback().await;
    let error = serve_embedded(
        embedded_config(&dir.0),
        EmbeddedServe {
            read: read_listener,
            write: write_listener,
            read_token: "read-secret".to_string(),
            write_token: String::new(),
        },
        std::future::pending(),
    )
    .await
    .expect_err("空写凭据应被拒绝");
    assert!(matches!(error, EmbedError::Token(_)), "实际: {error:?}");
}
