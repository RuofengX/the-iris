//! `/api/ui/*` 界面主题与 A2UI 主工作区 HTTP / SSE 接口。
//!
//! 路由挂在 `api::router` 内，随宿主 `/api` 层统一经过 `api_guard`
//! （回环 Host、CSRF Origin / Sec-Fetch-Site 与 JSON Content-Type 检查）。

use std::convert::Infallible;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::config::{A2uiStyle, UiMode};
use crate::state::HostState;
use crate::ui_workspace::WorkspaceError;

type Shared = Arc<HostState>;

/// `/api/ui/*` 路由集合（在 `api::router` 里 merge）。
pub fn router() -> Router<Shared> {
    Router::new()
        .route("/api/ui/mode", put(put_ui_mode))
        .route("/api/ui/style", put(put_ui_style))
        .route("/api/ui/experimental", put(put_ui_experimental))
        .route("/api/ui/workspace", get(get_workspace))
        .route("/api/ui/workspace/messages", post(post_workspace_messages))
        .route("/api/ui/workspace/undo", post(post_workspace_undo))
        .route("/api/ui/workspace/reset", post(post_workspace_reset))
        .route("/api/ui/workspace/events", get(get_workspace_events))
}

async fn put_ui_mode(State(state): State<Shared>, body: axum::body::Bytes) -> Response {
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("JSON 解析失败: {error}")})),
            )
                .into_response();
        }
    };
    let mode: UiMode = match value
        .get("mode")
        .cloned()
        .ok_or_else(|| "缺少 mode".to_string())
        .and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()))
    {
        Ok(mode) => mode,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("非法 ui.mode: {error}")})),
            )
                .into_response();
        }
    };

    // 用独立串行锁保护读改写，避免与 style 切换互相覆盖；不在持 config 锁时调 save_config。
    let result = {
        let _serial = state.ui_config_lock.lock().await;
        let mut config = state.config_snapshot();
        config.ui.mode = mode;
        state.save_config(config)
    };
    if let Err(error) = result {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error})),
        )
            .into_response();
    }

    state
        .ui_workspace()
        .publish("mode", json!({"type": "mode", "mode": mode.as_str()}));
    Json(json!({"mode": mode.as_str()})).into_response()
}

async fn put_ui_style(State(state): State<Shared>, body: axum::body::Bytes) -> Response {
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("JSON 解析失败: {error}")})),
            )
                .into_response();
        }
    };
    let style: A2uiStyle = match value
        .get("style")
        .cloned()
        .ok_or_else(|| "缺少 style".to_string())
        .and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()))
    {
        Ok(style) => style,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("非法 ui.style: {error}")})),
            )
                .into_response();
        }
    };

    let result = {
        let _serial = state.ui_config_lock.lock().await;
        let mut config = state.config_snapshot();
        config.ui.a2ui_style = style;
        state.save_config(config)
    };
    if let Err(error) = result {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error})),
        )
            .into_response();
    }

    state.ui_workspace().publish(
        "ui_style",
        json!({"type": "ui_style", "style": style.as_str()}),
    );
    Json(json!({"style": style.as_str()})).into_response()
}

async fn put_ui_experimental(State(state): State<Shared>, body: axum::body::Bytes) -> Response {
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("JSON 解析失败: {error}")})),
            )
                .into_response();
        }
    };
    let enabled: bool = match value
        .get("experimental")
        .cloned()
        .ok_or_else(|| "缺少 experimental".to_string())
        .and_then(|v| v.as_bool().ok_or_else(|| "experimental 必须是布尔值".to_string()))
    {
        Ok(enabled) => enabled,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("非法 ui.experimental: {error}")})),
            )
                .into_response();
        }
    };

    let result = {
        let _serial = state.ui_config_lock.lock().await;
        let mut config = state.config_snapshot();
        config.ui.experimental = enabled;
        state.save_config(config)
    };
    if let Err(error) = result {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error})),
        )
            .into_response();
    }

    state.ui_workspace().publish(
        "ui_experimental",
        json!({"type": "ui_experimental", "experimental": enabled}),
    );
    Json(json!({"experimental": enabled})).into_response()
}

