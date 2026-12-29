//! 真实宿主端到端启动冒烟：直接运行 `host::run`（真实 infer、UDS、对端 HTTPS、
//! 浏览器模块与 boxes 沙箱管理器），验证核心路由与真实 headless Chrome 实例开关。
//!
//! 运行建议：设置 `IRIS_APP__SANDBOX_IMAGE` 为本地已缓存镜像避免在线拉取。

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_boots_and_serves_real_routes_and_browser() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let data_dir = PathBuf::from(format!(
        "/tmp/iris-host-boot-{stamp}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data_dir);

    // 预挑一个空闲端口给对端 HTTPS 监听器。
    let peer_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };

    let shutdown = core::Cancel::new();
    let host_shutdown = shutdown.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let host_task = tokio::spawn({
        let data_dir = data_dir.clone();
        async move {
            iris_app::host::run(
                iris_app::host::HostOptions {
                    listen: "127.0.0.1:0".to_string(),
                    dist: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../iris-app/dist"),
                    data_dir: Some(data_dir),
                    peer_listen: Some(format!("127.0.0.1:{peer_port}")),
                    allow_mdns: false,
                    window_manager: None,
                    browser_file_picker: None,
                },
                move |ready| {
                    let _ = ready_tx.send(ready);
                },
                host_shutdown,
            )
            .await
        }
    });

    let ready = tokio::time::timeout(Duration::from_secs(90), ready_rx)
        .await
        .expect("宿主 90 秒内未就绪")
        .expect("宿主提前退出");

    let client = reqwest::Client::new();
    let base = ready.base_url.clone();

    // 1. 健康检查与聚合状态（含默认 iris 会话）。
    let health = client.get(format!("{base}/healthz")).send().await.unwrap();
    assert_eq!(health.status(), 200);

    // 1b. 页面响应必须带严格 CSP（禁 unsafe-inline 脚本，含桥接脚本 SHA-256 哈希）。
    let page_resp = client.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(page_resp.status(), 200);
    let csp = page_resp
        .headers()
        .get(axum::http::header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .expect("serve_static 必须下发 Content-Security-Policy 响应头")
        .to_string();
    assert!(csp.contains("script-src 'self' 'sha256-"), "script-src 策略异常: {csp}");
    assert!(!csp.contains("script-src 'unsafe-inline'"), "脚本不允许 unsafe-inline: {csp}");
    let state: Value = client
        .get(format!("{base}/api/state"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state["runtime"]["running"], Value::Bool(true));

    // 2. 默认主卡 iris 已在统一智能体目录中（后台异步确保就绪）。
    let mut has_iris = false;
    for _ in 0..20 {
        let agents: Value = client
            .get(format!("{base}/api/agents"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if agents["agents"]
            .as_array()
            .map(|arr| arr.iter().any(|a| a["ref"] == "local:iris"))
            .unwrap_or(false)
        {
            has_iris = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert!(has_iris, "GET /api/agents 应包含 local:iris");

    // 3. 会话 CRUD 走真实宿主接口。
    let created: Value = client
        .post(format!("{base}/api/conversations"))
        .json(&json!({"agent_ref": "local:iris", "title": "冒烟会话"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let conv_id = created["id"].as_str().expect("新建会话返回 id").to_string();
    let list: Value = client
        .get(format!("{base}/api/conversations"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        list.as_array()
            .map(|arr| arr.iter().any(|c| c["id"] == conv_id))
            .unwrap_or(false)
    );

    // 4. 浏览器管理路由已挂进宿主，且能通过作用域桥接打开真实 headless Chrome。
    let insts = client
        .get(format!("{base}/api/browser/instances"))
        .send()
        .await
        .unwrap();
    assert_eq!(insts.status(), 200);

    let opened = client
        .post(format!("{base}/api/browser/open"))
        .json(&json!({
            "conversation_id": conv_id,
            "url": "about:blank",
            "headless": true,
            "display": "embedded"
        }))
        .send()
        .await
        .unwrap();
    let opened_status = opened.status();
    let opened_body: Value = opened.json().await.unwrap_or(Value::Null);
    assert_eq!(opened_status, 200, "真实浏览器打开失败：{opened_body}");
    assert!(opened_body["instance_id"].is_string());

    // 5. 对端 HTTPS 监听器：只暴露配对/门控路由，不泄露本机 /api 与 /cards。
    let insecure = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let peer_base = format!("https://127.0.0.1:{peer_port}");
    let peer_health = insecure
        .get(format!("{peer_base}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(peer_health.status(), 200);
    let peer_api = insecure
        .get(format!("{peer_base}/api/state"))
        .send()
        .await
        .unwrap();
    assert_eq!(peer_api.status(), 404, "对端端口绝不可访问宿主 /api/state");
    let peer_cards = insecure
        .get(format!("{peer_base}/agents"))
        .send()
        .await
        .unwrap();
    assert!(
        matches!(peer_cards.status().as_u16(), 401 | 403 | 404),
        "对端无 token 访问 /agents 不应成功：{}",
        peer_cards.status()
    );

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(20), host_task).await;
    let _ = std::fs::remove_dir_all(&data_dir);
}
