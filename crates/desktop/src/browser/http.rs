//! 回环管理 API：`/api/browser/*`（挂在 `.nest("/api/browser", router)` 下）。
//!
//! 路由：`/mcp`（浏览器 MCP）、实例/标签/导航/聚焦/控制/共享、`/ticket`、
//! `/stream`（screencast WS）、`/input`、`/secrets`。
//!
//! 安全：
//! - 非 GET 管理路由（`/mcp` 除外）自带 CSRF 防护：必须 `Content-Type: application/json`
//!   （DELETE 可无 body），拒绝 `Sec-Fetch-Site: cross-site` 与外源 `Origin`（回环 origin 放行）；
//! - 所有请求校验 `Host` 白名单（只允许回环主机）；
//! - `/mcp` 校验 `Authorization: Bearer <scope_token>` → [`BrowserScopeResolver`]，
//!   无效 token 401，非本机会话（`is_local_conversation = false`）403。

use std::sync::Arc;

use axum::body::Body;
use axum::extract::ws::{Message as WsMessage, WebSocket};
use axum::extract::{Path, Query, Request, State, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post};
use axum::{Json, Router};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};

use super::manager::{BrowserManager, InputState, WindowMode};
use super::mcp::BrowserMcp;

/// 构造 `/api/browser` 路由。
pub fn router(manager: &Arc<BrowserManager>) -> Router {
    let state = Arc::new(AppState {
        manager: Arc::clone(manager),
        services: std::sync::Mutex::new(std::collections::HashMap::new()),
    });
    Router::new()
        .route("/mcp", any(handle_mcp))
        .route("/instances", get(list_instances))
        .route("/open", post(open_instance))
        .route("/settings", get(get_settings).put(put_settings))
        .route("/settings/pick", post(pick_executable))
        .route("/instances/{instance_id}", get(get_instance))
        .route("/instances/{instance_id}/tabs", post(create_tab))
        .route(
            "/instances/{instance_id}/tabs/{tab_id}/activate",
            post(activate_tab),
        )
        .route("/instances/{instance_id}/tabs/{tab_id}", delete(close_tab))
        .route("/instances/{instance_id}/navigate", post(navigate))
        .route("/instances/{instance_id}/focus", post(focus_instance))
        .route("/instances/{instance_id}/control", post(control_instance))
        .route("/instances/{instance_id}/viewport", post(set_viewport))
        .route("/instances/{instance_id}/share", post(share_instance))
        .route("/ticket", post(issue_ticket))
        .route("/stream", get(stream))
        .route("/input", post(input))
        .route("/secrets", get(list_secrets).post(add_secret))
        .route("/secrets/{id}", delete(remove_secret))
        .with_state(state)
        .layer(middleware::from_fn(guard_host))
        .layer(middleware::from_fn(guard_csrf))
}

/// 处理器共享状态。
struct AppState {
    manager: Arc<BrowserManager>,
    /// 每个会话作用域一套 Streamable HTTP MCP 服务（会话留在它的 `LocalSessionManager` 里）。
    services: std::sync::Mutex<std::collections::HashMap<String, McpService>>,
}

type McpService = rmcp::transport::streamable_http_server::StreamableHttpService<
    BrowserMcp,
    rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
>;

fn build_mcp_service(manager: Arc<BrowserManager>, scope: super::BrowserScopeInfo) -> McpService {
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };
    let config =
        StreamableHttpServerConfig::default().with_allowed_hosts(["localhost", "127.0.0.1", "::1"]);
    StreamableHttpService::new(
        move || {
            Ok(BrowserMcp {
                manager: Arc::clone(&manager),
                scope: scope.clone(),
            })
        },
        Arc::new(LocalSessionManager::default()),
        config,
    )
}

/// `Host` 白名单：只放行回环主机（防 DNS 重绑定）。
async fn guard_host(request: Request<Body>, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let Some(host) = host else {
        return (StatusCode::BAD_REQUEST, "缺少 Host 头").into_response();
    };
    let hostname = host.split(':').next().unwrap_or(host);
    let hostname = hostname.trim_matches(['[', ']']);
    if !matches!(hostname, "127.0.0.1" | "localhost" | "::1") {
        return (StatusCode::FORBIDDEN, "Host 不在回环白名单里").into_response();
    }
    next.run(request).await
}

