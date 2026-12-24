//! 配对会话状态机（PRD 5.3 / 5.4 / 5.5）。
//!
//! 内存会话表由 `tokio::sync::Mutex` 保护；临界区里只做短计算与内存更新，
//! 不跨网络 `.await` 持锁。PIN 临时密钥与共享密钥放在 `Secret32`
//! （`Drop` 时 `zeroize`）。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use super::crypto::{
    self, DIR_A_TO_B, DIR_B_TO_A, INFO_OPEN_ENC, INFO_PAIR_ENC, INFO_PAIR_MAC, Secret32,
};

/// 配对会话超时参数（测试可缩短）。
#[derive(Debug, Clone)]
pub struct PairTimings {
    /// 会话总 TTL（默认 120 秒）。
    pub session_ttl: Duration,
    /// `AwaitingConfirm` 等待 finish 的超时（默认 30 秒）。
    pub confirm_timeout: Duration,
    /// 全机未完结会话上限（默认 32）。
    pub max_sessions: usize,
    /// 同来源 IP 每分钟 `/pair/start` 上限（默认 10）。
    pub start_per_minute: u32,
    /// 同来源 IP 每分钟其他 `/pair/*` 上限（默认 30）。
    pub other_per_minute: u32,
}

impl Default for PairTimings {
    fn default() -> Self {
        Self {
            session_ttl: Duration::from_secs(120),
            confirm_timeout: Duration::from_secs(30),
            max_sessions: 32,
            start_per_minute: 10,
            other_per_minute: 30,
        }
    }
}

/// 会话角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// 发起方 A。
    Initiator,
    /// 被配对方 B。
    Responder,
}

/// 会话模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 需要 6 位 PIN 的 SPAKE2 模式。
    Pin,
    /// 免 PIN 的 X25519 直接配对模式。
    Open,
}

/// B 侧 PIN 会话的子状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponderStatus {
    /// 等待 A 提交一次 pake1。
    AwaitingPin,
    /// 已受理一次 pake1，等待 finish。
    AwaitingConfirm,
}

/// B 侧缓存的当前 attempt 响应（幂等重试直接返回）。
#[derive(Debug, Clone)]
pub struct Pake1Cache {
    /// A 发来的 SPAKE2 消息 M 完整字节（含首字节角色标识）。
    pub m_bytes: Vec<u8>,
    /// 本次响应体（`spake2_b`/`confirm_b`/`sig_b`/`attempt`/`attempts_remaining`）。
    pub response: serde_json::Value,
    /// 本次 K_enc（失败时立即丢弃）。
    pub k_enc: Secret32,
    /// 本次 transcript 摘要 T。
    pub t: [u8; 32],
    /// 本次 `sig_b`（base64）。
    pub sig_b: String,
    /// 本次期望的 `confirm_a` 原始 32 字节。
    pub confirm_a_expected: Secret32,
}

/// 配对会话状态。
#[allow(clippy::large_enum_variant)]
pub enum SessionState {
    /// B 侧 PIN 模式会话。
    ResponderPin {
        /// 6 位 PIN（只在 B 界面显示）。
        pin: String,
        /// 已使用尝试次数。
        used_attempts: u32,
        /// 已受理的最大 attempt 序号。
        active_attempt: u32,
        /// 子状态。
        status: ResponderStatus,
        /// 当前 attempt 缓存。
        cached: Option<Pake1Cache>,
        /// 进入 `AwaitingConfirm` 后的截止时间。
        confirm_deadline: Option<Instant>,
    },
    /// A 侧 PIN 模式会话。
    InitiatorPin {
        /// 已提交的最大 attempt 序号。
        last_attempt: u32,
        /// 是否有一次提交正在进行。
        in_flight: bool,
        /// 最近一次失败原因（供界面展示）。
        last_error: Option<String>,
        /// 对方 `/pair/start` 返回的 `public_base`。
        peer_public_base: String,
        /// 对方随机数。
        peer_nonce: String,
        /// 对方证书指纹。
        peer_tls_fp: String,
        /// 对方原始公钥。
        peer_pubkey: [u8; 32],
        /// 对方名。
        peer_name: String,
    },
    /// B 侧 open 模式会话。
    ResponderOpen {
        /// 本端一次性 X25519 私钥。
        ephem_priv: [u8; 32],
        /// 本端一次性 X25519 公钥。
        ephem_pub: [u8; 32],
        /// A 的一次性 X25519 公钥。
        ephem_pub_a: [u8; 32],
    },
    /// A 侧 open 模式会话。
    InitiatorOpen {
        /// 本端一次性 X25519 私钥。
        ephem_priv: [u8; 32],
        /// 本端一次性 X25519 公钥。
        ephem_pub: [u8; 32],
        /// B 的一次性 X25519 公钥（`/pair/start` 响应给出）。
        ephem_pub_b: Option<[u8; 32]>,
        /// 用户是否已经点了直接配对确认（或批量路径自动确认）。
        confirmed_direct: bool,
        /// 对方 `/pair/start` 返回的 `public_base`。
        peer_public_base: String,
        /// 对方随机数。
        peer_nonce: String,
        /// 对方证书指纹。
        peer_tls_fp: String,
        /// 对方原始公钥。
        peer_pubkey: [u8; 32],
        /// 对方名。
        peer_name: String,
    },
    /// 已完成（应尽快清出表）。
    Done,
    /// 尝试次数用尽，后续请求一律 410。
    Burned,
}

