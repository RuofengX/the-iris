//! `peers.db`（已配对设备与 ACL）、候选发现缓存与 0600 出站 token 文件。
//!
//! 一切 SQLite 读写都通过 `tokio::task::spawn_blocking` + `rusqlite` 完成，
//! 不在 async 上下文阻塞事件循环；数据库句柄只在同步闭包里短暂加锁。

use std::collections::BTreeMap;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, params};

use crate::policy::PolicyValue;

/// 已配对设备记录（`peers` 表一行）。
#[derive(Debug, Clone)]
pub struct PeerRecord {
    /// 32 位小写 hex 身份标识。
    pub peer_id: String,
    /// 对端显示名。
    pub name: String,
    /// base64 的 32 字节 Ed25519 公钥。
    pub identity_pubkey: String,
    /// 对端叶子 TLS 证书 SHA-256 指纹 hex。
    pub tls_fp: String,
    /// 对端调本机时的 Bearer token 哈希 hex（只存哈希）。
    pub inbound_token_hash: String,
    /// 允许的卡片 id 列表（`*` 表示全部共享卡）。
    pub allowed_cards: Vec<String>,
    /// 是否允许该对端会话使用 `delegate`/`agent_list`。
    pub allow_delegate: bool,
    /// 是否允许该对端会话 `delegate` 到第三方对端。
    pub allow_peer_relay: bool,
    /// 工具策略（默认 `{"*":"off"}`）。
    pub tool_policy: BTreeMap<String, PolicyValue>,
    /// 该对端唯一允许使用的沙箱租户名。
    pub sandbox: String,
    /// 该对端主体最大同时运行推理任务数。
    pub max_running_tasks: u32,
    /// 对方自报并经转录绑定的对端 HTTPS 基址（规范化纯 origin）。
    pub base_url: String,
    /// 其他可达地址候选（`host:port`）。
    pub addrs: Vec<String>,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近一次成功连通时间（Unix 秒）。
    pub last_seen_at: i64,
}

/// 候选发现条目（`candidates` 表一行，仅用于界面展示待连接设备）。
#[derive(Debug, Clone)]
pub struct CandidateRecord {
    /// 32 位小写 hex。
    pub peer_id: String,
    /// 设备名。
    pub name: String,
    /// base64 完整公钥（冲突时保存首个来源的值）。
    pub identity_pubkey: String,
    /// 证书指纹 hex。
    pub tls_fp: String,
    /// 规范化纯 https origin（可空）。
    pub base_url: String,
    /// 合并后的地址候选（最多 8 个）。
    pub addrs: Vec<String>,
    /// 来源：`mdns` / `manual` / 引荐方 `peer_id` 列表（逗号分隔）。
    pub source: String,
    /// `identity_pubkey` 冲突时标 true（不参与自动一键配对）。
    pub conflict: bool,
    /// 最后更新时间（Unix 秒）。
    pub updated_at: i64,
}

/// 入站 token 候选（只存哈希，用于常量时间比对）。
#[derive(Debug, Clone)]
pub struct InboundCredential {
    /// 对端 `peer_id`。
    pub peer_id: String,
    /// `SHA-256(token)` 的 64 位小写 hex。
    pub token_hash: String,
}

/// `peers.db` + token 文件存储句柄（`Clone` 内部共享同一连接）。
#[derive(Clone)]
pub struct PeerStore {
    inner: Arc<Inner>,
}

struct Inner {
    db_path: PathBuf,
    tokens_dir: PathBuf,
    conn: Mutex<Connection>,
}

