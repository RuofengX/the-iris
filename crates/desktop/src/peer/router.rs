//! 对端 HTTPS 监听器根路由（PRD 2.2 / 5.3 / 5.4 / 7.2）。
//!
//! 包含 `/healthz`、`/.well-known/iris-peer`、`/pair/*` 与受 Bearer 保护的
//! `/peers/referrals`；**不**包含 `/.well-known/agent-card.json`、`/agents` 等 A2A
//! 路由（由主线程用 `infer::gated_agents_router` 合并到同一监听器）。

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::{Instant as TokioInstant, sleep_until};

use super::crypto;
use super::pairing::{
    Mode, PairSession, PairingSessionView, Pake1Cache, ResponderStatus, Role, SessionState,
};
use super::store::{self, now_secs};
use super::{PeerError, PeerManager};

/// 单个来源 IP 的滑动窗口限速状态。
pub struct RateWindow {
    /// 窗口起点。
    pub started: Instant,
    /// `/pair/start` 次数。
    pub starts: u32,
    /// 其他 `/pair/*` 次数。
    pub others: u32,
}

impl RateWindow {
    fn fresh(now: Instant) -> Self {
        Self {
            started: now,
            starts: 0,
            others: 0,
        }
    }

    fn roll(&mut self, now: Instant) {
        if now.duration_since(self.started) >= Duration::from_secs(60) {
            *self = Self::fresh(now);
        }
    }
}

/// 对端 ACL 快照（主线程构造 `GateDecision` 用）。
#[derive(Debug, Clone, Serialize)]
pub struct AclSnapshot {
    /// 对端 `peer_id`。
    pub peer_id: String,
    /// 允许的卡片 id。
    pub allowed_cards: Vec<String>,
    /// 工具策略。
    pub tool_policy: BTreeMap<String, crate::policy::PolicyValue>,
    /// 是否允许 `delegate`。
    pub allow_delegate: bool,
    /// 是否允许中继到第三方对端。
    pub allow_peer_relay: bool,
    /// 沙箱租户名。
    pub sandbox: String,
    /// 并发任务上限。
    pub max_running_tasks: u32,
    /// infer 主体字符串 `peer:<peer_id>`。
    pub principal: String,
}

/// 构造对端 HTTPS 监听器根路由。
pub fn peer_router(manager: PeerManager) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/.well-known/iris-peer", get(well_known))
        .route("/pair/start", post(pair_start))
        .route("/pair/pake1", post(pair_pake1))
        .route("/pair/finish", post(pair_finish))
        .route("/pair/cancel", post(pair_cancel))
        .route("/peers/referrals", get(peers_referrals))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(manager)
}

/// 错误响应：JSON `{"error": code, ...}`。
fn error_response(status: StatusCode, code: &str, extra: Value) -> Response {
    let mut body = json!({"error": code});
    if let (Some(target), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            target.insert(key.clone(), value.clone());
        }
    }
    (status, axum::Json(body)).into_response()
}

fn rate_limited(retry_after: u64) -> Response {
    let mut response = error_response(StatusCode::TOO_MANY_REQUESTS, "rate_limited", json!({}));
    if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// 来源 IP 提取器：挂 `into_make_service_with_connect_info` 时取连接地址，否则回落
/// 一个固定占位地址（测试里没有 ConnectInfo 也能跑）。
pub struct SourceIp(pub IpAddr);

impl<S: Send + Sync> FromRequestParts<S> for SourceIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| addr.ip())
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
        Ok(Self(ip))
    }
}

/// 按来源 IP 限速，返回 `None` 表示放行。
fn check_rate(manager: &PeerManager, ip: IpAddr, is_start: bool) -> Option<u64> {
    let timings = manager.timings();
    let now = Instant::now();
    let Ok(mut map) = manager.inner.rate.lock() else {
        return None;
    };
    let window = map.entry(ip).or_insert_with(|| RateWindow::fresh(now));
    window.roll(now);
    let limit = if is_start {
        timings.start_per_minute
    } else {
        timings.other_per_minute
    };
    let counter = if is_start {
        &mut window.starts
    } else {
        &mut window.others
    };
    if *counter >= limit {
        let elapsed = now.duration_since(window.started).as_secs();
        return Some(60u64.saturating_sub(elapsed).max(1));
    }
    *counter += 1;
    None
}

