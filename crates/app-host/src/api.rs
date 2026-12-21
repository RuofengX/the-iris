//! 前端 `/api/*`：状态、模型配置、对话 SSE、审批、工具开关、策略、归档与清空。
//!
//! 另外挂 `/api/mcp`（宿主聚合 MCP 端点，给 infer 用）：一个 `/mcp` 路由，
//! Bearer 凭据是 `state.host_token`，只在进程内回环上可达。

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put, any};
use futures::stream::Stream;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::state::{HostState, TurnEvent};
use crate::tools::{enabled_tools, groups};

/// 路由类型别名。
type Shared = Arc<HostState>;

/// 构造 `/api/*` 路由。
pub fn router(state: Shared) -> Router {
    Router::new()
        .route("/api/state", get(get_state))
        .route("/api/provider", put(put_provider))
        .route("/api/chat", post(post_chat))
        .route("/api/chat/cancel", post(post_cancel))
        .route("/api/approval/{id}", post(post_approval))
        .route("/api/session/reset", post(post_reset))
        .route("/api/tools", put(put_tools))
        .route("/api/policy/active", put(put_policy_active))
        .route("/api/policy/sets/{name}", put(put_policy_set))
        .route("/api/prefs", put(put_prefs))
        .route("/api/archive", post(post_archive))
        .route("/api/mcp", any(handle_mcp))
        .with_state(state)
}

/// `GET /api/state`
async fn get_state(State(state): State<Shared>) -> axum::Json<Value> {
    let config = state.config_snapshot();
    let session = state.session_snapshot();
    let provider = fetch_infer_provider(&state).await;
    let (running, error) = state.runtime();
    let model = provider
        .as_ref()
        .and_then(|value| value.get("model").and_then(Value::as_str))
        .map(str::to_string);
    let base_url = provider
        .as_ref()
        .and_then(|value| value.get("base_url").and_then(Value::as_str))
        .map(str::to_string);
    let has_key = provider
        .as_ref()
        .and_then(|value| value.get("has_key").and_then(Value::as_bool))
        .unwrap_or(false);
    let configured = model.as_deref().is_some_and(|text| !text.trim().is_empty()) && has_key;
    let groups: BTreeMap<String, Vec<String>> = groups();
    axum::Json(json!({
        "configured": configured,
        "model": model,
        "base_url": base_url,
        "has_key": has_key,
        "policy": {
            "active": config.policy.active,
            "sets": config.policy.sets,
        },
        "tools": enabled_tools(&config.tools),
        "groups": groups,
        "prefs": {"show_reasoning": config.show_reasoning},
        "runtime": {"running": running, "error": error},
        "session": {
            "contextId": session.context_id,
            "messages": session.messages,
        },
    }))
}

/// 读 infer 的 `/provider`；infer 没起来时返回 `None`。
async fn fetch_infer_provider(state: &Shared) -> Option<Value> {
    let url = format!("{}/infer/provider", state.base_url);
    let response = reqwest::Client::new()
        .get(url)
        .bearer_auth(&state.infer_token)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<Value>().await.ok()
}

/// 确保 infer 里有 `iris` 卡片：没有就建一张默认卡（模型留空 = 用默认 provider）。
///
/// 建卡要构造模型，所以只在模型已配置后调用（保存模型配置之后、或启动时
/// 已经有 provider 配置）。
pub async fn ensure_iris_card(state: &Shared) {
    // 模型没配置时建不了卡（建卡要构造模型），静默跳过。
    let Some(provider) = fetch_infer_provider(state).await else {
        return;
    };
    let has_model = provider
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty());
    if !has_model {
        return;
    }
    let base = format!("{}/infer/cards", state.base_url);
    let client = reqwest::Client::new();
    let existing = client
        .get(format!("{base}/iris"))
        .bearer_auth(&state.infer_token)
        .send()
        .await;
    if let Ok(response) = existing
        && response.status().is_success()
    {
        return;
    }
    let body = json!({
        "id": "iris",
        "name": "Iris",
        "description": "Iris 桌面智能体",
        "default": true,
    });
    match client
        .post(&base)
        .bearer_auth(&state.infer_token)
        .json(&body)
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => {
            eprintln!("infer：已创建 iris 卡片");
        }
        Ok(response) => {
            let text = response.text().await.unwrap_or_default();
            eprintln!("infer：创建 iris 卡片失败：{text}");
        }
        Err(error) => eprintln!("infer：创建 iris 卡片请求失败：{error}"),
    }
}

