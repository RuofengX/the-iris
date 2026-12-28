//! 智能体卡片注册表：运行时增删改查、持久化与按智能体构造 A2A 路由。
//!
//! 卡片就是智能体定义，字段与 `IRIS_INFER__AGENTS` 的元素一致。定义落在 infer 自己
//! 的 SQLite 库（`cards_db`）：启动时把配置里的智能体按 id 补种进去（库里已有的
//! 保持原样），之后以库里的卡片为准。每张卡片一套独立的 `DefaultRequestHandler`
//! （装着按主体拦任务访问的 `RequestAuthorizer`，外面再套一层只过滤 `ListTasks`
//! 的包装）与 `SqliteTaskStore`（按卡片实例隔离的任务库视图），路由由官方的
//! `jsonrpc_router`、`rest::rest_router` 与 `agent_card_router` 组成；这里只做按 id
//! 的动态分发。卡片每次新建或覆盖都会拿到新的实例 id，旧实例的任务记录留在库里但
//! 新卡片看不到（重启装载时清理不属于当前卡片实例的孤立记录）。
//!
//! 每张卡片的 `mcp` 列表在建卡时连接：工具追加在所有卡片共享的 `default_mcp`
//! 工具之后，与调用者按请求提供的 `iris.mcp` 一起交给执行器；工具名重复不在这里
//! 静默取舍（由执行期的重名规则处理）。单个 MCP 连接或列工具失败只记警告并跳过，
//! 不阻断建卡或宿主启动。
//!
//! 卡片的 `supportedInterfaces` 保留 `JSONRPC` 在第 0 位（`<base>/agents/<id>/jsonrpc`），
//! 追加 `HTTP+JSON` 在第 1 位（`<base>/agents/<id>/rest`，挂在同一单卡片路由的 `/rest`
//! 下）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use a2a::{
    AgentCapabilities, AgentCard, AgentInterface, AgentSkill, TRANSPORT_PROTOCOL_HTTP_JSON,
    TRANSPORT_PROTOCOL_JSONRPC,
};
use a2a_server::agent_card::agent_card_router;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::middleware::ServiceParams;
use a2a_server::rest::rest_router;
use a2a_server::{DefaultRequestHandler, StaticAgentCard};
use axum::Router;
use rig_core::DynModel;
use rig_core::operation::Completion;
use rig_core::tool::DynamicTool;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::RwLock;

use crate::config::{DEFAULT_CARD_ID, InferAgent};
use crate::delegate::{McpInheritance, RemoteAgentDirectory, ToolPolicyFilter};
use crate::executor::{
    AgentRuntime, InferExecutor, PrincipalScopedHandler, SanitizingTaskStore, Shared,
    authorize_task,
};
use crate::tasks::{SqliteTaskStore, TaskDatabase, open_private};

/// 按模型引用构造模型句柄。生产用配置里的 provider，测试可以注入 mock。
pub type ModelFactory = Arc<dyn Fn(&str) -> Result<DynModel<Completion>, String> + Send + Sync>;

/// 卡片操作失败。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CardError {
    /// 卡片载荷不合法（id、模型引用等）。
    #[error("卡片不合法: {0}")]
    Invalid(String),
    /// 卡片不存在。
    #[error("卡片不存在: {0}")]
    NotFound(String),
    /// 与已有卡片冲突（id 重复、多个默认卡片）。
    #[error("卡片冲突: {0}")]
    Conflict(String),
    /// 卡片运行部件构造失败（自调用工具等）。
    #[error("构造智能体失败: {0}")]
    Build(String),
    /// 卡片库读写失败。
    #[error("卡片库出错: {0}")]
    Store(String),
}

/// 打开注册表需要的参数。
pub struct RegistryOptions {
    /// 卡片库文件路径。
    pub store_path: PathBuf,
    /// 启动时补种的智能体（`IRIS_INFER__AGENTS`）。
    pub seed: Vec<InferAgent>,
    /// 卡片里写的外部地址（写到 `supportedInterfaces`）。
    pub base: String,
    /// infer 本机 UDS 路径（自调用工具走它）。
    pub socket: PathBuf,
    /// 所有卡片共用的默认工具（`default_mcp`）；建卡时再追加卡片自带的 `mcp` 工具。
    pub tools: Vec<DynamicTool>,
    /// 模型构造工厂。
    pub model: ModelFactory,
    /// 各智能体共享的会话状态。
    pub shared: Arc<Shared>,
    /// 运行时 provider 密钥文件路径（0600）；`/provider` 写入时用。
    pub provider_key_file: PathBuf,
    /// 与模型工厂共享的运行时 provider 槽；`/provider` 改它，下一次建模型读到新值。
    pub runtime_provider: Arc<std::sync::RwLock<Option<RuntimeProvider>>>,
}

/// 运行时模型配置（`GET/PUT /provider`）：宿主在界面填的模型名、接口地址与密钥。
///
/// 与 `IRIS_INFER__PROVIDER*` 环境变量等价，只是可以在运行时改、不用重启；密钥
/// 写进 `<数据目录>/provider.key`（0600），`cards.db` 的 `settings` 表只存模型名与
/// 接口地址（不存密钥）。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RuntimeProvider {
    /// 模型名（如 `deepseek-chat`）。
    pub model: String,
    /// 接口地址。
    pub base_url: String,
}

/// 卡片注册表：内存里的当前卡片集与背后的 SQLite 卡片库。
pub type SessionMcpProvider = Arc<dyn Fn(&str) -> Vec<core::McpConfig> + Send + Sync>;

pub struct Registry {
    base: String,
    socket: PathBuf,
    tools: Vec<DynamicTool>,
    model: ModelFactory,
    shared: Arc<Shared>,
    store: Mutex<Connection>,
    /// 持久化任务记录的任务库。
    tasks: Arc<TaskDatabase>,
    agents: RwLock<HashMap<String, Arc<AgentEntry>>>,
    /// 运行时 provider 配置（`/provider` 修改后立即生效，下次 `build_model` 用新值）。
    /// 与模型工厂共享同一个 `Arc`，`/provider` 写入后下一次模型构造立刻读到新值。
    runtime_provider: Arc<std::sync::RwLock<Option<RuntimeProvider>>>,
    /// 运行时密钥文件路径（`<数据目录>/provider.key`）。
    provider_key_file: PathBuf,
    /// 远端智能体目录（宿主注入；默认空）。
    remote_directory: std::sync::RwLock<Arc<dyn RemoteAgentDirectory>>,
    /// 允许继承给本地子代理的 `iris.mcp` 过滤钩子。
    mcp_inheritance: std::sync::RwLock<Arc<dyn McpInheritance>>,
    /// 宿主注入的「取某父上下文当前完整宿主 MCP 列表」回调（保证子代理工具与主会话一致）。
    session_mcp_provider: std::sync::RwLock<Option<SessionMcpProvider>>,
    /// 原生工具策略过滤钩子（返回 false 时不注入）。
    tool_policy_filter: std::sync::RwLock<Option<ToolPolicyFilter>>,
    /// 自身弱引用：构造卡片运行部件时传给执行器。
    weak: std::sync::OnceLock<Weak<Registry>>,
    /// 非 Unix 下的本机内部回环 HTTP 基址（宿主用回环 `TcpListener` 跑
    /// `uds_router` 后写进来）；Unix 下本机入口是 UDS，不用这个值。
    local_tcp_url: std::sync::RwLock<Option<String>>,
}