/// 公开描述：`/healthz`。
async fn healthz() -> &'static str {
    "ok"
}

/// 极简公开描述：`/.well-known/iris-peer`。
async fn well_known(State(manager): State<PeerManager>) -> axum::Json<Value> {
    axum::Json(json!({
        "v": 1,
        "peer_id": manager.peer_id(),
        "name": manager.name(),
        "identity_pubkey": manager.identity_pubkey(),
        "pairing": true,
        "open_pair": manager.open_pairing(),
        "public_base": manager.public_base(),
    }))
}

/// 同步 Bearer 鉴权：命中返回对应 `peer_id`。
pub fn authenticate_peer_sync(manager: &PeerManager, headers: &HeaderMap) -> Option<String> {
    let header = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, credential) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let credential = credential.trim();
    if credential.is_empty() {
        return None;
    }
    let hash = hex::encode(crypto::sha256(credential.as_bytes()));
    let creds = manager.store().list_inbound_credentials_sync();
    for cred in creds {
        if crypto::constant_time_eq(hash.as_bytes(), cred.token_hash.as_bytes()) {
            return Some(cred.peer_id);
        }
    }
    None
}

fn unauthorized() -> Response {
    let mut response = error_response(StatusCode::UNAUTHORIZED, "unauthorized", json!({}));
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

/// 受 Bearer 保护的引荐列表（PRD 7.2）：绝不包含 token 与 ACL。
async fn peers_referrals(State(manager): State<PeerManager>, headers: HeaderMap) -> Response {
    let Some(caller) = authenticate_peer_sync(&manager, &headers) else {
        return unauthorized();
    };
    match manager.store().list_peers().await {
        Ok(peers) => {
            let entries: Vec<Value> = peers
                .into_iter()
                .filter(|record| record.peer_id != caller && record.peer_id != manager.peer_id())
                .take(256)
                .map(|record| {
                    json!({
                        "peer_id": record.peer_id,
                        "name": record.name,
                        "identity_pubkey": record.identity_pubkey,
                        "tls_fp": record.tls_fp,
                        "base_url": record.base_url,
                        "addrs": record.addrs,
                        "last_seen_at": record.last_seen_at,
                    })
                })
                .collect();
            axum::Json(json!({"v": 1, "peers": entries})).into_response()
        }
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal", json!({})),
    }
}

// ---------- 配对请求体（全部 deny_unknown_fields） ----------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairStartRequest {
    v: u32,
    name: String,
    identity_pubkey: String,
    tls_fp: String,
    nonce: String,
    public_base: String,
    #[serde(default)]
    ephem_pub_a: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairPake1Request {
    pair_id: String,
    attempt: u32,
    spake2_a: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairFinishRequest {
    pair_id: String,
    #[serde(default)]
    attempt: Option<u32>,
    #[serde(default)]
    confirm_a: Option<String>,
    sig_a: String,
    enc_token_a: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairCancelRequest {
    pair_id: String,
}

/// `POST /pair/start`：按 B 当前 `open_pairing` 决定本次会话 mode。
async fn pair_start(
    State(manager): State<PeerManager>,
    SourceIp(ip): SourceIp,
    body: Result<axum::Json<PairStartRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(retry) = check_rate(&manager, ip, true) {
        return rate_limited(retry);
    }
    let Ok(axum::Json(req)) = body else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    };
    if req.v != 1 {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    }
    let Ok(peer_pubkey) = crypto::b64_decode_32(&req.identity_pubkey) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    };
    if crypto::decode_hex32(&req.tls_fp).is_err() || crypto::decode_hex16(&req.nonce).is_err() {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    }
    let Ok(public_base_a) = super::client::normalize_base_url(&req.public_base) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    };
    let peer_id = crypto::peer_id_from_pubkey(&peer_pubkey);
    if peer_id == manager.peer_id() {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    }
    let mode = if manager.open_pairing() {
        Mode::Open
    } else {
        Mode::Pin
    };
    let ephem_pub_a = match (mode, req.ephem_pub_a.as_deref()) {
        (Mode::Open, Some(encoded)) => match crypto::b64_decode_32(encoded) {
            Ok(bytes) => Some(bytes),
            Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({})),
        },
        (Mode::Open, None) => {
            return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
        }
        (Mode::Pin, Some(_)) => {
            return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
        }
        (Mode::Pin, None) => None,
    };
    let timings = manager.timings();
    let now = Instant::now();
    let pair_id = crypto::random_hex16();
    let local_nonce = crypto::random_hex16();
    let mut response_ephem_pub_b: Option<[u8; 32]> = None;
    let state = match mode {
        Mode::Pin => {
            let pin = crypto::generate_pin();
            eprintln!("peer：配对会话 {} 等待 PIN", &pair_id[..8]);
            SessionState::ResponderPin {
                pin,
                used_attempts: 0,
                active_attempt: 0,
                status: ResponderStatus::AwaitingPin,
                cached: None,
                confirm_deadline: None,
            }
        }
        Mode::Open => {
            let (ephem_priv, ephem_pub) = crypto::x25519_keypair();
            response_ephem_pub_b = Some(ephem_pub);
            SessionState::ResponderOpen {
                ephem_priv,
                ephem_pub,
                ephem_pub_a: ephem_pub_a.unwrap_or([0u8; 32]),
            }
        }
    };
    let session = PairSession {
        pair_id: pair_id.clone(),
        role: Role::Responder,
        mode,
        peer_name: req.name.clone(),
        peer_id,
        peer_pubkey,
        peer_tls_fp: req.tls_fp.clone(),
        peer_nonce: req.nonce.clone(),
        peer_public_base: public_base_a,
        local_nonce: local_nonce.clone(),
        created_at: now,
        expires_at: now + timings.session_ttl,
        peer_source_ip: Some(ip),
        error: None,
        state,
    };
    {
        let mut guard = manager.sessions().lock().await;
        let now = Instant::now();
        guard.purge_expired(now);
        if guard.active_count(now) >= timings.max_sessions {
            return rate_limited(60);
        }
        guard.sessions.insert(pair_id.clone(), session);
    }
    manager.notify_event("pairing_sessions_changed");
    schedule_expire(&manager, &pair_id, timings.session_ttl);
    let mut response = json!({
        "pair_id": pair_id,
        "mode": if mode == Mode::Pin { "pin" } else { "open" },
        "name": manager.name(),
        "identity_pubkey": manager.identity_pubkey(),
        "tls_fp": manager.tls_fp(),
        "nonce": local_nonce,
        "public_base": manager.public_base(),
        "ttl_secs": timings.session_ttl.as_secs(),
    });
    if mode == Mode::Pin {
        response["max_attempts"] = json!(5);
    } else if let Some(ephem_pub) = response_ephem_pub_b {
        response["ephem_pub_b"] = json!(crypto::b64_encode(&ephem_pub));
    }
    axum::Json(response).into_response()
}

