//! 本机回环 `/api/peers...` 路由（PRD 7.3）与 CSRF 防护。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use futures::stream::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::crypto;
use super::pairing::{Mode, PairSession, Role, SessionState};
use super::{PeerError, PeerManager, candidate_json, parse_tool_policy, peer_summary_json};

/// 构造 `/api/peers...` 路由（含 Host 白名单与 CSRF 中间件）。
pub fn api_router(manager: PeerManager) -> Router {
    Router::new()
        .route("/api/peers", get(list_peers))
        .route("/api/peers/pairing-sessions", get(pairing_sessions))
        .route("/api/peers/open-pairing", put(put_open_pairing))
        .route("/api/peers/discovered", get(discovered))
        .route("/api/peers/candidates", get(candidates))
        .route("/api/peers/events", get(events))
        .route("/api/peers/pair/start", post(pair_start_local))
        .route(
            "/api/peers/pair/{pair_id}/confirm-direct",
            post(confirm_direct),
        )
        .route("/api/peers/pair/{pair_id}/pin", post(submit_pin))
        .route("/api/peers/pair/{pair_id}/cancel", post(cancel_pair))
        .route("/api/peers/{peer_id}/referrals", get(peer_referrals))
        .route("/api/peers/import", post(import_peers))
        .route("/api/peers/batch-pair", post(batch_pair))
        .route("/api/peers/{peer_id}", put(update_peer).delete(delete_peer))
        .route_layer(middleware::from_fn(csrf_guard))
        .with_state(manager)
}

fn api_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        axum::Json(json!({"error": code, "message": message})),
    )
        .into_response()
}

/// Host 白名单 + CSRF 防护（所有方法都查 Host，非 GET 再查 Content-Type/Origin/Sec-Fetch-Site）。
async fn csrf_guard(request: axum::extract::Request, next: Next) -> Response {
    let connect = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| *addr);
    let headers = request.headers();
    // 1) Host 白名单：回环地址（含端口）或测试直连时的监听地址。
    let host_ok = match headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    {
        Some(host) => host_allowed(host),
        None => true,
    };
    if !host_ok {
        return api_error(StatusCode::FORBIDDEN, "bad_host", "Host 不在白名单内");
    }
    let method = request.method().clone();
    if method != Method::GET && method != Method::HEAD {
        let path = request.uri().path().to_string();
        // 无 body 的 cancel 可豁免 Content-Type 检查。
        let bodyless_cancel = path.ends_with("/cancel") && path.starts_with("/api/peers/pair/");
        if !bodyless_cancel {
            let content_type = headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            if !content_type
                .split(';')
                .next()
                .map(|value| value.trim().eq_ignore_ascii_case("application/json"))
                .unwrap_or(false)
            {
                return api_error(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "unsupported_media_type",
                    "非 GET 请求必须带 Content-Type: application/json",
                );
            }
        }
        if let Some(site) = headers
            .get("sec-fetch-site")
            .and_then(|value| value.to_str().ok())
            && site.eq_ignore_ascii_case("cross-site")
        {
            return api_error(StatusCode::FORBIDDEN, "cross_site", "拒绝跨站请求");
        }
        if let Some(origin) = headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
        {
            let allowed = origin_allowed(origin, connect);
            if !allowed {
                return api_error(StatusCode::FORBIDDEN, "bad_origin", "Origin 不是本回环源");
            }
        }
    }
    next.run(request).await
}

fn host_allowed(host: &str) -> bool {
    let trimmed = host.trim();
    let (name, _port) = split_host_port(trimmed);
    matches!(name, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

fn split_host_port(host: &str) -> (&str, Option<&str>) {
    if let Some(rest) = host.strip_prefix('[') {
        if let Some((name, port)) = rest.split_once(']') {
            return (name, port.strip_prefix(':'));
        }
        return (host, None);
    }
    match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|ch| ch.is_ascii_digit()) => (name, Some(port)),
        _ => (host, None),
    }
}

fn origin_allowed(origin: &str, connect: Option<SocketAddr>) -> bool {
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return true;
    }
    // 测试用：Origin 与本回环监听端口一致。
    connect.is_some_and(|addr| addr.port() == parsed.port().unwrap_or(80))
}

// ---------- 已配对设备列表 ----------

async fn list_peers(State(manager): State<PeerManager>) -> Response {
    match manager.list_paired_peers().await {
        Ok(peers) => {
            let discovered = super::discovery::discovered_snapshot(&manager);
            let online: Vec<String> = discovered
                .iter()
                .filter(|item| !item.peer_id.is_empty())
                .map(|item| item.peer_id.clone())
                .collect();
            let items: Vec<Value> = peers
                .iter()
                .map(|record| {
                    let mut value = peer_summary_json(record);
                    value["online"] = json!(online.iter().any(|id| id == &record.peer_id));
                    value
                })
                .collect();
            axum::Json(json!(items)).into_response()
        }
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &error.to_string(),
        ),
    }
}

// ---------- 配对会话列表 ----------

async fn pairing_sessions(State(manager): State<PeerManager>) -> axum::Json<Value> {
    let views = super::router::session_views(&manager).await;
    axum::Json(json!(views))
}

// ---------- 免密开关 ----------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenPairingRequest {
    enabled: bool,
}

async fn put_open_pairing(
    State(manager): State<PeerManager>,
    body: Result<axum::Json<OpenPairingRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(axum::Json(req)) = body else {
        return api_error(StatusCode::BAD_REQUEST, "invalid_request", "请求体非法");
    };
    match manager.set_open_pairing(req.enabled, true) {
        Ok(()) => axum::Json(json!({"open_pairing": manager.open_pairing()})).into_response(),
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &error.to_string(),
        ),
    }
}

// ---------- 发现与候选 ----------

async fn discovered(State(manager): State<PeerManager>) -> axum::Json<Value> {
    // 过滤掉本机自己的 mDNS 广播，避免前端合并候选时把「自己」当成可配对设备。
    let own_id = manager.peer_id().to_string();
    let list: Vec<_> = super::discovery::discovered_snapshot(&manager)
        .into_iter()
        .filter(|item| item.peer_id != own_id)
        .collect();
    axum::Json(json!(list))
}