const PEERS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS peers (
    peer_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    identity_pubkey TEXT NOT NULL,
    tls_fp TEXT NOT NULL,
    inbound_token_hash TEXT NOT NULL,
    allowed_cards TEXT NOT NULL,
    allow_delegate INTEGER NOT NULL,
    allow_peer_relay INTEGER NOT NULL,
    tool_policy TEXT NOT NULL,
    sandbox TEXT NOT NULL,
    max_running_tasks INTEGER NOT NULL,
    base_url TEXT NOT NULL,
    addrs TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS candidates (
    peer_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    identity_pubkey TEXT NOT NULL,
    tls_fp TEXT NOT NULL,
    base_url TEXT NOT NULL,
    addrs TEXT NOT NULL,
    source TEXT NOT NULL,
    conflict INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS remote_cards (
    peer_id TEXT NOT NULL,
    card_id TEXT NOT NULL,
    card_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (peer_id, card_id)
);
";

impl PeerStore {
    /// 打开（或创建）`<peer_dir>/peers.db`，目录 0700、数据库 0600。
    pub fn open(peer_dir: &Path) -> io::Result<Self> {
        create_private_dir(peer_dir)?;
        let tokens_dir = peer_dir.join("tokens");
        create_private_dir(&tokens_dir)?;
        let db_path = peer_dir.join("peers.db");
        let conn = Connection::open(&db_path).map_err(io::Error::other)?;
        conn.execute_batch(PEERS_SCHEMA).map_err(io::Error::other)?;
        // 数据库文件收紧到 0600。
        #[cfg(unix)]
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            inner: Arc::new(Inner {
                db_path,
                tokens_dir,
                conn: Mutex::new(conn),
            }),
        })
    }

    /// 数据库路径（诊断用）。
    pub fn db_path(&self) -> &Path {
        &self.inner.db_path
    }

    /// 出站 token 文件路径：`tokens/<peer_id>.token`。
    fn token_path(&self, peer_id: &str) -> PathBuf {
        self.inner.tokens_dir.join(format!("{peer_id}.token"))
    }

    /// 写入已配对设备（同 `peer_id` 覆盖，即凭据轮换）。
    pub async fn upsert_peer(&self, record: PeerRecord) -> io::Result<()> {
        let this = self.clone();
        run_blocking(move || {
            let conn = this.inner.conn.lock().expect("peers.db 锁中毒");
            let allowed_cards =
                serde_json::to_string(&record.allowed_cards).map_err(io::Error::other)?;
            let tool_policy =
                serde_json::to_string(&record.tool_policy).map_err(io::Error::other)?;
            let addrs = serde_json::to_string(&record.addrs).map_err(io::Error::other)?;
            conn.execute(
                "INSERT INTO peers (peer_id, name, identity_pubkey, tls_fp, inbound_token_hash,
                    allowed_cards, allow_delegate, allow_peer_relay, tool_policy, sandbox,
                    max_running_tasks, base_url, addrs, created_at, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                 ON CONFLICT(peer_id) DO UPDATE SET
                    name=excluded.name, identity_pubkey=excluded.identity_pubkey,
                    tls_fp=excluded.tls_fp, inbound_token_hash=excluded.inbound_token_hash,
                    allowed_cards=excluded.allowed_cards, allow_delegate=excluded.allow_delegate,
                    allow_peer_relay=excluded.allow_peer_relay, tool_policy=excluded.tool_policy,
                    sandbox=excluded.sandbox, max_running_tasks=excluded.max_running_tasks,
                    base_url=excluded.base_url, addrs=excluded.addrs,
                    last_seen_at=excluded.last_seen_at",
                params![
                    record.peer_id,
                    record.name,
                    record.identity_pubkey,
                    record.tls_fp,
                    record.inbound_token_hash,
                    allowed_cards,
                    record.allow_delegate as i64,
                    record.allow_peer_relay as i64,
                    tool_policy,
                    record.sandbox,
                    record.max_running_tasks as i64,
                    record.base_url,
                    addrs,
                    record.created_at,
                    record.last_seen_at,
                ],
            )
            .map_err(io::Error::other)?;
            Ok(())
        })
        .await
    }

    /// 写 0600 出站 token 文件（临时文件 rename，覆盖旧值）。
    pub async fn write_outbound_token(&self, peer_id: &str, token: &str) -> io::Result<()> {
        let path = self.token_path(peer_id);
        let text = token.to_string();
        run_blocking(move || write_private_file(&path, text.as_bytes())).await
    }

    /// 读 0600 出站 token 文件（不存在返回 `Ok(None)`）。
    pub async fn read_outbound_token(&self, peer_id: &str) -> io::Result<Option<String>> {
        let path = self.token_path(peer_id);
        run_blocking(move || match std::fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text.trim().to_string())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        })
        .await
    }

    /// 同步读 0600 出站 token 文件（给非 async 查询接口用）。
    pub fn read_outbound_token_sync(&self, peer_id: &str) -> Option<String> {
        std::fs::read_to_string(self.token_path(peer_id))
            .ok()
            .map(|text| text.trim().to_string())
    }

    /// 删除出站 token 文件（不存在不报错）。
    pub async fn remove_outbound_token(&self, peer_id: &str) -> io::Result<()> {
        let path = self.token_path(peer_id);
        run_blocking(move || match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        })
        .await
    }

    /// 读全部已配对设备（按 `last_seen_at` 降序）。
    pub async fn list_peers(&self) -> io::Result<Vec<PeerRecord>> {
        let this = self.clone();
        run_blocking(move || {
            let conn = this.inner.conn.lock().expect("peers.db 锁中毒");
            let mut stmt = conn
                .prepare(
                    "SELECT peer_id, name, identity_pubkey, tls_fp, inbound_token_hash,
                            allowed_cards, allow_delegate, allow_peer_relay, tool_policy,
                            sandbox, max_running_tasks, base_url, addrs, created_at, last_seen_at
                     FROM peers ORDER BY last_seen_at DESC, peer_id ASC",
                )
                .map_err(io::Error::other)?;
            let rows = stmt.query_map([], row_to_peer).map_err(io::Error::other)?;
            let mut peers = Vec::new();
            for row in rows {
                peers.push(row.map_err(io::Error::other)?);
            }
            Ok(peers)
        })
        .await
    }

    /// 按 `peer_id` 读单个已配对设备。
    pub async fn get_peer(&self, peer_id: &str) -> io::Result<Option<PeerRecord>> {
        let this = self.clone();
        let peer_id = peer_id.to_string();
        run_blocking(move || {
            let conn = this.inner.conn.lock().expect("peers.db 锁中毒");
            conn.query_row(
                "SELECT peer_id, name, identity_pubkey, tls_fp, inbound_token_hash,
                        allowed_cards, allow_delegate, allow_peer_relay, tool_policy,
                        sandbox, max_running_tasks, base_url, addrs, created_at, last_seen_at
                 FROM peers WHERE peer_id = ?1",
                params![peer_id],
                row_to_peer,
            )
            .optional()
            .map_err(io::Error::other)
        })
        .await
    }

    /// 读全部入站凭据（只含 `peer_id` 与 token 哈希）。
    pub async fn list_inbound_credentials(&self) -> io::Result<Vec<InboundCredential>> {
        let this = self.clone();
        run_blocking(move || {
            let conn = this.inner.conn.lock().expect("peers.db 锁中毒");
            let mut stmt = conn
                .prepare("SELECT peer_id, inbound_token_hash FROM peers")
                .map_err(io::Error::other)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(InboundCredential {
                        peer_id: row.get(0)?,
                        token_hash: row.get(1)?,
                    })
                })
                .map_err(io::Error::other)?;
            let mut creds = Vec::new();
            for row in rows {
                creds.push(row.map_err(io::Error::other)?);
            }
            Ok(creds)
        })
        .await
    }

    /// 同步读全部入站凭据（供 `authenticate_peer` 同步接口用）。
    pub fn list_inbound_credentials_sync(&self) -> Vec<InboundCredential> {
        let conn = self.inner.conn.lock().expect("peers.db 锁中毒");
        let Ok(mut stmt) = conn.prepare("SELECT peer_id, inbound_token_hash FROM peers") else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |row| {
            Ok(InboundCredential {
                peer_id: row.get(0)?,
                token_hash: row.get(1)?,
            })
        }) else {
            return Vec::new();
        };
        rows.filter_map(Result::ok).collect()
    }

    /// 删除已配对设备行（不删 token 文件，由调用方单独删）。
    pub async fn delete_peer(&self, peer_id: &str) -> io::Result<()> {
        let this = self.clone();
        let peer_id = peer_id.to_string();
        run_blocking(move || {
            let conn = this.inner.conn.lock().expect("peers.db 锁中毒");
            conn.execute("DELETE FROM peers WHERE peer_id = ?1", params![peer_id])
                .map_err(io::Error::other)?;
            Ok(())
        })
        .await
    }

    /// 更新 `last_seen_at` 与地址候选。
    pub async fn touch_peer(&self, peer_id: &str, addrs: Vec<String>, now: i64) -> io::Result<()> {
        let this = self.clone();
        let peer_id = peer_id.to_string();
        run_blocking(move || {
            let conn = this.inner.conn.lock().expect("peers.db 锁中毒");
            let addrs = serde_json::to_string(&addrs).map_err(io::Error::other)?;
            conn.execute(
                "UPDATE peers SET last_seen_at = ?2, addrs = ?3 WHERE peer_id = ?1",
                params![peer_id, now, addrs],
            )
            .map_err(io::Error::other)?;
            Ok(())
        })
        .await
    }

    /// 更新 ACL（只覆盖 ACL 列，不动凭据与时间）。
    #[allow(clippy::too_many_arguments)]
    pub async fn update_acl(
        &self,
        peer_id: &str,
        name: Option<String>,
        allowed_cards: Option<Vec<String>>,
        allow_delegate: Option<bool>,
        allow_peer_relay: Option<bool>,
        tool_policy: Option<BTreeMap<String, PolicyValue>>,
        sandbox: Option<String>,
        max_running_tasks: Option<u32>,
    ) -> io::Result<()> {
        let current = self
            .get_peer(peer_id)
            .await?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "对端不存在"))?;
        let updated = PeerRecord {
            name: name.unwrap_or(current.name),
            allowed_cards: allowed_cards.unwrap_or(current.allowed_cards),
            allow_delegate: allow_delegate.unwrap_or(current.allow_delegate),
            allow_peer_relay: allow_peer_relay.unwrap_or(current.allow_peer_relay),
            tool_policy: tool_policy.unwrap_or(current.tool_policy),
            sandbox: sandbox.unwrap_or(current.sandbox),
            max_running_tasks: max_running_tasks.unwrap_or(current.max_running_tasks),
            ..current
        };
        self.upsert_peer(updated).await
    }

    /// 读候选发现列表。
    pub async fn list_candidates(&self) -> io::Result<Vec<CandidateRecord>> {
        let this = self.clone();
        run_blocking(move || {
            let conn = this.inner.conn.lock().expect("peers.db 锁中毒");
            let mut stmt = conn
                .prepare(
                    "SELECT peer_id, name, identity_pubkey, tls_fp, base_url, addrs, source,
                            conflict, updated_at FROM candidates ORDER BY updated_at DESC",
                )
                .map_err(io::Error::other)?;
            let rows = stmt
                .query_map([], row_to_candidate)
                .map_err(io::Error::other)?;
            let mut list = Vec::new();
            for row in rows {
                list.push(row.map_err(io::Error::other)?);
            }
            Ok(list)
        })
        .await
    }

    /// 合并写入一条候选（同 `peer_id` 合并地址、检查公钥冲突）。
    pub async fn upsert_candidate(&self, incoming: CandidateRecord) -> io::Result<CandidateRecord> {
        let existing = self
            .list_candidates()
            .await?
            .into_iter()
            .find(|candidate| candidate.peer_id == incoming.peer_id);
        let mut merged = incoming.clone();
        if let Some(existing) = existing {
            // 地址合并去重（base_url 的 host:port 优先），上限 8。
            let mut addrs: Vec<String> = Vec::new();
            if let Some(host_port) = base_url_host_port(&incoming.base_url) {
                addrs.push(host_port);
            }
            for addr in incoming.addrs.iter().chain(existing.addrs.iter()) {
                push_addr(&mut addrs, addr.clone());
            }
            merged.addrs = addrs;
            if merged.base_url.is_empty() {
                merged.base_url = existing.base_url.clone();
            }
            if merged.identity_pubkey.is_empty() {
                merged.identity_pubkey = existing.identity_pubkey.clone();
            }
            if merged.tls_fp.is_empty() {
                merged.tls_fp = existing.tls_fp.clone();
            }
            if merged.name.is_empty() {
                merged.name = existing.name.clone();
            }
            let conflict = existing.conflict
                || (!existing.identity_pubkey.is_empty()
                    && !incoming.identity_pubkey.is_empty()
                    && existing.identity_pubkey != incoming.identity_pubkey);
            merged.conflict = conflict;
            if existing.identity_pubkey.is_empty() && !incoming.identity_pubkey.is_empty() {
                merged.identity_pubkey = incoming.identity_pubkey.clone();
            }
            // 来源合并去重。
            let mut sources: Vec<String> = existing
                .source
                .split(',')
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect();
            for part in incoming.source.split(',') {
                if !part.is_empty() && !sources.iter().any(|item| item == part) {
                    sources.push(part.to_string());
                }
            }
            merged.source = sources.join(",");
        }
        let this = self.clone();
        let record = merged.clone();
        run_blocking(move || {
            let conn = this.inner.conn.lock().expect("peers.db 锁中毒");
            let addrs = serde_json::to_string(&record.addrs).map_err(io::Error::other)?;
            conn.execute(
                "INSERT INTO candidates (peer_id, name, identity_pubkey, tls_fp, base_url, addrs,
                    source, conflict, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(peer_id) DO UPDATE SET
                    name=excluded.name, identity_pubkey=excluded.identity_pubkey,
                    tls_fp=excluded.tls_fp, base_url=excluded.base_url, addrs=excluded.addrs,
                    source=excluded.source, conflict=excluded.conflict,
                    updated_at=excluded.updated_at",
                params![
                    record.peer_id,
                    record.name,
                    record.identity_pubkey,
                    record.tls_fp,
                    record.base_url,
                    addrs,
                    record.source,
                    record.conflict as i64,
                    record.updated_at,
                ],
            )
            .map_err(io::Error::other)?;
            Ok(())
        })
        .await?;
        Ok(merged)
    }

    /// 缓存远端卡片目录（不是授权依据）。
    pub async fn cache_remote_cards(
        &self,
        peer_id: &str,
        cards: Vec<(String, String)>,
        now: i64,
    ) -> io::Result<()> {
        let this = self.clone();
        let peer_id = peer_id.to_string();
        run_blocking(move || {
            let conn = this.inner.conn.lock().expect("peers.db 锁中毒");
            conn.execute(
                "DELETE FROM remote_cards WHERE peer_id = ?1",
                params![peer_id],
            )
            .map_err(io::Error::other)?;
            for (card_id, card_json) in cards {
                conn.execute(
                    "INSERT INTO remote_cards (peer_id, card_id, card_json, updated_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![peer_id, card_id, card_json, now],
                )
                .map_err(io::Error::other)?;
            }
            Ok(())
        })
        .await
    }
}

