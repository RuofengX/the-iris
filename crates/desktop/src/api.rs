//! 前端 `/api/*`：状态、模型配置、多会话、对话 SSE、审批、工具开关、策略、归档。
//!
//! 另外挂 `/api/mcp`（宿主聚合 MCP 端点，给 infer 用）：Bearer 是本会话的
//! **scope token**（不是全局 host token），权限按 scope 逐请求查。

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post, put};
use futures::stream::Stream;
use serde_json::{Value, json};

use crate::state::{HostState, TurnEvent};
use crate::tools::catalog;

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
        .route("/api/policy/active", put(put_policy_active))
        .route("/api/ui-skin", get(get_ui_skin).put(put_ui_skin))
        .route("/api/policy/sets/{name}", put(put_policy_set))
        .route("/api/archive", post(post_archive))
        .merge(crate::ui_api::router())
        .route("/api/mcp", any(handle_mcp))
        .route("/api/agents", get(get_agents))
        .route("/api/cards", post(create_card))
        .route("/api/cards/{id}", axum::routing::patch(patch_card))
        .route(
            "/api/conversations",
            get(list_conversations).post(create_conversation),
        )
        .route(
            "/api/conversations/{id}",
            get(get_conversation)
                .patch(patch_conversation)
                .delete(delete_conversation),
        )
        .route("/api/conversations/{id}/reset", post(reset_conversation))
        .merge(crate::context_api::router())
        .with_state(state)
}

/// `GET /api/state`
async fn get_state(State(state): State<Shared>) -> axum::Json<Value> {
    let config = state.config_snapshot();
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
    // 工具目录（带分组与说明）——界面上的长列表就按这个渲染。
    let tools: Vec<Value> = catalog(&state)
        .into_iter()
        .map(|entry| {
            json!({"name": entry.name, "group": entry.group, "description": entry.description})
        })
        .collect();
    // 当前激活（默认）会话的消息与 contextId（兼容旧前端）。
    let active_id = state.conversations.active_id();
    let active = active_id
        .as_deref()
        .and_then(|id| state.conversations.get(id));
    axum::Json(json!({
        "configured": configured,
        "model": model,
        "base_url": base_url,
        "has_key": has_key,
        "policy": {
            "active": config.policy.active,
            "sets": config.policy.sets,
        },
        "tools": tools,
        "runtime": {"running": running, "error": error},
        "peer_open_pairing": config.peer.open_pairing,
        "ui": {
            "mode": config.ui.mode,
            "a2ui_style": config.ui.a2ui_style,
            "experimental": config.ui.experimental,
            "workspace_revision": state.ui_workspace().revision(),
        },
        "session": {
            "contextId": active.as_ref().and_then(|record| record.context_id.clone()),
            "messages": active.map(|record| record.messages.clone()).unwrap_or_default(),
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
async fn put_provider(
    State(state): State<Shared>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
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

/// `POST /api/chat`：把一条消息发给指定会话，SSE 流式返回该会话的本轮事件。
async fn post_chat(State(state): State<Shared>, axum::Json(body): axum::Json<Value>) -> Response {
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "消息不能为空"})),
        )
            .into_response();
    }
    let conversation_id = match body
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(id) => id.to_string(),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": "conversation_id 必填"})),
            )
                .into_response();
        }
    };
    let Some(record) = state.conversations.get(&conversation_id) else {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"error": format!("会话不存在：{conversation_id}")})),
        )
            .into_response();
    };
    // 对端来源会话由本机操作员介入：权限仍限在对端 scope 内。
    let text = if record.is_peer_origin() {
        format!("[本机操作员] {text}")
    } else {
        text
    };
    let cancel = core::Cancel::new();
    let assistant_id = format!("msg-{}", state.next_call_id());
    let Some(receiver) = state
        .conversations
        .begin_turn(&conversation_id, cancel, assistant_id)
    else {
        return (
            StatusCode::CONFLICT,
            axum::Json(json!({"error": "该会话正在回复中"})),
        )
            .into_response();
    };
    let task_state = Arc::clone(&state);
    let task_conversation = conversation_id.clone();
    // 第一条用户消息点发送的这一刻立即触发会话标题生成（先即时短标题，再后台模型概括），不等回合结束。
    let is_first_user_message = !record.messages.iter().any(|m| m.role == "user");
    crate::title::trigger_on_first_send(&state, &conversation_id, &text, is_first_user_message);
    tokio::spawn(async move {
        let _ = crate::turn::run_turn(task_state, task_conversation, text).await;
    });
    let stream = conversation_stream(receiver, conversation_id);
    Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}

