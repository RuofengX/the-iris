//! 对端 URL 规范化和出站客户端辅助（钉证书 + Bearer，401 时重读 token 重试一次）。

use std::net::IpAddr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::store::{CandidateRecord, now_secs};
use super::{PeerError, PeerManager};

/// 把地址格式化成规范化纯 origin：`https://host:port`（IPv6 加方括号）。
pub fn format_base_url(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("https://{v4}:{port}"),
        IpAddr::V6(v6) => format!("https://[{v6}]:{port}"),
    }
}

/// 校验并规范化纯 `https` origin：拒绝 userinfo / query / fragment / 非空路径。
pub fn normalize_base_url(raw: &str) -> Result<String, String> {
    let parsed = url::Url::parse(raw.trim()).map_err(|_| "不是合法 URL".to_string())?;
    if parsed.scheme() != "https" {
        return Err("必须是 https:// 开头".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("禁止 userinfo".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("禁止 query / fragment".to_string());
    }
    if parsed.path() != "/" && !parsed.path().is_empty() {
        return Err("路径只允许为空或 /".to_string());
    }
    let host = parsed.host_str().ok_or_else(|| "缺少主机".to_string())?;
    let port = parsed.port().unwrap_or(443);
    // `url::Url::host_str` 对 IPv6 已经带方括号（[fe80::1]）。
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    Ok(format!("https://{host_part}:{port}"))
}

/// 公开描述 `/.well-known/iris-peer`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerDescriptor {
    /// 协议版本。
    pub v: u32,
    /// 32 位 hex `peer_id`。
    pub peer_id: String,
    /// 设备名。
    pub name: String,
    /// base64 公钥。
    pub identity_pubkey: String,
    /// 是否允许配对。
    pub pairing: bool,
    /// 当前免密开关。
    pub open_pair: bool,
    /// 本端规范化基址。
    pub public_base: String,
}

/// 引荐列表响应（`GET /peers/referrals`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReferralList {
    /// 协议版本。
    pub v: u32,
    /// 引荐设备条目。
    pub peers: Vec<ReferralEntry>,
}

/// 单条引荐（绝不包含 token 或 ACL 字段）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReferralEntry {
    /// 32 位 hex `peer_id`。
    pub peer_id: String,
    /// 设备名。
    pub name: String,
    /// base64 完整公钥。
    pub identity_pubkey: String,
    /// 证书指纹 hex64。
    pub tls_fp: String,
    /// 规范化纯 https origin。
    pub base_url: String,
    /// 地址候选。
    pub addrs: Vec<String>,
    /// 最后在线时间。
    pub last_seen_at: i64,
}

/// `PeerManager` 的出站请求辅助（钉证书 + 出站 token，401 时重读 token 重试一次）。
pub async fn peer_get_json(
    manager: &PeerManager,
    peer_id: &str,
    path: &str,
) -> Result<(u16, Value), PeerError> {
    let record = manager
        .store()
        .get_peer(peer_id)
        .await?
        .ok_or_else(|| PeerError::NotFound(peer_id.to_string()))?;
    let base_url = normalize_base_url(&record.base_url).map_err(PeerError::Invalid)?;
    let client = manager.pinned_client(&record.tls_fp)?;
    let url = format!("{base_url}{path}");
    for attempt in 0..2 {
        let token = if attempt == 0 {
            manager.outbound_token(peer_id).await?
        } else {
            // 401 时重读当前 0600 token 文件重试一次（凭据轮换窗口）。
            manager.outbound_token(peer_id).await?
        };
        let Some(token) = token else {
            return Err(PeerError::Invalid(format!("对端 {peer_id} 缺少出站 token")));
        };
        let response = client
            .get(&url)
            .bearer_auth(&token)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|error| PeerError::Protocol(format!("请求对端失败: {error}")))?;
        let status = response.status().as_u16();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if status == 401 && attempt == 0 {
            continue;
        }
        return Ok((status, body));
    }
    Err(PeerError::Protocol("对端凭据不匹配".to_string()))
}

