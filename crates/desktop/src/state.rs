//! 宿主共享状态：配置、多会话、作用域、待审批、归档、本机工具与各模块端点。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::config::{AppConfig, load, save};
use crate::conversations::ConversationStore;
use crate::local_tools::LocalTools;
use crate::memory::Memory;
use crate::policy::PolicyValue;
use crate::scope::ScopeRegistry;
use crate::session::PendingApprovals;

/// 一条推给前端的 SSE 事件。
#[derive(Debug, Clone)]
pub struct TurnEvent {
    /// 事件名（`reasoning` / `text` / `tool` / `done` / `error`）。
    pub event: String,
    /// 事件负载（负载内一定带 `conversation_id`）。
    pub data: Value,
}

/// 宿主共享状态。
pub struct HostState {
    /// 数据目录。
    pub dir: PathBuf,
    /// 应用配置（`config.json`）：回调与后台任务也直接共享这份。
    pub config: Arc<Mutex<AppConfig>>,
    /// 多会话存储与每会话运行态。
    pub conversations: Arc<ConversationStore>,
    /// 会话作用域注册表（每个会话一个受限 token）。
    pub scope_registry: Arc<ScopeRegistry>,
    /// 待审批项。
    pub pending: PendingApprovals,
    /// 上下文归档。
    pub memory: Arc<Memory>,
    /// 本机工具。
    pub local: LocalTools,
    /// 本机工作目录。
    pub workspace_root: PathBuf,
    /// 工具调用序号。
    next_call: AtomicU64,
    /// 审批序号。
    next_approval: AtomicU64,
    /// 后端运行状态。
    running: AtomicBool,
    /// 后端错误。
    runtime_error: Mutex<Option<String>>,
    /// 对外地址（`http://127.0.0.1:<port>`）。
    pub base_url: String,
    /// 各模块 Bearer 凭据（只在内存）。
    pub infer_token: String,
    /// 宿主聚合 MCP 端点的凭据（仅回环内部使用；模型不再拿它）。
    pub host_token: String,
    /// skill 端点凭据。
    pub skill_token: String,
    /// khala 读端点凭据。
    pub khala_read_token: String,
    /// khala 写端点凭据。
    pub khala_write_token: String,
    /// boxes 端点凭据。
    pub boxes_token: String,
    /// boxes 沙箱服务（沙箱管理用）。
    pub boxes_service: Arc<boxes::service::Service>,
    /// 统一寻址规则实例（沙箱写入委托给 boxes 连接器）。
    pub save_space: std::sync::RwLock<core::save_space::SaveSpace>,
    /// 上游 MCP 工具缓存：服务器名 → 工具定义（rmcp 原始定义）。
    pub upstream_defs: Mutex<BTreeMap<String, Vec<UpstreamTool>>>,
    /// 宿主聚合 MCP 端点的 service（只建一次，会话留在它的 `LocalSessionManager` 里）。
    pub host_mcp: std::sync::OnceLock<Arc<HostMcpService>>,
    /// infer 卡片注册表（对端网关设 principal 任务上限与取消用；`host.rs` 装配后填入）。
    pub infer_registry: std::sync::OnceLock<Arc<infer::Registry>>,
    /// 对端管理器（`host.rs` 装配后填入）。
    pub peer: std::sync::OnceLock<crate::peer::PeerManager>,
    /// 远程智能体目录（`host.rs` 装配后填入）。
    pub peer_directory: std::sync::OnceLock<Arc<crate::peer_a2a::PeerDirectory>>,
}

/// 宿主聚合 MCP 端点的 service 类型。
pub type HostMcpService = rmcp::transport::streamable_http_server::StreamableHttpService<
    crate::agent_mcp::HostHandler,
    rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
>;

/// 从上游 MCP 取回的一条工具定义。
#[derive(Debug, Clone)]
pub struct UpstreamTool {
    /// 上游服务器名（`skill` / `khala-read` / `khala-write` / `boxes`）。
    pub server: String,
    /// 工具在模型侧的名字（对 sandbox 工具就是原名）。
    pub name: String,
    /// 工具描述。
    pub description: String,
    /// 输入 schema。
    pub schema: Value,
}