/// 把会话广播转成 SSE 流：直到收到 `done`；接收端断开不取消后台回合。
fn conversation_stream(
    receiver: tokio::sync::broadcast::Receiver<TurnEvent>,
    conversation_id: String,
) -> impl Stream<Item = Result<Event, Infallible>> {
    futures::stream::unfold(Some(receiver), move |state| {
        let conversation_id = conversation_id.clone();
        async move {
            let mut receiver = state?;
            loop {
                match receiver.recv().await {
                    Ok(event) => {
                        // 只转发本会话的事件（广播频道只属该会话，此处再兜一层）。
                        if event.data.get("conversation_id").and_then(Value::as_str)
                            != Some(conversation_id.as_str())
                        {
                            continue;
                        }
                        let data =
                            serde_json::to_string(&event.data).unwrap_or_else(|_| "{}".to_string());
                        let is_done = event.event == "done";
                        let item = Ok(Event::default().event(event.event).data(data));
                        let next = if is_done { None } else { Some(receiver) };
                        return Some((item, next));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return None,
                }
            }
        }
    })
}

/// `POST /api/chat/cancel`：只取消指定会话的任务（不误伤其他会话）。
async fn post_cancel(State(state): State<Shared>, axum::Json(body): axum::Json<Value>) -> Response {
    let conversation_id = match body
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(id) => id.to_string(),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": "conversation_id 必填"})),
            )
                .into_response();
        }
    };
    state.conversations.abort_turn(&conversation_id);
    state.pending.deny_for_conversation(&conversation_id);
    axum::Json(json!({"ok": true})).into_response()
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
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "decision 不合法"})),
        )
            .into_response();
    }
    let pending_owner = state.pending.owner_of(&id);
    if state.pending.resolve(&id, decision) {
        // 多窗口审批同步：把该审批所属上下文的频道也广播一次更新。
        if let Some((conversation_id, scope_id)) = pending_owner
            && let Some(context_id) = state
                .context_channels
                .context_for_scope(&scope_id)
                .or_else(|| state.context_for_conversation(&conversation_id))
        {
            state.context_channels.resolve_approval(&context_id, &id);
            state.context_channels.emit(
                &context_id,
                "approval",
                json!({
                    "id": id,
                    "decision": decision,
                    "pending_approvals": state.context_channels.pending_approvals(&context_id),
                }),
            );
        }
        axum::Json(json!({"ok": true})).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"error": "审批项不存在或已处理"})),
        )
            .into_response()
    }
}

/// `POST /api/session/reset` 路由已删除（前端统一用 `/api/conversations/{id}/reset`）。
/// 清空一条会话的活上下文与界面消息，并作废旧 scope token。
fn reset_conversation_state(state: &Shared, id: &str) {
    state.conversations.abort_turn(id);
    state.pending.deny_for_conversation(id);
    state.scope_registry.revoke_conversation(id);
    if let Some(mut record) = state.conversations.get(id) {
        record.context_id = None;
        record.task_id = None;
        record.messages.clear();
        state.conversations.save_record(&record);
    }
    // 立刻给它一个新的空 scope（同 id，新 token）。
    let snapshot = state.scope_registry.create_local_conversation(id);
    state
        .scope_registry
        .clear_session_allowed(&snapshot.scope_id);
}

/// `GET /api/ui-skin`：读取当前外观方案（存于 `<data_dir>/ui-skin.json`，跨进程共享给浏览器预览选择器）。
async fn get_ui_skin(State(state): State<Shared>) -> Response {
    let path = state.dir.join("ui-skin.json");
    let body = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| {
            json!({
                "palette": "lumen",
                "mat": "soft",
                "key": "soft",
                "led": "off",
                "rad": "calm",
            })
        });
    axum::Json(body).into_response()
}

