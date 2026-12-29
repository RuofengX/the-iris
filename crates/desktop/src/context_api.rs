//! 统一底层会话接口与工作台/窗口路由（契约 §3.1、§3.2）。
//!
//! 主窗口、副窗口、子会话都用同一套底层身份 `(agent_ref, context_id)` 只读
//! 查看 `infer` 的会话库（`SessionStore`）并直聊续接该上下文；不复制会话账本、
//! 不新建 `ConversationRecord` 文件。

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use futures::stream::Stream;
use infer::RemoteAgentDirectory as _;
use serde_json::{Value, json};

use crate::context_channels::SnapshotInput;
use crate::session::ToolState;
use crate::state::{HostState, TurnEvent};
use crate::windows::{SessionRef, WindowInfo};

type Shared = Arc<HostState>;

/// 统一底层会话与工作台/窗口路由（挂进 `api::router`）。
pub fn router() -> Router<Shared> {
    Router::new()
        .route("/api/context-links", get(list_context_links))
        .route("/api/workspace", get(get_workspace))
        .route("/api/workspace/compact", put(put_workspace_compact))
        .route("/api/windows", get(list_windows).post(create_window))
        .route("/api/windows/focus", post(focus_window))
        .route("/api/contexts/{context_id}", get(get_context))
        .route("/api/contexts/{context_id}/events", get(context_events))
        .route("/api/contexts/{context_id}/chat", post(context_chat))
        .route("/api/contexts/{context_id}/cancel", post(context_cancel))
        .route(
            "/api/contexts/{context_id}/compact/{block_id}",
            get(get_context_block),
        )
}

async fn list_context_links(State(state): State<Shared>) -> Response {
    // 兜底对账：流事件可能漏收或早于本功能落盘，直接从已持久化的会话消息里找回委派父子关系。
    for record in state.conversations.list() {
        if record.is_peer_origin() {
            continue;
        }
        let Some(parent_ctx) = record.context_id.as_deref() else {
            continue;
        };
        if let Ok(Value::Array(messages)) = serde_json::to_value(&record.messages) {
            scan_delegate_links_in_chat(state.as_ref(), parent_ctx, &messages);
        }
    }
    Json(json!({ "links": state.list_context_links() })).into_response()
}

/// 从统一快照格式的聊天消息里提取 `delegate` 工具卡，登记父子上下文链接。
fn scan_delegate_links_in_chat(state: &HostState, parent_context_id: &str, messages: &[Value]) {
    for (child_id, agent_ref, summary) in delegate_links_from_chat(parent_context_id, messages) {
        state.record_context_link(&child_id, parent_context_id, &agent_ref, &summary);
    }
}

/// 纯解析：从消息列表中提取 `(子上下文 id, 目标卡片, 任务摘要)`（排除自引用与空 id）。
fn delegate_links_from_chat(parent_context_id: &str, messages: &[Value]) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for message in messages {
        let Some(parts) = message.get("parts").and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            if part.get("type").and_then(Value::as_str) != Some("tool")
                || part.get("name").and_then(Value::as_str) != Some("delegate")
            {
                continue;
            }
            let output = part.get("output");
            let input = part.get("input");
            let child_id = output
                .and_then(|o| o.get("context_id"))
                .or_else(|| input.and_then(|i| i.get("context_id")))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if child_id.is_empty() || child_id == parent_context_id {
                continue;
            }
            if out.iter().any(|(existing, _, _)| existing == child_id) {
                continue;
            }
            let agent_ref = output
                .and_then(|o| o.get("agent_ref"))
                .or_else(|| input.and_then(|i| i.get("target")))
                .and_then(Value::as_str)
                .unwrap_or("local:iris");
            let summary = input
                .and_then(|i| i.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("");
            out.push((child_id.to_string(), agent_ref.to_string(), summary.to_string()));
        }
    }
    out
}

/// 从 `delegate` 工具事件里解析子会话身份并登记父子上下文关系。
pub(crate) fn track_delegate_link(state: &HostState, parent_context_id: &str, event: &Value) {
    if event.get("name").and_then(Value::as_str) != Some("delegate") {
        return;
    }
    let find_cid = |v: &Value| -> Option<String> {
        v.get("context_id")
            .or_else(|| v.get("contextId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let child_id = event
        .get("output")
        .and_then(find_cid)
        .or_else(|| event.get("input").and_then(find_cid));
    if let Some(child_id) = child_id {
        let agent_ref = event
            .get("output")
            .and_then(|o| o.get("agent_ref"))
            .or_else(|| event.get("input").and_then(|i| i.get("target")))
            .and_then(Value::as_str)
            .unwrap_or("local:iris");
        let summary = event
            .get("input")
            .and_then(|i| i.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("");
        state.record_context_link(&child_id, parent_context_id, agent_ref, summary);
    }
}

fn bad_request(error: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": error.into() })),
    )
        .into_response()
}

fn not_found(error: impl Into<String>) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": error.into() })),
    )
        .into_response()
}

/// 从查询参数取并校验 `agent_ref`（缺失或空 → 400）。
fn query_agent_ref(query: &HashMap<String, String>) -> Result<String, Response> {
    let raw = query.get("agent_ref").map(String::as_str).unwrap_or("");
    crate::windows::normalize_agent_ref(raw)
        .map_err(|error| bad_request(format!("agent_ref 参数不合法：{error}")))
}

/// 从 URL path 取并校验 `context_id`。
fn path_context_id(raw: &str) -> Result<String, Response> {
    crate::windows::validate_context_id(raw).map_err(bad_request)
}

// ---------------------------------------------------------------------------
// 工作台：主会话与折叠配置
// ---------------------------------------------------------------------------

/// 确定并持久化主工作台会话：优先沿用已记住的；失效时挑最近的未归档
/// `local:iris` 会话；都没有就新建一条「主工作台」。
fn ensure_main_conversation(state: &HostState) -> String {
    let config = state.config_snapshot();
    if let Some(id) = config
        .workspace_main_conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        && state.conversations.get(id).is_some()
    {
        return id.to_string();
    }
    let candidate = state
        .conversations
        .list()
        .into_iter()
        .filter(|record| {
            !record.archived && record.origin == "local" && record.agent_ref == "local:iris"
        })
        .max_by_key(|record| record.updated_at);
    let id = match candidate {
        Some(record) => record.id,
        None => {
            let record = state.conversations.create("local:iris", "主工作台");
            state.scope_registry.create_local_conversation(&record.id);
            record.id
        }
    };
    let mut next = config;
    next.workspace_main_conversation_id = Some(id.clone());
    if let Err(error) = state.save_config(next) {
        eprintln!("工作台：保存主会话 id 失败：{error}");
    }
    id
}

/// `GET /api/workspace`
async fn get_workspace(State(state): State<Shared>) -> Response {
    let main_conversation_id = ensure_main_conversation(&state);
    let compact = state.config_snapshot().compact;
    let open_windows: Vec<WindowInfo> = match state.window_manager() {
        Some(manager) => manager.list().await,
        None => Vec::new(),
    };
    Json(json!({
        "main_conversation_id": main_conversation_id,
        "compact": compact,
        "open_windows": open_windows,
        "window_directives": state.window_directives(),
    }))
    .into_response()
}

/// `PUT /api/workspace/compact`：部分更新折叠配置，并同步给推理运行时。
async fn put_workspace_compact(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    if !body.is_object() {
        return bad_request("折叠配置必须是 JSON 对象");
    }
    let current = state.config_snapshot();
    let mut merged = serde_json::to_value(&current.compact).unwrap_or_else(|_| json!({}));
    if let (Some(base), Some(patch)) = (merged.as_object_mut(), body.as_object()) {
        for (key, value) in patch {
            base.insert(key.clone(), value.clone());
        }
    }
    let compact: core::compact::CompactConfig = match serde_json::from_value(merged) {
        Ok(config) => config,
        Err(error) => return bad_request(format!("折叠配置不合法：{error}")),
    };
    let mut next = current;
    next.compact = compact.clone();
    if let Err(error) = state.save_config(next) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": error })),
        )
            .into_response();
    }
    if let Some(registry) = state.infer_registry.get() {
        registry.shared().set_compact_config(compact.clone());
    }
    Json(json!({ "ok": true, "compact": compact })).into_response()
}