async fn get_workspace(State(state): State<Shared>) -> axum::Json<Value> {
    axum::Json(state.ui_workspace().document())
}

async fn post_workspace_messages(State(state): State<Shared>, body: axum::body::Bytes) -> Response {
    let store = state.ui_workspace();
    if state.config_snapshot().ui.mode != UiMode::A2uiResponsive {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": "ui_mode_inactive", "revision": store.revision()})),
        )
            .into_response();
    }
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("JSON 解析失败: {error}")})),
            )
                .into_response();
        }
    };
    let Some(expected_revision) = value.get("expected_revision").and_then(Value::as_u64) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({"error": "expected_revision 必须是非负整数", "revision": store.revision()}),
            ),
        )
            .into_response();
    };
    let Some(messages) = value.get("messages").and_then(Value::as_array) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "messages 必须是数组", "revision": store.revision()})),
        )
            .into_response();
    };
    let reason = match value.get("reason") {
        None => None,
        Some(raw) => {
            let Some(text) = raw.as_str() else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "reason 必须是字符串", "revision": store.revision()})),
                )
                    .into_response();
            };
            if text.chars().count() > 200 {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "reason 最长 200 字", "revision": store.revision()})),
                )
                    .into_response();
            }
            Some(text.to_string())
        }
    };
    match store
        .commit(expected_revision, messages, "user", reason)
        .await
    {
        Ok(value) => Json(value).into_response(),
        Err(error) => workspace_error_response(error),
    }
}

async fn post_workspace_undo(State(state): State<Shared>) -> Response {
    match state.ui_workspace().undo().await {
        Ok(value) => Json(value).into_response(),
        Err(error) => workspace_error_response(error),
    }
}

async fn post_workspace_reset(State(state): State<Shared>) -> Response {
    match state.ui_workspace().reset().await {
        Ok(value) => Json(value).into_response(),
        Err(error) => workspace_error_response(error),
    }
}

fn workspace_error_response(error: WorkspaceError) -> Response {
    let status = match error.code.as_str() {
        "revision_conflict" | "ui_mode_inactive" | "nothing_to_undo" => StatusCode::CONFLICT,
        "workspace_io_error" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    };
    (
        status,
        Json(json!({
            "error": error.code,
            "message": error.message,
            "revision": error.revision,
        })),
    )
        .into_response()
}

fn sse_frame(name: &str, payload: &Value) -> Result<Event, Infallible> {
    Ok(Event::default().event(name).data(payload.to_string()))
}