/// 一张可用卡片的运行期部件。
pub struct AgentEntry {
    spec: InferAgent,
    card: AgentCard,
    /// 本机内部入口使用的卡片：Unix 下接口基址是 `http://localhost`（UDS 客户端
    /// 忽略 host），非 Unix 下是宿主写入的回环 TCP 基址（见
    /// [`Registry::local_tcp_url`]）。
    uds_card: AgentCard,
    /// 卡片实例 id：新建/覆盖卡片时重新生成，任务记录按它隔离。
    instance: String,
    /// 乐观并发修订号：每次成功写 spec 递增。
    revision: u64,
    /// `jsonrpc_router`、`rest_router` 与 `agent_card_router` 组成的单智能体路由。
    router: Router,
}

impl AgentEntry {
    /// 卡片定义。
    pub fn spec(&self) -> &InferAgent {
        &self.spec
    }

    /// 对外的 A2A 卡片。
    pub fn card(&self) -> &AgentCard {
        &self.card
    }

    /// 本机入口（Unix UDS / 非 Unix 回环 TCP）的 A2A 卡片。
    pub fn uds_card(&self) -> &AgentCard {
        &self.uds_card
    }

    /// 卡片实例 id。
    pub fn instance(&self) -> &str {
        &self.instance
    }

    /// 卡片修订号。
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// 单智能体路由（路径相对于 `/agents/<id>`）。
    pub fn router(&self) -> Router {
        self.router.clone()
    }
}

impl Registry {
    /// 打开卡片库并装载全部卡片；库里没有的配置智能体按 id 补种。
    ///
    /// 任务库默认用 `cards_db` 同目录的 `tasks.db`（可用 `IRIS_INFER__TASKS_DB` 改）；
    /// 新库文件与新建目录按 [`open_private`] 收紧权限，与 `core::SessionStore::open`
    /// 一致。装载时先清掉不属于当前卡片实例的孤立任务记录，再把留存的归属与谱系
    /// 恢复到 `Shared`。
    pub async fn open(options: RegistryOptions) -> Result<Arc<Self>, CardError> {
        let parent = options
            .store_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let tasks_db = parent.join("tasks.db");
        Self::open_with_tasks(options, tasks_db).await
    }

    /// 同 [`Registry::open`]，但任务库路径由调用方给定（`IRIS_INFER__TASKS_DB`）。
    pub async fn open_with_tasks(
        options: RegistryOptions,
        tasks_db: PathBuf,
    ) -> Result<Arc<Self>, CardError> {
        let conn = open_private(&options.store_path).map_err(CardError::Store)?;
        ensure_cards_schema(&conn)?;
        // 启动迁移：补 revision 列、保 Iris 默认卡、清其他卡的 default。
        migrate_default_card(&conn)?;
        let tasks = Arc::new(TaskDatabase::open(&tasks_db).map_err(CardError::Store)?);

        let registry = Arc::new(Self {
            base: options.base,
            socket: options.socket,
            tools: options.tools,
            model: options.model,
            shared: options.shared,
            store: Mutex::new(conn),
            tasks,
            agents: RwLock::new(HashMap::new()),
            runtime_provider: options.runtime_provider,
            provider_key_file: options.provider_key_file,
            remote_directory: std::sync::RwLock::new(Arc::new(crate::delegate::NoRemoteDirectory)),
            mcp_inheritance: std::sync::RwLock::new(Arc::new(
                crate::delegate::DenyAllMcpInheritance,
            )),
            session_mcp_provider: std::sync::RwLock::new(None),
            tool_policy_filter: std::sync::RwLock::new(None),
            weak: std::sync::OnceLock::new(),
            local_tcp_url: std::sync::RwLock::new(None),
        });
        let _ = registry.weak.set(Arc::downgrade(&registry));
        registry.load_runtime_provider()?;

        let mut agents = HashMap::new();
        for loaded in registry.load_all()? {
            let entry =
                build_entry(&registry, loaded.spec, loaded.instance, loaded.revision).await?;
            agents.insert(entry.spec.id.clone(), Arc::new(entry));
        }
        for mut spec in options.seed {
            spec.id = spec.id.trim().to_string();
            validate_agent_id(&spec.id).map_err(CardError::Invalid)?;
            if spec.id != DEFAULT_CARD_ID && spec.default {
                return Err(CardError::Invalid(format!(
                    "只有默认卡 {DEFAULT_CARD_ID} 能标 default = true: {}",
                    spec.id
                )));
            }
            if agents.contains_key(&spec.id) {
                continue;
            }
            let instance = registry.new_instance()?;
            let entry = build_entry(&registry, spec, instance, 1).await?;
            registry.persist(&entry.spec, &entry.instance, entry.revision)?;
            agents.insert(entry.spec.id.clone(), Arc::new(entry));
        }
        // 先清理孤立记录，再把留存记录的归属与谱系恢复到共享表。
        let live: HashMap<String, String> = agents
            .iter()
            .map(|(id, entry)| (id.clone(), entry.instance.clone()))
            .collect();
        registry
            .tasks
            .purge_orphans(&live)
            .map_err(|error| CardError::Store(error.to_string()))?;
        registry
            .tasks
            .fail_interrupted(&live, registry.shared.terminal_task_limit)
            .map_err(|error| CardError::Store(error.to_string()))?;
        registry
            .tasks
            .restore_shared(&live, &registry.shared)
            .map_err(|error| CardError::Store(error.to_string()))?;
        *registry.agents.write().await = agents;
        Ok(registry)
    }

    /// 卡片对外地址基址（`http.public_url`）。
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// 默认卡 id（标了 `default` 的那张；没有就取 id 最小的）。
    pub async fn default_card_id(&self) -> Option<String> {
        let agents = self.agents.read().await;
        agents
            .values()
            .filter(|entry| entry.spec.default)
            .min_by(|a, b| a.spec.id.cmp(&b.spec.id))
            .or_else(|| agents.values().min_by(|a, b| a.spec.id.cmp(&b.spec.id)))
            .map(|entry| entry.spec.id.clone())
    }

    /// 本机 UDS 路径（本地 `delegate`、自调用工具用）。
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// 注册宿主的父上下文完整 MCP 列表提供器（供 `delegate` 本地子代理继承全套宿主工具）。
    pub fn set_session_mcp_provider(&self, provider: SessionMcpProvider) {
        *self
            .session_mcp_provider
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(provider);
    }