/// 重建 `iris` 卡片：卡片里的模型句柄在建卡时构造，模型配置改了以后要重建
/// 卡片才会用上新配置（同样的 spec 再 PUT 一次即可，卡片实例 id 会换新）。
pub async fn rebuild_iris_card(state: &Shared) {
    let base = format!("{}/infer/cards", state.base_url);
    let client = reqwest::Client::new();
    let Ok(response) = client
        .get(format!("{base}/iris"))
        .bearer_auth(&state.infer_token)
        .send()
        .await
    else {
        return;
    };
    if !response.status().is_success() {
        return;
    }
    let Ok(spec) = response.json::<serde_json::Value>().await else {
        return;
    };
    match client
        .put(format!("{base}/iris"))
        .bearer_auth(&state.infer_token)
        .json(&spec)
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => {
            eprintln!("infer：已用新模型配置重建 iris 卡片");
        }
        Ok(response) => {
            let text = response.text().await.unwrap_or_default();
            eprintln!("infer：重建 iris 卡片失败：{text}");
        }
        Err(error) => eprintln!("infer：重建 iris 卡片请求失败：{error}"),
    }
}

/// `PUT /api/provider`：写 infer 的运行时 provider 配置。
async fn put_provider(State(state): State<Shared>, axum::Json(body): axum::Json<Value>) -> Response {
    let url = format!("{}/infer/provider", state.base_url);
    let response = reqwest::Client::new()
        .put(url)
        .bearer_auth(&state.infer_token)
        .json(&body)
        .send()
        .await;
    match response {
        Ok(response) => {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            if status.is_success() {
                // 模型配置好了，确保会话用的 `iris` 卡片存在；已存在则重建，
                // 让卡片里的模型句柄用上新 provider。
                ensure_iris_card(&state).await;
                rebuild_iris_card(&state).await;
                (StatusCode::OK, axum::Json(json!({"ok": true}))).into_response()
            } else {
                (StatusCode::BAD_REQUEST, axum::Json(json!({"error": text}))).into_response()
            }
        }
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            axum::Json(json!({"error": format!("连接 infer 失败：{error}")})),
        )
            .into_response(),
    }
}

/// `POST /api/chat`：SSE 流式返回本轮事件。
async fn post_chat(State(state): State<Shared>, axum::Json(body): axum::Json<Value>) -> Response {
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "消息不能为空"}))).into_response();
    }
    let (sender, receiver) = mpsc::unbounded_channel::<TurnEvent>();
    let cancel = core::Cancel::new();
    state.begin_turn(sender, cancel);
    let task_state = Arc::clone(&state);
    tokio::spawn(async move {
        crate::turn::run_turn(task_state, text).await;
    });
    let stream = receiver_stream(receiver);
    Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}

fn receiver_stream(
    receiver: mpsc::UnboundedReceiver<TurnEvent>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    // 状态 `None` 表示已经发出 done，流随即结束。
    futures::stream::unfold(Some(receiver), |state| async move {
        let mut receiver = state?;
        let event = receiver.recv().await?;
        let data = serde_json::to_string(&event.data).unwrap_or_else(|_| "{}".to_string());
        let is_done = event.event == "done";
        let item = Ok(Event::default().event(event.event).data(data));
        let next = if is_done { None } else { Some(receiver) };
        Some((item, next))
    })
}

/// `POST /api/chat/cancel`：取消当前回合。
async fn post_cancel(State(state): State<Shared>) -> axum::Json<Value> {
    if let Some(cancel) = state.turn_cancel() {
        cancel.cancel();
    }
    state.pending.deny_all();
    axum::Json(json!({"ok": true}))
}

/// `POST /api/approval/{id}`：提交审批决定。
async fn post_approval(
    State(state): State<Shared>,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let decision = body
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("deny");
    if !matches!(decision, "once" | "session" | "deny") {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "decision 不合法"}))).into_response();
    }
    if state.pending.resolve(&id, decision) {
        axum::Json(json!({"ok": true})).into_response()
    } else {
        (StatusCode::NOT_FOUND, axum::Json(json!({"error": "审批项不存在或已处理"}))).into_response()
    }
}

/// `POST /api/session/reset`：清空会话（不动 `memory/`）。
async fn post_reset(State(state): State<Shared>) -> axum::Json<Value> {
    let _ = state.save_session(crate::session::SessionFile::default());
    axum::Json(json!({"ok": true}))
}

/// `PUT /api/tools`：整体覆盖启用的工具映射。
async fn put_tools(State(state): State<Shared>, axum::Json(body): axum::Json<Value>) -> Response {
    let Some(tools) = body.get("tools").and_then(Value::as_object) else {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "缺少 tools"}))).into_response();
    };
    let mut config = state.config_snapshot();
    config.tools.clear();
    for (name, value) in tools {
        if let Some(flag) = value.as_bool() {
            config.tools.insert(name.clone(), flag);
        }
    }
    match state.save_config(config) {
        Ok(()) => axum::Json(json!({"ok": true})).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": error}))).into_response(),
    }
}