async fn candidates(State(manager): State<PeerManager>) -> Response {
    match manager.store().list_candidates().await {
        Ok(list) => {
            let items: Vec<Value> = list.iter().map(candidate_json).collect();
            axum::Json(json!(items)).into_response()
        }
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &error.to_string(),
        ),
    }
}

// ---------- SSE 事件 ----------

async fn events(
    State(manager): State<PeerManager>,
) -> Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>> {
    let receiver = manager.inner.events.subscribe();
    let stream = futures::stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(payload) => {
                    let event = Ok(Event::default().event("change").data(payload));
                    return Some((event, receiver));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

// ---------- A 侧手动发起配对 ----------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalPairStartRequest {
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    peer_id: Option<String>,
    #[serde(default)]
    expected_identity_pubkey: Option<String>,
    #[serde(default)]
    expected_tls_fp: Option<String>,
}

pub(crate) struct InitiatorStart {
    pub(crate) pair_id: String,
    pub(crate) mode: String,
    pub(crate) status: String,
}

async fn pair_start_local(
    State(manager): State<PeerManager>,
    body: Result<axum::Json<LocalPairStartRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(axum::Json(req)) = body else {
        return api_error(StatusCode::BAD_REQUEST, "invalid_request", "请求体非法");
    };
    let target = match resolve_target(&manager, &req).await {
        Ok(target) => target,
        Err(error) => return api_error(StatusCode::BAD_REQUEST, "invalid_request", &error),
    };
    match initiate_pairing(
        &manager,
        &target.base_url,
        req.expected_identity_pubkey.as_deref(),
        req.expected_tls_fp.as_deref(),
    )
    .await
    {
        Ok(start) => axum::Json(json!({
            "pair_id": start.pair_id,
            "mode": start.mode,
            "status": start.status,
        }))
        .into_response(),
        Err(error) => api_error(StatusCode::BAD_GATEWAY, "pair_failed", &error.to_string()),
    }
}

struct Target {
    base_url: String,
}

async fn resolve_target(
    manager: &PeerManager,
    req: &LocalPairStartRequest,
) -> Result<Target, String> {
    if let Some(address) = req.address.as_deref() {
        let base = super::discovery::parse_manual_address(address)?;
        return Ok(Target { base_url: base });
    }
    if let Some(peer_id) = req.peer_id.as_deref() {
        if let Some(record) = manager
            .store()
            .get_peer(peer_id)
            .await
            .map_err(|error| error.to_string())?
        {
            return Ok(Target {
                base_url: record.base_url,
            });
        }
        if let Some(candidate) = manager
            .store()
            .list_candidates()
            .await
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|item| item.peer_id == peer_id)
        {
            let base_url = if !candidate.base_url.is_empty() {
                super::client::normalize_base_url(&candidate.base_url)?
            } else {
                let Some(addr) = candidate.addrs.first() else {
                    return Err("候选设备没有可用地址".to_string());
                };
                super::discovery::parse_manual_address(addr)?
            };
            return Ok(Target { base_url });
        }
        return Err(format!("找不到目标设备 {peer_id}"));
    }
    Err("需要 address 或 peer_id".to_string())
}