/// 从指定已配对对端拉取 `/peers/referrals` 并返回条目（已做本地校验）。
pub async fn fetch_referrals(
    manager: &PeerManager,
    peer_id: &str,
) -> Result<Vec<ReferralEntry>, PeerError> {
    let (status, body) = peer_get_json(manager, peer_id, "/peers/referrals").await?;
    if status != 200 {
        return Err(PeerError::Protocol(format!("对端引荐接口返回 {status}")));
    }
    let list: ReferralList = serde_json::from_value(body)
        .map_err(|error| PeerError::Protocol(format!("引荐响应解析失败: {error}")))?;
    let mut valid = Vec::new();
    for entry in list.peers {
        if !validate_referral(manager, &entry).is_ok() {
            continue;
        }
        valid.push(entry);
    }
    Ok(valid)
}

/// 校验一条引荐：本地重算 `peer_id`、基址合法、排除自己。返回冲突标记。
pub fn validate_referral(manager: &PeerManager, entry: &ReferralEntry) -> Result<(), String> {
    if !super::discovery::is_peer_id(&entry.peer_id) {
        return Err("peer_id 格式非法".to_string());
    }
    let pubkey = super::crypto::b64_decode(&entry.identity_pubkey)
        .map_err(|_| "identity_pubkey 非法".to_string())?;
    if pubkey.len() != 32 {
        return Err("identity_pubkey 长度非法".to_string());
    }
    let recomputed = super::crypto::peer_id_from_pubkey(&pubkey);
    if recomputed != entry.peer_id {
        return Err("peer_id 与公钥不匹配".to_string());
    }
    if entry.peer_id == manager.peer_id() {
        return Err("不能包含本机".to_string());
    }
    if !entry.base_url.is_empty() {
        normalize_base_url(&entry.base_url)?;
    }
    if !entry.tls_fp.is_empty() {
        super::crypto::decode_hex32(&entry.tls_fp).map_err(|_| "tls_fp 非法".to_string())?;
    }
    Ok(())
}

/// 把引荐条目写入候选缓存，返回（新增/更新数、已跳过、冲突列表）。
pub async fn import_referrals(
    manager: &PeerManager,
    from_peer_ids: &[String],
    all_paired: bool,
) -> Result<Value, PeerError> {
    let sources: Vec<String> = if all_paired {
        manager
            .store()
            .list_peers()
            .await?
            .into_iter()
            .map(|record| record.peer_id)
            .collect()
    } else {
        from_peer_ids.to_vec()
    };
    let mut imported = 0usize;
    let mut skipped = 0usize;
    let mut conflicts: Vec<Value> = Vec::new();
    let paired_ids: Vec<String> = manager
        .store()
        .list_peers()
        .await?
        .into_iter()
        .map(|record| record.peer_id)
        .collect();
    for source in sources {
        let entries = match fetch_referrals(manager, &source).await {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries {
            let candidate = CandidateRecord {
                peer_id: entry.peer_id.clone(),
                name: entry.name.clone(),
                identity_pubkey: entry.identity_pubkey.clone(),
                tls_fp: entry.tls_fp.clone(),
                base_url: entry.base_url.clone(),
                addrs: entry.addrs.clone(),
                source: source.clone(),
                conflict: false,
                updated_at: now_secs(),
            };
            if paired_ids.iter().any(|id| id == &entry.peer_id) {
                skipped += 1;
                // 仍更新候选缓存但不算新配对。
                let _ = manager.store().upsert_candidate(candidate).await;
                continue;
            }
            match manager.store().upsert_candidate(candidate).await {
                Ok(merged) => {
                    if merged.conflict {
                        conflicts.push(json!({"peer_id": merged.peer_id}));
                    }
                    imported += 1;
                }
                Err(error) => {
                    return Err(PeerError::Io(error));
                }
            }
        }
    }
    Ok(json!({
        "imported": imported,
        "skipped_already_paired": skipped,
        "conflicts": conflicts,
    }))
}