/// `PUT /api/policy/active`：切换当前策略集。
async fn put_policy_active(State(state): State<Shared>, axum::Json(body): axum::Json<Value>) -> Response {
    let name = body.get("name").and_then(Value::as_str).unwrap_or("").trim();
    let mut config = state.config_snapshot();
    if !config.policy.sets.contains_key(name) {
        return (StatusCode::NOT_FOUND, axum::Json(json!({"error": format!("策略集不存在：{name}")}))).into_response();
    }
    config.policy.active = name.to_string();
    match state.save_config(config) {
        Ok(()) => axum::Json(json!({"ok": true})).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": error}))).into_response(),
    }
}

/// `PUT /api/policy/sets/{name}`：新建或覆盖一个策略集。
async fn put_policy_set(
    State(state): State<Shared>,
    Path(name): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let Some(tools) = body.get("tools").and_then(Value::as_object) else {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "缺少 tools"}))).into_response();
    };
    let mut set = BTreeMap::new();
    for (tool, value) in tools {
        match serde_json::from_value::<crate::policy::PolicyValue>(value.clone()) {
            Ok(policy) => {
                set.insert(tool.clone(), policy);
            }
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error": format!("工具 {tool} 的策略值不合法")})),
                )
                    .into_response();
            }
        }
    }
    let mut config = state.config_snapshot();
    config.policy.sets.insert(name.clone(), set);
    match state.save_config(config) {
        Ok(()) => axum::Json(json!({"ok": true})).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": error}))).into_response(),
    }
}

/// `PUT /api/prefs`：改界面偏好（目前只有是否显示思考过程）。
async fn put_prefs(State(state): State<Shared>, axum::Json(body): axum::Json<Value>) -> Response {
    let mut config = state.config_snapshot();
    if let Some(flag) = body.get("show_reasoning").and_then(Value::as_bool) {
        config.show_reasoning = flag;
    }
    match state.save_config(config) {
        Ok(()) => axum::Json(json!({"ok": true})).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": error}))).into_response(),
    }
}

/// `POST /api/archive`：手动归档当前话题（把消息写进 `memory/`，然后清空会话并换新 contextId）。
async fn post_archive(State(state): State<Shared>) -> axum::Json<Value> {
    let session = state.session_snapshot();
    let mut transcript = String::new();
    for message in &session.messages {
        let role = if message.role == "user" { "用户" } else { "助手" };
        let mut text = String::new();
        for part in &message.parts {
            if let crate::session::MessagePart::Text { text: chunk } = part {
                text.push_str(chunk);
            }
        }
        if !text.trim().is_empty() {
            transcript.push_str(&format!("### {role}\n\n{text}\n\n"));
        }
    }
    if transcript.trim().is_empty() {
        return axum::Json(json!({"error": "当前会话没有可归档的内容"}));
    }
    let topic = format!("topic-{}", chrono_stamp());
    match state.memory.write(&topic, "归档的话题", &transcript) {
        Ok(file) => {
            // 归档后会话清空：消息与上下文都重开（归档文件留在 memory/）。
            let _ = state.save_session(crate::session::SessionFile::default());
            axum::Json(json!({"ok": true, "file": file}))
        }
        Err(error) => axum::Json(json!({"error": error})),
    }
}

fn chrono_stamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    format!("{seconds}")
}

/// `/api/mcp`：宿主聚合 MCP 端点，Bearer 校验后交给常驻的 `HostHandler` service。
async fn handle_mcp(State(state): State<Shared>, request: Request) -> Response {
    let headers = request.headers();
    let okay = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(|value| core::config::bearer_matches(Some(value), state.host_token.as_bytes()))
        .unwrap_or(false);
    if !okay {
        let mut response = (StatusCode::UNAUTHORIZED, "需要 Bearer 凭据").into_response();
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return response;
    }
    let service = state.host_mcp.get().cloned().unwrap_or_else(|| {
        let handler = crate::agent_mcp::HostHandler::new(Arc::clone(&state));
        Arc::new(
            rmcp::transport::streamable_http_server::StreamableHttpService::new(
                move || Ok(handler.clone()),
                Arc::new(
                    rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
                ),
                rmcp::transport::streamable_http_server::StreamableHttpServerConfig::default(),
            ),
        )
    });
    // 第一次请求时把 service 存进 `OnceLock`，后续请求共用同一个会话表。
    let _ = state.host_mcp.set(service.clone());
    let response = service.handle(request).await.into_response();
    if !response.status().is_success() {
        eprintln!("api/mcp 返回 {}", response.status());
    }
    response
}