/// 非 GET 管理路由的 CSRF 防护；`/mcp` 与 GET/DELETE 无 body 豁免。
async fn guard_csrf(request: Request<Body>, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    if path.ends_with("/mcp") {
        return next.run(request).await;
    }
    if method == Method::GET || method == Method::HEAD || method == Method::OPTIONS {
        return next.run(request).await;
    }
    // DELETE 可无 body：只检查 content-type 如果带了。
    let is_delete = method == Method::DELETE;
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if !is_delete || content_type.is_some() {
        let ok = content_type.as_deref().is_some_and(|value| {
            value
                .split_once(';')
                .map_or(value, |(essence, _)| essence)
                .trim()
                .eq_ignore_ascii_case("application/json")
        });
        if !ok {
            return (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "非 GET 管理路由需要 Content-Type: application/json",
            )
                .into_response();
        }
    }
    if let Some(site) = request
        .headers()
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        && site.eq_ignore_ascii_case("cross-site")
    {
        return (StatusCode::FORBIDDEN, "拒绝跨站请求").into_response();
    }
    if let Some(origin) = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        && !is_loopback_origin(origin)
    {
        return (StatusCode::FORBIDDEN, "拒绝外源 Origin 请求").into_response();
    }
    next.run(request).await
}

fn is_loopback_origin(origin: &str) -> bool {
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return false;
    }
    matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1"))
}

/// 从请求头取 Bearer 凭据。
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let rest = value.strip_prefix("Bearer ")?;
    let token = rest.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// `/mcp`：鉴权（本机会话才给）→ 按作用域取 MCP 服务 → 处理请求。
async fn handle_mcp(State(state): State<Arc<AppState>>, request: Request<Body>) -> Response {
    let Some(token) = bearer_token(request.headers()) else {
        let mut response = (
            StatusCode::UNAUTHORIZED,
            "需要 Authorization: Bearer <scope_token>",
        )
            .into_response();
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return response;
    };
    let Some(scope) = state.manager.resolver.resolve(&token) else {
        let mut response = (StatusCode::UNAUTHORIZED, "无效的 scope_token").into_response();
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return response;
    };
    if !scope.is_local_conversation {
        return (StatusCode::FORBIDDEN, "远端会话不允许访问主机浏览器 MCP").into_response();
    }
    let service = {
        let mut services = state
            .services
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        services
            .entry(scope.scope_id.clone())
            .or_insert_with(|| build_mcp_service(Arc::clone(&state.manager), scope.clone()))
            .clone()
    };
    let response = service.handle(request).await;
    response.into_response()
}

/// 统一错误响应：权限类用 403，其余用 400/500 按需。
fn failure(message: String) -> Response {
    let status = if message.contains("无权") || message.contains("不在当前会话的作用域")
    {
        StatusCode::FORBIDDEN
    } else if message.contains("没有这个浏览器实例") {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_REQUEST
    };
    (status, message).into_response()
}

/// 界面操作锁拦截响应（409 JSON，方便前端直接展示中文原因）。
/// 只挂在 `/api/browser` 的界面 HTTP 接口上；模型 MCP 工具直接调 `manager` 不受影响。
fn locked_conflict(action: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({"error": format!("当前窗口已锁定，请先点击画面解锁后再{action}")})),
    )
        .into_response()
}

