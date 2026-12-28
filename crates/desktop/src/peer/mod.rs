//! 对端配对、身份互信与发现模块（实现契约见 `docs/prd/peer.md`）。
//!
//! 入口是 `PeerManager`（Clone 的 Arc 句柄）：
//! - `peer_router()`：挂在局域网对端 HTTPS 监听器根路径的公开/配对路由；
//! - `api_router()`：挂在本地回环宿主的 `/api/peers...` 路由（含 CSRF 防护）；
//! - `tls_server_config()`：对端 HTTPS 监听器用的 rustls ServerConfig；
//! - 出站工具：钉证书 client、token/base_url/ACL 查询等。

pub mod api;
pub mod client;
pub mod crypto;
pub mod discovery;
pub mod pairing;
pub mod router;
pub mod store;
pub mod tls;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, broadcast};

use crate::policy::PolicyValue;
use store::{CandidateRecord, PeerRecord, PeerStore};

type Shared = Arc<PeerInner>;
/// 配对会话状态快照（会话状态机在 `pairing` 里）。
pub use pairing::{PairTimings, PairingSessionView, SharedPairState};

/// `open_pairing` 持久化回调类型（返回 `Err` 时 `set_open_pairing` 报错）。
pub type OpenPairingCallback = Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync>;

/// 对端模块打开参数。
pub struct PeerOptions {
    /// 宿主数据目录（会在下面建 `peer/`）。
    pub data_dir: PathBuf,
    /// 设备名；`None` 用系统主机名。
    pub name: Option<String>,
    /// 是否启用对端监听（关闭后不绑端口、不广播 mDNS）。
    pub enabled: bool,
    /// 对端 HTTPS 监听地址（默认 `127.0.0.1:47620`）。
    pub listen: String,
    /// 显式公网/对内基址（`peer.public_url`）；非空时必须是纯 https origin。
    pub public_url: Option<String>,
    /// 初始「允许局域网直接配对（免 PIN）」开关（`peer.open_pairing`）。
    pub open_pairing: bool,
    /// 是否启用 mDNS 广播/浏览（测试可关）。
    pub allow_mdns: bool,
    /// 配对会话超时（默认 120s / 30s；测试可缩短）。
    pub timings: PairTimings,
    /// `open_pairing` 切换后的持久化回调（主线程写 `config.json`）。
    pub on_open_pairing_change: Option<OpenPairingCallback>,
}

impl Default for PeerOptions {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::new(),
            name: None,
            enabled: true,
            listen: "127.0.0.1:47620".to_string(),
            public_url: None,
            open_pairing: false,
            allow_mdns: true,
            timings: PairTimings::default(),
            on_open_pairing_change: None,
        }
    }
}

/// 对端模块错误。
#[derive(Debug, thiserror::Error)]
pub enum PeerError {
    /// IO 错误（文件/目录/数据库）。
    #[error("对端存储 IO 失败: {0}")]
    Io(#[from] std::io::Error),
    /// 初始化或参数错误。
    #[error("对端初始化失败: {0}")]
    Init(String),
    /// 协议/网络请求错误。
    #[error("对端协议错误: {0}")]
    Protocol(String),
    /// 对端未配对或不存在。
    #[error("对端不存在或未配对: {0}")]
    NotFound(String),
    /// 参数不合法。
    #[error("对端参数非法: {0}")]
    Invalid(String),
}

/// 对端模块句柄（`Clone` 内部共享同一 `Arc`）。
#[derive(Clone)]
pub struct PeerManager {
    inner: Shared,
}

pub(crate) struct PeerInner {
    pub(crate) options: PeerOptions,
    pub(crate) peer_dir: PathBuf,
    pub(crate) name: String,
    pub(crate) identity: tls::Identity,
    pub(crate) store: PeerStore,
    pub(crate) open_pairing: AtomicBool,
    pub(crate) listen_port: AtomicU16,
    pub(crate) listen_host: StdMutex<IpAddr>,
    pub(crate) sessions: SharedPairState,
    pub(crate) events: broadcast::Sender<String>,
    pub(crate) discovered: StdMutex<Vec<discovery::DiscoveredPeer>>,
    pub(crate) rate: StdMutex<HashMap<IpAddr, router::RateWindow>>,
    pub(crate) mdns: StdMutex<Option<discovery::MdnsHandle>>,
}

impl PeerManager {
    /// 打开（首次生成）本机身份、TLS 证书与 `peers.db`。
    ///
    /// 该方法是同步的（首次启动要写种子/证书/建库，之后只读文件），
    /// 调用方主线程可在启动装配阶段直接调用；所有后续网络操作均为异步。
    /// `peer/` 目录权限 0700，种子/私钥/数据库/token 文件均 0600。
    pub fn open(options: PeerOptions) -> Result<Self, PeerError> {
        let peer_dir = options.data_dir.join("peer");
        store::create_private_dir(&peer_dir)?;
        let host_name = options
            .name
            .clone()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(system_hostname);
        let listen_host = parse_listen_host(&options.listen);
        let lan_ips = local_lan_ips();
        let identity = tls::Identity::load_or_create(&peer_dir, &host_name, &lan_ips)
            .map_err(PeerError::Init)?;
        let store = PeerStore::open(&peer_dir)?;
        let (events, _) = broadcast::channel(64);
        let listen_port = options
            .listen
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse::<u16>().ok())
            .unwrap_or(47620);
        let open_pairing = options.open_pairing;
        let listen = options.listen.clone();
        let inner = Arc::new(PeerInner {
            options,
            peer_dir,
            name: host_name,
            identity,
            store,
            open_pairing: AtomicBool::new(open_pairing),
            listen_port: AtomicU16::new(listen_port),
            listen_host: StdMutex::new(listen_host),
            sessions: AsyncMutex::new(pairing::PairState::default()),
            events,
            discovered: StdMutex::new(Vec::new()),
            rate: StdMutex::new(HashMap::new()),
            mdns: StdMutex::new(None),
        });
        let manager = Self { inner };
        if manager.inner.options.allow_mdns && manager.inner.options.enabled {
            discovery::start_mdns(&manager);
        }
        let _ = listen;
        Ok(manager)
    }