    /// 取指定父上下文应下发的宿主 MCP 配置（未注册时返回空）。
    pub fn session_mcp_for(&self, context_id: &str) -> Vec<core::McpConfig> {
        self.session_mcp_provider
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|provider| provider(context_id))
            .unwrap_or_default()
    }

    /// 写入本机内部回环 HTTP 基址（非 Unix 用）。
    ///
    /// Windows 没有 Unix 域套接字，宿主自己绑 `127.0.0.1:0` 的 `TcpListener` 用
    /// [`crate::server::uds_router`] 跑本机入口，再把基址（如
    /// `http://127.0.0.1:47201`）写进来；`allow_self` 自调用工具与本地 `delegate`
    /// 按它发普通 HTTP。Unix 下本机入口是 UDS，这个值不使用（写了也无害）。
    pub fn set_local_tcp_url(&self, url: String) {
        *self
            .local_tcp_url
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(url);
    }

    /// 本机内部回环 HTTP 基址（trim 后非空才返回 `Some`）。
    pub fn local_tcp_url(&self) -> Option<String> {
        self.local_tcp_url
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string)
    }

    /// 本机内部入口的卡片接口基址。
    ///
    /// - Unix：本机入口是 UDS，客户端忽略 host，固定 `http://localhost`；
    /// - 非 Unix：宿主在回环 TCP 上跑 `uds_router`，用 [`Registry::local_tcp_url`]；
    ///   宿主还没写入时退回卡片对外基址 [`Registry::base_url`]。
    pub(crate) fn local_base(&self) -> String {
        #[cfg(unix)]
        {
            let _ = self;
            "http://localhost".to_string()
        }
        #[cfg(not(unix))]
        {
            self.local_tcp_url().unwrap_or_else(|| self.base.clone())
        }
    }

    /// 按 task id 查持久化任务记录：返回 `(agent_id, card_instance, task)`。
    ///
    /// 供 `delegate` 续接参数归属校验用；任务不存在或不在当前卡片实例下时
    /// 返回 `None`。
    pub async fn task_record(
        &self,
        task_id: &str,
    ) -> Result<Option<(String, String, a2a::Task)>, CardError> {
        self.tasks
            .lookup(task_id)
            .map_err(|error| CardError::Store(error.to_string()))
    }

    /// 全部卡片，按 id 排序。
    pub async fn list(&self) -> Vec<InferAgent> {
        let agents = self.agents.read().await;
        let mut specs: Vec<InferAgent> = agents.values().map(|entry| entry.spec.clone()).collect();
        specs.sort_by(|a, b| a.id.cmp(&b.id));
        specs
    }

    /// 模型构造工厂（宿主复用同一套 provider/密钥配置生成轻量文本，如即时会话标题）。
    pub fn model_factory(&self) -> ModelFactory {
        std::sync::Arc::clone(&self.model)
    }

    /// 查一张卡片。
    pub async fn get(&self, id: &str) -> Option<InferAgent> {
        self.agents
            .read()
            .await
            .get(id.trim())
            .map(|entry| entry.spec.clone())
    }

    /// 取一张卡片的运行期部件。
    pub async fn entry(&self, id: &str) -> Option<Arc<AgentEntry>> {
        self.agents.read().await.get(id.trim()).cloned()
    }

    /// 根卡片：标了 `default` 的那张，没有就取 id 最小的那张。
    pub async fn default_card(&self) -> Option<AgentCard> {
        let agents = self.agents.read().await;
        agents
            .values()
            .filter(|entry| entry.spec.default)
            .min_by(|a, b| a.spec.id.cmp(&b.spec.id))
            .or_else(|| agents.values().min_by(|a, b| a.spec.id.cmp(&b.spec.id)))
            .map(|entry| entry.card.clone())
    }

    /// 新建一张卡片。
    ///
    /// `build_entry` 会连卡片 `mcp`、列工具（网络 I/O），必须在全局写锁之外做；
    /// 锁内只做最终的冲突判定、落库与内存插入，期间所有 A2A 请求照常走读锁。
    pub async fn create(&self, spec: InferAgent) -> Result<InferAgent, CardError> {
        let spec = check_spec(spec)?;
        check_mcp_names(&spec.mcp)?;
        if spec.id != DEFAULT_CARD_ID && spec.default {
            return Err(CardError::Conflict(format!(
                "只有默认卡 {DEFAULT_CARD_ID} 能标 default = true"
            )));
        }
        // 锁外先看一眼：明显冲突时不必为一次会被拒的建卡去连 MCP。
        {
            let agents = self.agents.read().await;
            if agents.contains_key(&spec.id) {
                return Err(CardError::Conflict(format!("卡片 id 已存在: {}", spec.id)));
            }
            check_default_conflict(&agents, &spec)?;
        }
        let instance = self.new_instance()?;
        let entry = build_entry(self, spec, instance, 1).await?;
        let mut agents = self.agents.write().await;
        // 建卡期间卡片集可能已经变了：以锁内的最新状态再判一次。
        if agents.contains_key(&entry.spec.id) {
            return Err(CardError::Conflict(format!(
                "卡片 id 已存在: {}",
                entry.spec.id
            )));
        }
        check_default_conflict(&agents, &entry.spec)?;
        self.persist(&entry.spec, &entry.instance, entry.revision)?;
        let spec = entry.spec.clone();
        agents.insert(spec.id.clone(), Arc::new(entry));
        Ok(spec)
    }

    /// 覆盖一张已有卡片：`mcp` 不变时保留原 `instance`。
    pub async fn update(&self, id: &str, spec: InferAgent) -> Result<InferAgent, CardError> {
        let mut spec = spec;
        spec.id = id.trim().to_string();
        let spec = check_spec(spec)?;
        self.write_spec(spec, None).await
    }

    /// 部分更新：先合并旧 spec 再校验与应用；`expected_revision` 不符报冲突。
    pub async fn patch(
        &self,
        id: &str,
        patch: serde_json::Value,
        expected_revision: Option<u64>,
    ) -> Result<InferAgent, CardError> {
        let id = id.trim().to_string();
        let old = self
            .get(&id)
            .await
            .ok_or_else(|| CardError::NotFound(id.clone()))?;
        let current_revision = self.revision(&id).await.unwrap_or(1);
        if let Some(expected) = expected_revision
            && expected != current_revision
        {
            return Err(CardError::Conflict(format!(
                "revision 不匹配: 期望 {expected}，当前 {current_revision}"
            )));
        }
        let Some(overrides) = patch.as_object() else {
            return Err(CardError::Invalid("patch 必须是 JSON 对象".to_string()));
        };
        let mut merged = serde_json::to_value(&old).map_err(|e| CardError::Store(e.to_string()))?;
        if let Some(target) = merged.as_object_mut() {
            for (key, value) in overrides {
                target.insert(key.clone(), value.clone());
            }
        }
        let spec: InferAgent = serde_json::from_value(merged)
            .map_err(|e| CardError::Invalid(format!("patch 合并后不合法: {e}")))?;
        let given = spec.id.trim().to_string();
        if !given.is_empty() && given != id {
            return Err(CardError::Invalid(format!(
                "卡片载荷里的 id（{given}）与路径 id（{id}）不一致"
            )));
        }
        let mut spec = spec;
        spec.id = id.clone();
        self.write_spec(spec, Some(current_revision)).await
    }

    /// `PUT` / `PATCH` 共用写入路径：校验主卡规则、决定是否换 `instance`。
    async fn write_spec(
        &self,
        spec: InferAgent,
        expected_revision: Option<u64>,
    ) -> Result<InferAgent, CardError> {
        let id = spec.id.clone();
        let previous = self
            .entry(&id)
            .await
            .ok_or_else(|| CardError::NotFound(id.clone()))?;
        if let Some(expected) = expected_revision
            && expected != previous.revision
        {
            return Err(CardError::Conflict(format!(
                "revision 不匹配: 期望 {expected}，当前 {}",
                previous.revision
            )));
        }
        let mut spec = spec;
        spec.icon = clean_icon(&spec.icon);
        if id == DEFAULT_CARD_ID {
            if !spec.default {
                return Err(CardError::Conflict(
                    "default_card_protected: 不允许把 iris 的 default 改成 false".to_string(),
                ));
            }
            spec.default = true;
        } else if spec.default {
            return Err(CardError::Conflict(format!(
                "只有默认卡 {DEFAULT_CARD_ID} 能标 default = true"
            )));
        }
        check_mcp_names(&spec.mcp)?;
        {
            let agents = self.agents.read().await;
            check_default_conflict(&agents, &spec)?;
        }
        // `McpConfig` 没实现 `PartialEq`：按序列化后的 JSON 比较列表是否变化。
        let mcp_changed =
            serde_json::to_value(&previous.spec.mcp).ok() != serde_json::to_value(&spec.mcp).ok();
        let instance = if mcp_changed {
            self.new_instance()?
        } else {
            previous.instance.clone()
        };
        let revision = previous.revision + 1;
        let entry = build_entry(self, spec, instance, revision).await?;
        let mut agents = self.agents.write().await;
        let Some(current) = agents.get(&id) else {
            return Err(CardError::NotFound(id));
        };
        if expected_revision.is_some_and(|expected| expected != current.revision) {
            return Err(CardError::Conflict(format!(
                "revision 不匹配: 当前 {}",
                current.revision
            )));
        }
        check_default_conflict(&agents, &entry.spec)?;
        self.persist(&entry.spec, &entry.instance, entry.revision)?;
        let spec = entry.spec.clone();
        agents.insert(id, Arc::new(entry));
        Ok(spec)
    }

    /// 删除一张卡片。先落库再移除内存条目，避免库删失败时两边不一致。
    ///
    /// 默认卡永不可删；删普通卡前先取消该卡正在运行的本地任务。
    pub async fn delete(&self, id: &str) -> Result<(), CardError> {
        let id = id.trim();
        if id == DEFAULT_CARD_ID {
            return Err(CardError::Conflict(
                "default_card_protected: 默认卡 iris 不可删除".to_string(),
            ));
        }
        let mut agents = self.agents.write().await;
        if !agents.contains_key(id) {
            return Err(CardError::NotFound(id.to_string()));
        }
        self.shared.cancel_card(id);
        self.remove(id)?;
        agents.remove(id);
        Ok(())
    }

    /// 卡片当前修订号；卡片不存在时返回 `None`。
    pub async fn revision(&self, id: &str) -> Option<u64> {
        self.agents
            .read()
            .await
            .get(id.trim())
            .map(|entry| entry.revision)
    }

    /// 取消该卡片正在运行的本地任务（供宿主与 `delete` 调用）。
    pub fn cancel_card(&self, id: &str) {
        self.shared.cancel_card(id.trim());
    }

    /// 取消该主体名下所有在跑任务。
    pub fn cancel_principal(&self, principal: &str) {
        self.shared.cancel_principal(principal);
    }

    /// 设置某个主体的并发任务数上限。
    pub fn set_principal_task_limit(&self, principal: &str, limit: usize) {
        self.shared.set_principal_task_limit(principal, limit);
    }

    /// 各智能体共享的运行状态（宿主改折叠配置、取消上下文、查上下文运行态用）。
    pub fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.shared)
    }

    /// 注入远端智能体目录（默认空）。
    pub fn set_remote_agent_directory(&self, directory: Arc<dyn RemoteAgentDirectory>) {
        *self
            .remote_directory
            .write()
            .unwrap_or_else(|error| error.into_inner()) = directory;
    }

    /// 注入 `iris.mcp` 继承过滤钩子。
    pub fn set_mcp_inheritance(&self, filter: Arc<dyn McpInheritance>) {
        *self
            .mcp_inheritance
            .write()
            .unwrap_or_else(|error| error.into_inner()) = filter;
    }

    /// 设置原生工具策略过滤钩子（返回 `false` 时该任务不注入）。
    pub fn set_tool_policy_filter(&self, filter: ToolPolicyFilter) {
        *self
            .tool_policy_filter
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(filter);
    }

    pub(crate) fn remote_directory(&self) -> Arc<dyn RemoteAgentDirectory> {
        Arc::clone(
            &self
                .remote_directory
                .read()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    pub(crate) fn mcp_inheritance(&self) -> Arc<dyn McpInheritance> {
        Arc::clone(
            &self
                .mcp_inheritance
                .read()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    pub(crate) fn tool_policy_allows(&self, tool: &str) -> bool {
        match self
            .tool_policy_filter
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            Some(filter) => filter(tool),
            None => true,
        }
    }

    pub(crate) fn weak_reference(&self) -> Option<Weak<Registry>> {
        self.weak.get().cloned()
    }

    /// 启动时把 `settings` 表里的运行时 provider 读回内存（没有就用环境变量配置）。
    fn load_runtime_provider(&self) -> Result<(), CardError> {
        let conn = self.lock_store()?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (id TEXT PRIMARY KEY, value TEXT NOT NULL)",
        )
        .map_err(store_error)?;
        let row: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE id = 'provider'",
                [],
                |row| row.get(0),
            )
            .ok();
        if let Some(text) = row {
            let provider: RuntimeProvider = serde_json::from_str(&text).map_err(|error| {
                CardError::Store(format!("settings 里的 provider 解析失败: {error}"))
            })?;
            *self
                .runtime_provider
                .write()
                .unwrap_or_else(|error| error.into_inner()) = Some(provider);
        }
        Ok(())
    }

    /// 当前运行时 provider（`GET /provider`）。
    pub fn runtime_provider(&self) -> Option<RuntimeProvider> {
        self.runtime_provider
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 运行时密钥文件是否有内容（`GET /provider` 的 `has_key`）。
    pub fn has_provider_key(&self) -> bool {
        std::fs::read_to_string(&self.provider_key_file)
            .map(|text| !text.trim().is_empty())
            .unwrap_or(false)
    }

    /// 写运行时 provider：内存 → `settings` 表 → 密钥文件（0600）。
    ///
    /// 先写密钥文件再更新内存，密钥文件写失败时内存保持原样。
    pub async fn set_runtime_provider(
        &self,
        provider: RuntimeProvider,
        api_key: Option<&str>,
    ) -> Result<RuntimeProvider, CardError> {
        let model = provider.model.trim().to_string();
        if model.is_empty() {
            return Err(CardError::Invalid("模型名不能为空".to_string()));
        }
        let base_url = provider.base_url.trim().to_string();
        if !base_url.is_empty()
            && !(base_url.starts_with("http://") || base_url.starts_with("https://"))
        {
            return Err(CardError::Invalid(
                "接口地址必须以 http:// 或 https:// 开头".to_string(),
            ));
        }
        if let Some(key) = api_key {
            let key = key.trim();
            if !key.is_empty() {
                write_private_file(&self.provider_key_file, key)
                    .map_err(|error| CardError::Store(format!("写密钥文件失败: {error}")))?;
            }
        }
        let provider = RuntimeProvider { model, base_url };
        let text = serde_json::to_string(&provider)
            .map_err(|error| CardError::Store(error.to_string()))?;
        {
            let conn = self.lock_store()?;
            conn.execute(
                "INSERT INTO settings (id, value) VALUES ('provider', ?1) \
                 ON CONFLICT(id) DO UPDATE SET value = excluded.value",
                params![text],
            )
            .map_err(store_error)?;
        }
        *self
            .runtime_provider
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(provider.clone());
        Ok(provider)
    }

    fn load_all(&self) -> Result<Vec<LoadedCard>, CardError> {
        let conn = self.lock_store()?;
        let rows: Vec<(String, String, String, i64)> = {
            let mut statement = conn
                .prepare("SELECT id, spec, instance, revision FROM cards ORDER BY id")
                .map_err(store_error)?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })
                .map_err(store_error)?;
            let mut collected = Vec::new();
            for row in rows {
                collected.push(row.map_err(store_error)?);
            }
            collected
        };
        let mut loaded = Vec::new();
        for (id, text, mut instance, revision) in rows {
            let spec: InferAgent = serde_json::from_str(&text)
                .map_err(|error| CardError::Store(format!("卡片库里的定义解析失败: {error}")))?;
            if instance.trim().is_empty() {
                // 旧库里的行没有实例 id：补一个并写回，后续重启保持同一视图。
                instance = generate_instance(&conn).map_err(store_error)?;
                conn.execute(
                    "UPDATE cards SET instance = ?1 WHERE id = ?2",
                    params![instance, id],
                )
                .map_err(store_error)?;
            }
            loaded.push(LoadedCard {
                spec,
                instance,
                revision: revision.max(1) as u64,
            });
        }
        Ok(loaded)
    }

    fn new_instance(&self) -> Result<String, CardError> {
        let conn = self.lock_store()?;
        generate_instance(&conn).map_err(store_error)
    }

    fn persist(&self, spec: &InferAgent, instance: &str, revision: u64) -> Result<(), CardError> {
        let text =
            serde_json::to_string(spec).map_err(|error| CardError::Store(error.to_string()))?;
        let conn = self.lock_store()?;
        conn.execute(
            "INSERT INTO cards (id, spec, instance, revision) VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(id) DO UPDATE SET spec = excluded.spec, instance = excluded.instance, \
             revision = excluded.revision",
            params![spec.id, text, instance, revision as i64],
        )
        .map_err(store_error)?;
        Ok(())
    }

    fn remove(&self, id: &str) -> Result<(), CardError> {
        let conn = self.lock_store()?;
        conn.execute("DELETE FROM cards WHERE id = ?1", params![id])
            .map_err(store_error)?;
        Ok(())
    }

    fn lock_store(&self) -> Result<std::sync::MutexGuard<'_, Connection>, CardError> {
        self.store
            .lock()
            .map_err(|_| CardError::Store("卡片库锁中毒".to_string()))
    }
}

