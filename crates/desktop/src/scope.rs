//! 会话作用域注册表：每个对话/对端会话一份受限工具作用域 token。
//!
//! 模型从 MCP 端点拿到的 Bearer 就是这个 scope token；工具列表与调用权限、
//! 「本会话始终允许」集合、MCP 继承资格都按 token 查这里，不按下连接会话缓存。
//!
//! - 本地会话：工具策略直接读 `AppConfig.policy` 的当前激活集，用户切策略集立即生效；
//!   再叠加该 scope 内的 `session_allowed`（永不跨 scope 共享）。
//! - 对端会话：读创建时快照下来的 `tool_policy_map`（缺省 `*` → `off`），
//!   `card_admin = false`，沙箱管理工具一律强制 `off`。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::config::AppConfig;
use crate::policy::PolicyValue;

/// 作用域种类（没有单独的 subagent：子代理复用父会话 scope）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeKind {
    /// 本机会话：`conversation_id` 与重置代次 `epoch`。
    LocalConversation { conversation_id: String, epoch: u64 },
    /// 对端会话：`(peer_id, context_id)` 唯一确定一条会话与一个 scope。
    PeerSession {
        conversation_id: String,
        peer_id: String,
        context_id: String,
    },
}

/// 一个作用域的全部权限状态。
#[derive(Debug, Clone)]
pub struct ScopeEntry {
    /// scope 标识（`sc_<16hex>`）。
    pub scope_id: String,
    /// 作用域种类。
    pub kind: ScopeKind,
    /// 128 位随机 hex 凭据（Bearer）。
    pub token: String,
    /// 是否允许卡片管理工具（`card_*`）。
    pub card_admin: bool,
    /// 对端/固定作用域的工具策略表（本地会话不用它，直读配置）。
    pub tool_policy_map: BTreeMap<String, PolicyValue>,
    /// 允许的沙箱名集合（`None` 不限制）。
    pub sandbox_allow: Option<Vec<String>>,
    /// 默认沙箱名。
    pub default_sandbox: String,
    /// 本作用域内「始终允许」的工具集合。
    pub session_allowed: BTreeSet<String>,
    /// 本作用域的 MCP 条目能否被 `delegate` 子代理继承。
    pub inheritable: bool,
    /// 是否允许 `delegate`。
    pub allow_delegate: bool,
}

/// 给调用方的作用域快照（不含锁、可跨 await 携带）。
#[derive(Debug, Clone)]
pub struct ScopeSnapshot {
    /// scope 标识。
    pub scope_id: String,
    /// token 原文。
    pub token: String,
    /// 作用域种类。
    pub kind: ScopeKind,
    /// 所属会话 id。
    pub conversation_id: String,
    /// 是否是本机会话。
    pub is_local_conversation: bool,
    /// 是否允许卡片管理工具。
    pub card_admin: bool,
    /// 工具策略表（快照；本地会话的策略请另外用 `policy_for_token` 实时查）。
    pub tool_policy_map: BTreeMap<String, PolicyValue>,
    /// 本作用域内已「始终允许」的工具。
    pub session_allowed: BTreeSet<String>,
    /// 是否允许 `delegate`。
    pub allow_delegate: bool,
    /// 默认沙箱名。
    pub default_sandbox: String,
}

/// 建对端会话作用域时用的策略与沙箱约束。
#[derive(Debug, Clone, Default)]
pub struct PeerScopePolicy {
    /// 对端工具策略表（`{"*": Off}` 缺省）。
    pub tool_policy_map: BTreeMap<String, PolicyValue>,
    /// 允许的沙箱名集合（`None` 不限制）。
    pub sandbox_allow: Option<Vec<String>>,
    /// 默认沙箱名（空表示 `default`）。
    pub default_sandbox: String,
    /// 是否允许 `delegate`。
    pub allow_delegate: bool,
}

struct Index {
    by_id: BTreeMap<String, ScopeEntry>,
    by_token: BTreeMap<String, String>,
    by_peer_context: BTreeMap<(String, String), String>,
    by_conversation: BTreeMap<String, String>,
}