/// 安排会话总 TTL 过期清理。
async fn expire_watch(manager: PeerManager, pair_id: String, deadline: Instant) {
    let target: TokioInstant = TokioInstant::from_std(deadline);
    sleep_until(target).await;
    let removed = {
        let mut guard = manager.sessions().lock().await;
        let now = Instant::now();
        match guard.sessions.get(&pair_id) {
            Some(session) if session.is_expired(now) => guard.sessions.remove(&pair_id).is_some(),
            _ => false,
        }
    };
    if removed {
        manager.notify_event("pairing_sessions_changed");
    }
}

fn schedule_expire(manager: &PeerManager, pair_id: &str, ttl: Duration) {
    let manager = manager.clone();
    let pair_id = pair_id.to_string();
    let deadline = Instant::now() + ttl;
    tokio::spawn(async move {
        expire_watch(manager, pair_id, deadline).await;
    });
}

fn schedule_confirm_deadline(manager: &PeerManager, pair_id: &str, timeout: Duration) {
    let manager = manager.clone();
    let pair_id = pair_id.to_string();
    let deadline = Instant::now() + timeout;
    tokio::spawn(async move {
        let target: TokioInstant = TokioInstant::from_std(deadline);
        sleep_until(target).await;
        let changed = {
            let mut guard = manager.sessions().lock().await;
            let now = Instant::now();
            let Some(session) = guard.sessions.get_mut(&pair_id) else {
                return;
            };
            if let SessionState::ResponderPin {
                status,
                used_attempts,
                cached,
                confirm_deadline,
                ..
            } = &mut session.state
            {
                if *status == ResponderStatus::AwaitingConfirm
                    && confirm_deadline.is_some_and(|value| now >= value)
                {
                    *cached = None;
                    *confirm_deadline = None;
                    if *used_attempts >= 5 {
                        session.state = SessionState::Burned;
                    } else {
                        *status = ResponderStatus::AwaitingPin;
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if changed {
            manager.notify_event("pairing_sessions_changed");
        }
    });
}

/// `POST /pair/pake1`：B 侧 PIN 尝试状态机（PRD 5.3）。
///
/// SPAKE2 计算是纯 CPU（百微秒量级），在会话锁内一次做完，不在锁内 `await` 网络。
async fn pair_pake1(
    State(manager): State<PeerManager>,
    SourceIp(ip): SourceIp,
    body: Result<axum::Json<PairPake1Request>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(retry) = check_rate(&manager, ip, false) {
        return rate_limited(retry);
    }
    let Ok(axum::Json(req)) = body else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    };
    if crypto::decode_hex16(&req.pair_id).is_err() || req.attempt == 0 {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    }
    let Ok(m_bytes) = crypto::b64_decode(&req.spake2_a) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    };
    if m_bytes.len() != 33 {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    }
    let timings = manager.timings();
    let now = Instant::now();
    let mut guard = manager.sessions().lock().await;
    guard.purge_expired(now);
    let Some(session) = guard.sessions.get_mut(&req.pair_id) else {
        return error_response(StatusCode::GONE, "pair_expired_or_unknown", json!({}));
    };
    if session.role != Role::Responder || session.mode != Mode::Pin {
        return error_response(StatusCode::GONE, "pair_expired_or_unknown", json!({}));
    }
    let public_base_b = manager.public_base();
    let name_b = manager.name().to_string();
    let identity_pubkey_b = manager.identity_pubkey();
    let tls_fp_b = manager.tls_fp().to_string();
    let identity_pubkey_a = crypto::b64_encode(&session.peer_pubkey);
    let Some(PairSession {
        pair_id,
        peer_name,
        peer_nonce,
        peer_public_base,
        local_nonce,
        peer_tls_fp,
        peer_pubkey,
        state,
        ..
    }) = Some(session)
    else {
        unreachable!()
    };
    let SessionState::ResponderPin {
        pin,
        used_attempts,
        active_attempt,
        status,
        cached,
        confirm_deadline,
    } = state
    else {
        return match state {
            SessionState::Burned => {
                error_response(StatusCode::GONE, "attempts_exhausted", json!({}))
            }
            _ => error_response(StatusCode::GONE, "pair_expired_or_unknown", json!({})),
        };
    };
    // 同序号幂等重试：负载完全相同才返回缓存，不加计数。
    if req.attempt == *active_attempt {
        if cached
            .as_ref()
            .is_some_and(|entry| entry.m_bytes == m_bytes)
        {
            let response = cached.as_ref().map(|entry| entry.response.clone());
            return match response {
                Some(value) => axum::Json(value).into_response(),
                None => error_response(StatusCode::GONE, "pair_expired_or_unknown", json!({})),
            };
        }
        return error_response(StatusCode::CONFLICT, "attempt_conflict", json!({}));
    }
    if *used_attempts >= 5 {
        *state = SessionState::Burned;
        return error_response(StatusCode::GONE, "attempts_exhausted", json!({}));
    }
    if req.attempt != *active_attempt + 1 {
        return error_response(StatusCode::CONFLICT, "attempt_conflict", json!({}));
    }
    // 受理新尝试：立即计分，丢弃旧 attempt 缓存与密钥。
    *used_attempts += 1;
    *active_attempt = req.attempt;
    let used_now = *used_attempts;
    let pin_value = pin.clone();
    *cached = None;
    *confirm_deadline = None;
    *status = ResponderStatus::AwaitingConfirm;
    // 纯 CPU 计算留在锁内完成（不 await 网络）。
    let (state_b, n_bytes) = crypto::spake2_start_b(
        &pin_value,
        peer_pubkey,
        manager.inner.identity.pubkey_bytes(),
    );
    let Ok(k) = crypto::spake2_finish(state_b, &m_bytes) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    };
    let spake2_a_b64 = crypto::b64_encode(&m_bytes);
    let spake2_b_b64 = crypto::b64_encode(&n_bytes);
    let transcript = crypto::build_transcript(
        "pin",
        pair_id,
        peer_public_base,
        &public_base_b,
        peer_name,
        &name_b,
        &identity_pubkey_a,
        &identity_pubkey_b,
        peer_nonce,
        local_nonce,
        peer_tls_fp,
        &tls_fp_b,
        ("spake2_a", &spake2_a_b64),
        ("spake2_b", &spake2_b_b64),
    );
    let t = crypto::transcript_hash(&transcript);
    let (k_mac, k_enc) = super::pairing::derive_pin_keys(&k, &t);
    let confirm_b_bytes = crypto::confirm_b(&k_mac, &t);
    let sig_b = manager
        .inner
        .identity
        .sign(&crypto::signed_message(crypto::SIG_PIN_B, &t));
    let confirm_a_expected = crypto::confirm_a(&k_mac, &t);
    let attempts_remaining = 5u32.saturating_sub(used_now);
    let response = json!({
        "spake2_b": spake2_b_b64,
        "confirm_b": crypto::b64_encode(&confirm_b_bytes),
        "sig_b": sig_b,
        "attempt": req.attempt,
        "attempts_remaining": attempts_remaining,
    });
    *cached = Some(Pake1Cache {
        m_bytes: m_bytes.clone(),
        response: response.clone(),
        k_enc: crypto::Secret32(k_enc),
        t,
        sig_b,
        confirm_a_expected: crypto::Secret32(confirm_a_expected),
    });
    *confirm_deadline = Some(Instant::now() + timings.confirm_timeout);
    let pair_id_clone = pair_id.clone();
    drop(guard);
    schedule_confirm_deadline(&manager, &pair_id_clone, timings.confirm_timeout);
    manager.notify_event("pairing_sessions_changed");
    axum::Json(response).into_response()
}

/// `POST /pair/finish`：PIN 与 open 两种模式的收尾、token 落盘矩阵（PRD 5.5）。
async fn pair_finish(
    State(manager): State<PeerManager>,
    SourceIp(ip): SourceIp,
    body: Result<axum::Json<PairFinishRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(retry) = check_rate(&manager, ip, false) {
        return rate_limited(retry);
    }
    let Ok(axum::Json(req)) = body else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    };
    if crypto::decode_hex16(&req.pair_id).is_err() {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    }
    let mode = {
        let guard = manager.sessions().lock().await;
        guard.sessions.get(&req.pair_id).map(|session| session.mode)
    };
    match mode {
        None => error_response(StatusCode::GONE, "pair_expired_or_unknown", json!({})),
        Some(Mode::Pin) => finish_pin(&manager, req).await,
        Some(Mode::Open) => finish_open(&manager, req).await,
    }
}