fn store_error(error: rusqlite::Error) -> CardError {
    CardError::Store(error.to_string())
}

/// 从卡片库装载出来的一行：卡片定义、实例 id 与修订号。
struct LoadedCard {
    spec: InferAgent,
    instance: String,
    revision: u64,
}

/// 卡片库表结构；旧库缺 `instance`/`revision` 列时补上。
fn ensure_cards_schema(conn: &Connection) -> Result<(), CardError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS cards (id TEXT PRIMARY KEY, spec TEXT NOT NULL)",
    )
    .map_err(store_error)?;
    for (column, ddl) in [
        (
            "instance",
            "ALTER TABLE cards ADD COLUMN instance TEXT NOT NULL DEFAULT ''",
        ),
        (
            "revision",
            "ALTER TABLE cards ADD COLUMN revision INTEGER NOT NULL DEFAULT 1",
        ),
    ] {
        if !has_column(conn, "cards", column)? {
            conn.execute_batch(ddl).map_err(store_error)?;
        }
    }
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, CardError> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(store_error)?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(store_error)?;
    for name in columns {
        if name.map_err(store_error)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 启动时的默认卡修复迁移（单事务、幂等）。
///
/// 保证：`iris` 卡片存在且 `default=true`；所有非 `iris` 卡 `default=false`。
/// 已有 `iris` 保留用户改过的其它字段，只强制修正 `id` 与 `default`。
fn migrate_default_card(conn: &Connection) -> Result<(), CardError> {
    let tx = conn.unchecked_transaction().map_err(store_error)?;
    let rows: Vec<(String, String, Option<String>)> = {
        let mut statement = tx
            .prepare("SELECT id, spec, instance FROM cards ORDER BY id")
            .map_err(store_error)?;
        let mapped = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(store_error)?;
        let mut out = Vec::new();
        for row in mapped {
            out.push(row.map_err(store_error)?);
        }
        out
    };
    let mut saw_default = false;
    for (row_id, text, instance) in rows {
        let mut spec: InferAgent = match serde_json::from_str(&text) {
            Ok(spec) => spec,
            Err(_) => continue,
        };
        let mut changed = false;
        if row_id == DEFAULT_CARD_ID {
            saw_default = true;
            if spec.id != DEFAULT_CARD_ID {
                spec.id = DEFAULT_CARD_ID.to_string();
                changed = true;
            }
            if !spec.default {
                spec.default = true;
                changed = true;
            }
        } else if spec.default {
            spec.default = false;
            changed = true;
        }
        let mut instance = instance.unwrap_or_default();
        if instance.trim().is_empty() {
            instance = generate_instance(&tx).map_err(store_error)?;
            changed = true;
        }
        if changed {
            let text = serde_json::to_string(&spec)
                .map_err(|error| CardError::Store(error.to_string()))?;
            tx.execute(
                "UPDATE cards SET spec = ?1, instance = ?2 WHERE id = ?3",
                params![text, instance, row_id],
            )
            .map_err(store_error)?;
        }
    }
    if !saw_default {
        let spec = InferAgent {
            id: DEFAULT_CARD_ID.to_string(),
            name: "Iris".to_string(),
            description: "Iris 默认智能体".to_string(),
            default: true,
            shared: true,
            allow_delegate: true,
            ..InferAgent::default()
        };
        let text =
            serde_json::to_string(&spec).map_err(|error| CardError::Store(error.to_string()))?;
        let instance = generate_instance(&tx).map_err(store_error)?;
        tx.execute(
            "INSERT INTO cards (id, spec, instance, revision) VALUES (?1, ?2, ?3, 1)",
            params![DEFAULT_CARD_ID, text, instance],
        )
        .map_err(store_error)?;
    }
    tx.commit().map_err(store_error)?;
    Ok(())
}

/// 卡片 `mcp` 列表内的 `name` 必须互不重复。
fn check_mcp_names(mcp: &[core::McpConfig]) -> Result<(), CardError> {
    let mut seen = std::collections::HashSet::new();
    for server in mcp {
        if !seen.insert(server.name.trim().to_string()) {
            return Err(CardError::Invalid(format!(
                "卡片 mcp 的 name 重复: {}",
                server.name
            )));
        }
    }
    Ok(())
}

/// 卡片脱敏副本：`mcp[].authorization` 与 `headers` 值替换为 `***`，`url` 里的
/// userinfo 密码与敏感 query 参数打码。
pub fn redact_card_spec(spec: &InferAgent) -> InferAgent {
    let mut redacted = spec.clone();
    for server in &mut redacted.mcp {
        if server.authorization.is_some() {
            server.authorization = Some("***".to_string());
        }
        for value in server.headers.values_mut() {
            *value = "***".to_string();
        }
        if let Some(url) = server.url.as_mut() {
            *url = redact_url(url);
        }
    }
    redacted
}

fn redact_url(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return raw.to_string();
    };
    if url.password().is_some() {
        let _ = url.set_password(Some("***"));
    }
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| {
            let key = k.to_string();
            let lower = key.to_ascii_lowercase();
            let sensitive = ["token", "key", "secret", "auth"]
                .iter()
                .any(|needle| lower.contains(needle));
            let value = if sensitive {
                "***".to_string()
            } else {
                v.into_owned()
            };
            (key, value)
        })
        .collect();
    if !pairs.is_empty() {
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    url.to_string()
}