fn row_to_peer(row: &rusqlite::Row<'_>) -> rusqlite::Result<PeerRecord> {
    let allowed_cards: String = row.get(5)?;
    let tool_policy: String = row.get(8)?;
    let addrs: String = row.get(12)?;
    Ok(PeerRecord {
        peer_id: row.get(0)?,
        name: row.get(1)?,
        identity_pubkey: row.get(2)?,
        tls_fp: row.get(3)?,
        inbound_token_hash: row.get(4)?,
        allowed_cards: serde_json::from_str(&allowed_cards).unwrap_or_else(|_| vec!["*".into()]),
        allow_delegate: row.get::<_, i64>(6)? != 0,
        allow_peer_relay: row.get::<_, i64>(7)? != 0,
        tool_policy: serde_json::from_str(&tool_policy).unwrap_or_else(|_| {
            let mut map = BTreeMap::new();
            map.insert("*".into(), PolicyValue::Off);
            map
        }),
        sandbox: row.get(9)?,
        max_running_tasks: row.get::<_, i64>(10)? as u32,
        base_url: row.get(11)?,
        addrs: serde_json::from_str(&addrs).unwrap_or_default(),
        created_at: row.get(13)?,
        last_seen_at: row.get(14)?,
    })
}

fn row_to_candidate(row: &rusqlite::Row<'_>) -> rusqlite::Result<CandidateRecord> {
    let addrs: String = row.get(5)?;
    Ok(CandidateRecord {
        peer_id: row.get(0)?,
        name: row.get(1)?,
        identity_pubkey: row.get(2)?,
        tls_fp: row.get(3)?,
        base_url: row.get(4)?,
        addrs: serde_json::from_str(&addrs).unwrap_or_default(),
        source: row.get(6)?,
        conflict: row.get::<_, i64>(7)? != 0,
        updated_at: row.get(8)?,
    })
}