async fn finish_pin(manager: &PeerManager, req: PairFinishRequest) -> Response {
    let Some(attempt) = req.attempt else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    };
    let Some(confirm_a) = req.confirm_a.as_deref() else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    };
    let Ok(confirm_a_bytes) = crypto::b64_decode(confirm_a) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    };
    if confirm_a_bytes.len() != 32 {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    }
    // 锁内完成全部验证与状态更新（纯 CPU，不跨网络 await）。
    let mut guard = manager.sessions().lock().await;
    let now = Instant::now();
    guard.purge_expired(now);
    let Some(session) = guard.sessions.get_mut(&req.pair_id) else {
        return error_response(StatusCode::GONE, "pair_expired_or_unknown", json!({}));
    };
    let SessionState::ResponderPin {
        used_attempts,
        active_attempt,
        status,
        cached,
        confirm_deadline,
        ..
    } = &mut session.state
    else {
        return match session.state {
            SessionState::Burned => {
                error_response(StatusCode::GONE, "attempts_exhausted", json!({}))
            }
            _ => error_response(StatusCode::GONE, "pair_expired_or_unknown", json!({})),
        };
    };
    if *status != ResponderStatus::AwaitingConfirm || attempt != *active_attempt {
        return error_response(StatusCode::CONFLICT, "attempt_conflict", json!({}));
    }
    let Some(entry) = cached.clone() else {
        return error_response(StatusCode::GONE, "pair_expired_or_unknown", json!({}));
    };
    let used_now = *used_attempts;
    let pair_id = session.pair_id.clone();
    let peer_id = session.peer_id.clone();
    let peer_name = session.peer_name.clone();
    let peer_pubkey = session.peer_pubkey;
    let peer_tls_fp = session.peer_tls_fp.clone();
    let peer_public_base = session.peer_public_base.clone();
    let peer_source_ip = session.peer_source_ip;

    // 常量时间比 confirm_a + verify_strict 验 sig_a + 解 enc_token_a。
    let confirm_ok =
        crypto::constant_time_eq(&confirm_a_bytes, entry.confirm_a_expected.as_bytes());
    let sig_ok = crypto::verify_identity(
        &peer_pubkey,
        &crypto::signed_message(crypto::SIG_PIN_A, &entry.t),
        &req.sig_a,
    );
    let token_b_calls_a = if confirm_ok && sig_ok {
        super::pairing::open_token_a(&entry.k_enc.0, &pair_id, &entry.t, &req.enc_token_a).ok()
    } else {
        None
    };
    let Some(token_b_calls_a) = token_b_calls_a else {
        // 失败：销毁当前 attempt 密钥；满 5 次烧毁，否则退回 AwaitingPin。
        *cached = None;
        *confirm_deadline = None;
        let burned = if used_now >= 5 {
            session.state = SessionState::Burned;
            true
        } else {
            *status = ResponderStatus::AwaitingPin;
            false
        };
        drop(guard);
        manager.notify_event("pairing_sessions_changed");
        return if burned {
            error_response(StatusCode::GONE, "attempts_exhausted", json!({}))
        } else {
            error_response(
                StatusCode::BAD_REQUEST,
                "pin_mismatch_or_bad_sig",
                json!({"attempts_remaining": 5u32.saturating_sub(used_now)}),
            )
        };
    };

    // 通过：生成 token_a_calls_b 并加密，落盘（锁内先记下会话信息，再释放锁写库）。
    let token_a_calls_b = crypto::random_token_hex();
    let Ok(enc_token_b) =
        super::pairing::seal_token_b(&entry.k_enc.0, &pair_id, &entry.t, &token_a_calls_b)
    else {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal", json!({}));
    };
    let sig_b = manager
        .inner
        .identity
        .sign(&crypto::signed_message(crypto::SIG_PIN_B, &entry.t));
    let inbound_hash = hex::encode(crypto::sha256(token_a_calls_b.as_bytes()));
    let addrs = initial_addrs(peer_source_ip, &peer_public_base, &peer_tls_fp);
    let record = super::peer_record_for(
        &peer_id,
        &peer_name,
        &crypto::b64_encode(&peer_pubkey),
        &peer_tls_fp,
        &inbound_hash,
        &peer_public_base,
        addrs,
        now_secs(),
    );
    guard.sessions.remove(&pair_id);
    drop(guard);
    if let Err(error) = persist_pairing(manager, &peer_id, &record, &token_b_calls_a).await {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            json!({"detail": error.to_string()}),
        );
    }
    manager.notify_event("peers_changed");
    super::api::spawn_post_pair_probe(manager.clone(), peer_id);
    axum::Json(json!({
        "ok": true,
        "sig_b": sig_b,
        "enc_token_b": enc_token_b,
    }))
    .into_response()
}