/// `PUT /api/ui-skin`：保存外观方案（原子写入固定文件名，避免并发半写）。
async fn put_ui_skin(State(state): State<Shared>, axum::Json(body): axum::Json<Value>) -> Response {
    if !body.is_object() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "外观方案必须是 JSON 对象"})),
        )
            .into_response();
    }
    let path = state.dir.join("ui-skin.json");
    let tmp = state
        .dir
        .join(format!("ui-skin.{}.tmp", std::process::id()));
    let text = serde_json::to_string_pretty(&body).unwrap_or_else(|_| "{}".to_string());
    let result = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &path));
    match result {
        Ok(()) => axum::Json(json!({"ok": true})).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": format!("保存外观方案失败：{error}")})),
        )
            .into_response(),
    }
}

/// `PUT /api/policy/active`：切换当前策略集。
async fn put_policy_active(
    State(state): State<Shared>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let mut config = state.config_snapshot();
    if !config.policy.sets.contains_key(name) {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"error": format!("策略集不存在：{name}")})),
        )
            .into_response();
    }
    config.policy.active = name.to_string();
    match state.save_config(config) {
        Ok(()) => axum::Json(json!({"ok": true})).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": error})),
        )
            .into_response(),
    }
}

/// `PUT /api/policy/sets/{name}`：新建或覆盖一个策略集。
async fn put_policy_set(
    State(state): State<Shared>,
    Path(name): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let Some(tools) = body.get("tools").and_then(Value::as_object) else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "缺少 tools"})),
        )
            .into_response();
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
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": error})),
        )
            .into_response(),
    }
}

/// `POST /api/archive`：把指定内容存入长期记忆（**不清空**当前会话的消息与上下文）。
async fn post_archive(
    State(state): State<Shared>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let id = body
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| state.conversations.active_id());
    let Some(id) = id else {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"error": "没有可用会话"})),
        )
            .into_response();
    };
    let Some(record) = state.conversations.get(&id) else {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"error": format!("会话不存在：{id}")})),
        )
            .into_response();
    };
    // 调用方可以直接给 `content` / `title`；不给时从会话消息里拼一份对话摘要。
    let explicit_content = body
        .get("content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let transcript = match explicit_content {
        Some(content) => content.to_string(),
        None => {
            let mut transcript = String::new();
            for message in &record.messages {
                let role = if message.role == "user" {
                    "用户"
                } else {
                    "助手"
                };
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
            transcript
        }
    };
    if transcript.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "没有可存入长期记忆的内容"})),
        )
            .into_response();
    }
    let topic = format!("topic-{}", chrono_stamp());
    let title = body
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("长期记忆");
    // 只写 `memory/` 长期记忆；不清空会话消息、不换 context_id（旧阈值归档已取消）。
    match state.memory.write(&topic, title, &transcript) {
        Ok(file) => (
            StatusCode::OK,
            axum::Json(json!({"ok": true, "context_reset": false, "file": file})),
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": error})),
        )
            .into_response(),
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

/// 一条会话的摘要 JSON（带未决审批数与 running）。
fn conversation_json(
    state: &HostState,
    record: &crate::conversations::ConversationRecord,
) -> Value {
    let pending = state.pending.count_for_conversation(&record.id);
    let running = state.conversations.is_running(&record.id);
    let messages = state
        .conversations
        .assistant_snapshot(&record.id)
        .map(|assistant| {
            let mut all = record.messages.clone();
            all.push(assistant);
            all
        })
        .unwrap_or_else(|| record.messages.clone());
    record.summary_json(pending, running, &messages)
}

/// `GET /api/conversations`：裸数组会话摘要列表。
async fn list_conversations(State(state): State<Shared>) -> axum::Json<Value> {
    let items: Vec<Value> = state
        .conversations
        .list()
        .iter()
        .map(|record| conversation_json(&state, record))
        .collect();
    axum::Json(Value::Array(items))
}

/// `POST /api/conversations`：新建我的会话（同时建它的 scope）。
///
/// 对话目标只能是本机卡（`local:<card_id>` 或裸卡 id）；远端对端卡不再作为
/// 独立会话目标，请在本地会话里用 `delegate` 子代理工具调用。
async fn create_conversation(
    State(state): State<Shared>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let raw_ref = body
        .get("agent_ref")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("local:iris");
    if raw_ref.starts_with("peer:") {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({
                "error": "remote_target_not_conversation",
                "message": "远端智能体不在本机新建会话；请在本地会话里让模型用 delegate 工具调用"
            })),
        )
            .into_response();
    }
    let agent_ref = if raw_ref.starts_with("local:") {
        raw_ref.to_string()
    } else {
        format!("local:{raw_ref}")
    };
    let title = body.get("title").and_then(Value::as_str).unwrap_or("");
    let record = state.conversations.create(&agent_ref, title);
    state.scope_registry.create_local_conversation(&record.id);
    axum::Json(conversation_json(&state, &record)).into_response()
}