/// `https://host:port` → `host:port`（IPv6 加方括号）。
pub fn base_url_host_port(base_url: &str) -> Option<String> {
    let parsed = url::Url::parse(base_url).ok()?;
    let host = parsed.host_str()?;
    let port = parsed.port().unwrap_or(443);
    if host.contains(':') {
        Some(format!("[{host}]:{port}"))
    } else {
        Some(format!("{host}:{port}"))
    }
}

/// 合并地址候选：去重、去回环、上限 8。
pub fn push_addr(addrs: &mut Vec<String>, addr: String) {
    let trimmed = addr.trim();
    if trimmed.is_empty() || addrs.len() >= 8 {
        return;
    }
    if is_loopback_addr(trimmed) {
        return;
    }
    if addrs.iter().any(|existing| existing == trimmed) {
        return;
    }
    addrs.push(trimmed.to_string());
}

/// 判断 `host:port` 是否为回环地址。
pub fn is_loopback_addr(addr: &str) -> bool {
    let host = if let Some(rest) = addr.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default()
    } else {
        addr.rsplit_once(':').map(|(host, _)| host).unwrap_or(addr)
    };
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

/// 建私有目录（已存在不报错），Unix 上收紧到 0700。
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir)?;
    #[cfg(unix)]
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    Ok(())
}

