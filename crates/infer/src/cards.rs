//! 智能体卡片注册表：运行时增删改查、持久化与按智能体构造 A2A 路由。
//!
//! 卡片就是智能体定义，字段与 `IRIS_INFER__AGENTS` 的元素一致。定义落在 infer 自己
//! 的 SQLite 库（`cards_db`）：启动时把配置里的智能体按 id 补种进去（库里已有的
//! 保持原样），之后以库里的卡片为准。每张卡片一套独立的 `DefaultRequestHandler`
//! （装着按主体拦任务访问的 `RequestAuthorizer`，外面再套一层只过滤 `ListTasks`
//! 的包装）与 `InMemoryTaskStore`，路由由官方的 `jsonrpc_router`、`rest::rest_router`
//! 与 `agent_card_router` 组成；这里只做按 id 的动态分发。
//!
//! 每张卡片的 `mcp` 列表在建卡时连接：工具追加在所有卡片共享的 `default_mcp`
//! 工具之后，与调用者按请求提供的 `iris.mcp` 一起交给执行器；工具名重复不在这里
//! 静默取舍（由执行期的重名规则处理）。连接或列工具失败会让建卡失败：
//! [`CardError::Invalid`]，对外 HTTP 的 `/cards` 返回 400。
//!
//! 卡片的 `supportedInterfaces` 保留 `JSONRPC` 在第 0 位（`<base>/agents/<id>/jsonrpc`），
//! 追加 `HTTP+JSON` 在第 1 位（`<base>/agents/<id>/rest`，挂在同一单卡片路由的 `/rest`
//! 下）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use a2a::{
    AgentCapabilities, AgentCard, AgentInterface, AgentSkill, TRANSPORT_PROTOCOL_HTTP_JSON,
    TRANSPORT_PROTOCOL_JSONRPC,
};
use a2a_server::agent_card::agent_card_router;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::middleware::ServiceParams;
use a2a_server::rest::rest_router;
use a2a_server::{DefaultRequestHandler, InMemoryTaskStore, StaticAgentCard};
use axum::Router;
use rig_core::DynModel;
use rig_core::operation::Completion;
use rig_core::tool::DynamicTool;
use rusqlite::{Connection, params};
use thiserror::Error;
use tokio::sync::RwLock;

use crate::config::InferAgent;
use crate::executor::{
    AgentRuntime, InferExecutor, PrincipalScopedHandler, SanitizingTaskStore, Shared,
    authorize_task,
};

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
}

/// 卡片注册表：内存里的当前卡片集与背后的 SQLite 卡片库。
pub struct Registry {
    base: String,
    socket: PathBuf,
    tools: Vec<DynamicTool>,
    model: ModelFactory,
    shared: Arc<Shared>,
    store: Mutex<Connection>,
    agents: RwLock<HashMap<String, Arc<AgentEntry>>>,
}

/// 一张可用卡片的运行期部件。
pub struct AgentEntry {
    spec: InferAgent,
    card: AgentCard,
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

    /// 单智能体路由（路径相对于 `/agents/<id>`）。
    pub fn router(&self) -> Router {
        self.router.clone()
    }
}

