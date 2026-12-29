//! 宿主共享状态：配置、多会话、作用域、待审批、归档、本机工具与各模块端点。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::config::{AppConfig, load, save};
use crate::context_channels::ContextChannels;
use crate::conversations::ConversationStore;
use crate::local_tools::LocalTools;
use crate::memory::Memory;
use crate::policy::PolicyValue;
use crate::scope::ScopeRegistry;
use crate::session::PendingApprovals;
use crate::windows::{WindowDirective, WindowManager, WindowManagerSlot};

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
    /// infer 会话库（只读查看底层会话、块原文用）；宿主装配时与 infer 共用的句柄。
    /// `OnceLock` 因为 `HostState::new` 同步构造而 `SessionStore::open` 异步，
    /// 装配阶段由 `host.rs` 填入。
    pub session_store: std::sync::OnceLock<core::store::SessionStore>,
    /// 按底层上下文（`context_id`）的事件频道与直聊运行态。
    pub context_channels: ContextChannels,
    /// 委派父子上下文链接（child_context_id -> {parent_context_id, agent_ref, summary}），供侧栏继承树。
    pub context_links: std::sync::Mutex<std::collections::BTreeMap<String, serde_json::Value>>,
    /// 会话窗口管理器（桌面壳 `setup` 注入；无头模式为 None）。
    pub window_manager: std::sync::OnceLock<WindowManagerSlot>,
    /// 给已存在窗口的「打开某条会话」指令（label → 指令，`GET /api/workspace` 返回）。
    window_directives: Mutex<BTreeMap<String, WindowDirective>>,
    /// 指令序号（单调递增）。
    next_window_directive: AtomicU64,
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
    /// A2UI 主窗口工作区（惰性加载，避免启动阶段读盘或编译 schema 失败阻塞宿主）。
    pub ui_workspace: std::sync::OnceLock<Arc<crate::ui_workspace::WorkspaceStore>>,
    /// 人工切换界面模式 / 二级风格的配置写锁（只串行 `config_snapshot`+`save_config`，不持配置锁跨调用）。
    pub ui_config_lock: tokio::sync::Mutex<()>,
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
            session_store: std::sync::OnceLock::new(),
            context_channels: ContextChannels::new(),
            context_links: std::sync::Mutex::new(load_context_links_from_disk(&dir)),
            window_manager: std::sync::OnceLock::new(),
            window_directives: Mutex::new(BTreeMap::new()),
            next_window_directive: AtomicU64::new(1),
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
            ui_workspace: std::sync::OnceLock::new(),
            ui_config_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// 注入 infer 会话库句柄（与 infer 共用同一个 `infer.db`）。
    pub fn set_session_store(&self, store: core::store::SessionStore) {
        let _ = self.session_store.set(store);
    }

    /// 注入窗口管理器槽（桌面壳 `setup` 先建槽，拿到 `AppHandle` 再填入实现）。
    pub fn set_window_manager_slot(&self, slot: WindowManagerSlot) {
        let _ = self.window_manager.set(slot);
    }

    /// 当前可用的窗口管理器实现（无头模式或桌面尚未就绪时为 `None`）。
    pub fn window_manager(&self) -> Option<Arc<dyn WindowManager>> {
        self.window_manager
            .get()
            .and_then(|slot| slot.get().cloned())
    }

    /// 记一条给某窗口的「打开会话」指令，返回带新序号的指令。
    pub fn set_window_directive(
        &self,
        label: &str,
        agent_ref: &str,
        context_id: &str,
    ) -> WindowDirective {
        let seq = self.next_window_directive.fetch_add(1, Ordering::Relaxed);
        let directive = WindowDirective {
            label: label.to_string(),
            agent_ref: agent_ref.to_string(),
            context_id: context_id.to_string(),
            seq,
        };
        self.window_directives
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(label.to_string(), directive.clone());
        directive
    }

    /// 按会话 id 找它当前的底层上下文 id（审批跨窗口同步用）。
    /// 登记一条委派父子上下文关系（幂等，同一子上下文保留首次父级并更新摘要/工具状态）。
    pub fn record_context_link(
        &self,
        child_id: &str,
        parent_id: &str,
        agent_ref: &str,
        summary: &str,
    ) {
        if child_id.trim().is_empty() || parent_id.trim().is_empty() || child_id == parent_id {
            return;
        }
        let mut map = self
            .context_links
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut changed = false;
        if !map.contains_key(child_id) {
            map.insert(
                child_id.to_string(),
                serde_json::json!({
                    "child_context_id": child_id,
                    "parent_context_id": parent_id,
                }),
            );
            changed = true;
        }
        if let Some(obj) = map.get_mut(child_id).and_then(Value::as_object_mut) {
            if obj.get("agent_ref").and_then(Value::as_str) != Some(agent_ref) {
                obj.insert("agent_ref".to_string(), serde_json::json!(agent_ref));
                changed = true;
            }
            let summary = summary.trim();
            if !summary.is_empty()
                && obj.get("summary").and_then(Value::as_str) != Some(summary)
            {
                obj.insert("summary".to_string(), serde_json::json!(summary));
                changed = true;
            }
        }
        if changed && let Ok(raw) = serde_json::to_string_pretty(&*map) {
            let _ = std::fs::write(self.dir.join("context-links.json"), raw);
        }
        drop(map);
    }

    /// 全部委派父子上下文链接（侧栏构建继承树用）。
    pub fn list_context_links(&self) -> Vec<serde_json::Value> {
        self.context_links
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .cloned()
            .collect()
    }

    pub fn context_for_conversation(&self, conversation_id: &str) -> Option<String> {
        self.conversations
            .get(conversation_id)
            .and_then(|record| record.context_id)
    }

    /// 当前全部窗口指令（按 label 排序）。
    pub fn window_directives(&self) -> Vec<WindowDirective> {
        self.window_directives
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// 移除已关闭窗口的指令。
    pub fn clear_window_directive(&self, label: &str) {
        self.window_directives
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(label);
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

    /// 主窗口 A2UI 工作区存储（首次访问时惰性初始化）。
    pub fn ui_workspace(&self) -> Arc<crate::ui_workspace::WorkspaceStore> {
        self.ui_workspace
            .get_or_init(|| Arc::new(crate::ui_workspace::WorkspaceStore::open(self.dir.clone())))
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

    /// 为底层上下文（副窗口 / 子会话窗口直聊）建/复用作用域。
    ///
    /// scope 的会话 id 用 `ctx:<hash>`（不会与 `cv_...` 会话 id 撞），策略与
    /// 本机默认策略集一致（不提升任何权限）；同一个 `context_id` 复用同一份
    /// scope，并记住它与上下文的对应关系供审批同步。
    pub fn ensure_context_scope(&self, context_id: &str) -> crate::scope::ScopeSnapshot {
        let scope_conversation_id = context_scope_conversation_id(context_id);
        let snapshot = match self
            .scope_registry
            .lookup_conversation(&scope_conversation_id)
        {
            Some(snapshot) => snapshot,
            None => self
                .scope_registry
                .create_local_conversation(&scope_conversation_id),
        };
        self.context_channels
            .bind_scope(&snapshot.scope_id, context_id);
        snapshot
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

/// 底层上下文直聊作用域的会话 id：`ctx:<sha256 前 12 hex>`。
fn context_scope_conversation_id(context_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(context_id.as_bytes());
    format!("ctx:{}", &hex::encode(digest)[..12])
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

/// 从数据目录读取持久化的委派父子上下文链接。
fn load_context_links_from_disk(
    dir: &std::path::Path,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    let raw = std::fs::read_to_string(dir.join("context-links.json")).unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}