/// 单个配对会话。
pub struct PairSession {
    /// 16 字节随机数的小写 hex。
    pub pair_id: String,
    /// 本机角色。
    pub role: Role,
    /// 会话模式。
    pub mode: Mode,
    /// 对方自报名（未验证）。
    pub peer_name: String,
    /// 对方 `peer_id`。
    pub peer_id: String,
    /// 对方原始 32 字节公钥。
    pub peer_pubkey: [u8; 32],
    /// 对方证书指纹 hex。
    pub peer_tls_fp: String,
    /// 对方随机数 hex32。
    pub peer_nonce: String,
    /// 对方规范化基址。
    pub peer_public_base: String,
    /// 本端随机数 hex32。
    pub local_nonce: String,
    /// 会话创建时间。
    pub created_at: Instant,
    /// 会话过期时间。
    pub expires_at: Instant,
    /// 握手 TCP 来源 IP（非回环时用作 `addrs` 候选）。
    pub peer_source_ip: Option<std::net::IpAddr>,
    /// 最近错误（界面展示用）。
    pub error: Option<String>,
    /// 状态机。
    pub state: SessionState,
}

/// 会话表（`Arc<AsyncMutex<...>>` 共享）。
pub type SharedPairState = AsyncMutex<PairState>;

/// 全部未完结会话。
#[derive(Default)]
pub struct PairState {
    /// `pair_id` → 会话。
    pub sessions: HashMap<String, PairSession>,
}

/// `/api/peers/pairing-sessions` 的每项结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingSessionView {
    /// `pair_id`。
    pub pair_id: String,
    /// `initiator` | `responder`。
    pub role: String,
    /// 对方自报名。
    pub peer_name: String,
    /// 只在 role=responder（本机为 B）时非空。
    pub pin: Option<String>,
    /// 状态文本。
    pub state: String,
    /// 错误文本。
    pub error: Option<String>,
    /// 剩余秒数。
    pub expires_in_secs: u64,
}

impl PairSession {
    /// 是否已过期。
    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.expires_at
    }

    /// 状态文本。
    pub fn state_label(&self) -> String {
        match &self.state {
            SessionState::ResponderPin { status, .. } => match status {
                ResponderStatus::AwaitingPin => "awaiting_pin".to_string(),
                ResponderStatus::AwaitingConfirm => "awaiting_confirm".to_string(),
            },
            SessionState::InitiatorPin { in_flight, .. } => {
                if *in_flight {
                    "submitting_pin".to_string()
                } else {
                    "awaiting_local_pin".to_string()
                }
            }
            SessionState::ResponderOpen { .. } => "open_pending".to_string(),
            SessionState::InitiatorOpen {
                confirmed_direct, ..
            } => {
                if *confirmed_direct {
                    "completing".to_string()
                } else {
                    "awaiting_direct_confirm".to_string()
                }
            }
            SessionState::Done => "done".to_string(),
            SessionState::Burned => "burned".to_string(),
        }
    }

    /// 界面视图（`pin` 只在 responder 返回）。
    pub fn view(&self, now: Instant) -> PairingSessionView {
        let pin = match (&self.state, self.role) {
            (SessionState::ResponderPin { pin, .. }, Role::Responder) => Some(pin.clone()),
            _ => None,
        };
        let error = self.error.clone().or_else(|| match &self.state {
            SessionState::InitiatorPin { last_error, .. } => last_error.clone(),
            _ => None,
        });
        let remaining = self.expires_at.saturating_duration_since(now);
        PairingSessionView {
            pair_id: self.pair_id.clone(),
            role: match self.role {
                Role::Initiator => "initiator".to_string(),
                Role::Responder => "responder".to_string(),
            },
            peer_name: self.peer_name.clone(),
            pin,
            state: match &self.error {
                Some(_) => match &self.state {
                    SessionState::Burned => "burned".to_string(),
                    _ => "failed".to_string(),
                },
                None => self.state_label(),
            },
            error,
            expires_in_secs: remaining.as_secs(),
        }
    }
}