async fn finish_open(manager: &PeerManager, req: PairFinishRequest) -> Response {
    if req.attempt.is_some() || req.confirm_a.is_some() {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    }
    // 锁内重查 open_pairing 与取会话。
    let preparation = {
        let mut guard = manager.sessions().lock().await;
        let now = Instant::now();
        guard.purge_expired(now);
        let Some(session) = guard.sessions.get(&req.pair_id) else {
            return error_response(StatusCode::GONE, "pair_expired_or_unknown", json!({}));
        };
        if session.role != Role::Responder || session.mode != Mode::Open {
            return error_response(StatusCode::GONE, "pair_expired_or_unknown", json!({}));
        }
        if !manager.open_pairing() {
            guard.sessions.remove(&req.pair_id);
            manager.notify_event("pairing_sessions_changed");
            return error_response(StatusCode::FORBIDDEN, "open_pairing_disabled", json!({}));
        }
        let SessionState::ResponderOpen {
            ephem_priv,
            ephem_pub,
            ephem_pub_a,
        } = session.state
        else {
            return error_response(StatusCode::GONE, "pair_expired_or_unknown", json!({}));
        };
        Some(FinishOpenContext {
            session: PairSession {
                pair_id: session.pair_id.clone(),
                role: session.role,
                mode: session.mode,
                peer_name: session.peer_name.clone(),
                peer_id: session.peer_id.clone(),
                peer_pubkey: session.peer_pubkey,
                peer_tls_fp: session.peer_tls_fp.clone(),
                peer_nonce: session.peer_nonce.clone(),
                peer_public_base: session.peer_public_base.clone(),
                local_nonce: session.local_nonce.clone(),
                created_at: session.created_at,
                expires_at: session.expires_at,
                peer_source_ip: session.peer_source_ip,
                error: None,
                state: SessionState::Done,
            },
            ephem_priv,
            ephem_pub,
            ephem_pub_a,
        })
    };
    let Some(context) = preparation else {
        return error_response(StatusCode::GONE, "pair_expired_or_unknown", json!({}));
    };
    let FinishOpenContext {
        session,
        ephem_priv,
        ephem_pub,
        ephem_pub_a,
    } = context;
    let ephem_pub_a_b64 = crypto::b64_encode(&ephem_pub_a);
    let ephem_pub_b_b64 = crypto::b64_encode(&ephem_pub);
    let transcript = crypto::build_transcript(
        "open",
        &session.pair_id,
        &session.peer_public_base,
        &manager.public_base(),
        &session.peer_name,
        manager.name(),
        &crypto::b64_encode(&session.peer_pubkey),
        &manager.identity_pubkey(),
        &session.peer_nonce,
        &session.local_nonce,
        &session.peer_tls_fp,
        manager.tls_fp(),
        ("ephem_pub_a", &ephem_pub_a_b64),
        ("ephem_pub_b", &ephem_pub_b_b64),
    );
    let t_open = crypto::transcript_hash(&transcript);
    let Ok(shared) = crypto::x25519_shared(&ephem_priv, &ephem_pub_a) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "handshake_verification_failed",
            json!({}),
        );
    };
    let k_enc = super::pairing::derive_open_enc(&shared, &t_open);
    let sig_ok = crypto::verify_identity(
        &session.peer_pubkey,
        &crypto::signed_message(crypto::SIG_OPEN_A, &t_open),
        &req.sig_a,
    );
    let token_b_calls_a = if sig_ok {
        super::pairing::open_token_a(&k_enc, &session.pair_id, &t_open, &req.enc_token_a).ok()
    } else {
        None
    };
    let Some(token_b_calls_a) = token_b_calls_a else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "handshake_verification_failed",
            json!({}),
        );
    };
    let token_a_calls_b = crypto::random_token_hex();
    let Ok(enc_token_b) =
        super::pairing::seal_token_b(&k_enc, &session.pair_id, &t_open, &token_a_calls_b)
    else {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal", json!({}));
    };
    let sig_b = manager
        .inner
        .identity
        .sign(&crypto::signed_message(crypto::SIG_OPEN_B, &t_open));
    let addrs = initial_addrs(
        session.peer_source_ip,
        &session.peer_public_base,
        session.peer_tls_fp.as_str(),
    );
    let inbound_hash = hex::encode(crypto::sha256(token_a_calls_b.as_bytes()));
    let record = super::peer_record_for(
        &session.peer_id,
        &session.peer_name,
        &crypto::b64_encode(&session.peer_pubkey),
        &session.peer_tls_fp,
        &inbound_hash,
        &session.peer_public_base,
        addrs,
        now_secs(),
    );
    if let Err(error) = persist_pairing(manager, &session.peer_id, &record, &token_b_calls_a).await
    {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            json!({"detail": error.to_string()}),
        );
    }
    {
        let mut guard = manager.sessions().lock().await;
        guard.sessions.remove(&req.pair_id);
    }
    manager.notify_event("peers_changed");
    axum::Json(json!({
        "ok": true,
        "sig_b": sig_b,
        "enc_token_b": enc_token_b,
    }))
    .into_response()
}