impl Registry {
    /// 打开卡片库并装载全部卡片；库里没有的配置智能体按 id 补种。
    ///
    /// 新建的卡片库目录为 0700、新建的库文件收紧到 0600（均受 umask 再收紧），
    /// 与 `core::SessionStore::open` 一致；卡片 `mcp` 可能带凭据，库不能靠单元
    /// `UMask` 兜底。已存在的目录与文件不改。
    pub async fn open(options: RegistryOptions) -> Result<Arc<Self>, CardError> {
        if let Some(parent) = options
            .store_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|error| CardError::Store(format!("创建卡片库目录失败: {error}")))?;
        }
        let existed = options.store_path.exists();
        let conn = Connection::open(&options.store_path)
            .map_err(|error| CardError::Store(error.to_string()))?;
        if !existed {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&options.store_path, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| CardError::Store(format!("收紧卡片库文件权限失败: {error}")))?;
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS cards (id TEXT PRIMARY KEY, spec TEXT NOT NULL)",
        )
        .map_err(|error| CardError::Store(error.to_string()))?;

        let registry = Arc::new(Self {
            base: options.base,
            socket: options.socket,
            tools: options.tools,
            model: options.model,
            shared: options.shared,
            store: Mutex::new(conn),
            agents: RwLock::new(HashMap::new()),
        });

        let mut agents = HashMap::new();
        for spec in registry.load_all()? {
            let entry = build_entry(&registry, spec).await?;
            agents.insert(entry.spec.id.clone(), Arc::new(entry));
        }
        for mut spec in options.seed {
            spec.id = spec.id.trim().to_string();
            validate_agent_id(&spec.id).map_err(CardError::Invalid)?;
            if agents.contains_key(&spec.id) {
                continue;
            }
            let entry = build_entry(&registry, spec).await?;
            registry.persist(&entry.spec)?;
            agents.insert(entry.spec.id.clone(), Arc::new(entry));
        }
        *registry.agents.write().await = agents;
        Ok(registry)
    }

    /// 全部卡片，按 id 排序。
    pub async fn list(&self) -> Vec<InferAgent> {
        let agents = self.agents.read().await;
        let mut specs: Vec<InferAgent> = agents.values().map(|entry| entry.spec.clone()).collect();
        specs.sort_by(|a, b| a.id.cmp(&b.id));
        specs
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
        // 锁外先看一眼：明显冲突时不必为一次会被拒的建卡去连 MCP。
        {
            let agents = self.agents.read().await;
            if agents.contains_key(&spec.id) {
                return Err(CardError::Conflict(format!("卡片 id 已存在: {}", spec.id)));
            }
            check_default_conflict(&agents, &spec)?;
        }
        let entry = build_entry(self, spec).await?;
        let mut agents = self.agents.write().await;
        // 建卡期间卡片集可能已经变了：以锁内的最新状态再判一次。
        if agents.contains_key(&entry.spec.id) {
            return Err(CardError::Conflict(format!(
                "卡片 id 已存在: {}",
                entry.spec.id
            )));
        }
        check_default_conflict(&agents, &entry.spec)?;
        self.persist(&entry.spec)?;
        let spec = entry.spec.clone();
        agents.insert(spec.id.clone(), Arc::new(entry));
        Ok(spec)
    }

    /// 覆盖一张已有卡片。
    ///
    /// 与 [`Registry::create`] 一样：先锁外构造运行部件，再拿写锁重查存在性与
    /// `default` 冲突，锁内只做落库与内存替换。
    pub async fn update(&self, id: &str, spec: InferAgent) -> Result<InferAgent, CardError> {
        let mut spec = spec;
        spec.id = id.trim().to_string();
        let spec = check_spec(spec)?;
        // 锁外先看一眼：不存在的卡片不必为一次会被拒的更新去连 MCP。
        {
            let agents = self.agents.read().await;
            if !agents.contains_key(&spec.id) {
                return Err(CardError::NotFound(spec.id));
            }
            check_default_conflict(&agents, &spec)?;
        }
        let entry = build_entry(self, spec).await?;
        let mut agents = self.agents.write().await;
        // 建卡期间卡片可能已被删改：以锁内的最新状态再判一次。
        if !agents.contains_key(&entry.spec.id) {
            return Err(CardError::NotFound(entry.spec.id.clone()));
        }
        check_default_conflict(&agents, &entry.spec)?;
        self.persist(&entry.spec)?;
        let spec = entry.spec.clone();
        agents.insert(spec.id.clone(), Arc::new(entry));
        Ok(spec)
    }

    /// 删除一张卡片。先落库再移除内存条目，避免库删失败时两边不一致。
    pub async fn delete(&self, id: &str) -> Result<(), CardError> {
        let id = id.trim();
        let mut agents = self.agents.write().await;
        if !agents.contains_key(id) {
            return Err(CardError::NotFound(id.to_string()));
        }
        self.remove(id)?;
        agents.remove(id);
        Ok(())
    }

    fn load_all(&self) -> Result<Vec<InferAgent>, CardError> {
        let conn = self.lock_store()?;
        let mut statement = conn
            .prepare("SELECT spec FROM cards ORDER BY id")
            .map_err(store_error)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(store_error)?;
        let mut specs = Vec::new();
        for row in rows {
            let text = row.map_err(store_error)?;
            let spec: InferAgent = serde_json::from_str(&text)
                .map_err(|error| CardError::Store(format!("卡片库里的定义解析失败: {error}")))?;
            specs.push(spec);
        }
        Ok(specs)
    }

    fn persist(&self, spec: &InferAgent) -> Result<(), CardError> {
        let text =
            serde_json::to_string(spec).map_err(|error| CardError::Store(error.to_string()))?;
        let conn = self.lock_store()?;
        conn.execute(
            "INSERT INTO cards (id, spec) VALUES (?1, ?2) \
             ON CONFLICT(id) DO UPDATE SET spec = excluded.spec",
            params![spec.id, text],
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

fn check_spec(mut spec: InferAgent) -> Result<InferAgent, CardError> {
    let id = spec.id.trim().to_string();
    validate_agent_id(&id).map_err(CardError::Invalid)?;
    spec.id = id;
    Ok(spec)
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
/// 后面（各 MCP 的 `prefix_tools` 照常生效）。卡片 `mcp` 连接或列工具失败直接让
/// 建卡失败（[`CardError::Invalid`]），不静默降级成「没有工具」。
async fn build_entry(registry: &Registry, spec: InferAgent) -> Result<AgentEntry, CardError> {
    let id = spec.id.clone();
    let card = build_card(&spec, &registry.base, &id);
    let model = (registry.model)(&spec.model).map_err(CardError::Invalid)?;
    let mut tools = registry.tools.clone();
    for mcp in &spec.mcp {
        let prefix = mcp.prefix_tools;
        let server = core::McpServer::connect(mcp.clone())
            .await
            .map_err(|error| CardError::Invalid(format!("卡片 mcp 连接失败: {error}")))?;
        let extra = server
            .tools(prefix)
            .await
            .map_err(|error| CardError::Invalid(format!("卡片 mcp 连接失败: {error}")))?;
        tools.extend(extra);
    }

    let mut self_tool = None;
    if spec.allow_self {
        let tool = core::A2aCardBuilder::new(card.clone())
            .allow_self(true)
            .self_url(format!("{}/agents/{id}", registry.base))
            .unix_socket(registry.socket.clone())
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

    let runtime = Arc::new(AgentRuntime {
        id: id.clone(),
        card: card.clone(),
        model,
        tools,
        self_tool,
        system_prompt,
        temperature: spec.temperature,
    });
    let executor = InferExecutor::new(runtime, Arc::clone(&registry.shared));
    let shared = Arc::clone(&registry.shared);
    // 终态上限只在这里取一次，同时交给内层存储与包装器，两处不会漂移。
    let terminal_task_limit = shared.terminal_task_limit;
    let mut task_store = InMemoryTaskStore::new();
    if let Some(limit) = terminal_task_limit {
        task_store = task_store.with_terminal_task_limit(limit);
    }
    // 单个任务的访问按主体拦（见 `authorize_task`）；`ListTasks` 的响应过滤在
    // 外层包装里做（见 `PrincipalScopedHandler`）。
    let authorizer = {
        let shared = Arc::clone(&shared);
        move |params: &ServiceParams, task_id: Option<&str>| {
            authorize_task(&shared, params, task_id)
        }
    };
    let handler = DefaultRequestHandler::new(
        executor,
        SanitizingTaskStore::new(task_store, Arc::clone(&shared), terminal_task_limit),
    )
    .with_capabilities(card.capabilities.clone())
    .with_authorizer(authorizer);
    let handler = Arc::new(PrincipalScopedHandler::new(handler, shared));
    let router = Router::new()
        .nest("/jsonrpc", jsonrpc_router(Arc::clone(&handler)))
        .nest("/rest", rest_router(handler))
        .merge(agent_card_router(Arc::new(StaticAgentCard::new(
            card.clone(),
        ))));
    Ok(AgentEntry { spec, card, router })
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
    fn 智能体_id_只收小写字母数字与连字符() {
        assert!(validate_agent_id("iris").is_ok());
        assert!(validate_agent_id("a-1").is_ok());
        for bad in ["", "Iris", "a_b", "-a", "a-", "a b", "中"] {
            assert!(validate_agent_id(bad).is_err(), "应拒绝: {bad}");
        }
    }

    /// 卡片 `mcp` 可能带凭据，卡片库不能只靠单元 `UMask` 兑底：
    /// 新建目录 0700、新建库文件 0600，与 `core::SessionStore::open` 一致。
    #[tokio::test]
    async fn 卡片库目录与文件权限收紧() {
        use super::{Registry, RegistryOptions};
        use crate::executor::Shared;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let root =
            std::env::temp_dir().join(format!("iris-infer-cards-perm-{}", std::process::id()));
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
        use super::{CardError, Registry, RegistryOptions};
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

        let root =
            std::env::temp_dir().join(format!("iris-infer-cards-lock-{}", std::process::id()));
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
        assert!(listed.is_empty());

        let error = creating.await.expect("建卡任务不该 panic");
        assert!(
            matches!(error, Err(CardError::Invalid(_))),
            "手里连不上 MCP 应建卡失败: {error:?}"
        );
        stub.abort();
        let _ = std::fs::remove_dir_all(&root);
    }
}