/// A 侧发起配对：先探测公开描述拿 `open_pair` 提示，再发 `/pair/start` 拿权威
/// `mode`，建本地会话，返回 `{pair_id, mode, status}`。
///
/// B 的 `open_pair` 提示可能已过时（开关刚被关），所以：
/// - 提示为 true 时带 `ephem_pub_a` 发 start；若对端返回 `mode="pin"`，再用不带
///   `ephem_pub_a` 的请求重发一次（B 在 PIN 模式下禁止该字段）。
/// - 提示为 false/未知时不带 `ephem_pub_a` 发 start；若 B 已开免密，B 会因缺字段
///   返回 `400 invalid_request`，此时生成一次性 X25519 密钥对重发。
pub(crate) async fn initiate_pairing(
    manager: &PeerManager,
    target_base_url: &str,
    expected_pubkey: Option<&str>,
    expected_tls_fp: Option<&str>,
) -> Result<InitiatorStart, PeerError> {
    let base = super::client::normalize_base_url(target_base_url).map_err(PeerError::Invalid)?;
    let client = super::tls::bootstrap_client().map_err(PeerError::Init)?;
    let local_nonce = crypto::random_hex16();
    let public_base = manager.public_base();

    // 探测公开描述：核对期望公钥（若有），并拿 open_pair 提示。
    let mut hint_open = false;
    let probe = client
        .get(format!("{base}/.well-known/iris-peer"))
        .timeout(Duration::from_secs(5))
        .send()
        .await;
    if let Ok(response) = probe
        && response.status().is_success()
        && let Ok(descriptor) = response.json::<super::client::PeerDescriptor>().await
    {
        if let Some(expected) = expected_pubkey
            && descriptor.identity_pubkey != expected
        {
            return Err(PeerError::Protocol("目标身份公钥与期望不符".to_string()));
        }
        hint_open = descriptor.open_pair;
    }

    let base_body = |ephem: Option<&[u8; 32]>| {
        let mut body = json!({
            "v": 1,
            "name": manager.name(),
            "identity_pubkey": manager.identity_pubkey(),
            "tls_fp": manager.tls_fp(),
            "nonce": local_nonce,
            "public_base": public_base,
        });
        if let Some(ephem) = ephem {
            body["ephem_pub_a"] = json!(crypto::b64_encode(ephem));
        }
        body
    };

    // 一次发送：返回 (响应 JSON, mode, 证书指纹, 该次是否带了 ephem 密钥对)。
    let send_start = |ephem: Option<([u8; 32], [u8; 32])>| {
        let client = &client;
        let base = base.clone();
        let body = base_body(ephem.as_ref().map(|(_, public)| public));
        async move {
            let response = client
                .post(format!("{base}/pair/start"))
                .json(&body)
                .send()
                .await
                .map_err(|error| PeerError::Protocol(format!("配对 start 请求失败: {error}")))?;
            let status = response.status();
            let cert_fp = super::tls::response_cert_fp(&response);
            let value: Value = response.json().await.unwrap_or(Value::Null);
            Ok::<_, PeerError>((status, value, cert_fp, ephem))
        }
    };

    let mut open_keys: Option<([u8; 32], [u8; 32])> = None;
    let first = if hint_open {
        let keys = crypto::x25519_keypair();
        open_keys = Some(keys);
        send_start(Some(keys)).await?
    } else {
        send_start(None).await?
    };
    let (status, mut response, mut cert_fp, mut used_keys) = first;
    // 提示过时：B 实际是 PIN 模式，不带 ephem 重发。
    if hint_open
        && status.is_success()
        && response.get("mode").and_then(Value::as_str) != Some("open")
    {
        open_keys = None;
        let retry = send_start(None).await?;
        response = retry.1;
        cert_fp = retry.2;
        used_keys = retry.3;
    }
    // 提示过时：B 实际开了免密，带 ephem 重发。
    if !hint_open && status == StatusCode::BAD_REQUEST.as_u16() {
        let keys = crypto::x25519_keypair();
        open_keys = Some(keys);
        let retry = send_start(Some(keys)).await?;
        let (retry_status, retry_response, retry_fp, retry_keys) = retry;
        if !retry_status.is_success() {
            return Err(PeerError::Protocol(format!(
                "对端拒绝配对: {retry_status} {retry_response}"
            )));
        }
        response = retry_response;
        cert_fp = retry_fp;
        used_keys = retry_keys;
    } else if !status.is_success() {
        return Err(PeerError::Protocol(format!(
            "对端拒绝配对: {status} {response}"
        )));
    }

    let mode = match response.get("mode").and_then(Value::as_str) {
        Some("pin") => Mode::Pin,
        Some("open") => Mode::Open,
        _ => return Err(PeerError::Protocol("对端返回的 mode 非法".to_string())),
    };
    let pair_id = response
        .get("pair_id")
        .and_then(Value::as_str)
        .ok_or_else(|| PeerError::Protocol("响应缺少 pair_id".to_string()))?
        .to_string();
    let peer_pubkey_b64 = response
        .get("identity_pubkey")
        .and_then(Value::as_str)
        .ok_or_else(|| PeerError::Protocol("响应缺少 identity_pubkey".to_string()))?;
    let peer_pubkey = crypto::b64_decode_32(peer_pubkey_b64)
        .map_err(|_| PeerError::Protocol("对端公钥非法".to_string()))?;
    if let Some(expected) = expected_pubkey
        && peer_pubkey_b64 != expected
    {
        return Err(PeerError::Protocol("目标身份公钥与期望不符".to_string()));
    }
    let peer_tls_fp = response
        .get("tls_fp")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if crypto::decode_hex32(&peer_tls_fp).is_err() {
        return Err(PeerError::Protocol("对端 tls_fp 非法".to_string()));
    }
    if let Some(expected) = expected_tls_fp
        && peer_tls_fp != expected
    {
        return Err(PeerError::Protocol("目标证书指纹与期望不符".to_string()));
    }
    // 连接叶子证书指纹必须与对端自报一致（首次接触的指纹固定点）。
    if let Some(actual) = cert_fp.as_deref()
        && let (Ok(expected_bytes), Ok(actual_bytes)) = (
            crypto::decode_hex32(&peer_tls_fp),
            crypto::decode_hex32(actual),
        )
        && !crypto::constant_time_eq(&expected_bytes, &actual_bytes)
    {
        return Err(PeerError::Protocol(
            "对端 TLS 证书指纹与自报不一致".to_string(),
        ));
    }
    let peer_nonce = response
        .get("nonce")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if crypto::decode_hex16(&peer_nonce).is_err() {
        return Err(PeerError::Protocol("对端 nonce 非法".to_string()));
    }
    let peer_public_base = response
        .get("public_base")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let peer_public_base =
        super::client::normalize_base_url(&peer_public_base).map_err(PeerError::Protocol)?;
    let peer_name = response
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let peer_id = crypto::peer_id_from_pubkey(&peer_pubkey);
    let timings = manager.timings();
    let now = Instant::now();
    let state = match mode {
        Mode::Pin => SessionState::InitiatorPin {
            last_attempt: 0,
            in_flight: false,
            last_error: None,
            peer_public_base: peer_public_base.clone(),
            peer_nonce: peer_nonce.clone(),
            peer_tls_fp: peer_tls_fp.clone(),
            peer_pubkey,
            peer_name: peer_name.clone(),
        },
        Mode::Open => {
            let (ephem_priv, ephem_pub) = used_keys
                .take()
                .or(open_keys)
                .unwrap_or_else(crypto::x25519_keypair);
            let ephem_pub_b = response
                .get("ephem_pub_b")
                .and_then(Value::as_str)
                .and_then(|encoded| crypto::b64_decode_32(encoded).ok())
                .ok_or_else(|| PeerError::Protocol("open 响应缺少 ephem_pub_b".to_string()))?;
            SessionState::InitiatorOpen {
                ephem_priv,
                ephem_pub,
                ephem_pub_b: Some(ephem_pub_b),
                confirmed_direct: false,
                peer_public_base: peer_public_base.clone(),
                peer_nonce: peer_nonce.clone(),
                peer_tls_fp: peer_tls_fp.clone(),
                peer_pubkey,
                peer_name: peer_name.clone(),
            }
        }
    };
    let session = PairSession {
        pair_id: pair_id.clone(),
        role: Role::Initiator,
        mode,
        peer_name,
        peer_id,
        peer_pubkey,
        peer_tls_fp,
        peer_nonce,
        peer_public_base,
        local_nonce,
        created_at: now,
        expires_at: now + timings.session_ttl,
        peer_source_ip: None,
        error: None,
        state,
    };
    {
        let mut guard = manager.sessions().lock().await;
        guard.purge_expired(Instant::now());
        guard.sessions.insert(pair_id.clone(), session);
    }
    manager.notify_event("pairing_sessions_changed");
    let status = match mode {
        Mode::Pin => "awaiting_local_pin",
        Mode::Open => "awaiting_direct_confirm",
    };
    Ok(InitiatorStart {
        pair_id,
        mode: if mode == Mode::Pin { "pin" } else { "open" }.to_string(),
        status: status.to_string(),
    })
}

// ---------- open 直接确认 ----------

async fn confirm_direct(
    State(manager): State<PeerManager>,
    Path(pair_id): Path<String>,
) -> Response {
    match complete_open_pairing(&manager, &pair_id).await {
        Ok(record) => axum::Json(json!({"ok": true, "peer": super::peer_summary_json(&record)}))
            .into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, "pair_failed", &error.to_string()),
    }
}

