//! 嵌入模式（infer 跑在宿主进程自己的 tokio 运行时里）的集成测试。
//!
//! 宿主用 `Config::into_embedded` 把内存里的 token 与 boxes MCP 交给 infer，
//! 再用 `InferServer::serve_tcp`（宿主自己绑回环端口，不碰 UDS）或
//! `InferServer::run_on` / `run_with_shutdown`（本机 UDS 与对外 HTTP 都绑）
//! 起服务。请求经真实 TCP 与 reqwest 发出；UDS 请求用 core 已有的
//! `unix_socket_client`，不新造 HTTP 客户端。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use infer::config::{Config, EmbeddedConfig, InferAgent};
use infer::{InferError, build};
use serde_json::{Value, json};
use tokio::sync::oneshot;

const TOKEN: &str = "embedded-token";
static NEXT: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let index = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or_default();
    let dir = std::path::PathBuf::from("/tmp").join(format!(
        "iris-infer-embedded-{}-{nanos}-{index}-{label}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

/// 嵌入模式的配置：库都在临时目录，模型密钥在临时文件里（不靠环境变量）。
fn embedded_config(dir: &Path) -> Config {
    let key = dir.join("api-key");
    std::fs::write(&key, "sk-test\n").expect("写模型密钥文件");
    let mut config = Config {
        db: dir.join("infer.db").display().to_string(),
        cards_db: dir.join("cards.db").display().to_string(),
        tasks_db: dir.join("tasks.db").display().to_string(),
        socket: dir.join("infer.sock").display().to_string(),
        ..Config::default()
    };
    config.provider.model = "test-model".to_string();
    config.provider.api_key_file = Some(key.display().to_string());
    // 模型地址指向一个没人监听的端口：万一真的被调用也立刻报错，不会去连公网。
    config.provider.base_url = Some("http://127.0.0.1:1/v1".to_string());
    config.agents = vec![InferAgent {
        id: "iris".to_string(),
        name: "Iris".to_string(),
        description: "嵌入测试".to_string(),
        default: true,
        ..InferAgent::default()
    }];
    config.into_embedded(EmbeddedConfig {
        token: TOKEN.to_string(),
        boxes_mcp: Some(core::McpConfig {
            name: "boxes".to_string(),
            url: Some("http://127.0.0.1:1/tenants/iris/mcp".to_string()),
            ..core::McpConfig::default()
        }),
    })
}

/// 报错文本：`InferServer` 不实现 `Debug`，不用 `expect_err`。
fn error_of(result: Result<(), InferError>) -> String {
    match result {
        Ok(()) => panic!("本该报错"),
        Err(error) => error.to_string(),
    }
}

/// 等 UDS 上的服务起来（连不通就重试一小会儿）。
///
/// 客户端用 `core::a2a::unix_socket_client`（已有）构造，不新造 HTTP 客户端；
/// 它的返回类型不从 infer 的依赖里导出，所以这里不写类型名。
#[cfg(unix)]
async fn wait_uds(socket: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(client) = core::a2a::unix_socket_client(socket)
            && let Ok(response) = client.get("http://localhost/healthz").send().await
            && response.status().is_success()
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "UDS {} 没起来",
            socket.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `serve_tcp`：只提供对外 HTTP（宿主自己绑回环端口），不绑也不删本机 UDS。
#[tokio::test]
async fn 嵌入模式用内存_token_在宿主绑的端口上提供服务() {
    let dir = temp_dir("serve-tcp");
    let config = embedded_config(&dir);
    // 内存里的 token 与 boxes 在配置上可见。
    assert_eq!(config.http.token, TOKEN);
    assert!(config.http.token_file.is_empty(), "不用 token 文件");
    assert!(config.http.boxes.socket.is_empty(), "不用 boxes 套接字");
    assert_eq!(
        config.http.boxes_mcp.as_ref().map(|m| m.name.as_str()),
        Some("boxes")
    );

    let server = build(&config).await.expect("嵌入模式构建成功");
    assert!(
        server.http_router().is_some(),
        "有内存 token 时对外入口就该开（不需要 http.listen）"
    );
    assert!(
        server.http_listen().is_none(),
        "嵌入模式没有自己绑的对外端口"
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("宿主绑回环端口");
    let base = format!("http://{}", listener.local_addr().expect("本机地址"));
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        server
            .serve_tcp(listener, async move {
                let _ = shutdown_rx.await;
            })
            .await
    });

    let http = a2a_client::default_reqwest_client(None).expect("构造 HTTP 客户端");
    // 健康检查不鉴权。
    let response = http
        .get(format!("{base}/healthz"))
        .send()
        .await
        .expect("GET /healthz");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.text().await.expect("读响应体"), "ok");

    // 无 Bearer：/cards 与卡片地址都是 401。
    let response = http
        .get(format!("{base}/cards"))
        .send()
        .await
        .expect("GET /cards");
    assert_eq!(response.status().as_u16(), 401, "无 token 的卡片请求应 401");
    let response = http
        .get(format!("{base}/.well-known/agent-card.json"))
        .send()
        .await
        .expect("GET 根卡片");
    assert_eq!(response.status().as_u16(), 401, "无 token 的卡片地址应 401");

    // 带 Bearer：/cards 200，能列出种子卡片。
    let response = http
        .get(format!("{base}/cards"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("GET /cards");
    assert_eq!(response.status().as_u16(), 200);
    let cards: Vec<Value> = response.json().await.expect("解析卡片列表");
    assert_eq!(cards.len(), 1, "应有的种子卡片: {cards:?}");
    assert_eq!(cards[0]["id"], json!("iris"));

    // agents_router 的根卡片：带 Bearer 可达。
    let response = http
        .get(format!("{base}/.well-known/agent-card.json"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("GET 根卡片");
    assert_eq!(response.status().as_u16(), 200);
    let card: Value = response.json().await.expect("解析卡片");
    assert_eq!(card["name"], json!("Iris"));

    // 内嵌的 boxes MCP：没自带 iris.mcp 的 SendMessage 被注入内存里的 boxes
    // （指到一个没人监听的端口），所以拿不到回答；自带 iris.mcp 时不注入。
    let send = |metadata: Option<Value>| {
        let mut params = json!({
            "message": {
                "messageId": "m1",
                "role": "ROLE_USER",
                "parts": [{"text": "你好"}]
            }
        });
        if let Some(metadata) = metadata {
            params["metadata"] = metadata;
        }
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "SendMessage",
            "params": params
        })
    };
    let response = http
        .post(format!("{base}/agents/iris/jsonrpc"))
        .bearer_auth(TOKEN)
        .header("a2a-version", "1.0")
        .json(&send(None))
        .send()
        .await
        .expect("POST SendMessage");
    assert_eq!(response.status().as_u16(), 200);
    let body = response.text().await.expect("读响应体");
    assert!(
        body.contains("boxes") || body.contains("连接任务 MCP 失败"),
        "应看出是被注入的 boxes 连不上: {body}"
    );

    // 自带 iris.mcp（空数组）：不注入 boxes，请求正常进到模型（模型端口是关的，
    // 所以只要求错误里不再是 boxes 连接失败）。
    let response = http
        .post(format!("{base}/agents/iris/jsonrpc"))
        .bearer_auth(TOKEN)
        .header("a2a-version", "1.0")
        .json(&send(Some(json!({"iris.mcp": []}))))
        .send()
        .await
        .expect("POST SendMessage");
    assert_eq!(response.status().as_u16(), 200);
    let body = response.text().await.expect("读响应体");
    assert!(
        !body.contains("boxes"),
        "自带 iris.mcp 时不应再注入 boxes: {body}"
    );

    // 嵌入模式不碰本机 UDS：套接字文件不该出现。
    assert!(
        !config.socket_path().exists(),
        "serve_tcp 不该绑本机 UDS: {}",
        config.socket_path().display()
    );

    // shutdown future 到时退出。
    shutdown_tx.send(()).expect("触发 shutdown");
    let result = tokio::time::timeout(Duration::from_secs(10), server_task)
        .await
        .expect("serve_tcp 应按时退出")
        .expect("任务不该 panic");
    assert!(result.is_ok(), "优雅退出应返回 Ok: {result:?}");
}

/// `serve_tcp` 在没有对外入口时（既无 token 也无 listen）报配置错。
#[tokio::test]
async fn serve_tcp_没有对外入口时报配置错() {
    let dir = temp_dir("no-http");
    let mut config = embedded_config(&dir);
    config.http.token.clear();
    config.http.boxes_mcp = None;
    let server = build(&config).await.expect("只开本机入口也能构建");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑端口");
    let error = error_of(server.serve_tcp(listener, std::future::pending()).await);
    assert!(error.contains("没开启对外 HTTP 入口"), "实际: {error}");
}

/// `run_on`：本机 UDS 与宿主绑好的对外 TCP 一起跑（khala 的 A2A 节点派发器要连
/// UDS）；shutdown 触发后返回并删掉自己绑的 UDS 文件。
#[cfg(unix)]
#[tokio::test]
async fn run_on_同时绑本机_uds_与对外_tcp_并在退出时清理套接字() {
    let dir = temp_dir("run-on");
    let config = embedded_config(&dir);
    let socket = config.socket_path();
    let server = build(&config).await.expect("嵌入模式构建成功");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("宿主绑回环端口");
    let base = format!("http://{}", listener.local_addr().expect("本机地址"));
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        server
            .run_on(listener, async move {
                let _ = shutdown_rx.await;
            })
            .await
    });

    // 本机 UDS：免鉴权的 /healthz 能通。
    wait_uds(&socket).await;
    let uds = core::a2a::unix_socket_client(&socket).expect("构造 UDS 客户端");
    let response = uds
        .get("http://localhost/healthz")
        .send()
        .await
        .expect("UDS GET /healthz");
    assert_eq!(response.status().as_u16(), 200);

    // 对外 TCP：同样可达，且要 Bearer。
    let http = a2a_client::default_reqwest_client(None).expect("构造 HTTP 客户端");
    let response = http
        .get(format!("{base}/healthz"))
        .send()
        .await
        .expect("GET /healthz");
    assert_eq!(response.text().await.expect("读响应体"), "ok");
    let response = http
        .get(format!("{base}/cards"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("GET /cards");
    assert_eq!(response.status().as_u16(), 200);

    shutdown_tx.send(()).expect("触发 shutdown");
    let result = tokio::time::timeout(Duration::from_secs(10), server_task)
        .await
        .expect("run_on 应按时退出")
        .expect("任务不该 panic");
    assert!(result.is_ok(), "优雅退出应返回 Ok: {result:?}");
    assert!(
        !socket.exists(),
        "退出时应删掉自己绑的套接字: {}",
        socket.display()
    );
}

/// `run_with_shutdown`：对外端口由自己按 `http.listen` 绑（0 让系统选端口）。
#[cfg(unix)]
#[tokio::test]
async fn run_with_shutdown_按_listen_自己绑端口并在退出时清理套接字() {
    let dir = temp_dir("run-with-shutdown");
    let mut config = embedded_config(&dir);
    config.http.listen = "127.0.0.1:0".to_string();
    let socket = config.socket_path();
    let server = build(&config).await.expect("嵌入模式构建成功");
    assert_eq!(
        server.http_listen(),
        Some("127.0.0.1:0"),
        "配了 listen 就自己绑"
    );

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        server
            .run_with_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
    });

    // UDS 起了就说明两个入口都已绑（对外端口先绑、失败会直接返回错）。
    wait_uds(&socket).await;
    shutdown_tx.send(()).expect("触发 shutdown");
    let result = tokio::time::timeout(Duration::from_secs(10), server_task)
        .await
        .expect("run_with_shutdown 应按时退出")
        .expect("任务不该 panic");
    assert!(result.is_ok(), "优雅退出应返回 Ok: {result:?}");
    assert!(
        !socket.exists(),
        "退出时应删掉自己绑的套接字: {}",
        socket.display()
    );
}

/// `run_with_shutdown` 开了对外入口（有内存 token）但 `http.listen` 为空时报配置错：
/// 没有地址就没法绑（自己绑监听器的场景用 `serve_tcp` / `run_on`）。
#[tokio::test]
async fn run_with_shutdown_开了对外入口却没_listen_时报配置错() {
    let dir = temp_dir("run-no-listen");
    let config = embedded_config(&dir);
    let server = build(&config).await.expect("嵌入模式构建成功");
    let error = error_of(server.run_with_shutdown(std::future::pending()).await);
    assert!(error.contains("没有监听地址"), "实际: {error}");
}

/// 嵌入模式下 `build_model` 能用 `provider.api_key_file` 读密钥（不靠环境变量）：
/// 卡片建得出来就说明模型工厂拿到了密钥并造出了模型客户端。
#[tokio::test]
async fn 嵌入模式下模型密钥从_api_key_file_读() {
    let dir = temp_dir("api-key-file");
    let mut config = Config {
        db: dir.join("infer.db").display().to_string(),
        cards_db: dir.join("cards.db").display().to_string(),
        ..Config::default()
    };
    let key = dir.join("provider.key");
    std::fs::write(&key, "sk-from-file\n").expect("写密钥文件");
    config.provider.model = "test-model".to_string();
    config.provider.api_key_file = Some(key.display().to_string());
    config
        .build_model("")
        .expect("能读到 api_key_file 里的密钥");

    // 密钥文件空时建模型报 MissingKey，说明它确实去读了那个文件。
    std::fs::write(&key, "  \n").expect("写空密钥文件");
    let error = config
        .build_model("")
        .expect_err("空密钥文件应报错")
        .to_string();
    assert!(error.contains("缺少密钥"), "实际: {error}");
}