/// 生成一个卡片实例 id（SQLite 的随机 128 位十六进制）。
fn generate_instance(conn: &Connection) -> Result<String, rusqlite::Error> {
    conn.query_row("SELECT lower(hex(randomblob(16)))", [], |row| row.get(0))
}

/// 写一个私有文件：Unix 下父目录 0700、文件 0600；非 Unix（Windows）靠用户目录
/// ACL 隔离，不设 POSIX 权限位。先写临时文件再改名，避免半截内容。
fn write_private_file(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    rename_over(&tmp, path)
}

/// 改名覆盖目标文件。
///
/// Unix 的 `rename` 原子覆盖已存在的目标；Windows 的 `std::fs::rename` 对已存在
/// 的目标会失败（不覆盖），所以非 Unix 下失败且目标存在时先删旧文件再改名重试。
fn rename_over(from: &Path, to: &Path) -> std::io::Result<()> {
    let renamed = std::fs::rename(from, to);
    #[cfg(not(unix))]
    let renamed = match renamed {
        Err(_) if to.exists() => {
            std::fs::remove_file(to)?;
            std::fs::rename(from, to)
        }
        other => other,
    };
    renamed
}

fn check_spec(mut spec: InferAgent) -> Result<InferAgent, CardError> {
    let id = spec.id.trim().to_string();
    validate_agent_id(&id).map_err(CardError::Invalid)?;
    spec.id = id;
    spec.icon = clean_icon(&spec.icon);
    Ok(spec)
}