// ---------- PIN 提交 ----------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PinRequest {
    pin: String,
}

async fn submit_pin(
    State(manager): State<PeerManager>,
    Path(pair_id): Path<String>,
    body: Result<axum::Json<PinRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(axum::Json(req)) = body else {
        return api_error(StatusCode::BAD_REQUEST, "invalid_request", "请求体非法");
    };
    if !crypto::is_valid_pin(&req.pin) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "PIN 不是 6 位数字",
        );
    }
    match submit_pin_attempt(&manager, &pair_id, &req.pin).await {
        Ok(result) => axum::Json(result).into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, "pin_failed", &error.to_string()),
    }
}

// ---------- 取消配对 ----------

async fn cancel_pair(
    State(manager): State<PeerManager>,
    Path(pair_id): Path<String>,
) -> axum::Json<Value> {
    let target_base = {
        let mut guard = manager.sessions().lock().await;
        let base = guard
            .sessions
            .get(&pair_id)
            .map(|session| session.peer_public_base.clone());
        guard.sessions.remove(&pair_id);
        base
    };
    manager.notify_event("pairing_sessions_changed");
    if let Some(base) = target_base {
        let manager = manager.clone();
        let pair_id_clone = pair_id.clone();
        tokio::spawn(async move {
            if let Ok(client) = super::tls::bootstrap_client() {
                let _ = client
                    .post(format!("{base}/pair/cancel"))
                    .timeout(Duration::from_secs(3))
                    .json(&json!({"pair_id": pair_id_clone}))
                    .send()
                    .await;
            }
            let _ = manager;
        });
    }
    axum::Json(json!({"ok": true}))
}

// ---------- 引荐、导入、批量配对 ----------

async fn peer_referrals(
    State(manager): State<PeerManager>,
    Path(peer_id): Path<String>,
) -> Response {
    match super::client::fetch_referrals(&manager, &peer_id).await {
        Ok(entries) => {
            let _ = import_entries(&manager, &peer_id, &entries).await;
            let items: Vec<Value> = entries
                .iter()
                .map(|entry| serde_json::to_value(entry).unwrap_or(Value::Null))
                .collect();
            axum::Json(json!({"v": 1, "peers": items})).into_response()
        }
        Err(error) => api_error(
            StatusCode::BAD_GATEWAY,
            "referrals_failed",
            &error.to_string(),
        ),
    }
}