struct FinishOpenContext {
    session: PairSession,
    ephem_priv: [u8; 32],
    ephem_pub: [u8; 32],
    ephem_pub_a: [u8; 32],
}

/// B 侧落盘：写 `peers` 行（含 `token_a_calls_b` 哈希）与 `token_b_calls_a` 的 0600 文件。
pub(crate) async fn persist_pairing(
    manager: &PeerManager,
    peer_id: &str,
    record: &store::PeerRecord,
    outbound_token: &str,
) -> Result<(), PeerError> {
    manager.store().upsert_peer(record.clone()).await?;
    manager
        .store()
        .write_outbound_token(peer_id, outbound_token)
        .await?;
    Ok(())
}

/// 初始地址候选：`base_url` 的 host:port 与握手来源；过滤回环。
fn initial_addrs(source_ip: Option<IpAddr>, base_url: &str, _tls_fp: &str) -> Vec<String> {
    let mut addrs = Vec::new();
    if let Some(host_port) = store::base_url_host_port(base_url) {
        store::push_addr(&mut addrs, host_port);
    }
    // 握手 TCP 来源 IP 配对方 `public_base` 端口（去回环，由 push_addr 过滤）。
    if let Some(ip) = source_ip
        && let Ok(parsed) = url::Url::parse(base_url)
        && let Some(port) = parsed.port()
    {
        let addr = match ip {
            IpAddr::V4(v4) => format!("{v4}:{port}"),
            IpAddr::V6(v6) => format!("[{v6}]:{port}"),
        };
        store::push_addr(&mut addrs, addr);
    }
    addrs
}

/// `POST /pair/cancel`：存在则作废会话，不存在也返回 `{"ok":true}`（防探测）。
async fn pair_cancel(
    State(manager): State<PeerManager>,
    SourceIp(ip): SourceIp,
    body: Result<axum::Json<PairCancelRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(retry) = check_rate(&manager, ip, false) {
        return rate_limited(retry);
    }
    let Ok(axum::Json(req)) = body else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    };
    if crypto::decode_hex16(&req.pair_id).is_err() {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", json!({}));
    }
    {
        let mut guard = manager.sessions().lock().await;
        guard.cancel(&req.pair_id);
    }
    manager.notify_event("pairing_sessions_changed");
    axum::Json(json!({"ok": true})).into_response()
}

/// 测试与主线程可用的会话视图快照。
pub async fn session_views(manager: &PeerManager) -> Vec<PairingSessionView> {
    let now = Instant::now();
    let guard = manager.sessions().lock().await;
    guard
        .sessions
        .values()
        .filter(|session| !session.is_expired(now))
        .map(|session| session.view(now))
        .collect()
}