/// 头像只保留 trim 后的前 16 个字符，避免超长文本撑坏侧边栏与选择网格。
fn clean_icon(raw: &str) -> String {
    raw.trim().chars().take(16).collect()
}

/// 最多一张卡片可以标 `default`。
fn check_default_conflict(
    agents: &HashMap<String, Arc<AgentEntry>>,
    spec: &InferAgent,
) -> Result<(), CardError> {
    if !spec.default {
        return Ok(());
    }
    if let Some(other) = agents
        .values()
        .find(|entry| entry.spec.default && entry.spec.id != spec.id)
    {
        return Err(CardError::Conflict(format!(
            "已有默认卡片: {}",
            other.spec.id
        )));
    }
    Ok(())
}

/// 校验智能体 id：小写字母、数字与连字符，不能为空。
pub(crate) fn validate_agent_id(id: &str) -> Result<(), String> {
    let valid = !id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        && !id.starts_with('-')
        && !id.ends_with('-');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "智能体 id 不合法: {id}（只能是小写字母、数字与连字符）"
        ))
    }
}

/// 按卡片定义构造运行期部件：模型、工具、系统提示词、执行器与单智能体路由。
///
/// 工具顺序：全局 `default_mcp` 工具在前，卡片自带的 `mcp` 工具按配置顺序跟在
/// 后面（各 MCP 的 `prefix_tools` 照常生效）。单个卡片 `mcp` 连接或列工具失败
/// 只打印警告并跳过该 MCP，不影响整张卡与其余工具。
async fn build_entry(
    registry: &Registry,
    spec: InferAgent,
    instance: String,
    revision: u64,
) -> Result<AgentEntry, CardError> {
    let id = spec.id.clone();
    let card = build_card(&spec, &registry.base, &id);
    let local_base = registry.local_base();
    let uds_card = build_card(&spec, &local_base, &id);
    // 模型在每次任务开始时按当前 provider 配置解析；建卡时构不出来（如
    // provider 未配置）不阻止 `iris` 落入卡片库。
    let model = match (registry.model)(&spec.model) {
        Ok(model) => Some(model),
        Err(error) if id == DEFAULT_CARD_ID || spec.model.trim().is_empty() => {
            if id == DEFAULT_CARD_ID {
                eprintln!(
                    "infer：默认卡 {DEFAULT_CARD_ID} 暂未解析出模型（{error}），将在任务开始时重试"
                );
            }
            None
        }
        Err(error) => return Err(CardError::Invalid(error)),
    };
    let mut tools = registry.tools.clone();
    for mcp in &spec.mcp {
        let prefix = mcp.prefix_tools;
        let mcp_name = mcp.name.trim();
        let mcp_name = if mcp_name.is_empty() {
            mcp.url.as_deref().unwrap_or("mcp")
        } else {
            mcp_name
        };
        let server = match core::McpServer::connect(mcp.clone()).await {
            Ok(server) => server,
            Err(error) => {
                eprintln!(
                    "infer：卡片 {id} 的 MCP {mcp_name}（{}）连接失败，跳过该 MCP：{error}",
                    mcp.url.as_deref().unwrap_or("未配置 URL")
                );
                continue;
            }
        };
        let list_limit = mcp.timeout().unwrap_or(core::tool::mcp::DEFAULT_TIMEOUT);
        match tokio::time::timeout(list_limit, server.tools(prefix)).await {
            Ok(Ok(extra)) => tools.extend(extra),
            Ok(Err(error)) => {
                eprintln!("infer：卡片 {id} 的 MCP {mcp_name} 列工具失败，跳过该 MCP：{error}");
            }
            Err(_) => {
                eprintln!(
                    "infer：卡片 {id} 的 MCP {mcp_name} 列工具超过 {list_limit:?} 未返回，跳过该 MCP"
                );
            }
        }
    }

    let mut self_tool = None;
    if spec.allow_self {
        let mut builder = core::A2aCardBuilder::new(uds_card.clone())
            .allow_self(true)
            .self_url(format!("{local_base}/agents/{id}"));
        // Unix：本机入口是 UDS，客户端走套接字；非 Unix：卡片接口已经是宿主回环
        // TCP 的地址，默认 reqwest 客户端直接发普通 HTTP（`A2aCardBuilder` 在
        // 非 Unix 上本来也没有 `unix_socket`）。
        #[cfg(unix)]
        {
            builder = builder.unix_socket(registry.socket.clone());
        }
        if let Some(space) = registry.shared.save_space() {
            builder = builder.save_space(space);
        }
        let tool = builder
            .build()
            .await
            .map_err(|error| CardError::Build(format!("自调用工具构造失败: {error}")))?;
        self_tool = Some(tool);
    }

    let system_prompt = if spec.system_prompt.trim().is_empty() {
        let mut listed = tools.clone();
        if let Some(tool) = &self_tool {
            listed.push(tool.clone());
        }
        default_prompt(&spec, &id, &listed)
    } else {
        spec.system_prompt.clone()
    };

    let model_resolver = Some(Arc::clone(&registry.model));
    let runtime = Arc::new(AgentRuntime {
        id: id.clone(),
        card: card.clone(),
        model,
        tools,
        self_tool,
        system_prompt,
        temperature: spec.temperature,
        spec: spec.clone(),
        registry: registry.weak_reference(),
        model_resolver,
    });
    let executor = InferExecutor::new(runtime, Arc::clone(&registry.shared));
    let shared = Arc::clone(&registry.shared);
    // 终态上限只在这里取一次，同时交给内层存储与包装器，两处不会漂移。
    let terminal_task_limit = shared.terminal_task_limit;
    let task_store = SqliteTaskStore::new(
        Arc::clone(&registry.tasks),
        Arc::clone(&shared),
        id.clone(),
        instance.clone(),
        terminal_task_limit,
    )
    .map_err(|error| CardError::Store(error.to_string()))?;
    // 恢复该卡片视图里已有的终态队列，让包装器的回收与库里的记录同步。
    let terminal_ids = task_store
        .terminal_task_ids()
        .map_err(|error| CardError::Store(error.to_string()))?;
    let task_store = SanitizingTaskStore::new(task_store, Arc::clone(&shared), terminal_task_limit)
        .with_terminal_ids(terminal_ids);
    // 单个任务的访问按主体拦（见 `authorize_task`）；`ListTasks` 的响应过滤在
    // 外层包装里做（见 `PrincipalScopedHandler`）。
    let authorizer = {
        let shared = Arc::clone(&shared);
        move |params: &ServiceParams, task_id: Option<&str>| {
            authorize_task(&shared, params, task_id)
        }
    };
    let handler = DefaultRequestHandler::new(executor, task_store)
        .with_capabilities(card.capabilities.clone())
        .with_authorizer(authorizer);
    let handler = Arc::new(PrincipalScopedHandler::new(handler, shared));
    let router = Router::new()
        .nest("/jsonrpc", jsonrpc_router(Arc::clone(&handler)))
        .nest("/rest", rest_router(handler))
        .merge(agent_card_router(Arc::new(StaticAgentCard::new(
            card.clone(),
        ))));
    Ok(AgentEntry {
        spec,
        card,
        uds_card,
        instance,
        revision,
        router,
    })
}