async fn import_entries(
    manager: &PeerManager,
    source: &str,
    entries: &[super::client::ReferralEntry],
) -> Result<(), PeerError> {
    for entry in entries {
        let candidate = super::store::CandidateRecord {
            peer_id: entry.peer_id.clone(),
            name: entry.name.clone(),
            identity_pubkey: entry.identity_pubkey.clone(),
            tls_fp: entry.tls_fp.clone(),
            base_url: entry.base_url.clone(),
            addrs: entry.addrs.clone(),
            source: source.to_string(),
            conflict: false,
            updated_at: super::store::now_secs(),
        };
        let _ = manager.store().upsert_candidate(candidate).await?;
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportRequest {
    #[serde(default)]
    from_peer_ids: Vec<String>,
    #[serde(default)]
    all_paired: bool,
}

async fn import_peers(
    State(manager): State<PeerManager>,
    body: Result<axum::Json<ImportRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(axum::Json(req)) = body else {
        return api_error(StatusCode::BAD_REQUEST, "invalid_request", "请求体非法");
    };
    if !req.all_paired && req.from_peer_ids.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "需要 from_peer_ids 或 all_paired",
        );
    }
    match super::client::import_referrals(&manager, &req.from_peer_ids, req.all_paired).await {
        Ok(value) => axum::Json(value).into_response(),
        Err(error) => api_error(StatusCode::BAD_GATEWAY, "import_failed", &error.to_string()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchTarget {
    #[serde(default)]
    peer_id: Option<String>,
    #[serde(default)]
    addrs: Vec<String>,
    #[serde(default)]
    identity_pubkey: Option<String>,
    #[serde(default)]
    tls_fp: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchPairRequest {
    targets: Vec<BatchTarget>,
}

#[derive(Debug, Serialize)]
struct BatchResult {
    peer_id: Option<String>,
    name: Option<String>,
    status: String,
    pair_id: Option<String>,
    error: Option<String>,
    expires_in_secs: Option<u64>,
}

async fn batch_pair(
    State(manager): State<PeerManager>,
    body: Result<axum::Json<BatchPairRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(axum::Json(req)) = body else {
        return api_error(StatusCode::BAD_REQUEST, "invalid_request", "请求体非法");
    };
    // 最多 4 路并发。
    let semaphore = Arc::new(tokio::sync::Semaphore::new(4));
    let mut tasks = Vec::new();
    for target in req.targets {
        let manager = manager.clone();
        let sem = Arc::clone(&semaphore);
        tasks.push(tokio::spawn(async move {
            let _permit = sem.acquire_owned().await;
            run_batch_target(&manager, target).await
        }));
    }
    let mut results = Vec::new();
    for task in tasks {
        if let Ok(result) = task.await {
            results.push(result);
        }
    }
    axum::Json(json!({"results": results})).into_response()
}

async fn run_batch_target(manager: &PeerManager, target: BatchTarget) -> BatchResult {
    let base_url = match resolve_batch_base(manager, &target).await {
        Ok(base) => base,
        Err(error) => {
            return BatchResult {
                peer_id: target.peer_id.clone(),
                name: None,
                status: "failed".to_string(),
                pair_id: None,
                error: Some(error),
                expires_in_secs: None,
            };
        }
    };
    match initiate_pairing(
        manager,
        &base_url,
        target.identity_pubkey.as_deref(),
        target.tls_fp.as_deref(),
    )
    .await
    {
        Ok(start) => {
            if start.mode == "open" {
                // 批量已做整批确认：直接完成 open 握手。
                match complete_open_pairing(manager, &start.pair_id).await {
                    Ok(peer) => BatchResult {
                        peer_id: Some(peer.peer_id.clone()),
                        name: Some(peer.name.clone()),
                        status: "paired".to_string(),
                        pair_id: Some(start.pair_id),
                        error: None,
                        expires_in_secs: None,
                    },
                    Err(error) => BatchResult {
                        peer_id: target.peer_id,
                        name: None,
                        status: "failed".to_string(),
                        pair_id: Some(start.pair_id),
                        error: Some(error.to_string()),
                        expires_in_secs: None,
                    },
                }
            } else {
                let expires = {
                    let guard = manager.sessions().lock().await;
                    guard.sessions.get(&start.pair_id).map(|session| {
                        session
                            .expires_at
                            .saturating_duration_since(Instant::now())
                            .as_secs()
                    })
                };
                let name = {
                    let guard = manager.sessions().lock().await;
                    guard
                        .sessions
                        .get(&start.pair_id)
                        .map(|session| session.peer_name.clone())
                };
                BatchResult {
                    peer_id: target.peer_id,
                    name,
                    status: "awaiting_local_pin".to_string(),
                    pair_id: Some(start.pair_id),
                    error: None,
                    expires_in_secs: expires,
                }
            }
        }
        Err(error) => BatchResult {
            peer_id: target.peer_id,
            name: None,
            status: "failed".to_string(),
            pair_id: None,
            error: Some(error.to_string()),
            expires_in_secs: None,
        },
    }
}

async fn resolve_batch_base(manager: &PeerManager, target: &BatchTarget) -> Result<String, String> {
    if let Some(addrs) = Some(&target.addrs)
        && let Some(first) = addrs.first()
    {
        return super::discovery::parse_manual_address(first);
    }
    if let Some(peer_id) = target.peer_id.as_deref()
        && let Some(candidate) = manager
            .store()
            .list_candidates()
            .await
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|item| item.peer_id == peer_id)
    {
        if !candidate.base_url.is_empty() {
            return super::client::normalize_base_url(&candidate.base_url);
        }
        if let Some(addr) = candidate.addrs.first() {
            return super::discovery::parse_manual_address(addr);
        }
    }
    Err("目标没有可用地址".to_string())
}

// ---------- PUT / DELETE 对端 ----------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdatePeerRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    allowed_cards: Option<Vec<String>>,
    #[serde(default)]
    allow_delegate: Option<bool>,
    #[serde(default)]
    allow_peer_relay: Option<bool>,
    #[serde(default)]
    tool_policy: Option<Value>,
    #[serde(default)]
    sandbox: Option<String>,
    #[serde(default)]
    max_running_tasks: Option<u32>,
}

#[allow(clippy::too_many_arguments)]
async fn update_peer(
    State(manager): State<PeerManager>,
    Path(peer_id): Path<String>,
    body: Result<axum::Json<UpdatePeerRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(axum::Json(req)) = body else {
        return api_error(StatusCode::BAD_REQUEST, "invalid_request", "请求体非法");
    };
    let tool_policy = match req.tool_policy {
        Some(value) => match parse_tool_policy(&value) {
            Ok(map) => Some(map),
            Err(error) => return api_error(StatusCode::BAD_REQUEST, "invalid_request", &error),
        },
        None => None,
    };
    if let Some(sandbox) = req.sandbox.as_deref()
        && let Err(error) = super::validate_peer_sandbox(sandbox)
    {
        return api_error(StatusCode::BAD_REQUEST, "invalid_request", &error);
    }
    if let Some(max) = req.max_running_tasks
        && max < 1
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "max_running_tasks 必须 >= 1",
        );
    }
    match manager
        .store()
        .update_acl(
            &peer_id,
            req.name,
            req.allowed_cards,
            req.allow_delegate,
            req.allow_peer_relay,
            tool_policy,
            req.sandbox,
            req.max_running_tasks,
        )
        .await
    {
        Ok(()) => {
            manager.notify_event("peers_changed");
            match manager.peer_record(&peer_id).await {
                Ok(Some(record)) => {
                    axum::Json(json!({"ok": true, "peer": peer_summary_json(&record)}))
                        .into_response()
                }
                _ => axum::Json(json!({"ok": true})).into_response(),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            api_error(StatusCode::NOT_FOUND, "not_found", "对端不存在")
        }
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &error.to_string(),
        ),
    }
}

async fn delete_peer(State(manager): State<PeerManager>, Path(peer_id): Path<String>) -> Response {
    if let Err(error) = manager.store().delete_peer(&peer_id).await {
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &error.to_string(),
        );
    }
    let _ = manager.store().remove_outbound_token(&peer_id).await;
    manager.notify_event("peers_changed");
    axum::Json(json!({"ok": true})).into_response()
}

// ---------- A 侧核心：PIN 尝试与 open 完成 ----------

async fn submit_pin_attempt(
    manager: &PeerManager,
    pair_id: &str,
    pin: &str,
) -> Result<Value, PeerError> {
    // 锁内取快照并占位 in_flight（不跨网络持锁）。
    let snapshot = {
        let mut guard = manager.sessions().lock().await;
        let now = Instant::now();
        guard.purge_expired(now);
        let Some(session) = guard.sessions.get_mut(pair_id) else {
            return Err(PeerError::NotFound("配对会话不存在或已过期".to_string()));
        };
        if session.mode != Mode::Pin || session.role != Role::Initiator {
            return Err(PeerError::Invalid("该会话不是 PIN 发起方".to_string()));
        }
        let SessionState::InitiatorPin {
            last_attempt,
            in_flight,
            last_error,
            peer_public_base,
            ..
        } = &mut session.state
        else {
            return Err(PeerError::Invalid("会话状态非法".to_string()));
        };
        if *in_flight {
            return Err(PeerError::Invalid("上一次 PIN 提交尚未完成".to_string()));
        }
        *in_flight = true;
        *last_error = None;
        let attempt = *last_attempt + 1;
        InitiatorPinContext {
            pair_id: session.pair_id.clone(),
            attempt,
            peer_name: session.peer_name.clone(),
            peer_id: session.peer_id.clone(),
            peer_pubkey: session.peer_pubkey,
            peer_tls_fp: session.peer_tls_fp.clone(),
            peer_nonce: session.peer_nonce.clone(),
            peer_public_base: peer_public_base.clone(),
            local_nonce: session.local_nonce.clone(),
        }
    };
    let result = run_pin_attempt(manager, &snapshot, pin).await;
    // 锁内恢复 in_flight 并记录结果。
    {
        let mut guard = manager.sessions().lock().await;
        if let Some(session) = guard.sessions.get_mut(pair_id)
            && let SessionState::InitiatorPin {
                last_attempt,
                in_flight,
                last_error,
                ..
            } = &mut session.state
        {
            *in_flight = false;
            if result.is_ok() {
                *last_attempt = snapshot.attempt;
                *last_error = None;
            } else if let Err(error) = &result {
                *last_error = Some(error.to_string());
            }
        }
    }
    manager.notify_event("pairing_sessions_changed");
    result
}