// ---------------------------------------------------------------------------
// 窗口管理
// ---------------------------------------------------------------------------

/// `GET /api/windows`（无头模式也返回 200，方便前端统一轮询）。
async fn list_windows(State(state): State<Shared>) -> Response {
    match state.window_manager() {
        Some(manager) => {
            let windows = manager.list().await;
            let main_open = manager.is_open(crate::windows::MAIN_WINDOW_LABEL).await;
            Json(json!({ "windows": windows, "main_open": main_open })).into_response()
        }
        None => Json(json!({ "windows": [], "main_open": false })).into_response(),
    }
}

/// `POST /api/windows`：打开或聚焦一条会话的专属副窗口（同一条会话幂等聚焦）。
async fn create_window(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let raw_ref = body.get("agent_ref").and_then(Value::as_str).unwrap_or("");
    let raw_ctx = body.get("context_id").and_then(Value::as_str).unwrap_or("");
    // 参数校验优先于无头判断：非法入参永远先 400。
    let target = match SessionRef::new(raw_ref, raw_ctx) {
        Ok(target) => target,
        Err(error) => return bad_request(error),
    };
    let Some(manager) = state.window_manager() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({ "error": "无头模式不支持桌面窗口" })),
        )
            .into_response();
    };
    match manager.open_or_focus(&target).await {
        Ok(outcome) => {
            if outcome.created {
                state.set_window_directive(&outcome.label, &target.agent_ref, &target.context_id);
            }
            Json(json!({
                "label": outcome.label,
                "created": outcome.created,
                "agent_ref": target.agent_ref,
                "context_id": target.context_id,
            }))
            .into_response()
        }
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": error })),
        )
            .into_response(),
    }
}

/// `POST /api/windows/focus`：聚焦已有窗口（`main` 不在时重建）。
async fn focus_window(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let label = body
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or("")
        .to_string();
    if label.is_empty() {
        return bad_request("label 不能为空");
    }
    if label.chars().any(char::is_control) {
        return bad_request("label 不能包含控制字符");
    }
    let open = match body.get("open").filter(|value| value.is_object()) {
        Some(open) => {
            let raw_ref = open.get("agent_ref").and_then(Value::as_str).unwrap_or("");
            let raw_ctx = open.get("context_id").and_then(Value::as_str).unwrap_or("");
            match SessionRef::new(raw_ref, raw_ctx) {
                Ok(target) => Some(target),
                Err(error) => return bad_request(error),
            }
        }
        None => None,
    };
    let Some(manager) = state.window_manager() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({ "error": "无头模式不支持桌面窗口" })),
        )
            .into_response();
    };
    match manager.focus(&label, open.as_ref()).await {
        Ok(()) => {
            if let Some(target) = &open {
                state.set_window_directive(&label, &target.agent_ref, &target.context_id);
            }
            Json(json!({ "ok": true })).into_response()
        }
        Err(error) => not_found(error),
    }
}

// ---------------------------------------------------------------------------
// 底层会话：只读快照、事件订阅、直聊、取消、块原文
// ---------------------------------------------------------------------------

/// 按 `(agent_ref, context_id)` 只读读回原始 `Context`（读不到就给空上下文）。
pub(crate) async fn load_native_context(
    state: &HostState,
    agent_ref: &str,
    context_id: &str,
) -> core::Context {
    let Some(store) = state.session_store.get() else {
        return core::Context::new();
    };
    for (principal, card_id) in candidate_keys(state, agent_ref) {
        let key = infer::session_key(&principal, &card_id, context_id);
        if let Ok(context) = store.load(&key).await
            && !context.is_empty()
        {
            return context;
        }
    }
    // 跨主体兜底：token 重启轮换或本机入口主体不同（如 uid:1000）时，按会话键后缀找回原上下文。
    if !agent_ref.starts_with("peer:")
        && let Some((_key, context)) =
            find_context_across_principals(state, agent_ref, context_id).await
    {
        return context;
    }
    core::Context::new()
}