    /// 本机 `peer_id`（32 位小写 hex）。
    pub fn peer_id(&self) -> &str {
        &self.inner.identity.peer_id
    }

    /// 本机身份公钥原始 32 字节（配对 SPAKE2 身份参数用）。
    pub fn identity_pubkey_bytes(&self) -> &[u8; 32] {
        self.inner.identity.pubkey_bytes()
    }

    /// 本机身份公钥（base64 完整 32 字节）。
    pub fn identity_pubkey(&self) -> String {
        self.inner.identity.pubkey_b64()
    }

    /// 本机证书指纹（64 位小写 hex）。
    pub fn tls_fp(&self) -> &str {
        &self.inner.identity.tls_fp
    }

    /// 本机显示名。
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// 对端数据目录（`<数据目录>/peer`）。
    pub fn peer_dir(&self) -> &Path {
        &self.inner.peer_dir
    }

    /// 对端监听实际端口（主线程绑定后调 `set_listen_port` 更新）。
    pub fn listen_port(&self) -> u16 {
        self.inner.listen_port.load(Ordering::Relaxed)
    }

    /// 主线程绑定 HTTPS 监听器后把实际端口告诉模块（影响 `public_base`）。
    pub fn set_listen_port(&self, port: u16) {
        self.inner.listen_port.store(port, Ordering::Relaxed);
    }

    /// 当前「允许局域网直接配对」开关。
    pub fn open_pairing(&self) -> bool {
        self.inner.open_pairing.load(Ordering::SeqCst)
    }

    /// 切换开关；`persist=true` 时调用回调写回 `config.json`。
    pub fn set_open_pairing(&self, enabled: bool, persist: bool) -> Result<(), PeerError> {
        self.inner.open_pairing.store(enabled, Ordering::SeqCst);
        if persist
            && let Some(callback) = &self.inner.options.on_open_pairing_change
            && let Err(error) = callback(enabled)
        {
            return Err(PeerError::Init(format!("持久化免密开关失败：{error}")));
        }
        self.notify_event("open_pairing_changed");
        discovery::update_open_pair_txt(self);
        Ok(())
    }

    /// 本机规范化对端 HTTPS 基址（不含尾部 `/`）。
    pub fn public_base(&self) -> String {
        if let Some(explicit) = &self.inner.options.public_url
            && let Ok(normalized) = client::normalize_base_url(explicit)
        {
            return normalized;
        }
        let port = self.listen_port();
        let host = self
            .inner
            .listen_host
            .lock()
            .map(|guard| *guard)
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
        if !host.is_unspecified() {
            return client::format_base_url(host, port);
        }
        if let Some(ip) = default_route_ipv4() {
            return client::format_base_url(IpAddr::V4(ip), port);
        }
        format!("https://{}.local:{port}", self.inner.name)
    }

    /// 对端 HTTPS 监听器用的 rustls `ServerConfig`。
    pub fn tls_server_config(
        &self,
    ) -> Result<Arc<a2a_server::tls::rustls::ServerConfig>, PeerError> {
        tls::Identity::server_config(&self.inner.peer_dir).map_err(PeerError::Init)
    }