struct InitiatorPinContext {
    pair_id: String,
    attempt: u32,
    peer_name: String,
    peer_id: String,
    peer_pubkey: [u8; 32],
    peer_tls_fp: String,
    peer_nonce: String,
    peer_public_base: String,
    local_nonce: String,
}

async fn run_pin_attempt(
    manager: &PeerManager,
    context: &InitiatorPinContext,
    pin: &str,
) -> Result<Value, PeerError> {
    // 首次接触用 bootstrap client；拿到响应后核对证书指纹与 tls_fp_b。
    let client = super::tls::bootstrap_client().map_err(PeerError::Init)?;
    let (state_a, m_bytes) = crypto::spake2_start_a(
        pin,
        manager.inner.identity.pubkey_bytes(),
        &context.peer_pubkey,
    );
    let spake2_a = crypto::b64_encode(&m_bytes);
    let response = client
        .post(format!("{}/pair/pake1", context.peer_public_base))
        .timeout(Duration::from_secs(10))
        .json(&json!({
            "pair_id": context.pair_id,
            "attempt": context.attempt,
            "spake2_a": spake2_a,
        }))
        .send()
        .await
        .map_err(|error| PeerError::Protocol(format!("pake1 请求失败: {error}")))?;
    let status = response.status().as_u16();
    let cert_fp = super::tls::response_cert_fp(&response);
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if status != 200 {
        return Ok(json!({
            "ok": false,
            "error": body.get("error").and_then(Value::as_str).unwrap_or("pair_failed"),
            "attempts_remaining": body.get("attempts_remaining"),
            "attempt": context.attempt,
        }));
    }
    if let Some(actual) = cert_fp.as_deref()
        && let (Ok(expected), Ok(actual_bytes)) = (
            crypto::decode_hex32(&context.peer_tls_fp),
            crypto::decode_hex32(actual),
        )
        && !crypto::constant_time_eq(&expected, &actual_bytes)
    {
        return Err(PeerError::Protocol("对端 TLS 证书指纹不匹配".to_string()));
    }
    let spake2_b = body
        .get("spake2_b")
        .and_then(Value::as_str)
        .ok_or_else(|| PeerError::Protocol("pake1 响应缺少 spake2_b".to_string()))?;
    let Ok(n_bytes) = crypto::b64_decode(spake2_b) else {
        return Err(PeerError::Protocol("spake2_b 非法".to_string()));
    };
    let Ok(k) = crypto::spake2_finish(state_a, &n_bytes) else {
        return Err(PeerError::Protocol("SPAKE2 失败".to_string()));
    };
    let transcript = crypto::build_transcript(
        "pin",
        &context.pair_id,
        &manager.public_base(),
        &context.peer_public_base,
        manager.name(),
        &context.peer_name,
        &manager.identity_pubkey(),
        &crypto::b64_encode(&context.peer_pubkey),
        &context.local_nonce,
        &context.peer_nonce,
        manager.tls_fp(),
        &context.peer_tls_fp,
        ("spake2_a", &spake2_a),
        ("spake2_b", spake2_b),
    );
    let t = crypto::transcript_hash(&transcript);
    let (k_mac, k_enc) = super::pairing::derive_pin_keys(&k, &t);
    let expected_confirm_b = crypto::confirm_b(&k_mac, &t);
    let confirm_b_ok = body
        .get("confirm_b")
        .and_then(Value::as_str)
        .and_then(|encoded| crypto::b64_decode(encoded).ok())
        .is_some_and(|value| crypto::constant_time_eq(&value, &expected_confirm_b));
    let sig_b_ok = body
        .get("sig_b")
        .and_then(Value::as_str)
        .is_some_and(|sig| {
            crypto::verify_identity(
                &context.peer_pubkey,
                &crypto::signed_message(crypto::SIG_PIN_B, &t),
                sig,
            )
        });
    let attempts_remaining = body
        .get("attempts_remaining")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if !(confirm_b_ok && sig_b_ok) {
        // A 本地校验失败：不发 finish，清零临时密钥。
        if attempts_remaining == 0 {
            let _ = client
                .post(format!("{}/pair/cancel", context.peer_public_base))
                .timeout(Duration::from_secs(3))
                .json(&json!({"pair_id": context.pair_id}))
                .send()
                .await;
        }
        return Ok(json!({
            "ok": false,
            "error": "pin_mismatch_or_bad_sig",
            "attempts_remaining": attempts_remaining,
            "attempt": context.attempt,
        }));
    }
    // 通过：生成 token_b_calls_a 并加密，发 finish。
    let token_b_calls_a = crypto::random_token_hex();
    let Ok(enc_token_a) =
        super::pairing::seal_token_a(&k_enc, &context.pair_id, &t, &token_b_calls_a)
    else {
        return Err(PeerError::Protocol("加密 token 失败".to_string()));
    };
    let sig_a = manager
        .inner
        .identity
        .sign(&crypto::signed_message(crypto::SIG_PIN_A, &t));
    let confirm_a = crypto::b64_encode(&crypto::confirm_a(&k_mac, &t));
    let finish = client
        .post(format!("{}/pair/finish", context.peer_public_base))
        .timeout(Duration::from_secs(10))
        .json(&json!({
            "pair_id": context.pair_id,
            "attempt": context.attempt,
            "confirm_a": confirm_a,
            "sig_a": sig_a,
            "enc_token_a": enc_token_a,
        }))
        .send()
        .await
        .map_err(|error| PeerError::Protocol(format!("finish 请求失败: {error}")))?;
    let finish_status = finish.status().as_u16();
    let finish_fp = super::tls::response_cert_fp(&finish);
    let finish_body: Value = finish.json().await.unwrap_or(Value::Null);
    if finish_status != 200 {
        return Ok(json!({
            "ok": false,
            "error": finish_body.get("error").and_then(Value::as_str).unwrap_or("pair_failed"),
            "attempts_remaining": finish_body.get("attempts_remaining"),
            "attempt": context.attempt,
        }));
    }
    if let Some(actual) = finish_fp.as_deref()
        && let (Ok(expected), Ok(actual_bytes)) = (
            crypto::decode_hex32(&context.peer_tls_fp),
            crypto::decode_hex32(actual),
        )
        && !crypto::constant_time_eq(&expected, &actual_bytes)
    {
        return Err(PeerError::Protocol("对端 TLS 证书指纹不匹配".to_string()));
    }
    let sig_b = finish_body
        .get("sig_b")
        .and_then(Value::as_str)
        .ok_or_else(|| PeerError::Protocol("finish 响应缺少 sig_b".to_string()))?;
    if !crypto::verify_identity(
        &context.peer_pubkey,
        &crypto::signed_message(crypto::SIG_PIN_B, &t),
        sig_b,
    ) {
        return Err(PeerError::Protocol("sig_b 验签失败".to_string()));
    }
    let enc_token_b = finish_body
        .get("enc_token_b")
        .and_then(Value::as_str)
        .ok_or_else(|| PeerError::Protocol("finish 响应缺少 enc_token_b".to_string()))?;
    let token_a_calls_b = super::pairing::open_token_b(&k_enc, &context.pair_id, &t, enc_token_b)
        .map_err(|_| PeerError::Protocol("解 enc_token_b 失败".to_string()))?;
    // A 侧落盘：写 peers 行（token_b_calls_a 哈希）与 token_a_calls_b 文件。
    let inbound_hash = hex::encode(crypto::sha256(token_b_calls_a.as_bytes()));
    let addrs = initial_addrs_local(&context.peer_public_base);
    let record = super::peer_record_for(
        &context.peer_id,
        &context.peer_name,
        &crypto::b64_encode(&context.peer_pubkey),
        &context.peer_tls_fp,
        &inbound_hash,
        &context.peer_public_base,
        addrs,
        super::store::now_secs(),
    );
    manager.store().upsert_peer(record).await?;
    manager
        .store()
        .write_outbound_token(&context.peer_id, &token_a_calls_b)
        .await?;
    {
        let mut guard = manager.sessions().lock().await;
        guard.sessions.remove(&context.pair_id);
    }
    manager.notify_event("peers_changed");
    spawn_post_pair_probe(manager.clone(), context.peer_id.clone());
    Ok(json!({
        "ok": true,
        "pair_id": context.pair_id,
        "peer_id": context.peer_id,
    }))
}