/// 与 `infer` 会话键相同的转义规则（非字母数字与 `-_` 的字符转 `%XX`）。
fn escape_key_part(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for byte in part.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// 按会话键后缀 `!<card_id>!<context_id>` 在底层会话库全库只读查找该上下文的原始会话。
/// 返回（存储键, 上下文），仅在找到非空上下文时返回 Some。
pub(crate) async fn find_context_across_principals(
    state: &HostState,
    agent_ref: &str,
    context_id: &str,
) -> Option<(String, core::Context)> {
    if agent_ref.starts_with("peer:") {
        return None;
    }
    let store = state.session_store.get()?;
    let card_id = agent_ref.strip_prefix("local:").unwrap_or(agent_ref);
    let suffix = format!(
        "!{}!{}",
        escape_key_part(card_id),
        escape_key_part(context_id)
    );
    let names = store.list_names().await.ok()?;
    let mut best: Option<(String, core::Context)> = None;
    for name in names.into_iter().filter(|n| n.ends_with(&suffix)) {
        if let Ok(ctx) = store.load(&name).await
            && !ctx.is_empty()
            && best.as_ref().is_none_or(|(_, b)| ctx.len() > b.len())
        {
            best = Some((name, ctx));
        }
    }
    best
}

/// 直聊前确保当前宿主 token 主体下的会话键已包含该上下文的历史：
/// 若当前主体下还没有内容而其它主体下有同 `context_id` 的非空历史（如跨重启、子会话本机入口），
/// 用底层 `SessionStore::save` 官方接口把原上下文完整播种到当前主体会话键下，后续推理原地续写同一上下文。
pub(crate) async fn ensure_context_seeded(
    state: &HostState,
    agent_ref: &str,
    context_id: &str,
) -> bool {
    if agent_ref.starts_with("peer:") {
        return true;
    }
    let Some(store) = state.session_store.get() else {
        return false;
    };
    let principal = infer::local_principal_for_token(&state.infer_token);
    let card_id = agent_ref.strip_prefix("local:").unwrap_or(agent_ref);
    let target_key = infer::session_key(&principal, card_id, context_id);
    if let Ok(existing) = store.load(&target_key).await
        && !existing.is_empty()
    {
        return true;
    }
    if let Some((_old_key, ctx)) =
        find_context_across_principals(state, agent_ref, context_id).await
    {
        // 播种前再确认一次目标键仍为空，避免并发重复写。
        let still_empty = store
            .load(&target_key)
            .await
            .map(|c| c.is_empty())
            .unwrap_or(true);
        if still_empty {
            return store.save(&target_key, &ctx).await.is_ok();
        }
        return true;
    }
    false
}

/// 同步底层直聊的会话标题：主工作台/已存在历史会话记录走即时短标题 + 后台模型精炼，
/// 并保证主工作台记录绑定 `context_id`；无宿主记录的子会话直接推送临时标题给窗口流（不新建记录文件）。
pub(crate) fn sync_context_title(
    state: &Shared,
    agent_ref: &str,
    context_id: &str,
    text: &str,
    raw_before: usize,
) {
    let mut target_record = state
        .conversations
        .list()
        .into_iter()
        .find(|r| r.context_id.as_deref() == Some(context_id));

    // 主工作台会话第一次直聊时，把它的 context_id 绑定回主工作台 ConversationRecord。
    if target_record.is_none()
        && let Some(main_id) = state
            .config_snapshot()
            .workspace_main_conversation_id
            .filter(|id| state.conversations.get(id).is_some())
        && let Some(mut rec) = state.conversations.get(&main_id)
        && (rec.context_id.is_none() || rec.context_id.as_deref() == Some(context_id))
    {
        rec.context_id = Some(context_id.to_string());
        state.conversations.save_record(&rec);
        target_record = Some(rec);
    }

    if let Some(record) = target_record {
        let has_user = record.messages.iter().any(|m| m.role == "user");
        let is_first = !has_user && raw_before == 0;
        crate::title::trigger_on_first_send(state, &record.id, text, is_first);
    } else {
        let provisional = crate::title::provisional_title(text);
        state.context_channels.bind_agent(context_id, agent_ref);
        state
            .context_channels
            .emit(context_id, "title", json!({ "title": provisional }));
    }
}

/// 计算会话键的候选（主体，卡片 id）：本地卡用 infer 的 Bearer 主体，远端卡用
/// `peer:<peer_id>` 主体。
fn candidate_keys(state: &HostState, agent_ref: &str) -> Vec<(String, String)> {
    let local_principal = infer::local_principal_for_token(&state.infer_token);
    if let Some(card_id) = agent_ref.strip_prefix("local:") {
        return vec![(local_principal, card_id.to_string())];
    }
    if let Some(rest) = agent_ref.strip_prefix("peer:")
        && let Some((peer_id, card_id)) = rest.split_once('/')
    {
        return vec![(format!("peer:{peer_id}"), card_id.to_string())];
    }
    vec![(local_principal, agent_ref.to_string())]
}

/// 把原始上下文与频道实时状态合成一份 `ContextSnapshot` JSON。
fn compose_snapshot(
    state: &HostState,
    agent_ref: &str,
    context_id: &str,
    context: &core::Context,
    input: &SnapshotInput,
) -> Value {
    let messages = context.messages();
    // 回合进行中只取回合开始前的历史，再接流式缓冲：store 每完成一步就落一次盘，
    // 避免同一段助手内容重复出现。
    let slice = if input.running {
        let limit = input.base_raw_len.min(messages.len());
        &messages[..limit]
    } else {
        messages
    };
    let mut chat_messages = infer::context_view::messages_to_chat_json(slice);
    if let Some(live) = &input.live
        && !live.parts.is_empty()
        && (input.running || messages.len() <= input.base_raw_len)
        && let Ok(value) = serde_json::to_value(live)
    {
        chat_messages.push(value);
    }
    let config = state.config_snapshot().compact;
    let derived = core::compact::derive_state(messages);
    let view_tokens = core::compact::view_token_estimate(context, &config);
    let limit = config.model_context_limit.max(1) as f64;
    let blocks: Vec<Value> = derived
        .blocks
        .iter()
        .filter(|block| block.active)
        .map(|block| {
            json!({
                "block_id": block.block_id,
                "tier": block.tier.as_str(),
                "topic": block.topic,
                "summary": block.summary,
                "summary_preview": block.summary.chars().take(100).collect::<String>(),
                "folded_chars": block.folded_chars,
                "start_ref": core::compact::message_ref(block.start_idx),
                "end_ref": core::compact::message_ref(block.end_idx),
            })
        })
        .collect();
    scan_delegate_links_in_chat(state, context_id, &chat_messages);
    let task_running = state
        .infer_registry
        .get()
        .is_some_and(|registry| registry.shared().is_context_running(context_id));
    // 同一条上下文若同时有 `ConversationRecord` 视图（如主工作台），其未决审批一并计入。
    let record_pending: usize = state
        .conversations
        .list()
        .iter()
        .filter(|record| record.context_id.as_deref() == Some(context_id))
        .map(|record| state.pending.count_for_conversation(&record.id))
        .sum();
    json!({
        "agent_ref": agent_ref,
        "context_id": context_id,
        "messages": chat_messages,
        "compact": {
            "enabled": config.enabled,
            "model_context_limit": config.model_context_limit,
            "view_tokens_estimate": view_tokens,
            "usage_ratio": view_tokens as f64 / limit,
            "blocks": blocks,
        },
        "running": input.running || task_running,
        "pending_approvals": input.pending_approvals + record_pending,
    })
}

/// `GET /api/contexts/{context_id}?agent_ref=...`
async fn get_context(
    State(state): State<Shared>,
    Path(context_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let context_id = match path_context_id(&context_id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let agent_ref = match query_agent_ref(&query) {
        Ok(agent_ref) => agent_ref,
        Err(response) => return response,
    };
    let input = state.context_channels.snapshot_input(&context_id);
    let context = load_native_context(&state, &agent_ref, &context_id).await;
    let mut snapshot = compose_snapshot(&state, &agent_ref, &context_id, &context, &input);
    snapshot["seq"] = json!(input.seq);
    Json(snapshot).into_response()
}

/// `GET /api/contexts/{context_id}/events?agent_ref=...`：SSE 订阅。
async fn context_events(
    State(state): State<Shared>,
    Path(context_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let context_id = match path_context_id(&context_id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let agent_ref = match query_agent_ref(&query) {
        Ok(agent_ref) => agent_ref,
        Err(response) => return response,
    };
    // 先订阅再读 store：订阅与快照之间的事件会按 `seq` 由客户端过滤。
    let receiver = state.context_channels.subscribe(&context_id);
    let snapshot = build_snapshot(&state, &agent_ref, &context_id).await;
    let stream = context_event_stream(state, agent_ref, context_id, receiver, snapshot);
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

/// 把上下文频道转成 SSE 流：首帧 `snapshot`，其后转发增量；`Lagged` 时重发
/// 一帧 `snapshot` 自愈。
fn context_event_stream(
    state: Shared,
    agent_ref: String,
    context_id: String,
    receiver: tokio::sync::broadcast::Receiver<TurnEvent>,
    snapshot: Value,
) -> impl Stream<Item = Result<Event, Infallible>> {
    type State = (Phase, tokio::sync::broadcast::Receiver<TurnEvent>);
    enum Phase {
        First(Value),
        Live,
    }
    let state_shared = state;
    futures::stream::unfold(
        Some((Phase::First(snapshot), receiver)) as Option<State>,
        move |state| {
            let state_outer = Arc::clone(&state_shared);
            let agent_ref = agent_ref.clone();
            let context_id = context_id.clone();
            async move {
                let (phase, mut receiver) = state?;
                match phase {
                    Phase::First(value) => {
                        let data =
                            serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string());
                        let item = Ok(Event::default().event("snapshot").data(data));
                        Some((item, Some((Phase::Live, receiver))))
                    }
                    Phase::Live => match receiver.recv().await {
                        Ok(event) => {
                            let data = serde_json::to_string(&event.data)
                                .unwrap_or_else(|_| "{}".to_string());
                            let is_done = event.event == "done";
                            let item = Ok(Event::default().event(event.event).data(data));
                            let next = if is_done {
                                None
                            } else {
                                Some((Phase::Live, receiver))
                            };
                            Some((item, next))
                        }
                        // 落后丢事件时补一帧新快照自愈。
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let snapshot =
                                build_snapshot(&state_outer, &agent_ref, &context_id).await;
                            let data = serde_json::to_string(&snapshot)
                                .unwrap_or_else(|_| "{}".to_string());
                            let item = Ok(Event::default().event("snapshot").data(data));
                            Some((item, Some((Phase::Live, receiver))))
                        }
                        Err(_) => None,
                    },
                }
            }
        },
    )
}

/// 用给定原生上下文与频道当前状态拼一份 `ContextSnapshot` JSON（不含 `seq`）。
///
/// 供其他模块（主会话回合收尾）发 `snapshot` 事件复用，保持快照形状唯一。
pub fn snapshot_json(
    state: &HostState,
    agent_ref: &str,
    context_id: &str,
    context: &core::Context,
) -> Value {
    let input = state.context_channels.snapshot_input(context_id);
    compose_snapshot(state, agent_ref, context_id, context, &input)
}

/// 读会话库与频道状态拼一份 snapshot（含当前 `seq`）。
async fn build_snapshot(state: &HostState, agent_ref: &str, context_id: &str) -> Value {
    // 乐观一致性读：先读 store 再读频道状态，若读 store 期间频道又前进了（seq 变化）则重读，
    // 确保首帧 seq 与快照内容对应同一时刻，避免 seq 过滤丢掉刚落盘的回复。
    let mut chosen = state.context_channels.snapshot_input(context_id);
    let mut context = load_native_context(state, agent_ref, context_id).await;
    for _ in 0..4 {
        let before_seq = chosen.seq;
        context = load_native_context(state, agent_ref, context_id).await;
        let after = state.context_channels.snapshot_input(context_id);
        if after.seq == before_seq {
            chosen = after;
            break;
        }
        chosen = after;
    }
    let mut snapshot = compose_snapshot(state, agent_ref, context_id, &context, &chosen);
    if agent_ref.starts_with("peer:")
        && context.is_empty()
        && let Some(remote_msgs) = load_remote_messages(state, agent_ref, context_id).await
    {
        snapshot["messages"] = Value::Array(remote_msgs);
    }
    snapshot["seq"] = json!(chosen.seq);
    snapshot["context_id"] = json!(context_id);
    snapshot
}

/// 远端 `peer:` 会话历史：用远端 `ListTasks` 的用户提问与 response 产物拼成只读快照消息。
async fn load_remote_messages(
    state: &HostState,
    agent_ref: &str,
    context_id: &str,
) -> Option<Vec<Value>> {
    let dir = state.peer_directory.get()?;
    let principal = infer::local_principal_for_token(&state.infer_token);
    let conn = dir.resolve_remote_connection(agent_ref, &principal).await?;
    let client = core::a2a::client_from_card_with_client(
        &conn.card,
        conn.client.clone(),
        conn.bearer.as_deref(),
    )
    .await
    .ok()?;
    let req = ::a2a::ListTasksRequest {
        context_id: Some(context_id.to_string()),
        status: None,
        page_size: Some(100),
        page_token: None,
        history_length: None,
        status_timestamp_after: None,
        include_artifacts: Some(true),
        tenant: None,
    };
    let list = client.list_tasks(&req).await.ok()?;
    let mut out = Vec::new();
    for task in list.tasks {
        if let Some(history) = &task.history {
            for msg in history {
                if msg.role != ::a2a::Role::User {
                    continue;
                }
                let text = core::a2a::parts_text(&msg.parts);
                if text.trim().is_empty() {
                    continue;
                }
                out.push(json!({
                    "id": msg.message_id.clone(),
                    "role": "user",
                    "parts": [{ "type": "text", "text": text }],
                }));
            }
        }
        let mut body = String::new();
        if let Some(artifacts) = &task.artifacts {
            for art in artifacts {
                for part in &art.parts {
                    body.push_str(&core::a2a::parts_text(std::slice::from_ref(part)));
                }
            }
        }
        if body.trim().is_empty()
            && let Some(m) = &task.status.message
        {
            body = core::a2a::parts_text(&m.parts);
        }
        if !body.trim().is_empty() {
            out.push(json!({
                "id": format!("{}-reply", task.id),
                "role": "assistant",
                "parts": [{ "type": "text", "text": body }],
            }));
        }
    }
    Some(out)
}

/// `POST /api/contexts/{context_id}/chat`：在该底层上下文里直接续接一轮对话。
///
/// 后台跑流式回合并把增量写进该上下文的频道（HTTP 立即返回）；不写
/// `ConversationStore`、不新建任何 `ConversationRecord` 文件。
async fn context_chat(
    State(state): State<Shared>,
    Path(context_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let context_id = match path_context_id(&context_id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let raw_ref = body.get("agent_ref").and_then(Value::as_str).unwrap_or("");
    let agent_ref = match crate::windows::normalize_agent_ref(raw_ref) {
        Ok(agent_ref) => agent_ref,
        Err(error) => return bad_request(format!("agent_ref 不合法：{error}")),
    };
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return bad_request("消息不能为空");
    }
    let is_peer = agent_ref.starts_with("peer:");
    let card_id = agent_ref.strip_prefix("local:").unwrap_or("").to_string();
    // 上下文对应的作用域：按 `ctx:<hash>` 注册本机会话作用域，策略读当前激活策略集
    // （与主会话同一套，不升权），并记住它对应的底层上下文用于审批同步。
    let scope = state.ensure_context_scope(&context_id);
    state.context_channels.bind_agent(&context_id, &agent_ref);
    if !is_peer {
        let _ = ensure_context_seeded(&state, &agent_ref, &context_id).await;
    }
    let base_raw_len = load_native_context(&state, &agent_ref, &context_id)
        .await
        .len();
    let cancel = core::Cancel::new();
    let assistant_id = format!("msg-{}", state.next_call_id());
    if !state
        .context_channels
        .begin_turn(&context_id, cancel.clone(), assistant_id, base_raw_len)
    {
        // 模型输出中途收到新输入：优先作为 steer 插话投递给正在运行的推理回合（打断当前流并带插话继续），
        // 只有刚好没有运行中回合（竞态收尾）时才退回「正在回复」提示让前端重发。
        let steered = if !is_peer {
            state
                .infer_registry
                .get()
                .is_some_and(|r| r.shared().steer_context(&context_id, &text))
        } else {
            false
        };
        if steered {
            // 前端把当前半截流式缓冲落盘显示并追加这条插话气泡，随后推理循环会产生新的流与快照。
            state
                .context_channels
                .emit(&context_id, "steer", json!({ "text": text }));
            return Json(json!({ "ok": true, "steered": true })).into_response();
        }
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "该会话正在回复中" })),
        )
            .into_response();
    }
    // 远端子会话由对端 ACL 与工具策略约束，绝不把本机 scope token 注入给远端机器。
    let configs = if is_peer {
        Vec::new()
    } else {
        context_mcp_configs(&state, &scope)
    };
    if !is_peer {
        sync_context_title(&state, &agent_ref, &context_id, &text, base_raw_len);
    }
    let task_state = Arc::clone(&state);
    let task_context = context_id.clone();
    let task_agent = agent_ref.clone();
    let card = card_id.to_string();
    tokio::spawn(async move {
        run_context_turn(
            task_state,
            task_context,
            task_agent,
            card,
            text,
            configs,
            cancel,
        )
        .await;
    });
    Json(json!({ "ok": true })).into_response()
}

/// 上下文直聊下发给 infer 的 `iris.mcp` 列表（宿主聚合端点 + 可选浏览器端点）。
pub(crate) fn context_mcp_configs(
    state: &HostState,
    scope: &crate::scope::ScopeSnapshot,
) -> Vec<core::McpConfig> {
    let mut configs = vec![core::McpConfig {
        name: "iris-host".to_string(),
        url: Some(format!("{}/api/mcp", state.base_url)),
        authorization: Some(format!("Bearer {}", scope.token)),
        ..core::McpConfig::default()
    }];
    if scope.is_local_conversation
        && crate::browser::BROWSER_TOOL_NAMES.iter().any(|tool| {
            state.scope_registry.policy_for_token(&scope.token, tool)
                != Some(crate::policy::PolicyValue::Off)
        })
    {
        configs.push(core::McpConfig {
            name: "browser".to_string(),
            url: Some(format!("{}/api/browser/mcp", state.base_url)),
            authorization: Some(format!("Bearer {}", scope.token)),
            ..core::McpConfig::default()
        });
    }
    configs
}

/// 在指定底层上下文里跑一轮 A2A 流式回合，把增量写进该上下文的频道。
async fn run_context_turn(
    state: Shared,
    context_id: String,
    agent_ref: String,
    card_id: String,
    text: String,
    configs: Vec<core::McpConfig>,
    cancel: core::Cancel,
) {
    let outcome = if agent_ref.starts_with("peer:") {
        call_remote_context_agent(
            &state,
            &context_id,
            &agent_ref,
            text.clone(),
            cancel.clone(),
        )
        .await
    } else {
        call_context_agent(
            &state,
            &context_id,
            &agent_ref,
            &card_id,
            &text,
            &configs,
            cancel.clone(),
        )
        .await
    };
    // `Completed` 终态先于最后一次会话落盘发出：短暂等会话库追上再收尾快照，
    // 避免收尾快照瞬间丢掉最后一段答案。
    if !cancel.is_cancelled() && outcome.is_ok() {
        let base_raw_len = state
            .context_channels
            .snapshot_input(&context_id)
            .base_raw_len;
        for _ in 0..40 {
            if load_native_context(&state, &agent_ref, &context_id)
                .await
                .len()
                > base_raw_len
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    state.context_channels.finish_turn(&context_id, false);
    // 失败（例如该上下文正被主会话的 delegate 占用）先发一条提示文本事件。
    if let Err(error) = &outcome {
        state.context_channels.emit(
            &context_id,
            "error",
            json!({ "message": format!("该会话这一轮没有完成：{error}") }),
        );
    }
    // 回合收尾对齐：发一帧新快照（含最新消息与运行态）再发 done。
    let snapshot = build_snapshot(&state, &agent_ref, &context_id).await;
    state
        .context_channels
        .emit(&context_id, "snapshot", snapshot);
    let mut done = json!({ "context_id": context_id });
    if cancel.is_cancelled() {
        done["cancelled"] = json!(true);
    }
    if let Err(error) = &outcome {
        done["error"] = json!(error);
    }
    state.context_channels.emit(&context_id, "done", done);
}

/// 向本机卡的该上下文发一条流式 A2A 消息并消费流。
async fn call_context_agent(
    state: &Arc<HostState>,
    context_id: &str,
    _agent_ref: &str,
    card_id: &str,
    text: &str,
    configs: &[core::McpConfig],
    cancel: core::Cancel,
) -> Result<(), String> {
    let url = format!("{}/infer/agents/{card_id}", state.base_url);
    let card = core::a2a::resolve_card(&url, Some(&state.infer_token))
        .await
        .map_err(|error| format!("读取卡片失败：{error}"))?;
    let client = core::a2a::client_from_card(&card, Some(&state.infer_token))
        .await
        .map_err(|error| format!("建立 A2A 客户端失败：{error}"))?;
    execute_context_call(
        state,
        context_id,
        &card,
        Arc::new(client),
        text.to_string(),
        configs,
        cancel,
        TargetKind::Local,
    )
    .await
}

/// 远端 `peer:<peer_id>/<card_id>` 子会话直聊：通过已配对目录解析出站连接，续接远端 `context_id`。
/// 不携带本机 `iris.mcp` 凭据（权限由对端 ACL 与工具策略约束）。
async fn call_remote_context_agent(
    state: &Arc<HostState>,
    context_id: &str,
    agent_ref: &str,
    text: String,
    cancel: core::Cancel,
) -> Result<(), String> {
    let Some(dir) = state.peer_directory.get() else {
        return Err("本机未启用远端设备目录，无法直连远端子会话".to_string());
    };
    let principal = infer::local_principal_for_token(&state.infer_token);
    let Some(conn) = dir.resolve_remote_connection(agent_ref, &principal).await else {
        return Err("未找到已配对的远端目标或无法建立连接（可能未配对或已解绑）".to_string());
    };
    let client = core::a2a::client_from_card_with_client(
        &conn.card,
        conn.client.clone(),
        conn.bearer.as_deref(),
    )
    .await
    .map_err(|error| format!("建立远端 A2A 客户端失败：{error}"))?;
    execute_context_call(
        state,
        context_id,
        &conn.card,
        Arc::new(client),
        text,
        &[],
        cancel,
        TargetKind::RemotePeer,
    )
    .await
}

/// 直聊目标种类：本机本地卡 / 远端对端卡（决定能否注入 A2UI 临时系统提示词）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Local,
    RemotePeer,
}

#[allow(clippy::too_many_arguments)]
async fn execute_context_call(
    state: &Arc<HostState>,
    context_id: &str,
    card: &::a2a::AgentCard,
    client: Arc<a2a_client::A2AClient<Box<dyn a2a_client::Transport>>>,
    text: String,
    configs: &[core::McpConfig],
    cancel: core::Cancel,
    target_kind: TargetKind,
) -> Result<(), String> {
    let mut metadata = HashMap::new();
    if !configs.is_empty() {
        metadata.insert(
            core::protocol::META_MCP.to_string(),
            serde_json::to_value(configs).unwrap_or_default(),
        );
    }
    if let Some(instructions) =
        crate::ui_workspace::prompt_instructions(state, target_kind == TargetKind::Local)
    {
        metadata.insert(
            core::protocol::META_SYSTEM_INSTRUCTIONS.to_string(),
            Value::String(instructions),
        );
    }
    let mut message = ::a2a::Message::new(::a2a::Role::User, vec![::a2a::Part::text(text)]);
    message.context_id = Some(context_id.to_string());
    let call = core::a2a::Call::new(message)
        .streaming(card.capabilities.streaming == Some(true))
        .metadata(Some(metadata))
        .cancel(cancel.clone());
    let mut emit = {
        let state = Arc::clone(state);
        let context_id = context_id.to_string();
        move |update: core::a2a::Update| match update {
            core::a2a::Update::Text(delta) => {
                state
                    .context_channels
                    .push_text(&context_id, "text", &delta);
                state
                    .context_channels
                    .emit(&context_id, "text", json!({ "delta": delta }));
            }
            core::a2a::Update::Reasoning(delta) => {
                state
                    .context_channels
                    .push_text(&context_id, "reasoning", &delta);
                state
                    .context_channels
                    .emit(&context_id, "reasoning", json!({ "delta": delta }));
            }
            core::a2a::Update::Replace(text) => {
                state
                    .context_channels
                    .replace_text(&context_id, "text", text.clone());
                state
                    .context_channels
                    .emit(&context_id, "text", json!({ "delta": "" }));
                state
                    .context_channels
                    .emit_snapshot(&context_id, |_| json!({}));
                let _ = text;
            }
            core::a2a::Update::ReplaceReasoning(text) => {
                state
                    .context_channels
                    .replace_text(&context_id, "reasoning", text);
                state
                    .context_channels
                    .emit_snapshot(&context_id, |_| json!({}));
            }
            core::a2a::Update::Progress(_) => {}
        }
    };
    let mut emitter = core::a2a::Emitter::new(card.capabilities.streaming == Some(true), &mut emit);
    let result = core::a2a::call(&client, call, |event| {
        emitter.apply(event);
        if let ::a2a::StreamResponse::StatusUpdate(update) = event
            && let Some(metadata) = &update.metadata
            && let Some(tool_event) = metadata.get(core::protocol::META_TOOL_EVENT)
        {
            record_context_tool_event(state, context_id, tool_event);
        }
    })
    .await;
    match result {
        Ok(_reply) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// 把 infer 原生工具事件（`delegate` / `agent_list` / 折叠工具）折成该上下文的
/// `tool` 事件与流式助手片段。
pub fn record_context_tool_event(state: &HostState, context_id: &str, event: &Value) {
    track_delegate_link(state, context_id, event);
    let id = event
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("native")
        .to_string();
    let name = event
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string();
    let state_name = event.get("state").and_then(Value::as_str).unwrap_or("");
    let ui_state = match state_name {
        "input-available" => ToolState::InputAvailable,
        "approval-requested" => ToolState::ApprovalRequested,
        "output-available" => ToolState::OutputAvailable,
        "output-error" => ToolState::OutputError,
        "output-denied" => ToolState::OutputDenied,
        _ => return,
    };
    let input = event.get("input").cloned();
    let output = event.get("output").cloned();
    let error_text = event
        .get("errorText")
        .and_then(Value::as_str)
        .map(str::to_string);
    state.context_channels.upsert_tool(
        context_id,
        &id,
        crate::conversations::ToolUpdate {
            name: Some(name.clone()),
            input: input.clone(),
            state: Some(ui_state),
            output: output.clone(),
            error_text: error_text.clone(),
            ..Default::default()
        },
    );
    let mut payload = json!({
        "id": id,
        "name": name,
        "state": state_name,
    });
    if let Some(input) = input {
        payload["input"] = input;
    }
    if let Some(output) = output {
        payload["output"] = output;
    }
    if let Some(error_text) = error_text {
        payload["errorText"] = Value::String(error_text);
    }
    state.context_channels.emit(context_id, "tool", payload);
}

/// `POST /api/contexts/{context_id}/cancel`：取消该上下文当前活跃回合。
async fn context_cancel(
    State(state): State<Shared>,
    Path(context_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let context_id = match path_context_id(&context_id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let raw_ref = body.get("agent_ref").and_then(Value::as_str).unwrap_or("");
    let agent_ref = if raw_ref.trim().is_empty() {
        state.context_channels.agent_ref(&context_id)
    } else {
        match crate::windows::normalize_agent_ref(raw_ref) {
            Ok(agent_ref) => Some(agent_ref),
            Err(error) => return bad_request(format!("agent_ref 不合法：{error}")),
        }
    };
    state.context_channels.abort_turn(&context_id);
    if let Some(registry) = state.infer_registry.get() {
        registry.shared().cancel_context(&context_id);
    }
    // 远端卡（以及本机卡的未终态任务）：按 `ListTasks(context_id)` 找出来逐个取消。
    if let Some(ref_name) = agent_ref.as_deref() {
        if let Some(card_id) = ref_name.strip_prefix("local:") {
            cancel_context_tasks(&state, card_id, &context_id).await;
        } else if ref_name.starts_with("peer:") {
            cancel_remote_context_tasks(&state, ref_name, &context_id).await;
        }
    }
    Json(json!({ "ok": true })).into_response()
}

/// 按 `context_id` 查出该上下文里的非终态任务并逐个 `CancelTask`（尽力而为）。
async fn cancel_context_tasks(state: &HostState, card_id: &str, context_id: &str) {
    let url = format!("{}/infer/agents/{card_id}", state.base_url);
    let Ok(card) = core::a2a::resolve_card(&url, Some(&state.infer_token)).await else {
        return;
    };
    let Ok(client) = core::a2a::client_from_card(&card, Some(&state.infer_token)).await else {
        return;
    };
    cancel_tasks_with_client(&client, context_id).await;
}

async fn cancel_remote_context_tasks(state: &HostState, agent_ref: &str, context_id: &str) {
    let Some(dir) = state.peer_directory.get() else {
        return;
    };
    let principal = infer::local_principal_for_token(&state.infer_token);
    let Some(conn) = dir.resolve_remote_connection(agent_ref, &principal).await else {
        return;
    };
    let Ok(client) = core::a2a::client_from_card_with_client(
        &conn.card,
        conn.client.clone(),
        conn.bearer.as_deref(),
    )
    .await
    else {
        return;
    };
    cancel_tasks_with_client(&client, context_id).await;
}

async fn cancel_tasks_with_client(
    client: &a2a_client::A2AClient<Box<dyn a2a_client::Transport>>,
    context_id: &str,
) {
    let request = ::a2a::ListTasksRequest {
        context_id: Some(context_id.to_string()),
        status: None,
        page_size: Some(50),
        page_token: None,
        history_length: None,
        status_timestamp_after: None,
        include_artifacts: None,
        tenant: None,
    };
    let Ok(list) = client.list_tasks(&request).await else {
        return;
    };
    for task in list.tasks {
        if task.status.state.is_terminal() {
            continue;
        }
        let cancel = ::a2a::CancelTaskRequest {
            id: task.id.clone(),
            metadata: None,
            tenant: None,
        };
        let _ = client.cancel_task(&cancel).await;
    }
}

/// `GET /api/contexts/{context_id}/compact/{block_id}?agent_ref=...`：只读取块原文。
async fn get_context_block(
    State(state): State<Shared>,
    Path((context_id, block_id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let context_id = match path_context_id(&context_id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let agent_ref = match query_agent_ref(&query) {
        Ok(agent_ref) => agent_ref,
        Err(response) => return response,
    };
    let block_id = block_id.trim().to_string();
    if block_id.is_empty() {
        return bad_request("block_id 不能为空");
    }
    let context = load_native_context(&state, &agent_ref, &context_id).await;
    let Some((block, messages)) = core::compact::compact_block_messages(&context, &block_id) else {
        return not_found(format!("折叠块不存在：{block_id}"));
    };
    Json(json!({
        "block_id": block.block_id,
        "topic": block.topic,
        "summary": block.summary,
        "messages": infer::context_view::messages_to_chat_json(&messages),
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::body::Body;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    use super::*;
    use crate::windows::{OpenOutcome, WindowManager};

    /// 内存窗口管理器替身：验证路由幂等与 label，不碰任何 GUI。
    #[derive(Default)]
    struct MockWindowManager {
        windows: Mutex<Vec<WindowInfo>>,
        focused: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl WindowManager for MockWindowManager {
        async fn open_or_focus(&self, target: &SessionRef) -> Result<OpenOutcome, String> {
            let label = target.label();
            let mut windows = self.windows.lock().unwrap();
            if windows.iter().any(|window| window.label == label) {
                self.focused.lock().unwrap().push(label.clone());
                return Ok(OpenOutcome {
                    label,
                    created: false,
                });
            }
            windows.push(WindowInfo {
                label: label.clone(),
                agent_ref: target.agent_ref.clone(),
                context_id: target.context_id.clone(),
            });
            Ok(OpenOutcome {
                label,
                created: true,
            })
        }

        async fn focus(&self, label: &str, open: Option<&SessionRef>) -> Result<(), String> {
            if let Some(target) = open {
                self.focused
                    .lock()
                    .unwrap()
                    .push(format!("{label}:{}", target.label()));
                return Ok(());
            }
            if label == crate::windows::MAIN_WINDOW_LABEL
                || self
                    .windows
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|window| window.label == label)
            {
                self.focused.lock().unwrap().push(label.to_string());
                return Ok(());
            }
            Err(format!("窗口不存在：{label}"))
        }

        async fn close(&self, label: &str) -> Result<bool, String> {
            let mut windows = self.windows.lock().unwrap();
            let before = windows.len();
            windows.retain(|window| window.label != label);
            Ok(windows.len() != before)
        }

        async fn list(&self) -> Vec<WindowInfo> {
            self.windows.lock().unwrap().clone()
        }

        async fn is_open(&self, label: &str) -> bool {
            label == crate::windows::MAIN_WINDOW_LABEL
                || self
                    .windows
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|window| window.label == label)
        }
    }

    async fn test_state(with_manager: bool) -> (std::path::PathBuf, Arc<HostState>) {
        let dir = std::env::temp_dir().join(format!(
            "iris-context-api-test-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            if with_manager { "m" } else { "h" }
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
        let store = core::store::SessionStore::open(dir.join("infer/infer.db"))
            .await
            .unwrap();
        state.set_session_store(store);
        if with_manager {
            state.set_window_manager_slot(crate::windows::manager_slot(Arc::new(
                MockWindowManager::default(),
            )));
        }
        (dir, state)
    }

    async fn call(
        state: Arc<HostState>,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let app = crate::api::router(state);
        let mut builder = Request::builder().method(method).uri(uri);
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let request = builder
            .body(match body {
                Some(body) => Body::from(body.to_string()),
                None => Body::empty(),
            })
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    #[tokio::test]
    async fn 工作台自动确定并持久化主会话() {
        let (dir, state) = test_state(false).await;
        // 默认库里已有一条「新对话」（local:iris），优先沿用它。
        let existing = state.conversations.list()[0].id.clone();
        let (status, workspace) =
            call(Arc::clone(&state), Method::GET, "/api/workspace", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(workspace["main_conversation_id"], json!(existing));
        assert_eq!(workspace["compact"]["enabled"], json!(true));
        assert_eq!(workspace["compact"]["model_context_limit"], json!(128_000));
        assert_eq!(workspace["open_windows"], json!([]));
        // 落盘：重读 config.json 仍是这个 id。
        let reloaded = crate::config::load(&dir);
        assert_eq!(
            reloaded.workspace_main_conversation_id.as_deref(),
            Some(existing.as_str())
        );
        // 记住的会话被删掉后会重新挑一条并更新。
        state.conversations.delete(&existing);
        let (_, workspace) = call(Arc::clone(&state), Method::GET, "/api/workspace", None).await;
        let next = workspace["main_conversation_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(next, existing);
        assert!(state.conversations.get(&next).is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn 折叠配置_put_保存并同步到推理运行时() {
        let (dir, state) = test_state(false).await;
        // 装一份最小 infer registry，验证 shared.set_compact_config 被同步。
        let registry = crate::host::open_test_registry(&dir).await;
        let shared = registry.shared();
        let _ = state.infer_registry.set(registry);

        let (status, response) = call(
            Arc::clone(&state),
            Method::PUT,
            "/api/workspace/compact",
            Some(json!({"enabled": false, "model_context_limit": 64_000})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "响应：{response}");
        assert_eq!(response["ok"], json!(true));
        assert_eq!(response["compact"]["enabled"], json!(false));
        assert_eq!(response["compact"]["model_context_limit"], json!(64_000));
        // 未传的字段保持原值（部分更新）。
        assert_eq!(response["compact"]["nudge_start_ratio"], json!(0.45));
        assert!(!state.config_snapshot().compact.enabled);
        assert!(!shared.compact_config().enabled, "推理运行时同步");
        assert_eq!(shared.compact_config().model_context_limit, 64_000);
        assert!(!crate::config::load(&dir).compact.enabled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn 无头模式窗口接口返回_501_与空列表() {
        let (dir, state) = test_state(false).await;
        let (status, list) = call(Arc::clone(&state), Method::GET, "/api/windows", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list, json!({"windows": [], "main_open": false}));

        let (status, error) = call(
            Arc::clone(&state),
            Method::POST,
            "/api/windows",
            Some(json!({"agent_ref": "local:iris", "context_id": "ctx-1"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert!(error["error"].as_str().unwrap().contains("无头模式"));

        let (status, _) = call(
            Arc::clone(&state),
            Method::POST,
            "/api/windows/focus",
            Some(json!({"label": "main"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);

        // 参数非法优先于无头判断：非法 context_id 仍先 400。
        let (status, _) = call(
            Arc::clone(&state),
            Method::POST,
            "/api/windows",
            Some(json!({"agent_ref": "local:iris", "context_id": ""})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(
            Arc::clone(&state),
            Method::POST,
            "/api/windows",
            Some(json!({"agent_ref": "", "context_id": "ctx-1"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn 窗口_post_同会话幂等聚焦且第二次_created_为_false() {
        let (dir, state) = test_state(true).await;
        let body = json!({"agent_ref": "iris", "context_id": "ctx-win"});
        let (status, first) = call(
            Arc::clone(&state),
            Method::POST,
            "/api/windows",
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "首次：{first}");
        assert_eq!(first["created"], json!(true));
        assert_eq!(first["agent_ref"], json!("local:iris"));
        assert_eq!(first["context_id"], json!("ctx-win"));
        let label = first["label"].as_str().unwrap().to_string();
        assert_eq!(label, crate::windows::window_label("local:iris", "ctx-win"));

        let (status, second) = call(
            Arc::clone(&state),
            Method::POST,
            "/api/windows",
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(second["created"], json!(false), "重复打开只聚焦不新建");
        assert_eq!(second["label"], json!(label));

        let (status, list) = call(Arc::clone(&state), Method::GET, "/api/windows", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list["windows"].as_array().unwrap().len(), 1);
        assert_eq!(list["main_open"], json!(true));

        // 聚焦已有窗口并带 open：记入 window_directives。
        let (status, _) = call(
            Arc::clone(&state),
            Method::POST,
            "/api/windows/focus",
            Some(json!({
                "label": label,
                "open": {"agent_ref": "local:iris", "context_id": "ctx-win-2"},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, workspace) = call(Arc::clone(&state), Method::GET, "/api/workspace", None).await;
        let directives = workspace["window_directives"].as_array().unwrap();
        assert_eq!(directives.len(), 1);
        assert_eq!(directives[0]["label"], json!(label));
        assert_eq!(directives[0]["context_id"], json!("ctx-win-2"));
        assert!(directives[0]["seq"].as_u64().unwrap() >= 1);
        assert_eq!(workspace["open_windows"][0]["label"], json!(label));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn 上下文快照把会话库消息转成界面消息并带折叠块() {
        let (dir, state) = test_state(false).await;
        // 往 infer 会话库里写一段带工具调用与结果、以及 compress 结果的原生上下文。
        let principal = infer::local_principal_for_token(&state.infer_token);
        let key = infer::session_key(&principal, "iris", "ctx-snap");
        let store = state.session_store.get().unwrap().clone();
        let fs_output = json!({"items": ["a.txt"]}).to_string();
        let compress_output = json!({
            "ok": true,
            "blocks": [{
                "block_id": "b1",
                "tier": 1,
                "topic": "查目录",
                "covered_indices": [1, 2, 3],
                "direct_block_ids": [],
                "superseded_block_ids": [],
                "folded_chars": 2048
            }],
            "errors": [],
            "warnings": []
        })
        .to_string();
        let context = infer::context_view::context_from_json(vec![
            json!({"role": "system", "content": "系统提示"}),
            json!({"role": "user", "content": [{"type": "text", "text": "查一下目录"}]}),
            json!({"role": "assistant", "content": [
                {"type": "text", "text": "我来查"},
                {
                    "type": "toolcall",
                    "id": {"provider": "call_snap"},
                    "function": {"name": "local_fs_list", "arguments": {"path": "."}}
                }
            ]}),
            json!({"role": "user", "content": [{
                "type": "toolresult",
                "call": {"provider": "call_snap"},
                "name": "local_fs_list",
                "content": [{"type": "text", "text": fs_output}]
            }]}),
            json!({"role": "assistant", "content": [
                {
                    "type": "toolcall",
                    "id": {"provider": "call_cmp"},
                    "function": {"name": "compress", "arguments": {"topic": "查目录", "summary": "s"}}
                }
            ]}),
            json!({"role": "user", "content": [{
                "type": "toolresult",
                "call": {"provider": "call_cmp"},
                "name": "compress",
                "content": [{"type": "text", "text": compress_output}]
            }]}),
        ])
        .await
        .unwrap();
        store.save(&key, &context).await.unwrap();

        let (status, snapshot) = call(
            Arc::clone(&state),
            Method::GET,
            "/api/contexts/ctx-snap?agent_ref=local:iris",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "快照：{snapshot}");
        assert_eq!(snapshot["agent_ref"], json!("local:iris"));
        assert_eq!(snapshot["context_id"], json!("ctx-snap"));
        assert_eq!(snapshot["running"], json!(false));
        let messages = snapshot["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["parts"][0]["text"], "查一下目录");
        let tool_part = messages[1]["parts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|part| part["type"] == "tool" && part["id"] == "call_snap")
            .expect("工具片段存在");
        assert_eq!(tool_part["state"], "output-available");
        assert_eq!(tool_part["output"]["items"][0], "a.txt");
        assert_eq!(tool_part["name"], "local_fs_list");
        assert_eq!(snapshot["compact"]["enabled"], json!(true));
        assert!(snapshot["compact"]["usage_ratio"].as_f64().unwrap() > 0.0);

        // 空上下文返回 200 空消息（不 404）。
        let (status, empty) = call(
            Arc::clone(&state),
            Method::GET,
            "/api/contexts/ctx-missing?agent_ref=local:iris",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(empty["messages"], json!([]));
        // 缺 agent_ref 参数：400。
        let (status, _) = call(
            Arc::clone(&state),
            Method::GET,
            "/api/contexts/ctx-snap",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // 远端 peer 不 panic。
        let (status, peer) = call(
            Arc::clone(&state),
            Method::GET,
            "/api/contexts/ctx-peer?agent_ref=peer:abc/card",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(peer["messages"], json!([]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn 事件流首帧为快照且_seq_严格递增_重连拿到新快照() {
        use futures::StreamExt;

        let (dir, state) = test_state(false).await;
        let app = crate::api::router(Arc::clone(&state));
        let request = Request::builder()
            .uri("/api/contexts/ctx-sse/events?agent_ref=local:iris")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        let read_event = |chunk: &[u8]| -> String { String::from_utf8_lossy(chunk).to_string() };
        // 首帧 snapshot。
        let first = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("首帧超时")
            .expect("流未结束")
            .unwrap();
        let text = read_event(&first);
        assert!(
            text.contains("event: snapshot"),
            "首帧应是 snapshot：{text}"
        );
        assert!(text.contains("\"seq\":"), "首帧带 seq：{text}");

        // 广播两条事件后再读：seq 严格递增。
        let seq1 = state
            .context_channels
            .emit("ctx-sse", "text", json!({"delta": "第一句"}));
        let seq2 = state
            .context_channels
            .emit("ctx-sse", "text", json!({"delta": "第二句"}));
        assert!(seq2 > seq1);
        let second = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("第二条超时")
            .expect("流未结束")
            .unwrap();
        let text = read_event(&second);
        assert!(text.contains("event: text"), "{text}");
        assert!(text.contains("\"seq\":1"), "首条广播序号为 1：{text}");
        assert!(text.contains("ctx-sse"), "带 context_id：{text}");
        let third = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("第三条超时")
            .expect("流未结束")
            .unwrap();
        let text = read_event(&third);
        assert!(text.contains("\"seq\":2"), "seq 严格递增：{text}");
        assert!(text.contains("第二句"), "{text}");

        // 重连：新连接再收一帧 snapshot，seq 不倒退。
        let app = crate::api::router(Arc::clone(&state));
        let request = Request::builder()
            .uri("/api/contexts/ctx-sse/events?agent_ref=local:iris")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let mut reconnected = response.into_body().into_data_stream();
        let first = tokio::time::timeout(Duration::from_secs(5), reconnected.next())
            .await
            .expect("重连首帧超时")
            .expect("重连流未结束")
            .unwrap();
        let text = read_event(&first);
        assert!(
            text.contains("event: snapshot"),
            "重连首帧也是 snapshot：{text}"
        );
        assert!(text.contains("\"seq\":2"), "seq 与当前一致：{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn 上下文直聊进行中返回_409_且不新建会话记录() {
        let (dir, state) = test_state(false).await;
        let before: Vec<_> = std::fs::read_dir(dir.join("conversations"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        // 模拟该上下文已有活跃回合。
        let busy_cancel = core::Cancel::new();
        assert!(state.context_channels.begin_turn(
            "ctx-busy",
            busy_cancel.clone(),
            "msg-1".to_string(),
            0
        ));
        let (status, error) = call(
            Arc::clone(&state),
            Method::POST,
            "/api/contexts/ctx-busy/chat",
            Some(json!({"agent_ref": "local:iris", "text": "你好"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(error["error"].as_str().unwrap().contains("正在回复"));
        // 空文本 / 非法 agent_ref 都是 400。
        let (status, _) = call(
            Arc::clone(&state),
            Method::POST,
            "/api/contexts/ctx-free/chat",
            Some(json!({"agent_ref": "local:iris", "text": "  "})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(
            Arc::clone(&state),
            Method::POST,
            "/api/contexts/ctx-free/chat",
            Some(json!({"agent_ref": "", "text": "hi"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let after: Vec<_> = std::fs::read_dir(dir.join("conversations"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(
            before.len(),
            after.len(),
            "直聊不新建 ConversationRecord 文件"
        );
        assert_eq!(state.conversations.list().len(), 1);
        // 取消不 panic，返回 ok。
        let (status, response) = call(
            Arc::clone(&state),
            Method::POST,
            "/api/contexts/ctx-busy/cancel",
            Some(json!({"agent_ref": "local:iris"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["ok"], json!(true));
        assert!(
            busy_cancel.is_cancelled(),
            "取消接口应停掉活跃回合的取消令牌"
        );
        state.context_channels.finish_turn("ctx-busy", true);
        assert!(!state.context_channels.running("ctx-busy"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn 上下文直聊立即_200_并在频道广播快照与_done() {
        let (dir, state) = test_state(false).await;
        let mut receiver = state.context_channels.subscribe("ctx-live");
        let (status, response) = call(
            Arc::clone(&state),
            Method::POST,
            "/api/contexts/ctx-live/chat",
            Some(json!({"agent_ref": "local:iris", "text": "你好"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "响应：{response}");
        assert_eq!(response["ok"], json!(true));
        // 后台回合因为连不上 infer 会失败，但频道仍会收到 snapshot + done（带 error）。
        let mut saw_done = false;
        let mut saw_snapshot = false;
        for _ in 0..50 {
            match tokio::time::timeout(Duration::from_millis(500), receiver.recv()).await {
                Ok(Ok(event)) => {
                    assert!(event.data["seq"].as_u64().is_some());
                    assert_eq!(event.data["context_id"], "ctx-live");
                    if event.event == "snapshot" {
                        saw_snapshot = true;
                    }
                    if event.event == "done" {
                        assert!(
                            event.data.get("error").is_some(),
                            "应带错误说明：{:?}",
                            event.data
                        );
                        saw_done = true;
                        break;
                    }
                }
                _ => break,
            }
        }
        assert!(saw_snapshot, "收尾应发新快照");
        assert!(saw_done, "收尾应发 done");
        assert!(
            !state.context_channels.running("ctx-live"),
            "回合结束后运行态清掉"
        );
        // 上下文作用域已注册：`ctx:<hash>`，不会与 `cv_...` 会话 id 撞。
        let scope = state.ensure_context_scope("ctx-live");
        assert!(scope.is_local_conversation, "直聊作用域走本机默认策略集");
        assert!(
            !state
                .conversations
                .list()
                .iter()
                .any(|record| record.id == scope.conversation_id),
            "作用域会话 id 不与 ConversationRecord id 冲突"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn 块原文接口无块返回_404() {
        let (dir, state) = test_state(false).await;
        let (status, error) = call(
            Arc::clone(&state),
            Method::GET,
            "/api/contexts/ctx-block/compact/b9?agent_ref=local:iris",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(error["error"].as_str().unwrap().contains("b9"));
        let _ = std::fs::remove_dir_all(dir);
    }
    #[tokio::test]
    async fn 跨主体轮换后窗口仍能读到原上下文且播种后续写同一键() {
        let (dir, state) = test_state(false).await;
        let store = state.session_store.get().unwrap().clone();
        let context_id = "ctx-restart-preserve-1";
        // 1. 模拟「重启前」在旧 token 主体（或本机 UDS uid:1000 主体）下存的会话历史。
        let old_principal = infer::local_principal_for_token("old-random-token-before-restart");
        let old_key = infer::session_key(&old_principal, "iris", context_id);
        let old_ctx = infer::context_view::context_from_json(vec![
            json!({"role": "user", "content": [{"type": "text", "text": "原会话第一问：记住暗号蓝鲸42号"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "原会话第一答：好的，已记住暗号蓝鲸42号"}]}),
        ])
        .await
        .unwrap();
        store.save(&old_key, &old_ctx).await.unwrap();

        // 2. 当前进程主体（新 token）直接按 session_key 查是空的——这就是之前新窗口显示新会话的原因。
        let cur_principal = infer::local_principal_for_token(&state.infer_token);
        let cur_key = infer::session_key(&cur_principal, "iris", context_id);
        assert!(store.load(&cur_key).await.unwrap().is_empty());

        // 3. 修复后：load_native_context 跨主体找回原历史。
        let loaded = load_native_context(&state, "local:iris", context_id).await;
        assert_eq!(loaded.len(), 2, "快照应能读到旧主体的原上下文");
        assert!(
            !find_context_across_principals(&state, "local:iris", context_id)
                .await
                .is_none()
        );

        // 4. 播种后当前主体会话键下已有完整历史，后续直聊原地续写同一上下文。
        assert!(ensure_context_seeded(&state, "local:iris", context_id).await);
        let seeded = store.load(&cur_key).await.unwrap();
        assert_eq!(seeded.len(), 2, "当前主体会话键下已播种原上下文");
        // 原旧键未被破坏或删除。
        assert_eq!(store.load(&old_key).await.unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn 主工作台默认标题可被首次直聊自动改名且绑定上下文() {
        let (dir, state) = test_state(false).await;
        let rec = state.conversations.create("local:iris", "主工作台");
        let mut cfg = state.config_snapshot();
        cfg.workspace_main_conversation_id = Some(rec.id.clone());
        state.save_config(cfg).unwrap();

        sync_context_title(
            &state,
            "local:iris",
            "ctx-title-auto-1",
            "帮我排查登录接口偶发 401 的问题",
            0,
        );
        let updated = state.conversations.get(&rec.id).unwrap();
        assert_eq!(
            updated.context_id.as_deref(),
            Some("ctx-title-auto-1"),
            "主工作台记录应绑定底层 context_id"
        );
        assert_ne!(
            updated.title, "主工作台",
            "默认主工作台标题应被即时标题替换"
        );
        assert!(
            updated.title.contains("登录接口") || updated.title.contains("帮我排查"),
            "临时标题取自首条消息: {}",
            updated.title
        );

        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod delegate_link_tests {
    use super::delegate_links_from_chat;
    use serde_json::json;

    #[test]
    fn extracts_child_context_from_output_or_early_input() {
        let messages = vec![json!({
            "role": "assistant",
            "parts": [
                {"type": "text", "text": "我来派一个子代理"},
                {
                    "type": "tool",
                    "name": "delegate",
                    "input": {"target": "local:iris", "message": "找雪山图"},
                    "output": {"context_id": "child-1", "agent_ref": "local:iris"}
                },
                {
                    "type": "tool",
                    "name": "delegate",
                    "input": {"target": "local:iris", "message": "运行中的委派", "context_id": "child-2"}
                },
                {
                    "type": "tool",
                    "name": "delegate",
                    "input": {"target": "local:iris"},
                    "output": {"context_id": "parent-1"}
                }
            ]
        })];
        let found = delegate_links_from_chat("parent-1", &messages);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].0, "child-1");
        assert_eq!(found[0].2, "找雪山图");
        assert_eq!(found[1].0, "child-2");
    }
}