/// 写私有文件：临时文件 0600、刷盘后 rename，目标 0600。
pub fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(unix)]
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    rename_overwrite(&tmp, path)?;
    Ok(())
}

#[cfg(unix)]
fn rename_overwrite(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

/// Windows 的 `rename` 在目标已存在时会报 AlreadyExists，先删目标再替换。
#[cfg(not(unix))]
fn rename_overwrite(from: &Path, to: &Path) -> io::Result<()> {
    if to.exists() {
        std::fs::remove_file(to)?;
    }
    std::fs::rename(from, to)
}

async fn run_blocking<T: Send + 'static>(
    function: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(function)
        .await
        .map_err(io::Error::other)?
}

/// 当前 Unix 秒。
pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// 新建一条带默认 ACL 的 `PeerRecord`（默认沙箱 `peer-<peer_id 前12位>`）。
#[allow(clippy::too_many_arguments)]
pub fn new_peer_record(
    peer_id: &str,
    name: &str,
    identity_pubkey: &str,
    tls_fp: &str,
    inbound_token_hash: &str,
    base_url: &str,
    addrs: Vec<String>,
    now: i64,
) -> PeerRecord {
    let mut tool_policy = BTreeMap::new();
    tool_policy.insert("*".to_string(), PolicyValue::Off);
    let prefix: String = peer_id.chars().take(12).collect();
    PeerRecord {
        peer_id: peer_id.to_string(),
        name: name.to_string(),
        identity_pubkey: identity_pubkey.to_string(),
        tls_fp: tls_fp.to_string(),
        inbound_token_hash: inbound_token_hash.to_string(),
        allowed_cards: vec!["*".to_string()],
        allow_delegate: true,
        allow_peer_relay: false,
        tool_policy,
        sandbox: format!("peer-{prefix}"),
        max_running_tasks: 8,
        base_url: base_url.to_string(),
        addrs,
        created_at: now,
        last_seen_at: now,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn private_dir_and_files_can_be_created_repeatedly() {
        let root =
            std::env::temp_dir().join(format!("iris-peer-store-{}-test", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("a").join("b");

        // 第二次启动时目录已存在，也必须成功（Windows 非递归 create_dir 会报 183）。
        super::create_private_dir(&nested).unwrap();
        super::create_private_dir(&nested).unwrap();

        let file = nested.join("token");
        super::write_private_file(&file, b"one").unwrap();
        super::write_private_file(&file, b"two").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");

        let _ = std::fs::remove_dir_all(&root);
    }
}