fn initial_addrs_local(base_url: &str) -> Vec<String> {
    let mut addrs = Vec::new();
    if let Some(host_port) = super::store::base_url_host_port(base_url) {
        super::store::push_addr(&mut addrs, host_port);
    }
    addrs
}

/// A 侧完成 open 握手（手动确认或批量自动路径）。
async fn complete_open_pairing(
    manager: &PeerManager,
    pair_id: &str,
) -> Result<super::store::PeerRecord, PeerError> {
    // 锁内确认会话为 open 发起方并标记已确认，取快照。
    let context = {
        let mut guard = manager.sessions().lock().await;
        let now = Instant::now();
        guard.purge_expired(now);
        let Some(session) = guard.sessions.get_mut(pair_id) else {
            return Err(PeerError::NotFound("配对会话不存在或已过期".to_string()));
        };
        if session.mode != Mode::Open || session.role != Role::Initiator {
            return Err(PeerError::Invalid("该会话不是 open 发起方".to_string()));
        }
        let SessionState::InitiatorOpen {
            confirmed_direct,
            ephem_priv,
            ephem_pub,
            ephem_pub_b,
            peer_public_base,
            ..
        } = &mut session.state
        else {
            return Err(PeerError::Invalid("会话状态非法".to_string()));
        };
        *confirmed_direct = true;
        InitiatorOpenContext {
            pair_id: session.pair_id.clone(),
            peer_name: session.peer_name.clone(),
            peer_id: session.peer_id.clone(),
            peer_pubkey: session.peer_pubkey,
            peer_tls_fp: session.peer_tls_fp.clone(),
            peer_nonce: session.peer_nonce.clone(),
            peer_public_base: peer_public_base.clone(),
            local_nonce: session.local_nonce.clone(),
            ephem_priv: *ephem_priv,
            ephem_pub: *ephem_pub,
            ephem_pub_b: *ephem_pub_b,
        }
    };
    let Some(ephem_pub_b) = context.ephem_pub_b else {
        return Err(PeerError::Protocol("缺少 ephem_pub_b".to_string()));
    };
    let transcript = crypto::build_transcript(
        "open",
        &context.pair_id,
        &manager.public_base(),
        &context.peer_public_base,
        manager.name(),
        &context.peer_name,
        &manager.identity_pubkey(),
        &crypto::b64_encode(&context.peer_pubkey),
        &context.local_nonce,
        &context.peer_nonce,
        manager.tls_fp(),
        &context.peer_tls_fp,
        ("ephem_pub_a", &crypto::b64_encode(&context.ephem_pub)),
        ("ephem_pub_b", &crypto::b64_encode(&ephem_pub_b)),
    );
    let t_open = crypto::transcript_hash(&transcript);
    let Ok(shared) = crypto::x25519_shared(&context.ephem_priv, &ephem_pub_b) else {
        return Err(PeerError::Protocol("X25519 共享密钥非法".to_string()));
    };
    let k_enc = super::pairing::derive_open_enc(&shared, &t_open);
    let token_b_calls_a = crypto::random_token_hex();
    let Ok(enc_token_a) =
        super::pairing::seal_token_a(&k_enc, &context.pair_id, &t_open, &token_b_calls_a)
    else {
        return Err(PeerError::Protocol("加密 token 失败".to_string()));
    };
    let sig_a = manager
        .inner
        .identity
        .sign(&crypto::signed_message(crypto::SIG_OPEN_A, &t_open));
    let client = super::tls::bootstrap_client().map_err(PeerError::Init)?;
    let response = client
        .post(format!("{}/pair/finish", context.peer_public_base))
        .timeout(Duration::from_secs(10))
        .json(&json!({
            "pair_id": context.pair_id,
            "sig_a": sig_a,
            "enc_token_a": enc_token_a,
        }))
        .send()
        .await
        .map_err(|error| PeerError::Protocol(format!("open finish 请求失败: {error}")))?;
    let status = response.status().as_u16();
    let cert_fp = super::tls::response_cert_fp(&response);
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if status != 200 {
        let code = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("pair_failed");
        return Err(PeerError::Protocol(format!("open finish 被拒: {code}")));
    }
    if let Some(actual) = cert_fp.as_deref()
        && let (Ok(expected), Ok(actual_bytes)) = (
            crypto::decode_hex32(&context.peer_tls_fp),
            crypto::decode_hex32(actual),
        )
        && !crypto::constant_time_eq(&expected, &actual_bytes)
    {
        return Err(PeerError::Protocol("对端 TLS 证书指纹不匹配".to_string()));
    }
    let sig_b = body
        .get("sig_b")
        .and_then(Value::as_str)
        .ok_or_else(|| PeerError::Protocol("finish 响应缺少 sig_b".to_string()))?;
    if !crypto::verify_identity(
        &context.peer_pubkey,
        &crypto::signed_message(crypto::SIG_OPEN_B, &t_open),
        sig_b,
    ) {
        return Err(PeerError::Protocol("sig_b 验签失败".to_string()));
    }
    let enc_token_b = body
        .get("enc_token_b")
        .and_then(Value::as_str)
        .ok_or_else(|| PeerError::Protocol("finish 响应缺少 enc_token_b".to_string()))?;
    let token_a_calls_b =
        super::pairing::open_token_b(&k_enc, &context.pair_id, &t_open, enc_token_b)
            .map_err(|_| PeerError::Protocol("解 enc_token_b 失败".to_string()))?;
    let inbound_hash = hex::encode(crypto::sha256(token_b_calls_a.as_bytes()));
    let addrs = initial_addrs_local(&context.peer_public_base);
    let record = super::peer_record_for(
        &context.peer_id,
        &context.peer_name,
        &crypto::b64_encode(&context.peer_pubkey),
        &context.peer_tls_fp,
        &inbound_hash,
        &context.peer_public_base,
        addrs,
        super::store::now_secs(),
    );
    manager.store().upsert_peer(record.clone()).await?;
    manager
        .store()
        .write_outbound_token(&context.peer_id, &token_a_calls_b)
        .await?;
    {
        let mut guard = manager.sessions().lock().await;
        guard.sessions.remove(&context.pair_id);
    }
    manager.notify_event("peers_changed");
    spawn_post_pair_probe(manager.clone(), context.peer_id.clone());
    Ok(record)
}