    /// 公开/配对路由（挂在 HTTPS 对端监听器根路径）。
    pub fn peer_router(&self) -> axum::Router {
        router::peer_router(self.clone())
    }

    /// 本地回环 `/api/peers...` 路由（带 CSRF 防护）。
    pub fn api_router(&self) -> axum::Router {
        api::api_router(self.clone())
    }

    /// 用对端 Bearer token 鉴权：命中返回该对端 `peer_id`。
    pub fn authenticate_peer(&self, headers: &axum::http::HeaderMap) -> Option<String> {
        router::authenticate_peer_sync(self, headers)
    }

    /// 对端 ACL 快照。
    pub async fn acl_snapshot(
        &self,
        peer_id: &str,
    ) -> Result<Option<router::AclSnapshot>, PeerError> {
        let Some(record) = self.inner.store.get_peer(peer_id).await? else {
            return Ok(None);
        };
        Ok(Some(router::AclSnapshot {
            peer_id: record.peer_id.clone(),
            allowed_cards: record.allowed_cards.clone(),
            tool_policy: record.tool_policy.clone(),
            allow_delegate: record.allow_delegate,
            allow_peer_relay: record.allow_peer_relay,
            sandbox: record.sandbox.clone(),
            max_running_tasks: record.max_running_tasks,
            principal: format!("peer:{}", record.peer_id),
        }))
    }

    /// 已配对设备列表。
    pub async fn list_paired_peers(&self) -> Result<Vec<PeerRecord>, PeerError> {
        Ok(self.inner.store.list_peers().await?)
    }

    /// 对端 `base_url`（已配对记录）。
    pub async fn base_url(&self, peer_id: &str) -> Option<String> {
        self.inner
            .store
            .get_peer(peer_id)
            .await
            .ok()
            .flatten()
            .map(|record| record.base_url)
            .filter(|value| !value.is_empty())
    }

    /// 对端地址候选列表。
    pub async fn addrs(&self, peer_id: &str) -> Vec<String> {
        self.inner
            .store
            .get_peer(peer_id)
            .await
            .ok()
            .flatten()
            .map(|record| record.addrs)
            .unwrap_or_default()
    }

    /// 读 0600 出站 token 文件（本机主动调该对端时带出）。
    pub async fn outbound_token(&self, peer_id: &str) -> Result<Option<String>, PeerError> {
        Ok(self.inner.store.read_outbound_token(peer_id).await?)
    }

    /// 按已验证基址查匹配的出站 Bearer token（`url` 只比较 origin）。
    pub async fn outbound_bearer_for_base(&self, url: &str) -> Option<String> {
        let target = client::normalize_base_url(url).ok()?;
        let peers = self.inner.store.list_peers().await.ok()?;
        for record in peers {
            if client::normalize_base_url(&record.base_url).ok().as_deref() == Some(target.as_str())
            {
                return self
                    .inner
                    .store
                    .read_outbound_token(&record.peer_id)
                    .await
                    .ok()
                    .flatten();
            }
        }
        None
    }

    /// 取对端完整记录。
    pub async fn peer_record(&self, peer_id: &str) -> Result<Option<PeerRecord>, PeerError> {
        Ok(self.inner.store.get_peer(peer_id).await?)
    }

    /// 构造按指定 `tls_fp` 钉住的出站 `reqwest::Client`。
    pub fn pinned_client(&self, tls_fp: &str) -> Result<reqwest::Client, PeerError> {
        tls::pinned_client(tls_fp).map_err(PeerError::Invalid)
    }

    /// 构造对已配对对端的钉证书 client（读取已存指纹）。
    pub async fn peer_client(&self, peer_id: &str) -> Result<reqwest::Client, PeerError> {
        let record = self
            .inner
            .store
            .get_peer(peer_id)
            .await?
            .ok_or_else(|| PeerError::NotFound(peer_id.to_string()))?;
        self.pinned_client(&record.tls_fp)
    }

    /// 给主线程 `RemoteAgentDirectory` 用：对端元信息。
    pub async fn peer_summary(&self, peer_id: &str) -> Result<Option<Value>, PeerError> {
        let Some(record) = self.inner.store.get_peer(peer_id).await? else {
            return Ok(None);
        };
        Ok(Some(peer_summary_json(&record)))
    }

    pub(crate) fn notify_event(&self, kind: &str) {
        let payload = serde_json::json!({"type": kind}).to_string();
        let _ = self.inner.events.send(payload);
    }