/// `GET /api/conversations/{id}`：快照（含最新消息与未决审批卡）。
async fn get_conversation(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    let Some(record) = state.conversations.get(&id) else {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"error": format!("会话不存在：{id}")})),
        )
            .into_response();
    };
    let mut snapshot = conversation_json(&state, &record);
    let messages = state
        .conversations
        .assistant_snapshot(&id)
        .map(|assistant| {
            let mut all = record.messages.clone();
            all.push(assistant);
            all
        })
        .unwrap_or_else(|| record.messages.clone());
    snapshot["messages"] = serde_json::to_value(messages).unwrap_or_default();
    axum::Json(snapshot).into_response()
}

/// `PATCH /api/conversations/{id}`：改会话元数据（可选 `title`、`archived`）。
/// 归档只是从主列表收起并放进「归档会话」，不删除记录、不清空消息、不撤销会话权限。
async fn patch_conversation(
    State(state): State<Shared>,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if state.conversations.get(&id).is_none() {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"error": format!("会话不存在：{id}")})),
        )
            .into_response();
    }
    if let Some(title) = body.get("title").and_then(Value::as_str) {
        state.conversations.set_title(&id, title);
    }
    if let Some(archived) = body.get("archived").and_then(Value::as_bool) {
        state.conversations.set_archived(&id, archived);
    }
    match state.conversations.get(&id) {
        Some(record) => axum::Json(conversation_json(&state, &record)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"error": format!("会话不存在：{id}")})),
        )
            .into_response(),
    }
}

/// `DELETE /api/conversations/{id}`：取消在跑任务并删记录（不动卡片）。
async fn delete_conversation(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    if state.conversations.get(&id).is_none() {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"error": format!("会话不存在：{id}")})),
        )
            .into_response();
    }
    state.conversations.abort_turn(&id);
    state.pending.deny_for_conversation(&id);
    state.scope_registry.revoke_conversation(&id);
    state.conversations.delete(&id);
    axum::Json(json!({"ok": true})).into_response()
}

/// `POST /api/conversations/{id}/reset`：清空该会话活上下文，作废旧 scope token。
async fn reset_conversation(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    if state.conversations.get(&id).is_none() {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"error": format!("会话不存在：{id}")})),
        )
            .into_response();
    }
    reset_conversation_state(&state, &id);
    match state.scope_registry.lookup_conversation(&id) {
        Some(snapshot) => {
            axum::Json(json!({"ok": true, "scope_id": snapshot.scope_id})).into_response()
        }
        None => axum::Json(json!({"ok": true})).into_response(),
    }
}

/// `GET /api/agents`：统一智能体目录（本地卡 + 已配对对端卡）。
async fn get_agents(State(state): State<Shared>) -> axum::Json<Value> {
    let mut agents: Vec<Value> = Vec::new();
    if let Some(registry) = state.infer_registry.get() {
        for spec in registry.list().await {
            agents.push(json!({
                "ref": format!("local:{}", spec.id),
                "name": spec.name,
                "icon": spec.icon,
                "description": spec.description,
                "kind": "local",
                "card_id": spec.id,
                "shared": spec.shared,
                "model": spec.model,
                "online": true,
            }));
        }
    }
    if let Some(peer) = state.peer.get() {
        let directory = state.peer_directory.get().cloned();
        if let Some(directory) = directory {
            let entries =
                <crate::peer_a2a::PeerDirectory as infer::RemoteAgentDirectory>::list_remote(
                    &*directory,
                    "local:operator",
                    None,
                )
                .await;
            for entry in entries {
                agents.push(json!({
                    "ref": entry.agent_ref,
                    "name": entry.name,
                    "description": entry.description,
                    "kind": "peer",
                    "card_id": entry.agent_ref.rsplit('/').next().unwrap_or(""),
                    "peer_id": entry.peer_id,
                    "peer_name": entry.peer_id,
                    "online": entry.online,
                }));
            }
        }
        let _ = peer;
    }
    axum::Json(json!({"agents": agents}))
}