async fn list_instances(State(state): State<Arc<AppState>>) -> Response {
    let instances: Vec<Value> = state
        .manager
        .instances()
        .into_iter()
        .map(|instance| {
            let tabs = instance.tabs();
            let mode = *instance
                .window_mode
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            json!({
                "instance_id": instance.id,
                "window_mode": mode.as_str(),
                "headless": instance.headless.load(std::sync::atomic::Ordering::SeqCst),
                "running": instance.is_running(),
                "input_state": if instance.unlocked() { "unlocked" } else { "locked" },
                "active_tab_id": tabs.iter().find(|tab| tab.active).map(|tab| tab.tab_id.clone()).unwrap_or_default(),
                "tabs": tabs,
                "created_by_scope": instance.created_by_scope,
                "allowed_scopes": instance.allowed_scopes.lock().unwrap_or_else(|error| error.into_inner()).iter().cloned().collect::<Vec<_>>(),
            })
        })
        .collect();
    Json(json!({"instances": instances})).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenRequest {
    #[serde(default)]
    conversation_id: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headless: Option<bool>,
    #[serde(default)]
    display: Option<String>,
    #[serde(default)]
    instance_id: Option<String>,
}

async fn get_settings(State(state): State<Arc<AppState>>) -> Response {
    Json(serde_json::to_value(state.manager.launch_settings().await).unwrap_or_default())
        .into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsRequest {
    #[serde(default)]
    executable: Option<String>,
    #[serde(default)]
    startup_timeout_secs: Option<u64>,
}

async fn put_settings(
    State(state): State<Arc<AppState>>,
    body: Result<Json<SettingsRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(req)) = body else {
        return settings_error(StatusCode::BAD_REQUEST, "请求体必须是 JSON 对象".to_string());
    };
    match state
        .manager
        .update_launch_settings(req.executable, req.startup_timeout_secs)
        .await
    {
        Ok(settings) => Json(serde_json::to_value(settings).unwrap_or_default()).into_response(),
        Err(message) => settings_error(StatusCode::BAD_REQUEST, message),
    }
}

async fn pick_executable(State(state): State<Arc<AppState>>) -> Response {
    match state.manager.pick_executable().await {
        Ok(path) => Json(json!({ "path": path })).into_response(),
        Err(message) => settings_error(StatusCode::NOT_IMPLEMENTED, message),
    }
}

fn settings_error(status: StatusCode, message: String) -> Response {
    (status, axum::Json(json!({ "error": message }))).into_response()
}

async fn open_instance(
    State(state): State<Arc<AppState>>,
    Json(body): Json<OpenRequest>,
) -> Response {
    let conv_key = if body.conversation_id.trim().is_empty() {
        "main-default"
    } else {
        body.conversation_id.as_str()
    };
    let Some(scope) = state.manager.resolver.resolve_conversation(conv_key) else {
        return failure(format!("找不到会话 {}", body.conversation_id));
    };
    if !scope.is_local_conversation {
        return failure("远端会话不能开主机浏览器".into());
    }
    let display = match body.display.as_deref() {
        Some(raw) => match WindowMode::parse(raw) {
            Ok(mode) => Some(mode),
            Err(message) => return failure(message),
        },
        None => None,
    };
    match state
        .manager
        .open(
            &scope.scope_id,
            body.url.as_deref(),
            body.headless,
            display,
            body.instance_id.as_deref(),
        )
        .await
    {
        Ok(detail) => Json(serde_json::to_value(detail).unwrap_or_default()).into_response(),
        Err(message) => failure(message),
    }
}

async fn get_instance(
    State(state): State<Arc<AppState>>,
    Path(instance_id): Path<String>,
) -> Response {
    let Some(instance) = state.manager.instance(&instance_id) else {
        return failure(format!("没有这个浏览器实例：{instance_id}"));
    };
    let _ = instance.refresh_tabs().await;
    match state.manager.detail(&instance) {
        Ok(detail) => Json(serde_json::to_value(detail).unwrap_or_default()).into_response(),
        Err(message) => failure(message),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TabBody {
    #[serde(default)]
    url: Option<String>,
}

async fn create_tab(
    State(state): State<Arc<AppState>>,
    Path(instance_id): Path<String>,
    Json(body): Json<TabBody>,
) -> Response {
    let Some(instance) = state.manager.instance(&instance_id) else {
        return failure(format!("没有这个浏览器实例：{instance_id}"));
    };
    if !instance.unlocked() {
        return locked_conflict("新建标签");
    }
    let url = body.url.as_deref().unwrap_or("about:blank");
    match state.manager.create_tab(&instance, url, true).await {
        Ok(_) => detail_response(&state.manager, &instance).await,
        Err(message) => failure(message),
    }
}

async fn detail_response(
    manager: &Arc<BrowserManager>,
    instance: &Arc<super::manager::Instance>,
) -> Response {
    let _ = instance.refresh_tabs().await;
    match manager.detail(instance) {
        Ok(detail) => Json(serde_json::to_value(detail).unwrap_or_default()).into_response(),
        Err(message) => failure(message),
    }
}

async fn activate_tab(
    State(state): State<Arc<AppState>>,
    Path((instance_id, tab_id)): Path<(String, String)>,
) -> Response {
    let Some(instance) = state.manager.instance(&instance_id) else {
        return failure(format!("没有这个浏览器实例：{instance_id}"));
    };
    if !instance.unlocked() {
        return locked_conflict("切换标签");
    }
    match state.manager.activate_tab(&instance, &tab_id).await {
        Ok(()) => detail_response(&state.manager, &instance).await,
        Err(message) => failure(message),
    }
}

async fn close_tab(
    State(state): State<Arc<AppState>>,
    Path((instance_id, tab_id)): Path<(String, String)>,
) -> Response {
    let Some(instance) = state.manager.instance(&instance_id) else {
        return failure(format!("没有这个浏览器实例：{instance_id}"));
    };
    if !instance.unlocked() {
        return locked_conflict("关闭标签");
    }
    match state.manager.close_tab(&instance, &tab_id).await {
        Ok(_) => detail_response(&state.manager, &instance).await,
        Err(message) => failure(message),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NavigateBody {
    #[serde(default)]
    tab_id: Option<String>,
    url: String,
}

async fn navigate(
    State(state): State<Arc<AppState>>,
    Path(instance_id): Path<String>,
    Json(body): Json<NavigateBody>,
) -> Response {
    let Some(instance) = state.manager.instance(&instance_id) else {
        return failure(format!("没有这个浏览器实例：{instance_id}"));
    };
    if !instance.unlocked() {
        return locked_conflict("使用地址栏导航");
    }
    let tab_id = match state
        .manager
        .resolve_tab(
            &instance,
            &instance.created_by_scope,
            body.tab_id.as_deref(),
        )
        .await
    {
        Ok(tab_id) => tab_id,
        Err(message) => return failure(message),
    };
    match state.manager.goto(&instance, &tab_id, &body.url).await {
        Ok(_) => detail_response(&state.manager, &instance).await,
        Err(message) => failure(message),
    }
}

async fn focus_instance(
    State(state): State<Arc<AppState>>,
    Path(instance_id): Path<String>,
) -> Response {
    let Some(instance) = state.manager.instance(&instance_id) else {
        return failure(format!("没有这个浏览器实例：{instance_id}"));
    };
    match state.manager.focus(&instance).await {
        Ok(detail) => Json(serde_json::to_value(detail).unwrap_or_default()).into_response(),
        Err(message) => failure(message),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlBody {
    action: String,
}

async fn control_instance(
    State(state): State<Arc<AppState>>,
    Path(instance_id): Path<String>,
    Json(body): Json<ControlBody>,
) -> Response {
    match state.manager.control(&instance_id, &body.action) {
        Ok(detail) => Json(serde_json::to_value(detail).unwrap_or_default()).into_response(),
        Err(message) => failure(message),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewportBody {
    width: u32,
    height: u32,
    #[serde(default = "default_viewport_scale")]
    device_scale_factor: f64,
}

fn default_viewport_scale() -> f64 {
    1.0
}

/// POST /instances/{instance_id}/viewport：把浏览器真实视口调成面板尺寸（CSS 像素 + 屏幕 DPR）。
async fn set_viewport(
    State(state): State<Arc<AppState>>,
    Path(instance_id): Path<String>,
    Json(body): Json<ViewportBody>,
) -> Response {
    let Some(instance) = state.manager.instance(&instance_id) else {
        return failure(format!("没有这个浏览器实例：{instance_id}"));
    };
    match state
        .manager
        .resize_viewport(&instance, body.width, body.height, body.device_scale_factor)
        .await
    {
        Ok(()) => detail_response(&state.manager, &instance).await,
        Err(message) => failure(message),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShareBody {
    conversation_id: String,
}

async fn share_instance(
    State(state): State<Arc<AppState>>,
    Path(instance_id): Path<String>,
    Json(body): Json<ShareBody>,
) -> Response {
    let conv_key = if body.conversation_id.trim().is_empty() {
        "main-default"
    } else {
        body.conversation_id.as_str()
    };
    let Some(scope) = state.manager.resolver.resolve_conversation(conv_key) else {
        return failure(format!("找不到会话 {}", body.conversation_id));
    };
    if !scope.is_local_conversation {
        return failure("只能共享给本机会话".into());
    }
    match state.manager.share(&instance_id, &scope.scope_id) {
        Ok(detail) => Json(serde_json::to_value(detail).unwrap_or_default()).into_response(),
        Err(message) => failure(message),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketBody {
    instance_id: String,
}

async fn issue_ticket(
    State(state): State<Arc<AppState>>,
    Json(body): Json<TicketBody>,
) -> Response {
    match state.manager.issue_ticket(&body.instance_id) {
        Ok((ticket, view_token, expires_in_secs)) => Json(json!({
            "ticket": ticket,
            "view_token": view_token,
            "expires_in_secs": expires_in_secs,
        }))
        .into_response(),
        Err(message) => failure(message),
    }
}

#[derive(Debug, Deserialize)]
struct StreamQuery {
    instance_id: String,
    ticket: String,
}

/// `GET /stream`：WebSocket，推 screencast 帧；收到前端 ack 后转发
/// `Page.screencastFrameAck`。
async fn stream(
    State(state): State<Arc<AppState>>,
    Query(query): Query<StreamQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(bound) = state.manager.consume_ticket(&query.ticket) else {
        return (StatusCode::UNAUTHORIZED, "ticket 无效或已过期").into_response();
    };
    if bound != query.instance_id {
        return (StatusCode::FORBIDDEN, "ticket 与实例不匹配").into_response();
    }
    let Some(instance) = state.manager.instance(&query.instance_id) else {
        return failure(format!("没有这个浏览器实例：{}", query.instance_id));
    };
    let manager = Arc::clone(&state.manager);
    ws.on_upgrade(move |socket| stream_loop(manager, instance, socket))
        .into_response()
}

async fn stream_loop(
    manager: Arc<BrowserManager>,
    instance: Arc<super::manager::Instance>,
    socket: WebSocket,
) {
    let receiver = match manager.subscribe_frames(&instance).await {
        Ok(receiver) => receiver,
        Err(message) => {
            let mut socket = socket;
            let _ = socket
                .send(WsMessage::Text(
                    json!({"type": "error", "message": message})
                        .to_string()
                        .into(),
                ))
                .await;
            return;
        }
    };
    let (mut sink, mut source) = socket.split();
    let mut frames = receiver;
    loop {
        tokio::select! {
            frame = frames.recv() => {
                match frame {
                    Ok(frame) => {
                        let message = json!({
                            "type": "screencast",
                            "data": frame.data,
                            "session_id": frame.session_id,
                        });
                        if sink
                            .send(WsMessage::Text(message.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            incoming = source.next() => {
                match incoming {
                    Some(Ok(WsMessage::Text(text))) => {
                        if let Ok(value) = serde_json::from_str::<Value>(&text)
                            && value.get("type").and_then(Value::as_str) == Some("ack")
                            && let Some(session_id) =
                                value.get("session_id").and_then(Value::as_i64)
                        {
                            manager.ack_frame(&instance, session_id).await;
                        }
                    }
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
    manager.unsubscribe_frames(&instance).await;
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InputBody {
    instance_id: String,
    #[serde(default)]
    tab_id: Option<String>,
    view_token: String,
    kind: String,
    #[serde(default)]
    event_type: Option<String>,
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
    #[serde(default)]
    delta_x: Option<f64>,
    #[serde(default)]
    delta_y: Option<f64>,
    #[serde(default)]
    click_count: Option<u32>,
    #[serde(default)]
    button: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    modifiers: Option<u32>,
    #[serde(default)]
    keys: Option<Vec<String>>,
    #[serde(default)]
    text: Option<String>,
}

/// `POST /input`：内嵌面板输入转发。locked 下直接 409，不调 CDP。
async fn input(State(state): State<Arc<AppState>>, Json(body): Json<InputBody>) -> Response {
    let Some(bound) = state.manager.check_view_token(&body.view_token) else {
        return (StatusCode::UNAUTHORIZED, "view_token 无效或已过期").into_response();
    };
    if bound != body.instance_id {
        return (StatusCode::FORBIDDEN, "view_token 与实例不匹配").into_response();
    }
    let Some(instance) = state.manager.instance(&body.instance_id) else {
        return failure(format!("没有这个浏览器实例：{}", body.instance_id));
    };
    // 服务端强制检查：只有 unlocked 才转发。
    if !instance.unlocked() {
        return (StatusCode::CONFLICT, "当前窗口已锁定，禁止鼠标键盘操作").into_response();
    }
    let tab_id = match state
        .manager
        .resolve_tab(
            &instance,
            &instance.created_by_scope,
            body.tab_id.as_deref(),
        )
        .await
    {
        Ok(tab_id) => tab_id,
        Err(message) => return failure(message),
    };
    let page = match instance.page(&tab_id).await {
        Ok(page) => page,
        Err(message) => return failure(message),
    };
    let result: Result<(), String> = match body.kind.as_str() {
        "mouse" => {
            let x = body.x.unwrap_or(0.0);
            let y = body.y.unwrap_or(0.0);
            // 前端 event_type 优先；缺省时兼容旧客户端（button=none 移动、带 delta_y 滚轮、其余整次点击）。
            let mouse_type = match body.event_type.as_deref() {
                Some(et @ ("mousePressed" | "mouseReleased" | "mouseMoved" | "mouseWheel")) => {
                    Some(et)
                }
                Some(other) => {
                    return failure(format!("不支持的鼠标事件类型：{other}"));
                }
                None => {
                    if body.delta_y.is_some() {
                        Some("mouseWheel")
                    } else if body.button.as_deref() == Some("none") {
                        Some("mouseMoved")
                    } else {
                        None
                    }
                }
            };
            match mouse_type {
                Some("mouseWheel") => {
                    let mut params = json!({
                        "type": "mouseWheel",
                        "x": x,
                        "y": y,
                        "deltaX": body.delta_x.unwrap_or(0.0),
                        "deltaY": body.delta_y.unwrap_or(0.0),
                    });
                    if let Some(m) = body.modifiers {
                        params["modifiers"] = json!(m);
                    }
                    super::cdp::page_call(&page, "Input.dispatchMouseEvent", params)
                        .await
                        .map(|_| ())
                }
                Some(et) => {
                    let mut params = json!({
                        "type": et,
                        "x": x,
                        "y": y,
                    });
                    if et != "mouseMoved" {
                        params["button"] = json!(body.button.as_deref().unwrap_or("left"));
                        params["clickCount"] = json!(body.click_count.unwrap_or(1));
                    }
                    if let Some(m) = body.modifiers {
                        params["modifiers"] = json!(m);
                    }
                    super::cdp::page_call(&page, "Input.dispatchMouseEvent", params)
                        .await
                        .map(|_| ())
                }
                None => super::cdp::click_at(&page, x, y).await,
            }
        }
        "key" => {
            if let Some(key) = body.key.as_deref().filter(|k| !k.is_empty()) {
                let event_type = match body.event_type.as_deref() {
                    None | Some("keyDown") => "keyDown",
                    Some("keyUp") => "keyUp",
                    Some(other) => {
                        return failure(format!("不支持的键盘事件类型：{other}"));
                    }
                };
                let mut params = json!({
                    "type": event_type,
                    "key": key,
                });
                if let Some(code) = body.code.as_deref().filter(|c| !c.is_empty()) {
                    params["code"] = json!(code);
                }
                if event_type == "keyDown"
                    && let Some(text) = body.text.as_deref().filter(|t| !t.is_empty())
                {
                    params["text"] = json!(text);
                }
                if let Some(m) = body.modifiers {
                    params["modifiers"] = json!(m);
                }
                super::cdp::page_call(&page, "Input.dispatchKeyEvent", params)
                    .await
                    .map(|_| ())
            } else {
                super::cdp::press_keys(&page, &body.keys.unwrap_or_default()).await
            }
        }
        "text" => {
            let text = body.text.unwrap_or_default();
            super::cdp::insert_text(&page, &text).await
        }
        other => Err(format!("kind 只支持 mouse / key / text，实得 {other}")),
    };
    match result {
        Ok(()) => {
            Json(json!({"ok": true, "input_state": InputState::Unlocked.as_str()})).into_response()
        }
        Err(message) => failure(message),
    }
}

async fn list_secrets(State(state): State<Arc<AppState>>) -> Response {
    Json(json!({ "secrets": state.manager.secrets.list() })).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretBody {
    label: String,
    origin: String,
    username: String,
    password: String,
}

async fn add_secret(State(state): State<Arc<AppState>>, Json(body): Json<SecretBody>) -> Response {
    match state
        .manager
        .secrets
        .add(&body.label, &body.origin, &body.username, &body.password)
    {
        Ok(public) => Json(json!({"secret": public})).into_response(),
        Err(error) => failure(error.0),
    }
}

async fn remove_secret(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.manager.secrets.remove(&id) {
        Ok(()) => Json(json!({"removed": true, "id": id})).into_response(),
        Err(error) => failure(error.0),
    }
}

#[cfg(test)]
mod input_tests {
    use super::InputBody;

    #[test]
    fn accepts_frontend_mouse_and_key_payloads() {
        let cases = [
            serde_json::json!({
                "instance_id": "bi_1", "tab_id": "t1", "view_token": "tok",
                "kind": "mouse", "event_type": "mousePressed", "x": 120, "y": 80,
                "button": "left", "click_count": 1, "modifiers": 0
            }),
            serde_json::json!({
                "instance_id": "bi_1", "tab_id": "t1", "view_token": "tok",
                "kind": "mouse", "event_type": "mouseReleased", "x": 120, "y": 80,
                "button": "left", "click_count": 1, "modifiers": 0
            }),
            serde_json::json!({
                "instance_id": "bi_1", "tab_id": "t1", "view_token": "tok",
                "kind": "mouse", "event_type": "mouseWheel", "x": 120, "y": 80,
                "delta_x": 0, "delta_y": 120, "modifiers": 8
            }),
            serde_json::json!({
                "instance_id": "bi_1", "view_token": "tok",
                "kind": "key", "event_type": "keyDown", "key": "a", "code": "KeyA",
                "text": "a", "modifiers": 0
            }),
            serde_json::json!({
                "instance_id": "bi_1", "view_token": "tok",
                "kind": "key", "event_type": "keyUp", "key": "a", "code": "KeyA", "modifiers": 0
            }),
            serde_json::json!({
                "instance_id": "bi_1", "view_token": "tok",
                "kind": "text", "text": "你好"
            }),
            // 旧客户端兼容
            serde_json::json!({
                "instance_id": "bi_1", "view_token": "tok",
                "kind": "mouse", "x": 1.0, "y": 1.0, "button": "none"
            }),
        ];
        for c in cases {
            serde_json::from_value::<InputBody>(c)
                .expect("前端输入 payload 必须能被 InputBody 反序列化");
        }
    }

    #[test]
    fn locked_conflict_returns_409_with_json_error() {
        let response = super::locked_conflict("切换标签");
        assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
    }

    #[test]
    fn viewport_body_accepts_dpr_and_defaults_to_one() {
        let with_dpr: super::ViewportBody = serde_json::from_value(
            serde_json::json!({"width": 1920, "height": 1080, "device_scale_factor": 1.5}),
        )
        .expect("带 DPR 的视口参数");
        assert!((with_dpr.device_scale_factor - 1.5).abs() < f64::EPSILON);
        let legacy: super::ViewportBody =
            serde_json::from_value(serde_json::json!({"width": 800, "height": 600}))
                .expect("旧客户端不带 DPR 字段仍可兼容");
        assert!((legacy.device_scale_factor - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn normalize_viewport_preserves_real_dpr_and_clamps_bounds() {
        use crate::browser::manager::normalize_viewport;
        let spec = normalize_viewport(1920, 1080, 1.5);
        assert_eq!((spec.width, spec.height), (1920, 1080));
        assert!((spec.scale_factor - 1.5).abs() < f64::EPSILON);
        let small = normalize_viewport(20, 10, 0.1);
        assert_eq!((small.width, small.height), (40, 40));
        assert!((small.scale_factor - 0.5).abs() < f64::EPSILON);
        let huge = normalize_viewport(20_000, 20_000, 9.0);
        assert_eq!((huge.width, huge.height), (8192, 8192));
        assert!((huge.scale_factor - 4.0).abs() < f64::EPSILON);
        let nan = normalize_viewport(800, 600, f64::NAN);
        assert!((nan.scale_factor - 1.0).abs() < f64::EPSILON);
    }
}

#[cfg(test)]
mod settings_tests {
    use std::sync::{Arc, Mutex};

    use axum::http::{Method, Request, StatusCode};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;
    use crate::browser::{BrowserOptions, BrowserScopeResolver};

    struct DummyResolver;
    impl BrowserScopeResolver for DummyResolver {
        fn resolve(&self, _: &str) -> Option<crate::browser::BrowserScopeInfo> {
            None
        }
    }

    async fn call(
        app: &axum::Router,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("Host", "127.0.0.1");
        let req = if let Some(b) = body {
            builder = builder.header("content-type", "application/json");
            builder.body(axum::body::Body::from(b.to_string())).unwrap()
        } else {
            builder.body(axum::body::Body::empty()).unwrap()
        };
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        (status, serde_json::from_str(&text).unwrap_or_else(|_| json!(text)))
    }

    #[tokio::test]
    async fn 浏览器设置读写校验与文件选择路由() {
        let dir = std::env::temp_dir().join(format!("iris-browser-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let manager = Arc::new(BrowserManager::new(
            BrowserOptions::new(&dir),
            Arc::new(DummyResolver),
            None,
        ));
        let persisted = Arc::new(Mutex::new(Vec::<(String, u64)>::new()));
        {
            let persisted = Arc::clone(&persisted);
            manager.set_config_persist(Arc::new(move |exe, secs| {
                persisted.lock().unwrap().push((exe.to_string(), secs));
                Ok(())
            }));
        }
        let app = router(&manager);

        let (status, default_cfg) = call(&app, Method::GET, "/settings", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(default_cfg["executable"], "");
        assert_eq!(default_cfg["startup_timeout_secs"], 60);

        // 不存在的绝对路径：400 带中文错误信封，且不落盘不改内存。
        let (status, bad) = call(
            &app,
            Method::PUT,
            "/settings",
            Some(json!({ "executable": "/nonexistent/iris-browser-nope.exe" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(bad["error"].as_str().is_some_and(|s| !s.is_empty()), "实得 {bad}");
        assert!(persisted.lock().unwrap().is_empty());

        // 超时超出 5..=300 范围拒绝。
        let (status, _) = call(
            &app,
            Method::PUT,
            "/settings",
            Some(json!({ "startup_timeout_secs": 1 })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(persisted.lock().unwrap().is_empty());

        // 合法路径（当前测试可执行文件）：保存并更新内存。
        let exe = std::env::current_exe().unwrap();
        let exe_str = exe.display().to_string();
        let (status, saved) = call(
            &app,
            Method::PUT,
            "/settings",
            Some(json!({ "executable": exe_str, "startup_timeout_secs": 90 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "保存应成功：{saved}");
        assert_eq!(saved["executable"], exe_str);
        assert_eq!(saved["startup_timeout_secs"], 90);
        assert_eq!(persisted.lock().unwrap().as_slice(), &[(exe_str.clone(), 90)]);

        // 无原生选择器时返回 501 中文错误信封。
        let (status, pick_err) = call(&app, Method::POST, "/settings/pick", Some(json!({}))).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert!(pick_err["error"].as_str().is_some());

        // 注入选择器后返回用户挑好的路径。
        manager.set_file_picker(Arc::new(|| {
            Box::pin(async { Some("C:\\Tools\\SafeBrowser.exe".to_string()) })
        }));
        let (status, picked) = call(&app, Method::POST, "/settings/pick", Some(json!({}))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(picked["path"], "C:\\Tools\\SafeBrowser.exe");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