struct InitiatorOpenContext {
    pair_id: String,
    peer_name: String,
    peer_id: String,
    peer_pubkey: [u8; 32],
    peer_tls_fp: String,
    peer_nonce: String,
    peer_public_base: String,
    local_nonce: String,
    ephem_priv: [u8; 32],
    ephem_pub: [u8; 32],
    ephem_pub_b: Option<[u8; 32]>,
}

// ---------- 测试辅助（仅 cfg(test)） ----------

#[cfg(test)]
pub(crate) async fn test_submit_pin(manager: &PeerManager, pair_id: &str, pin: &str) -> Value {
    submit_pin_attempt(manager, pair_id, pin)
        .await
        .unwrap_or_else(|error| json!({"ok": false, "error": error.to_string()}))
}

#[cfg(test)]
pub(crate) async fn test_used_attempts(manager: &PeerManager, pair_id: &str) -> u32 {
    let guard = manager.sessions().lock().await;
    match guard.sessions.get(pair_id).map(|session| &session.state) {
        Some(super::pairing::SessionState::ResponderPin { used_attempts, .. }) => *used_attempts,
        _ => 0,
    }
}

#[cfg(test)]
pub(crate) async fn test_complete_open(
    manager: &PeerManager,
    pair_id: &str,
) -> Result<super::store::PeerRecord, PeerError> {
    complete_open_pairing(manager, pair_id).await
}

/// 配对后后台双向实测：用钉证书 client 带出站 token 请求 `GET /agents`。
pub(crate) fn spawn_post_pair_probe(manager: PeerManager, peer_id: String) {
    tokio::spawn(async move {
        let _ = probe_peer(&manager, &peer_id).await;
    });
}

pub(crate) async fn probe_peer(manager: &PeerManager, peer_id: &str) -> Result<u16, PeerError> {
    let record = manager
        .store()
        .get_peer(peer_id)
        .await?
        .ok_or_else(|| PeerError::NotFound(peer_id.to_string()))?;
    let token = manager
        .outbound_token(peer_id)
        .await?
        .ok_or_else(|| PeerError::Invalid(format!("对端 {peer_id} 缺少出站 token")))?;
    let client = manager.pinned_client(&record.tls_fp)?;
    let candidates = probe_candidates(&record);
    for candidate in candidates {
        let url = format!("{candidate}/agents");
        let response = client
            .get(&url)
            .bearer_auth(&token)
            .timeout(Duration::from_secs(10))
            .send()
            .await;
        let Ok(response) = response else {
            continue;
        };
        let status = response.status().as_u16();
        match status {
            200 | 404 => {
                // 200 或 404 都说明 TLS 钉住与 Bearer 鉴权都通了。
                let mut addrs = record.addrs.clone();
                let base_host_port = super::store::base_url_host_port(&candidate);
                if let Some(host_port) = base_host_port {
                    addrs.retain(|item| item != &host_port);
                    addrs.insert(0, host_port);
                    addrs.truncate(8);
                }
                let _ = manager
                    .store()
                    .touch_peer(peer_id, addrs, super::store::now_secs())
                    .await;
                return Ok(status);
            }
            401 => {
                return Ok(401);
            }
            _ => continue,
        }
    }
    Err(PeerError::Protocol("对端连通性实测未通过".to_string()))
}

fn probe_candidates(record: &super::store::PeerRecord) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(base) = super::client::normalize_base_url(&record.base_url)
        && !base.is_empty()
    {
        out.push(base);
    }
    for addr in &record.addrs {
        if let Ok(url) = super::discovery::parse_manual_address(addr)
            && !out.contains(&url)
        {
            out.push(url);
        }
    }
    out
}