/// 构造 AgentCard。
///
/// 卡片里不声明鉴权方案：本机 UDS 免鉴权；对外 HTTP 入口的 Bearer token 由
/// 部署方直接加到请求头里，同一个卡片两处都可用。
pub fn build_card(spec: &InferAgent, base: &str, id: &str) -> AgentCard {
    let name = if spec.name.trim().is_empty() {
        id.to_string()
    } else {
        spec.name.clone()
    };
    let version = if spec.version.trim().is_empty() {
        "1.0".to_string()
    } else {
        spec.version.clone()
    };
    let jsonrpc = format!("{base}/agents/{id}/jsonrpc");
    let rest = format!("{base}/agents/{id}/rest");
    AgentCard {
        name: name.clone(),
        description: spec.description.clone(),
        version,
        supported_interfaces: vec![
            AgentInterface::new(jsonrpc, TRANSPORT_PROTOCOL_JSONRPC),
            AgentInterface::new(rest, TRANSPORT_PROTOCOL_HTTP_JSON),
        ],
        capabilities: AgentCapabilities {
            streaming: Some(true),
            ..Default::default()
        },
        default_input_modes: vec!["text/plain".to_string()],
        default_output_modes: vec!["text/plain".to_string()],
        skills: vec![AgentSkill {
            id: "chat".to_string(),
            name,
            description: spec.description.clone(),
            tags: vec!["chat".to_string()],
            examples: None,
            input_modes: None,
            output_modes: None,
            security_requirements: None,
        }],
        provider: None,
        documentation_url: None,
        icon_url: None,
        security_schemes: None,
        security_requirements: None,
        signatures: None,
    }
}

/// 没写系统提示词时按实际工具生成。
fn default_prompt(spec: &InferAgent, id: &str, tools: &[DynamicTool]) -> String {
    let name = if spec.name.trim().is_empty() {
        id
    } else {
        spec.name.as_str()
    };
    let mut text = format!("你是 {name}。{}\n", spec.description.trim());
    if tools.is_empty() {
        text.push_str("\n工具由调用者按请求提供。本次请求没有可用工具时只依据已有信息回答。\n");
        return text;
    }
    text.push_str("\n可用工具：\n");
    for tool in tools {
        let definition = tool.definition();
        let summary = definition
            .description
            .lines()
            .next()
            .unwrap_or_default()
            .trim();
        text.push_str(&format!("- {}: {}\n", definition.name, summary));
    }
    text.push_str("\n规则：\n- 回答保持简短。\n- 需要查看信息时先调用工具，不要猜。\n");
    text
}

#[cfg(test)]
mod tests {
    use super::validate_agent_id;

    #[test]
    fn 卡片头像_icon_兼容旧数据并截断超长文本() {
        let legacy: crate::config::InferAgent =
            serde_json::from_value(serde_json::json!({"id": "a", "name": "A"}))
                .expect("旧卡片 JSON");
        assert_eq!(legacy.icon, "");
        assert_eq!(super::clean_icon("  🦊  "), "🦊");
        assert_eq!(super::clean_icon("abcdef").chars().count(), 6);
        assert_eq!(super::clean_icon(&"🦊".repeat(30)).chars().count(), 16);
    }

    #[test]
    fn 智能体_id_只收小写字母数字与连字符() {
        assert!(validate_agent_id("iris").is_ok());
        assert!(validate_agent_id("a-1").is_ok());
        for bad in ["", "Iris", "a_b", "-a", "a-", "a b", "中"] {
            assert!(validate_agent_id(bad).is_err(), "应拒绝: {bad}");
        }
    }