    /// 订阅对端事件通知（远端目录据此即时刷新卡片缓存）。
    pub(crate) fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.inner.events.subscribe()
    }

    pub(crate) fn sessions(&self) -> &SharedPairState {
        &self.inner.sessions
    }

    pub(crate) fn store(&self) -> &PeerStore {
        &self.inner.store
    }

    pub(crate) fn timings(&self) -> PairTimings {
        self.inner.options.timings.clone()
    }
}

fn parse_listen_host(listen: &str) -> IpAddr {
    if let Some(rest) = listen.strip_prefix('[') {
        return rest
            .split(']')
            .next()
            .and_then(|host| host.parse::<IpAddr>().ok())
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    }
    listen
        .rsplit_once(':')
        .and_then(|(host, _)| host.parse::<IpAddr>().ok())
        .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
}

fn system_hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|value| value.trim().to_string())
        })
        .unwrap_or_else(|| "iris".to_string())
}

/// 本地非回环 IPv4 地址（用于证书 SAN 与推导）。
///
/// 纯 Rust UDP 路由探测（`connect` 不发网络包），覆盖公网默认路由与常见内网网段，
/// 不调用 `hostname` 等外部命令，Windows 下不会弹出控制台窗口。
pub fn local_lan_ips() -> Vec<IpAddr> {
    const PROBE_TARGETS: [&str; 4] = [
        "8.8.8.8:80",
        "192.168.1.1:80",
        "10.255.255.255:80",
        "172.16.0.1:80",
    ];
    let mut ips = Vec::new();
    for target in PROBE_TARGETS {
        let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if socket.connect(target).is_err() {
            continue;
        }
        if let Ok(IpAddr::V4(ip)) = socket.local_addr().map(|addr| addr.ip())
            && !ip.is_loopback()
            && !ip.is_unspecified()
            && !ips.contains(&IpAddr::V4(ip))
        {
            ips.push(IpAddr::V4(ip));
        }
    }
    ips
}

fn default_route_ipv4() -> Option<std::net::Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

/// 对端记录 → 前端 JSON 摘要（绝不包含 token 明文/哈希）。
pub fn peer_summary_json(record: &PeerRecord) -> Value {
    serde_json::json!({
        "peer_id": record.peer_id,
        "name": record.name,
        "identity_pubkey": record.identity_pubkey,
        "tls_fp": record.tls_fp,
        "allowed_cards": record.allowed_cards,
        "allow_delegate": record.allow_delegate,
        "allow_peer_relay": record.allow_peer_relay,
        "tool_policy": record.tool_policy,
        "sandbox": record.sandbox,
        "max_running_tasks": record.max_running_tasks,
        "base_url": record.base_url,
        "addrs": record.addrs,
        "created_at": record.created_at,
        "last_seen_at": record.last_seen_at,
    })
}

/// 候选记录 → 前端 JSON。
pub fn candidate_json(candidate: &CandidateRecord) -> Value {
    serde_json::json!({
        "peer_id": candidate.peer_id,
        "name": candidate.name,
        "identity_pubkey": candidate.identity_pubkey,
        "tls_fp": candidate.tls_fp,
        "base_url": candidate.base_url,
        "addrs": candidate.addrs,
        "source": candidate.source,
        "conflict": candidate.conflict,
        "updated_at": candidate.updated_at,
    })
}

/// 把 `tool_policy` 的 JSON 值解析成 `BTreeMap<String, PolicyValue>`（非法值拒写）。
pub fn parse_tool_policy(
    value: &Value,
) -> Result<std::collections::BTreeMap<String, PolicyValue>, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "tool_policy 必须是对象".to_string())?;
    let mut map = std::collections::BTreeMap::new();
    for (key, raw) in object {
        let parsed: PolicyValue = serde_json::from_value(raw.clone())
            .map_err(|_| format!("工具 {key} 的策略值不合法"))?;
        map.insert(key.clone(), parsed);
    }
    Ok(map)
}

/// 校验对端沙箱租户名：非空、非 `default`、通过 `validate_tenant`。
pub fn validate_peer_sandbox(value: &str) -> Result<(), String> {
    if value == "default" {
        return Err("对端沙箱不能是 default".to_string());
    }
    boxes::tenant::validate_tenant(value)
}

/// 构造 `PeerRecord`（落盘前填充默认 ACL）与测试共用。
#[allow(clippy::too_many_arguments)]
pub(crate) fn peer_record_for(
    peer_id: &str,
    name: &str,
    identity_pubkey: &str,
    tls_fp: &str,
    inbound_token_hash: &str,
    base_url: &str,
    addrs: Vec<String>,
    now: i64,
) -> PeerRecord {
    store::new_peer_record(
        peer_id,
        name,
        identity_pubkey,
        tls_fp,
        inbound_token_hash,
        base_url,
        addrs,
        now,
    )
}