/// 作用域注册表（`Arc` 共享）。
pub struct ScopeRegistry {
    index: Mutex<Index>,
    counter: AtomicU64,
    config: Arc<Mutex<AppConfig>>,
}

/// 128 位随机 hex。
pub fn random_hex(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes).expect("生成随机凭据失败");
    hex::encode(bytes)
}

impl ScopeRegistry {
    /// 用宿主配置的共享句柄建注册表：本地会话策略实时读它。
    pub fn new(config: Arc<Mutex<AppConfig>>) -> Arc<Self> {
        Arc::new(Self {
            index: Mutex::new(Index {
                by_id: BTreeMap::new(),
                by_token: BTreeMap::new(),
                by_peer_context: BTreeMap::new(),
                by_conversation: BTreeMap::new(),
            }),
            counter: AtomicU64::new(1),
            config,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Index> {
        self.index.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn new_scope_id(&self) -> String {
        let _ = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("sc_{}", random_hex(8))
    }

    fn insert(&self, mut entry: ScopeEntry) -> ScopeEntry {
        let mut index = self.lock();
        entry.token = random_hex(16);
        index
            .by_token
            .insert(entry.token.clone(), entry.scope_id.clone());
        match &entry.kind {
            ScopeKind::LocalConversation {
                conversation_id, ..
            }
            | ScopeKind::PeerSession {
                conversation_id, ..
            } => {
                index
                    .by_conversation
                    .insert(conversation_id.clone(), entry.scope_id.clone());
            }
        }
        if let ScopeKind::PeerSession {
            peer_id,
            context_id,
            ..
        } = &entry.kind
        {
            index.by_peer_context.insert(
                (peer_id.clone(), context_id.clone()),
                entry.scope_id.clone(),
            );
        }
        index.by_id.insert(entry.scope_id.clone(), entry.clone());
        entry
    }

    /// 建一个本机会话作用域（旧 scope 被替换，token 随之失效）。
    pub fn create_local_conversation(&self, conversation_id: &str) -> ScopeSnapshot {
        let entry = ScopeEntry {
            scope_id: self.new_scope_id(),
            kind: ScopeKind::LocalConversation {
                conversation_id: conversation_id.to_string(),
                epoch: 0,
            },
            token: String::new(),
            card_admin: true,
            tool_policy_map: BTreeMap::new(),
            sandbox_allow: None,
            default_sandbox: "default".to_string(),
            session_allowed: BTreeSet::new(),
            inheritable: true,
            allow_delegate: true,
        };
        snapshot(&self.insert(entry))
    }

    /// 建一个对端会话作用域；同一 `(peer_id, context_id)` 复用已有 scope。
    pub fn create_peer_session(
        &self,
        conversation_id: &str,
        peer_id: &str,
        context_id: &str,
        policy: PeerScopePolicy,
    ) -> ScopeSnapshot {
        if let Some(existing) = self.lookup_peer(peer_id, context_id) {
            return existing;
        }
        let PeerScopePolicy {
            tool_policy_map,
            sandbox_allow,
            default_sandbox,
            allow_delegate,
        } = policy;
        let mut policy = tool_policy_map;
        // 对端缺省全部关闭；沙箱管理工具对端一律禁。
        policy.entry("*".to_string()).or_insert(PolicyValue::Off);
        for name in [
            "sandbox_create",
            "sandbox_delete",
            "sandbox_list",
            "sandbox_info",
        ] {
            policy.insert(name.to_string(), PolicyValue::Off);
        }
        let entry = ScopeEntry {
            scope_id: self.new_scope_id(),
            kind: ScopeKind::PeerSession {
                conversation_id: conversation_id.to_string(),
                peer_id: peer_id.to_string(),
                context_id: context_id.to_string(),
            },
            token: String::new(),
            card_admin: false,
            tool_policy_map: policy,
            sandbox_allow,
            default_sandbox: default_sandbox.to_string(),
            session_allowed: BTreeSet::new(),
            inheritable: true,
            allow_delegate,
        };
        snapshot(&self.insert(entry))
    }

    fn lookup_peer(&self, peer_id: &str, context_id: &str) -> Option<ScopeSnapshot> {
        let index = self.lock();
        let scope_id = index
            .by_peer_context
            .get(&(peer_id.to_string(), context_id.to_string()))?;
        index.by_id.get(scope_id).map(snapshot)
    }

    /// 按 token 查快照。
    pub fn lookup_token(&self, token: &str) -> Option<ScopeSnapshot> {
        let index = self.lock();
        let scope_id = index.by_token.get(token)?;
        index.by_id.get(scope_id).map(snapshot)
    }

    /// 按 scope id 查快照。
    pub fn lookup_scope_id(&self, scope_id: &str) -> Option<ScopeSnapshot> {
        self.lock().by_id.get(scope_id).map(snapshot)
    }

    /// 查本机会话当前的 scope（供浏览器桥接与回合发请求用）。
    pub fn find_local_by_conversation(
        &self,
        conversation_id: &str,
    ) -> Option<(String, String, BTreeMap<String, PolicyValue>)> {
        let snap = self.lookup_conversation(conversation_id)?;
        if !snap.is_local_conversation {
            return None;
        }
        let map = self.policy_map_for(&snap);
        Some((snap.token, snap.scope_id, map))
    }

    /// 根据最新的对端 ACL 更新该对端所有已存会话作用域的权限：
    /// `tool_policy_map`、`allow_delegate` 与默认沙箱。主人改完权限立即生效。
    pub fn update_peer_policy(&self, peer_id: &str, policy: PeerScopePolicy) -> usize {
        let mut index = self.lock();
        let PeerScopePolicy {
            mut tool_policy_map,
            sandbox_allow,
            default_sandbox,
            allow_delegate,
        } = policy;
        tool_policy_map
            .entry("*".to_string())
            .or_insert(PolicyValue::Off);
        for name in [
            "sandbox_create",
            "sandbox_delete",
            "sandbox_list",
            "sandbox_info",
        ] {
            tool_policy_map.insert(name.to_string(), PolicyValue::Off);
        }
        let mut updated = 0;
        for entry in index.by_id.values_mut() {
            if let ScopeKind::PeerSession { peer_id: owner, .. } = &entry.kind
                && owner == peer_id
            {
                entry.tool_policy_map = tool_policy_map.clone();
                entry.allow_delegate = allow_delegate;
                entry.default_sandbox = default_sandbox.clone();
                let _ = sandbox_allow;
                updated += 1;
            }
        }
        updated
    }

    /// 按会话 id 找它的当前 scope。
    pub fn lookup_conversation(&self, conversation_id: &str) -> Option<ScopeSnapshot> {
        let index = self.lock();
        let scope_id = index.by_conversation.get(conversation_id)?;
        index.by_id.get(scope_id).map(snapshot)
    }

    /// 使一个会话的旧 token 失效并清空它的 `session_allowed`。
    pub fn revoke_conversation(&self, conversation_id: &str) {
        let mut index = self.lock();
        let Some(scope_id) = index.by_conversation.remove(conversation_id) else {
            return;
        };
        if let Some(entry) = index.by_id.remove(&scope_id) {
            index.by_token.remove(&entry.token);
            if let ScopeKind::PeerSession {
                peer_id,
                context_id,
                ..
            } = entry.kind
            {
                index.by_peer_context.remove(&(peer_id, context_id));
            }
        }
    }

    /// 该 scope 的完整工具策略表：本地会话直读当前激活策略集，对端读快照。
    fn policy_map_for(&self, snap: &ScopeSnapshot) -> BTreeMap<String, PolicyValue> {
        if !snap.is_local_conversation {
            return snap.tool_policy_map.clone();
        }
        let config = self
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        config
            .policy
            .sets
            .get(&config.policy.active)
            .or_else(|| config.policy.sets.get("standard"))
            .cloned()
            .unwrap_or_default()
    }

    /// 按 token 查某个工具的最终策略值。
    ///
    /// 除策略表外还有强制约束：非卡片管理 scope 的 `card_*` 一律 `off`；
    /// 对端会话的沙箱管理工具一律 `off`。
    pub fn policy_for_token(&self, token: &str, tool: &str) -> Option<PolicyValue> {
        let snap = self.lookup_token(token)?;
        Some(self.policy_value(&snap, tool))
    }

    /// 按快照算某个工具的最终策略值（不重新拿锁）。
    pub fn policy_value(&self, snap: &ScopeSnapshot, tool: &str) -> PolicyValue {
        if tool.starts_with("card_") && !snap.card_admin {
            return PolicyValue::Off;
        }
        if !snap.is_local_conversation
            && matches!(
                tool,
                "sandbox_create" | "sandbox_delete" | "sandbox_list" | "sandbox_info"
            )
        {
            return PolicyValue::Off;
        }
        if tool == "delegate" && !snap.allow_delegate {
            return PolicyValue::Off;
        }
        let map = self.policy_map_for(snap);
        map.get(tool)
            .copied()
            .or_else(|| map.get("*").copied())
            .unwrap_or(if snap.is_local_conversation {
                PolicyValue::Allow
            } else {
                PolicyValue::Off
            })
    }

    /// 该 scope 是否已对某工具「始终允许」。
    pub fn is_session_allowed(&self, token: &str, tool: &str) -> bool {
        let index = self.lock();
        let Some(scope_id) = index.by_token.get(token) else {
            return false;
        };
        index
            .by_id
            .get(scope_id)
            .is_some_and(|entry| entry.session_allowed.contains(tool))
    }

    /// 在本 scope 内记下「始终允许」。
    pub fn allow_for_session(&self, token: &str, tool: &str) {
        let mut index = self.lock();
        let Some(scope_id) = index.by_token.get(token).cloned() else {
            return;
        };
        if let Some(entry) = index.by_id.get_mut(&scope_id) {
            entry.session_allowed.insert(tool.to_string());
        }
    }

    /// 把 scope 的 `session_allowed` 清空（reset 时用）。
    pub fn clear_session_allowed(&self, scope_id: &str) {
        let mut index = self.lock();
        if let Some(entry) = index.by_id.get_mut(scope_id) {
            entry.session_allowed.clear();
        }
    }

    /// 该 MCP 条目能否被 `delegate` 子代理继承：按它的 Bearer token 查 scope。
    pub fn is_inheritable_mcp(&self, config: &core::McpConfig) -> bool {
        let Some(token) = bearer_of(config) else {
            return false;
        };
        let index = self.lock();
        let Some(scope_id) = index.by_token.get(token.as_str()) else {
            return false;
        };
        index
            .by_id
            .get(scope_id)
            .is_some_and(|entry| entry.inheritable)
    }
}

/// 从 `McpConfig.authorization` 里取 Bearer token。
fn bearer_of(config: &core::McpConfig) -> Option<String> {
    let raw = config.authorization.as_deref()?.trim();
    let rest = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))?;
    let token = rest.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

fn snapshot(entry: &ScopeEntry) -> ScopeSnapshot {
    ScopeSnapshot {
        scope_id: entry.scope_id.clone(),
        token: entry.token.clone(),
        kind: entry.kind.clone(),
        conversation_id: conversation_id_of(&entry.kind).to_string(),
        is_local_conversation: matches!(entry.kind, ScopeKind::LocalConversation { .. }),
        card_admin: entry.card_admin,
        tool_policy_map: entry.tool_policy_map.clone(),
        session_allowed: entry.session_allowed.clone(),
        allow_delegate: entry.allow_delegate,
        default_sandbox: entry.default_sandbox.clone(),
    }
}

fn conversation_id_of(kind: &ScopeKind) -> &str {
    match kind {
        ScopeKind::LocalConversation {
            conversation_id, ..
        }
        | ScopeKind::PeerSession {
            conversation_id, ..
        } => conversation_id,
    }
}