    /// 卡片 `mcp` 可能带凭据，卡片库不能只靠单元 `UMask` 兑底：
    /// 新建目录 0700、新建库文件 0600，与 `core::SessionStore::open` 一致。
    #[cfg(unix)]
    #[tokio::test]
    async fn 卡片库目录与文件权限收紧() {
        use super::{Registry, RegistryOptions};
        use crate::executor::Shared;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let root = std::path::PathBuf::from("/tmp")
            .join(format!("iris-infer-cards-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = core::SessionStore::open(root.join("infer.db"))
            .await
            .expect("打开会话库");
        let shared = Arc::new(Shared::new(store, Some(256)));
        let db = root.join("cards").join("cards.db");
        let _registry = Registry::open(RegistryOptions {
            store_path: db.clone(),
            seed: Vec::new(),
            base: "http://localhost".to_string(),
            socket: root.join("infer.sock"),
            tools: Vec::new(),
            model: Arc::new(|_| Err("测试不会建卡片".to_string())),
            shared,
            provider_key_file: root.join("provider.key"),
            runtime_provider: Arc::new(std::sync::RwLock::new(None)),
        })
        .await
        .expect("打开卡片注册表");

        let dir_mode = std::fs::metadata(db.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "新建卡片库目录应 0700，实际 {dir_mode:o}");
        let file_mode = std::fs::metadata(&db).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            file_mode, 0o600,
            "新建卡片库文件应 0600，实际 {file_mode:o}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 建卡时连卡片 `mcp`（网络 I/O）不能持着全局写锁：否则期间所有 A2A 请求
    /// 都卡在 `Registry::entry` 的读锁上。
    #[tokio::test]
    async fn 建卡时连_mcp_不占全局写锁() {
        use super::{Registry, RegistryOptions};
        use crate::config::InferAgent;
        use crate::executor::Shared;
        use rig_core::DynModel;
        use rig_core::operation::Completion;
        use rig_core::test_utils::MockCompletionModel;
        use std::sync::Arc;
        use std::time::Duration;

        // 只接受连接、从不回应的 MCP 桩：握手会挂到配置的 timeout_secs。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定 MCP 桩");
        let addr = listener.local_addr().expect("MCP 桩地址");
        let stub = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let root = std::path::PathBuf::from("/tmp")
            .join(format!("iris-infer-cards-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = core::SessionStore::open(root.join("infer.db"))
            .await
            .expect("打开会话库");
        let shared = Arc::new(Shared::new(store, Some(256)));
        let model: DynModel<Completion> = MockCompletionModel::from_stream_turns(Vec::<
            Vec<rig_core::test_utils::MockStreamEvent>,
        >::new())
        .into();
        let registry = Registry::open(RegistryOptions {
            store_path: root.join("cards.db"),
            seed: Vec::new(),
            base: "http://localhost".to_string(),
            socket: root.join("infer.sock"),
            tools: Vec::new(),
            model: Arc::new(move |_reference: &str| Ok(model.clone())),
            shared,
            provider_key_file: root.join("provider.key"),
            runtime_provider: Arc::new(std::sync::RwLock::new(None)),
        })
        .await
        .expect("打开卡片注册表");

        let creating = {
            let registry = Arc::clone(&registry);
            tokio::spawn(async move {
                registry
                    .create(InferAgent {
                        id: "slow".to_string(),
                        mcp: vec![core::McpConfig {
                            name: "silent".to_string(),
                            url: Some(format!("http://{addr}/mcp")),
                            timeout_secs: Some(1),
                            ..core::McpConfig::default()
                        }],
                        ..InferAgent::default()
                    })
                    .await
            })
        };
        // 让建卡真的走到 MCP 握手（持锁的话此时写锁已被占）。
        tokio::time::sleep(Duration::from_millis(100)).await;
        let listed = tokio::time::timeout(Duration::from_millis(400), registry.list())
            .await
            .expect("建卡连 MCP 期间卡片查询不该被全局锁阻塞");
        // 默认卡 `iris` 始终在库里；正在建的 `slow` 还没入表。
        assert_eq!(listed.len(), 1, "建卡未完成时只应有默认卡: {listed:?}");
        assert_eq!(listed[0].id, crate::config::DEFAULT_CARD_ID);

        let created = creating.await.expect("建卡任务不该 panic");
        assert!(
            created.is_ok(),
            "手里连不上 MCP 只跳过该 MCP，卡片仍建成: {created:?}"
        );
        assert!(
            registry.get("slow").await.is_some(),
            "跳过错 MCP 后卡片应入表"
        );
        stub.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 坏端口立即拒绝与非法 URL 都在 `build_entry` 里被跳过，建卡与改卡均照常成功。
    #[tokio::test]
    async fn 不可达_mcp_不阻断建卡且被跳过() {
        use super::{Registry, RegistryOptions};
        use crate::config::InferAgent;
        use crate::executor::Shared;
        use rig_core::DynModel;
        use rig_core::operation::Completion;
        use rig_core::test_utils::MockCompletionModel;
        use std::sync::Arc;

        let closed_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定临时端口");
            listener.local_addr().expect("本地端口").port()
        };
        let root = std::path::PathBuf::from("/tmp")
            .join(format!("iris-infer-cards-bad-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = core::SessionStore::open(root.join("infer.db"))
            .await
            .expect("打开会话库");
        let shared = Arc::new(Shared::new(store, Some(256)));
        let model: DynModel<Completion> = MockCompletionModel::from_stream_turns(Vec::<
            Vec<rig_core::test_utils::MockStreamEvent>,
        >::new())
        .into();
        let registry = Registry::open(RegistryOptions {
            store_path: root.join("cards.db"),
            seed: Vec::new(),
            base: "http://localhost".to_string(),
            socket: root.join("infer.sock"),
            tools: Vec::new(),
            model: Arc::new(move |_reference: &str| Ok(model.clone())),
            shared,
            provider_key_file: root.join("provider.key"),
            runtime_provider: Arc::new(std::sync::RwLock::new(None)),
        })
        .await
        .expect("打开卡片注册表");

        let created = registry
            .create(InferAgent {
                id: "degraded".to_string(),
                mcp: vec![
                    core::McpConfig {
                        name: "refused".to_string(),
                        url: Some(format!("http://127.0.0.1:{closed_port}/mcp")),
                        ..core::McpConfig::default()
                    },
                    core::McpConfig {
                        name: "bad-scheme".to_string(),
                        url: Some("ftp://127.0.0.1/mcp".to_string()),
                        ..core::McpConfig::default()
                    },
                ],
                ..InferAgent::default()
            })
            .await
            .expect("不可达 MCP 不应导致建卡失败");
        assert_eq!(created.id, "degraded");
        assert!(registry.get("degraded").await.is_some());

        let updated = registry
            .update(
                "degraded",
                InferAgent {
                    id: "degraded".to_string(),
                    mcp: vec![core::McpConfig {
                        name: "refused-again".to_string(),
                        url: Some("http://127.0.0.1:1/mcp".to_string()),
                        ..core::McpConfig::default()
                    }],
                    ..created
                },
            )
            .await
            .expect("更新时 MCP 不可达也不应失败");
        assert_eq!(updated.mcp.len(), 1);
        drop(registry);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 旧库里没有 `instance` 列：打开时补列、给旧行补实例 id，且后续重启保持同一实例。
    #[tokio::test]
    async fn 旧卡片库自动补实例列并保持实例() {
        use super::{Registry, RegistryOptions};
        use crate::config::InferAgent;
        use crate::executor::Shared;
        use rig_core::DynModel;
        use rig_core::operation::Completion;
        use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
        use std::sync::Arc;

        let root = std::path::PathBuf::from("/tmp")
            .join(format!("iris-infer-cards-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建目录");
        let db = root.join("cards.db");
        {
            let conn = rusqlite::Connection::open(&db).expect("建旧卡片库");
            conn.execute_batch("CREATE TABLE cards (id TEXT PRIMARY KEY, spec TEXT NOT NULL)")
                .expect("建旧表");
            let spec = InferAgent {
                id: "old".to_string(),
                name: "旧卡".to_string(),
                ..InferAgent::default()
            };
            conn.execute(
                "INSERT INTO cards (id, spec) VALUES (?1, ?2)",
                rusqlite::params![spec.id, serde_json::to_string(&spec).unwrap()],
            )
            .expect("插旧卡片");
        }
        let open = |root: &std::path::Path| {
            let root = root.to_path_buf();
            async move {
                let store = core::SessionStore::open(root.join("infer.db"))
                    .await
                    .expect("打开会话库");
                let shared = Arc::new(Shared::new(store, Some(256)));
                let model: DynModel<Completion> =
                    MockCompletionModel::from_stream_turns(Vec::<Vec<MockStreamEvent>>::new())
                        .into();
                Registry::open(RegistryOptions {
                    store_path: root.join("cards.db"),
                    seed: Vec::new(),
                    base: "http://localhost".to_string(),
                    socket: root.join("infer.sock"),
                    tools: Vec::new(),
                    model: Arc::new(move |_reference: &str| Ok(model.clone())),
                    shared,
                    provider_key_file: root.join("provider.key"),
                    runtime_provider: Arc::new(std::sync::RwLock::new(None)),
                })
                .await
                .expect("打开卡片注册表")
            }
        };

        let registry = open(&root).await;
        let card = registry.get("old").await.expect("旧卡片应能装载");
        assert_eq!(card.name, "旧卡");
        let instance_of = |db: &std::path::Path| -> String {
            let conn = rusqlite::Connection::open(db).expect("读卡片库");
            conn.query_row("SELECT instance FROM cards WHERE id = 'old'", [], |row| {
                row.get(0)
            })
            .expect("补上的实例 id")
        };
        let first = instance_of(&db);
        assert!(!first.trim().is_empty(), "旧行应补上非空实例 id");
        drop(registry);
        let _second_registry = open(&root).await;
        assert_eq!(instance_of(&db), first, "重启后保持同一实例 id");
        let _ = std::fs::remove_dir_all(&root);
    }
}