/// 卡片错误映射：与 infer `/infer/cards` 的 HTTP 状态码与 `{error}` 信封一致。
fn card_api_error(error: infer::CardError) -> Response {
    use infer::CardError;
    let status = match &error {
        CardError::Invalid(_) => StatusCode::BAD_REQUEST,
        CardError::NotFound(_) => StatusCode::NOT_FOUND,
        CardError::Conflict(_) => StatusCode::CONFLICT,
        CardError::Build(_) | CardError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, axum::Json(json!({ "error": error.to_string() }))).into_response()
}

/// `POST /api/cards`：宿主内直接调 `Registry::create` 建卡（界面「新建会话 → 新建卡片」用）。
/// 不接受 `default=true`（与 `card_create` 工具一致：默认卡只有 iris）。
async fn create_card(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let Some(registry) = state.infer_registry.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({"error": "推理服务尚未就绪，请稍后重试"})),
        )
            .into_response();
    };
    let mut spec: infer::config::InferAgent = match serde_json::from_value(body) {
        Ok(spec) => spec,
        Err(error) => {
            return card_api_error(infer::CardError::Invalid(format!(
                "卡片字段不合法：{error}"
            )));
        }
    };
    if spec.default && spec.id.trim() != infer::DEFAULT_CARD_ID {
        return card_api_error(infer::CardError::Conflict(
            "只有默认卡 iris 能标 default = true".to_string(),
        ));
    }
    spec.default = spec.id.trim() == infer::DEFAULT_CARD_ID;
    match registry.create(spec).await {
        Ok(created) => {
            axum::Json(serde_json::to_value(created).unwrap_or(Value::Null)).into_response()
        }
        Err(error) => card_api_error(error),
    }
}

/// `PATCH /api/cards/{id}`：局部更新卡片（如只改头像 `{ "patch": { "icon": "🦊" } }`）。
async fn patch_card(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let Some(registry) = state.infer_registry.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({"error": "推理服务尚未就绪，请稍后重试"})),
        )
            .into_response();
    };
    let patch = body.get("patch").cloned().unwrap_or_else(|| body.clone());
    let expected = body.get("expected_revision").and_then(Value::as_u64);
    match registry.patch(&id, patch, expected).await {
        Ok(updated) => {
            axum::Json(serde_json::to_value(updated).unwrap_or(Value::Null)).into_response()
        }
        Err(error) => card_api_error(error),
    }
}

/// `/api/mcp`：宿主聚合 MCP 端点。
///
/// Bearer 必须是合法 scope token（不是全局 host token）：权限按 scope 逐请求查，
/// 同一 URL 下不同 token 互不串权限。
async fn handle_mcp(State(state): State<Shared>, request: Request) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_string())
        .and_then(|value| {
            value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
                .map(|rest| rest.trim().to_string())
        });
    let valid = token
        .as_deref()
        .and_then(|token| state.scope_registry.lookup_token(token))
        .is_some();
    if !valid {
        let mut response = (StatusCode::UNAUTHORIZED, "需要有效 scope 凭据").into_response();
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
    let _ = state.host_mcp.set(service.clone());
    let response = service.handle(request).await.into_response();
    if !response.status().is_success() {
        eprintln!("api/mcp 返回 {}", response.status());
    }
    response
}

#[cfg(test)]
mod api_tests {
    use super::*;
    use tower::ServiceExt;