impl PairState {
    /// 删除过期会话。
    pub fn purge_expired(&mut self, now: Instant) {
        self.sessions.retain(|_, session| !session.is_expired(now));
    }

    /// 未完结会话数（不含已过期）。
    pub fn active_count(&self, now: Instant) -> usize {
        self.sessions
            .values()
            .filter(|session| !session.is_expired(now))
            .count()
    }

    /// 取消会话，返回它是否存在。
    pub fn cancel(&mut self, pair_id: &str) -> bool {
        self.sessions.remove(pair_id).is_some()
    }
}

/// 计算 PIN 模式共享派生密钥（`K` → `K_mac` / `K_enc`）。
pub fn derive_pin_keys(k: &[u8; 32], t: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    (
        crypto::hkdf_sha256(k, t, INFO_PAIR_MAC),
        crypto::hkdf_sha256(k, t, INFO_PAIR_ENC),
    )
}

/// 计算 open 模式 `K_enc`。
pub fn derive_open_enc(shared: &[u8; 32], t: &[u8; 32]) -> [u8; 32] {
    crypto::hkdf_sha256(shared, t, INFO_OPEN_ENC)
}

/// 加密 `token_b_calls_a`（A → B，`dir=0x01`）。
pub fn seal_token_a(
    k_enc: &[u8; 32],
    pair_id: &str,
    t: &[u8; 32],
    token: &str,
) -> Result<String, crypto::CryptoError> {
    let cipher = crypto::aead_seal(k_enc, pair_id, DIR_A_TO_B, t, token.as_bytes())?;
    Ok(crypto::b64_encode(&cipher))
}

/// 加密 `token_a_calls_b`（B → A，`dir=0x02`）。
pub fn seal_token_b(
    k_enc: &[u8; 32],
    pair_id: &str,
    t: &[u8; 32],
    token: &str,
) -> Result<String, crypto::CryptoError> {
    let cipher = crypto::aead_seal(k_enc, pair_id, DIR_B_TO_A, t, token.as_bytes())?;
    Ok(crypto::b64_encode(&cipher))
}

/// 解密 `enc_token_a`（A → B，`dir=0x01`）并校对 64 位 hex。
pub fn open_token_a(
    k_enc: &[u8; 32],
    pair_id: &str,
    t: &[u8; 32],
    cipher_b64: &str,
) -> Result<String, crypto::CryptoError> {
    let cipher = crypto::b64_decode(cipher_b64)?;
    let plain = crypto::aead_open(k_enc, pair_id, DIR_A_TO_B, t, &cipher)?;
    let token = String::from_utf8(plain).map_err(|_| crypto::CryptoError)?;
    if crypto::is_token_hex(&token) {
        Ok(token)
    } else {
        Err(crypto::CryptoError)
    }
}

/// 解密 `enc_token_b`（B → A，`dir=0x02`）并校对 64 位 hex。
pub fn open_token_b(
    k_enc: &[u8; 32],
    pair_id: &str,
    t: &[u8; 32],
    cipher_b64: &str,
) -> Result<String, crypto::CryptoError> {
    let cipher = crypto::b64_decode(cipher_b64)?;
    let plain = crypto::aead_open(k_enc, pair_id, DIR_B_TO_A, t, &cipher)?;
    let token = String::from_utf8(plain).map_err(|_| crypto::CryptoError)?;
    if crypto::is_token_hex(&token) {
        Ok(token)
    } else {
        Err(crypto::CryptoError)
    }
}