async fn get_workspace_events(State(state): State<Shared>) -> Response {
    let store = state.ui_workspace();
    // 先订阅再读 hello 快照，保证连接期间的新事件不丢（重放一致性由前端按 revision 对账）。
    let rx = store.subscribe();
    let config = state.config_snapshot();
    let hello = json!({
        "mode": config.ui.mode.as_str(),
        "a2ui_style": config.ui.a2ui_style.as_str(),
        "revision": store.revision(),
    });

    let stream =
        futures::stream::unfold((Some(hello), rx), |(mut first, mut receiver)| async move {
            if let Some(payload) = first.take() {
                return Some((sse_frame("hello", &payload), (first, receiver)));
            }
            loop {
                match receiver.recv().await {
                    Ok((event_name, payload)) => {
                        return Some((sse_frame(&event_name, &payload), (first, receiver)));
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return None,
                }
            }
        });
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{Method, header};
    use futures::StreamExt;
    use tower::ServiceExt;

    async fn call(
        state: &Arc<HostState>,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let app = crate::api::router(Arc::clone(state));
        let raw = body.map_or_else(String::new, |v| v.to_string());
        let req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:8000")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(raw))
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    #[tokio::test]
    async fn 路由挂载不冲突且_mode_style_与_state_联动() {
        let (dir, state) = crate::ui_workspace::test_host_state("routes-config");

        let (status, initial) = call(&state, Method::GET, "/api/state", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(initial["ui"]["mode"], "preset_compact");
        assert_eq!(initial["ui"]["a2ui_style"], "iris");
        assert_eq!(initial["ui"]["experimental"], false);
        assert_eq!(initial["ui"]["workspace_revision"], 0);

        // 实验性功能开关：默认关闭，开启后落盘并通过 /api/state 返回。
        let (status, _) = call(
            &state,
            Method::PUT,
            "/api/ui/experimental",
            Some(json!({"experimental": "yes"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, on) = call(
            &state,
            Method::PUT,
            "/api/ui/experimental",
            Some(json!({"experimental": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(on["experimental"], true);
        let (_, after) = call(&state, Method::GET, "/api/state", None).await;
        assert_eq!(after["ui"]["experimental"], true);
        let disk_cfg: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap()).unwrap();
        assert_eq!(disk_cfg["ui"]["experimental"], true);

        // 上游 /api/workspace 保持原响应结构，不被 A2UI 工作区占用。
        let (status, legacy) = call(&state, Method::GET, "/api/workspace", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(legacy.get("main_conversation_id").is_some(), "{legacy}");
        assert!(legacy.get("surface_id").is_none());

        let (status, ws) = call(&state, Method::GET, "/api/ui/workspace", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ws["surface_id"], "main");
        assert_eq!(ws["schema_version"], crate::ui_workspace::SCHEMA_VERSION);

        let (status, _) = call(
            &state,
            Method::PUT,
            "/api/ui/mode",
            Some(json!({"mode": "not-a-mode"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(
            &state,
            Method::PUT,
            "/api/ui/style",
            Some(json!({"style": "unknown-style"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // 预设紧凑下人工 messages 写接口拒绝。
        let (status, inactive) = call(
            &state,
            Method::POST,
            "/api/ui/workspace/messages",
            Some(json!({"expected_revision": 0, "messages": []})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(inactive["error"], "ui_mode_inactive");

        // 广播订阅测试：mode / ui_style / workspace 同一通道。
        let mut events = state.ui_workspace().subscribe();

        let (status, changed) = call(
            &state,
            Method::PUT,
            "/api/ui/mode",
            Some(json!({"mode": "a2ui_responsive"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        assert_eq!(changed["mode"], "a2ui_responsive");
        let mode_ev = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mode_ev.0, "mode");
        assert_eq!(mode_ev.1["type"], "mode");
        assert_eq!(mode_ev.1["mode"], "a2ui_responsive");

        let before_rev = state.ui_workspace().revision();
        let (status, style_changed) = call(
            &state,
            Method::PUT,
            "/api/ui/style",
            Some(json!({"style": "void_console"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(style_changed["style"], "void_console");
        assert_eq!(
            state.ui_workspace().revision(),
            before_rev,
            "换风格不改工作区 revision"
        );
        let style_ev = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(style_ev.0, "ui_style");
        assert_eq!(
            style_ev.1,
            json!({"type": "ui_style", "style": "void_console"})
        );

        let disk_cfg: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap())
                .unwrap();
        assert_eq!(disk_cfg["ui"]["mode"], "a2ui_responsive");
        assert_eq!(disk_cfg["ui"]["a2ui_style"], "void_console");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn messages_乐观锁_409_与_不变量拒绝_及_undo_reset() {
        let (dir, state) = crate::ui_workspace::test_host_state("routes-ws");
        call(
            &state,
            Method::PUT,
            "/api/ui/mode",
            Some(json!({"mode": "a2ui_responsive"})),
        )
        .await;

        let (status, ws) = call(&state, Method::GET, "/api/ui/workspace", None).await;
        assert_eq!(status, StatusCode::OK);
        let rev0 = ws["revision"].as_u64().unwrap();

        // revision 冲突：409 revision_conflict，带当前 revision。
        let (status, conflict) = call(
            &state,
            Method::POST,
            "/api/ui/workspace/messages",
            Some(json!({
                "expected_revision": rev0 + 10,
                "messages": [{"version": "1.0", "updateDataModel": {"surfaceId": "main", "path": "/x", "value": 1}}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["error"], "revision_conflict");
        assert_eq!(conflict["revision"], rev0);

        // 非法 surfaceId、样式 props、缺 ConversationView、deleteSurface main 都拒绝且 revision 不变。
        let invalid_batches = vec![
            vec![json!({"version": "1.0", "updateDataModel": {"surfaceId": "other", "value": 1}})],
            vec![
                json!({"version": "1.0", "updateComponents": {"surfaceId": "main", "components": [
                    {"id": "root", "component": "Column", "children": ["conversation", "bad"]},
                    {"id": "bad", "component": "Text", "text": "hi", "className": "text-lg"}
                ]}}),
            ],
            vec![
                json!({"version": "1.0", "updateComponents": {"surfaceId": "main", "components": [
                    {"id": "root", "component": "Column", "children": ["t"]},
                    {"id": "t", "component": "Text", "text": "no cv"}
                ]}}),
            ],
            vec![json!({"version": "1.0", "deleteSurface": {"surfaceId": "main"}})],
        ];
        for batch in invalid_batches {
            let (status, body) = call(
                &state,
                Method::POST,
                "/api/ui/workspace/messages",
                Some(json!({"expected_revision": rev0, "messages": batch})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["revision"], rev0);
        }

        // 合法 dataModel 更新 + undo + reset。
        let mut events = state.ui_workspace().subscribe();
        let (status, committed) = call(
            &state,
            Method::POST,
            "/api/ui/workspace/messages",
            Some(json!({
                "expected_revision": rev0,
                "reason": "测试写入",
                "messages": [{"version": "1.0", "updateDataModel": {"surfaceId": "main", "path": "/hello", "value": "world"}}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{committed}");
        let rev1 = committed["revision"].as_u64().unwrap();
        assert_eq!(rev1, rev0 + 1);

        let ws_ev = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let (_, payload) = events.recv().await.unwrap();
                if payload["type"] == "workspace" {
                    break payload;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(ws_ev["base_revision"], rev0);
        assert_eq!(ws_ev["revision"], rev1);
        assert_eq!(ws_ev["source"]["kind"], "user");

        let (_, state_after) = call(&state, Method::GET, "/api/state", None).await;
        assert_eq!(state_after["ui"]["workspace_revision"], rev1);

        let (status, undone) = call(
            &state,
            Method::POST,
            "/api/ui/workspace/undo",
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{undone}");
        assert_eq!(undone["revision"], rev1 + 1);

        // 连续 undo 到栈空返回 409 nothing_to_undo。
        let (status, empty_undo) = call(&state, Method::POST, "/api/ui/workspace/undo", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{empty_undo}");
        assert_eq!(empty_undo["error"], "nothing_to_undo");

        let (status, reset) = call(
            &state,
            Method::POST,
            "/api/ui/workspace/reset",
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reset["revision"], json!(rev1 + 2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sse_首帧_hello_结构正确() {
        let (dir, state) = crate::ui_workspace::test_host_state("routes-sse");
        let app = crate::api::router(Arc::clone(&state));
        let req = axum::http::Request::builder()
            .method(Method::GET)
            .uri("/api/ui/workspace/events")
            .header(header::HOST, "127.0.0.1:8000")
            .body(axum::body::Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(
            res.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.starts_with("text/event-stream"))
        );

        let mut data_stream = res.into_body().into_data_stream();
        let first_chunk =
            tokio::time::timeout(std::time::Duration::from_secs(2), data_stream.next())
                .await
                .expect("hello 应立即下发")
                .expect("流未关闭")
                .expect("读取帧成功");
        let text = String::from_utf8_lossy(&first_chunk);
        assert!(text.contains("event: hello"), "SSE 文本: {text}");
        let data_line = text
            .lines()
            .find(|line| line.starts_with("data:"))
            .expect("包含 data 行")
            .trim_start_matches("data:");
        let hello: Value = serde_json::from_str(data_line.trim()).unwrap();
        let obj = hello.as_object().unwrap();
        assert_eq!(
            obj.len(),
            3,
            "hello 只携带 mode/a2ui_style/revision: {hello}"
        );
        assert_eq!(hello["mode"], "preset_compact");
        assert_eq!(hello["a2ui_style"], "iris");
        assert_eq!(hello["revision"], 0);

        drop(data_stream);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