    async fn test_state() -> (std::path::PathBuf, Arc<HostState>) {
        let dir = std::env::temp_dir().join(format!(
            "iris-api-card-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = boxes::config::Config {
            local_root: Some(dir.join("local")),
            ..Default::default()
        };
        let boxes_service = Arc::new(boxes::service::Service::new(config).unwrap());
        let state = HostState::new(
            dir.clone(),
            "http://127.0.0.1:9".to_string(),
            crate::state::Tokens {
                infer: "infer-token".to_string(),
                host: "host-token".to_string(),
                skill: "skill-token".to_string(),
                khala_read: "kr".to_string(),
                khala_write: "kw".to_string(),
                boxes: "boxes-token".to_string(),
            },
            boxes_service,
        );

        let store = core::SessionStore::open(dir.join("infer.db"))
            .await
            .unwrap();
        let shared = Arc::new(infer::executor::Shared::new(store, Some(256)));
        let key_file = dir.join("test-provider.key");
        std::fs::write(&key_file, "sk-test-only").unwrap();
        let provider = core::config::Provider {
            model: "deepseek-chat".to_string(),
            base_url: Some("http://127.0.0.1:1/v1".to_string()),
            api_key_file: Some(key_file.display().to_string()),
            ..Default::default()
        };
        let registry = infer::Registry::open(infer::cards::RegistryOptions {
            store_path: dir.join("cards.db"),
            seed: Vec::new(),
            base: "http://localhost".to_string(),
            socket: dir.join("infer.sock"),
            tools: Vec::new(),
            model: Arc::new(move |reference| {
                core::config::build_model(&provider, &BTreeMap::new(), reference)
                    .map_err(|error| error.to_string())
            }),
            shared,
            provider_key_file: dir.join("provider.key"),
            runtime_provider: Arc::new(std::sync::RwLock::new(None)),
        })
        .await
        .unwrap();
        let _ = state.infer_registry.set(registry);
        (dir, state)
    }

    async fn call_json(
        state: Arc<HostState>,
        method: axum::http::Method,
        uri: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let app = router(state);
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    #[tokio::test]
    async fn 卡片_api_建卡改头像并在_agents_目录返回_icon() {
        let (dir, state) = test_state().await;
        let (status, created) = call_json(
            Arc::clone(&state),
            axum::http::Method::POST,
            "/api/cards",
            json!({"id": "fox-writer", "name": "狐狸写手", "icon": "  🦊  ", "description": "写推文"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "建卡响应：{created}");
        assert_eq!(created.get("icon").and_then(Value::as_str), Some("🦊"));

        let (status, agents) = call_json(
            Arc::clone(&state),
            axum::http::Method::GET,
            "/api/agents",
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let fox = agents["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["ref"] == "local:fox-writer")
            .cloned()
            .expect("新卡出现在 /api/agents");
        assert_eq!(fox["icon"], "🦊");

        let (status, patched) = call_json(
            Arc::clone(&state),
            axum::http::Method::PATCH,
            "/api/cards/fox-writer",
            json!({"patch": {"icon": "✨"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(patched["icon"], "✨");

        let (status, conflict) = call_json(
            Arc::clone(&state),
            axum::http::Method::POST,
            "/api/cards",
            json!({"id": "bad-default", "name": "x", "default": true}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(conflict["error"].is_string());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn 会话归档_patch_只改归档标志不删除会话也不改时间() {
        let (dir, state) = test_state().await;
        let (status, created) = call_json(
            Arc::clone(&state),
            axum::http::Method::POST,
            "/api/conversations",
            json!({"agent_ref": "local:iris", "title": "保留我"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let id = created["id"].as_str().unwrap().to_string();
        let updated_before = state.conversations.get(&id).unwrap().updated_at;

        let (status, patched) = call_json(
            Arc::clone(&state),
            axum::http::Method::PATCH,
            &format!("/api/conversations/{id}"),
            json!({"archived": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "归档响应：{patched}");
        assert_eq!(patched["archived"], json!(true));
        assert_eq!(
            patched["title"],
            json!("保留我"),
            "只传 archived 不能把标题清空"
        );
        assert_eq!(
            patched["updated_at"],
            json!(updated_before),
            "归档不改会话时间"
        );

        let (_, list) = call_json(
            Arc::clone(&state),
            axum::http::Method::GET,
            "/api/conversations",
            Value::Null,
        )
        .await;
        assert!(
            list.as_array()
                .unwrap()
                .iter()
                .any(|c| c["id"] == json!(id)),
            "归档后记录仍在库里"
        );
        assert!(state.conversations.get(&id).is_some());

        // 重开存储后 archived 标志仍在（落盘持久化）。
        let reopened = crate::conversations::ConversationStore::open(&dir);
        assert_eq!(reopened.get(&id).map(|r| r.archived), Some(true));

        let (_, unarchived) = call_json(
            Arc::clone(&state),
            axum::http::Method::PATCH,
            &format!("/api/conversations/{id}"),
            json!({"archived": false}),
        )
        .await;
        assert_eq!(unarchived["archived"], json!(false));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn 显式_conversation_id_必填且_session_reset_已删除() {
        let (dir, state) = test_state().await;
        // /api/chat 缺 conversation_id → 400（不再回退到 active_id）。
        let (status, error) = call_json(
            Arc::clone(&state),
            axum::http::Method::POST,
            "/api/chat",
            json!({"text": "你好"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(error["error"].as_str().unwrap().contains("conversation_id"));
        // 空字符串同样 400。
        let (status, _) = call_json(
            Arc::clone(&state),
            axum::http::Method::POST,
            "/api/chat",
            json!({"text": "你好", "conversation_id": "  "}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // /api/chat/cancel 同样必填。
        let (status, error) = call_json(
            Arc::clone(&state),
            axum::http::Method::POST,
            "/api/chat/cancel",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(error["error"].as_str().unwrap().contains("conversation_id"));
        // 旧 /api/session/reset 路由已删。
        let (status, _) = call_json(
            Arc::clone(&state),
            axum::http::Method::POST,
            "/api/session/reset",
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn 存入长期记忆不清空会话消息与上下文() {
        let (dir, state) = test_state().await;
        let record = state.conversations.create("local:iris", "记忆测试");
        let mut updated = record.clone();
        updated.context_id = Some("ctx-keep".to_string());
        updated.messages.push(crate::session::ChatMessage {
            id: "m1".to_string(),
            role: "user".to_string(),
            parts: vec![crate::session::MessagePart::Text {
                text: "请记住这个决定".to_string(),
            }],
        });
        state.conversations.save_record(&updated);

        let (status, response) = call_json(
            Arc::clone(&state),
            axum::http::Method::POST,
            "/api/archive",
            json!({"conversation_id": record.id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "响应：{response}");
        assert_eq!(response["ok"], json!(true));
        assert_eq!(response["context_reset"], json!(false));
        assert!(response["file"].as_str().is_some(), "写进 memory/ 了");
        // 会话消息与 context_id 原封不动。
        let after = state.conversations.get(&record.id).unwrap();
        assert_eq!(after.context_id.as_deref(), Some("ctx-keep"));
        assert_eq!(after.messages.len(), 1);
        assert_eq!(after.messages[0].parts.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn settings_get_不再暴露_archive_threshold() {
        let (dir, state) = test_state().await;
        let output = crate::tools::call_settings(&state, "settings_get", &json!({}))
            .expect("settings_get 能调");
        let value: Value = serde_json::from_str(&output).unwrap();
        assert!(
            value.get("archive_threshold").is_none(),
            "旧阈值键已移除：{value}"
        );
        assert!(value.get("policy_active").is_some());
        assert!(value.get("workspace_root").is_some());
        assert_eq!(value["ui_mode"], "preset_compact");
        assert_eq!(value["ui_style"], "iris");
        // settings_set 拒绝任何参数键，空对象仍可调用且不写文件。
        assert!(
            crate::tools::call_settings(&state, "settings_set", &json!({"archive_threshold": 10}))
                .is_err()
        );
        crate::tools::call_settings(&state, "settings_set", &json!({}))
            .expect("空参数 settings_set 可调用");
        let raw = std::fs::read_to_string(dir.join("config.json")).unwrap_or_default();
        assert!(
            !raw.contains("archive_threshold"),
            "配置里不再写旧字段：{raw}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