impl HostState {
    /// 新建共享状态。
    pub fn new(
        dir: PathBuf,
        base_url: String,
        tokens: Tokens,
        boxes_service: Arc<boxes::service::Service>,
    ) -> Arc<Self> {
        let config = load(&dir);
        let workspace_root = if config.workspace_root.trim().is_empty() {
            dir.join("workspace")
        } else {
            core::config::expand_home(&config.workspace_root)
        };
        let default_save_space = core::save_space::SaveSpace::new(workspace_root.clone());
        let config = Arc::new(Mutex::new(config));
        let conversations = ConversationStore::open(&dir);
        let scope_registry = ScopeRegistry::new(Arc::clone(&config));
        Arc::new(Self {
            dir: dir.clone(),
            config,
            conversations,
            scope_registry,
            pending: PendingApprovals::default(),
            memory: Arc::new(Memory::new(dir.clone())),
            local: LocalTools::new(workspace_root.clone()),
            workspace_root,
            next_call: AtomicU64::new(1),
            next_approval: AtomicU64::new(1),
            running: AtomicBool::new(true),
            runtime_error: Mutex::new(None),
            base_url,
            infer_token: tokens.infer,
            host_token: tokens.host,
            skill_token: tokens.skill,
            khala_read_token: tokens.khala_read,
            khala_write_token: tokens.khala_write,
            boxes_token: tokens.boxes,
            save_space: std::sync::RwLock::new(default_save_space),
            boxes_service,
            upstream_defs: Mutex::new(BTreeMap::new()),
            host_mcp: std::sync::OnceLock::new(),
            infer_registry: std::sync::OnceLock::new(),
            peer: std::sync::OnceLock::new(),
            peer_directory: std::sync::OnceLock::new(),
        })
    }

    /// 注入统一寻址规则实例（含 boxes 写入器）。
    pub fn set_save_space(&self, space: core::save_space::SaveSpace) {
        if let Ok(mut g) = self.save_space.write() {
            *g = space;
        }
    }

