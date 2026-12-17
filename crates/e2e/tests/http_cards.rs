//! 场景三：对外 HTTP 入口（真实 TCP）+ 卡片增删改查 + Bearer 鉴权与主体隔离。
//!
//! 同一个卡片注册表开两个 `external_router` 入口（两个不同的 `ExternalAuth`
//! token）；卡片 CRUD、A2A JSON-RPC 与 401 都经真实 TCP 与 reqwest 发出。
//! 主体隔离体现在两个 token 各自会话键分开、且第二个主体的模型请求不带第一个
//! 主体的会话历史。
//!
//! 本机 UDS 入口按 `SO_PEERCRED` uid 分主体的那段在这里验不了：主体中间件是
//! `infer::server` 内部实现，`InferServer` 也只能由 `build(config)` 构造（模型
//! 工厂固定读环境变量里的真实 provider，注不了 mock）；要补这个场景最小需要把
//! 该中间件（或接受 `ModelFactory` 的构造器）暴露出来。

use std::sync::Arc;

use e2e::{TempDir, agent, mock_model, open_registry, serve_tcp, turn, wait_saved};
use infer::executor::session_key;
use infer::{ExternalAuth, external_router};
use rig_core::test_utils::MockStreamEvent;
use serde_json::{Value, json};

#[tokio::test]
async fn 对外_http_入口的卡片增删改查鉴权与主体隔离() {
    let dir = TempDir::new("http");
    let (model, mock) = mock_model([
        turn([MockStreamEvent::text("答甲")]),
        turn([MockStreamEvent::text("答乙")]),
    ]);
    let opened = open_registry(dir.path(), model, vec![agent("alpha")], vec![]).await;
    let auth_a = Arc::new(ExternalAuth::new("token-a", None));
    let auth_b = Arc::new(ExternalAuth::new("token-b", None));
    let (base_a, _server_a) = serve_tcp(external_router(
        Arc::clone(&opened.registry),
        Arc::clone(&auth_a),
    ))
    .await;
    let (base_b, _server_b) = serve_tcp(external_router(
        Arc::clone(&opened.registry),
        Arc::clone(&auth_b),
    ))
    .await;
    let http = reqwest::Client::new();

    // 健康检查不鉴权；卡片与 A2A 路由没有或带错 token 都是 401。
    let response = http
        .get(format!("{base_a}/healthz"))
        .send()
        .await
        .expect("GET /healthz 失败");
    assert_eq!(response.status().as_u16(), 200, "健康检查不应鉴权");
    let response = http
        .get(format!("{base_a}/cards"))
        .send()
        .await
        .expect("GET /cards 失败");
    assert_eq!(response.status().as_u16(), 401, "无 token 的卡片请求应 401");
    let response = http
        .get(format!("{base_a}/cards"))
        .bearer_auth("wrong-token")
        .send()
        .await
        .expect("GET /cards 失败");
    assert_eq!(response.status().as_u16(), 401, "错 token 应 401");

    // POST /cards 建卡（201），重复 id 冲突（409）。
    let card = json!({
        "id": "created",
        "name": "新建智能体",
        "description": "经对外 HTTP 新建",
    });
    let response = http
        .post(format!("{base_a}/cards"))
        .bearer_auth("token-a")
        .json(&card)
        .send()
        .await
        .expect("POST /cards 失败");
    assert_eq!(response.status().as_u16(), 201);
    let created: Value = response.json().await.expect("解析建档响应失败");
    assert_eq!(created["id"], "created");
    let response = http
        .post(format!("{base_a}/cards"))
        .bearer_auth("token-a")
        .json(&card)
        .send()
        .await
        .expect("POST /cards 失败");
    assert_eq!(response.status().as_u16(), 409, "重复 id 应 409");

    // 列表、读取、更新、删除。
    let list: Value = http
        .get(format!("{base_a}/cards"))
        .bearer_auth("token-a")
        .send()
        .await
        .expect("GET /cards 失败")
        .json()
        .await
        .expect("解析卡片列表失败");
    let ids: Vec<&str> = list
        .as_array()
        .expect("卡片列表应是数组")
        .iter()
        .filter_map(|card| card["id"].as_str())
        .collect();
    assert!(
        ids.contains(&"alpha") && ids.contains(&"created"),
        "列表应包含种子卡与新建卡：{ids:?}"
    );
    let one: Value = http
        .get(format!("{base_a}/cards/created"))
        .bearer_auth("token-a")
        .send()
        .await
        .expect("GET /cards/created 失败")
        .json()
        .await
        .expect("解析卡片失败");
    assert_eq!(one["name"], "新建智能体");
    let response = http
        .put(format!("{base_a}/cards/created"))
        .bearer_auth("token-a")
        .json(&json!({
            "id": "created",
            "name": "改过的名字",
            "description": "改过",
        }))
        .send()
        .await
        .expect("PUT /cards/created 失败");
    assert_eq!(response.status().as_u16(), 200);
    let one: Value = http
        .get(format!("{base_a}/cards/created"))
        .bearer_auth("token-a")
        .send()
        .await
        .expect("GET /cards/created 失败")
        .json()
        .await
        .expect("解析卡片失败");
    assert_eq!(one["name"], "改过的名字");
    let response = http
        .delete(format!("{base_a}/cards/created"))
        .bearer_auth("token-a")
        .send()
        .await
        .expect("DELETE /cards/created 失败");
    assert_eq!(response.status().as_u16(), 204);
    let response = http
        .delete(format!("{base_a}/cards/created"))
        .bearer_auth("token-a")
        .send()
        .await
        .expect("DELETE /cards/created 失败");
    assert_eq!(response.status().as_u16(), 404, "再删已不存在的卡片应 404");
    let response = http
        .get(format!("{base_a}/cards/unknown"))
        .bearer_auth("token-a")
        .send()
        .await
        .expect("GET /cards/unknown 失败");
    assert_eq!(response.status().as_u16(), 404, "读不存在的卡片应 404");

    // 新建一张卡后立即能跑 A2A；无 token 401，带 token 成功。
    let worker = json!({
        "id": "worker",
        "name": "工作智能体",
        "description": "A2A 调用",
    });
    let response = http
        .post(format!("{base_a}/cards"))
        .bearer_auth("token-a")
        .json(&worker)
        .send()
        .await
        .expect("POST /cards 失败");
    assert_eq!(response.status().as_u16(), 201);

    let (status, body) = send_jsonrpc(&http, &base_a, None, "worker", "ctx-shared", "甲问").await;
    assert_eq!(status, 401, "无 token 的 A2A 请求应 401：{body}");

    let (status, body) = send_jsonrpc(
        &http,
        &base_a,
        Some("token-a"),
        "worker",
        "ctx-shared",
        "甲问",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("答甲"), "答案应来自 mock 模型第一轮：{body}");
    assert!(
        body.contains("TASK_STATE_COMPLETED"),
        "任务应 Completed：{body}"
    );

    // 主体隔离：两个 token 的会话键不同，第二个主体看不到也续不上第一个主体的会话。
    let key_a = session_key(auth_a.principal(), "worker", "ctx-shared");
    let key_b = session_key(auth_b.principal(), "worker", "ctx-shared");
    assert_ne!(key_a, key_b, "不同 token 应分属不同主体");
    wait_saved(&opened.shared, &key_a, 3).await;
    assert!(
        opened
            .shared
            .store
            .load(&key_b)
            .await
            .expect("读回上下文失败")
            .is_empty(),
        "token B 不该看到 token A 的会话"
    );

    let (status, body) = send_jsonrpc(
        &http,
        &base_b,
        Some("token-b"),
        "worker",
        "ctx-shared",
        "乙问",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("答乙"), "答案应来自 mock 模型第二轮：{body}");
    wait_saved(&opened.shared, &key_b, 3).await;
    assert_eq!(
        opened
            .shared
            .store
            .load(&key_a)
            .await
            .expect("读回上下文失败")
            .len(),
        3,
        "token A 的会话不该被 token B 续上"
    );

    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "两次 A2A 调用各用一轮模型");
    let second = serde_json::to_string(&requests[1].chat_history).expect("序列化模型请求失败");
    assert!(
        !second.contains("甲问"),
        "第二个主体的模型请求不该带第一个主体的会话历史：{second}"
    );
}

/// 发一条 JSON-RPC `SendMessage`（非流式）到指定入口的某张卡片。
async fn send_jsonrpc(
    http: &reqwest::Client,
    base: &str,
    token: Option<&str>,
    agent_id: &str,
    context_id: &str,
    text: &str,
) -> (u16, String) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "SendMessage",
        "params": {
            "message": {
                "messageId": format!("m-{text}"),
                "role": "ROLE_USER",
                "parts": [{"text": text}],
                "contextId": context_id,
            }
        }
    });
    let mut request = http
        .post(format!("{base}/agents/{agent_id}/jsonrpc"))
        // 官方 JSON-RPC 绑定要求协议版本头。
        .header("a2a-version", "1.0")
        .json(&body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.expect("发 JSON-RPC 请求失败");
    let status = response.status().as_u16();
    let text = response.text().await.expect("读响应体失败");
    (status, text)
}