    /// 读统一寻址规则实例。
    pub fn save_space(&self) -> core::save_space::SaveSpace {
        self.save_space
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| core::save_space::SaveSpace::new(&self.workspace_root))
    }

    /// 读一份配置快照。
    pub fn config_snapshot(&self) -> AppConfig {
        self.config
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 保存配置。
    pub fn save_config(&self, config: AppConfig) -> Result<(), String> {
        save(&self.dir, &config).map_err(|error| format!("写配置失败: {error}"))?;
        *self
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = config;
        Ok(())
    }

    /// 下一个工具调用 id。
    pub fn next_call_id(&self) -> String {
        format!("call_{}", self.next_call.fetch_add(1, Ordering::Relaxed))
    }

    /// 下一个审批 id。
    pub fn next_approval_id(&self) -> String {
        format!("ap_{}", self.next_approval.fetch_add(1, Ordering::Relaxed))
    }

    /// 设置后端运行状态。
    pub fn set_runtime(&self, running: bool, error: Option<String>) {
        self.running.store(running, Ordering::Relaxed);
        *self
            .runtime_error
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = error;
    }

    /// 后端运行状态。
    pub fn runtime(&self) -> (bool, Option<String>) {
        (
            self.running.load(Ordering::Relaxed),
            self.runtime_error
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone(),
        )
    }

    /// 当前策略值（查 `config.policy` 激活集）。
    pub fn policy_for(&self, tool: &str) -> PolicyValue {
        self.config_snapshot().policy.value_for(tool)
    }

    /// 为本机会话建作用域（返回 scope 快照）。
    pub fn ensure_local_scope(&self, conversation_id: &str) -> crate::scope::ScopeSnapshot {
        match self.scope_registry.lookup_conversation(conversation_id) {
            Some(snapshot) if snapshot.is_local_conversation => snapshot,
            _ => self
                .scope_registry
                .create_local_conversation(conversation_id),
        }
    }

    /// 给浏览桥接用的公开方法：按会话 id 拿本地会话的当前 scope。
    ///
    /// 返回 `(scope_token, scope_id, tool_policy_map)`；不是本地会话或会话不存在时
    /// 返回 `None`。主线程把 `BrowserScopeResolver` 接到它上即可。
    pub fn resolve_browser_scope_for_conversation(
        &self,
        conversation_id: &str,
    ) -> Option<(String, String, BTreeMap<String, PolicyValue>)> {
        self.scope_registry
            .find_local_by_conversation(conversation_id)
    }

    /// 给浏览桥接用的公开方法：走同一张按 scope 的审批表与工具卡。
    ///
    /// 参数可以是 `scope_id` 或 `scope token`；返回用户是否批准（`once` /
    /// `session` → `true`，`deny` / 超时 / 会话取消 → `false`）。`session` 会写入
    /// 该 scope 的 `session_allowed`。
    pub async fn request_browser_approval(
        &self,
        scope_id_or_token: &str,
        tool: &str,
        input: &Value,
    ) -> bool {
        self.request_browser_approval_with_id(scope_id_or_token, None, tool, input)
            .await
    }

    /// 在指定工具卡 `call_id` 上呈现审批（`None` 时新建卡片），审批通过置回执行中状态。
    pub async fn request_browser_approval_with_id(
        &self,
        scope_id_or_token: &str,
        call_id_override: Option<&str>,
        tool: &str,
        input: &Value,
    ) -> bool {
        let scope = match self.scope_registry.lookup_token(scope_id_or_token) {
            Some(scope) => scope,
            None => match self.scope_registry.lookup_scope_id(scope_id_or_token) {
                Some(scope) => scope,
                None => return false,
            },
        };
        if !scope.is_local_conversation {
            return false;
        }
        let conversation_id = scope.conversation_id.clone();
        let call_id = call_id_override
            .map(str::to_string)
            .unwrap_or_else(|| self.next_call_id());
        let approval_id = crate::scope::random_hex(16);
        self.conversations.upsert_tool(
            &conversation_id,
            &call_id,
            crate::conversations::ToolUpdate {
                name: Some(tool.to_string()),
                input: Some(input.clone()),
                state: Some(crate::session::ToolState::ApprovalRequested),
                approval: Some(crate::session::Approval {
                    id: approval_id.clone(),
                    decision: None,
                }),
                ..Default::default()
            },
        );
        self.conversations.emit(
            &conversation_id,
            "tool",
            serde_json::json!({
                "conversation_id": conversation_id,
                "id": call_id,
                "name": tool,
                "input": input,
                "state": "approval-requested",
                "approval": {"id": approval_id},
            }),
        );
        self.conversations.emit(
            &conversation_id,
            "approval",
            serde_json::json!({
                "conversation_id": conversation_id,
                "id": approval_id,
                "tool": tool,
                "input": input,
            }),
        );
        let receiver = self.pending.insert(
            approval_id.clone(),
            tool.to_string(),
            input.clone(),
            &conversation_id,
            &scope.scope_id,
        );
        let cancel = self.conversations.cancel_token(&conversation_id);
        let wait = async {
            match receiver.await {
                Ok(decision) => decision,
                Err(_) => "deny".to_string(),
            }
        };
        let decision = tokio::select! {
            decision = tokio::time::timeout(std::time::Duration::from_secs(300), wait) => {
                decision.unwrap_or_else(|_| "deny".to_string())
            }
            _ = async {
                match cancel {
                    Some(cancel) => cancel.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            } => "deny".to_string(),
        };
        let approved = decision != "deny";
        if decision == "session" {
            self.scope_registry.allow_for_session(&scope.token, tool);
        }
        self.conversations.upsert_tool(
            &conversation_id,
            &call_id,
            crate::conversations::ToolUpdate {
                state: Some(if approved {
                    crate::session::ToolState::InputAvailable
                } else {
                    crate::session::ToolState::OutputDenied
                }),
                approval: Some(crate::session::Approval {
                    id: approval_id,
                    decision: Some(decision),
                }),
                ..Default::default()
            },
        );
        approved
    }

    /// 给对端会话建/复用作用域。
    pub fn ensure_peer_scope(
        &self,
        conversation_id: &str,
        peer_id: &str,
        context_id: &str,
        policy: crate::scope::PeerScopePolicy,
    ) -> crate::scope::ScopeSnapshot {
        self.scope_registry
            .create_peer_session(conversation_id, peer_id, context_id, policy)
    }

    /// 对端 ACL 变更后，立即把新权限同步到该对端已存在的所有会话作用域。
    pub fn apply_peer_policy(&self, peer_id: &str, policy: crate::scope::PeerScopePolicy) -> usize {
        self.scope_registry.update_peer_policy(peer_id, policy)
    }
}

/// 工具片段的一次更新（只给有值的字段）。
pub use crate::conversations::ToolUpdate;

/// 各模块的内存 Bearer 凭据。
#[derive(Debug, Clone)]
pub struct Tokens {
    pub infer: String,
    pub host: String,
    pub skill: String,
    pub khala_read: String,
    pub khala_write: String,
    pub boxes: String,
}
