//! infer 服务端：按配置搭出每个智能体的路由与共享状态。
//!
//! infer 只监听本机 Unix 域套接字、不做鉴权：所有连接共用同一个本地主体，
//! 每个智能体一套官方 `DefaultRequestHandler` 与 `InMemoryTaskStore`。
//!
//! 路由布局（base 固定为 `http://localhost`）：
//!
//! ```text
//! 卡片    = <base>/agents/<id>/.well-known/agent-card.json
//! JSONRPC = <base>/agents/<id>/jsonrpc
//! 根卡片  = <base>/.well-known/agent-card.json（指向标为 default 的智能体）
//! 健康检查 = <base>/healthz
//! ```

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use a2a::{
    A2AError, AgentCapabilities, AgentCard, AgentInterface, AgentSkill, ListTasksRequest,
    ListTasksResponse, TRANSPORT_PROTOCOL_JSONRPC, Task,
};
use a2a_server::agent_card::agent_card_router;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::task_store::TaskVersion;
use a2a_server::{DefaultRequestHandler, InMemoryTaskStore, StaticAgentCard, TaskStore};
use async_trait::async_trait;
use axum::Router;
use rig_core::tool::DynamicTool;
use thiserror::Error;

use crate::config::{Config, InferAgent};
use crate::executor::{AgentRuntime, InferExecutor, Shared, sanitize_task};
use core::daemon::{SocketOptions, bind_unix_with, shutdown_signal};
use core::{A2aCardBuilder, A2aToolError, McpError, McpServer, SessionStore};

/// infer 启动或运行时的错误。
#[derive(Debug, Error)]
pub enum InferError {
    /// 配置不合法。
    #[error("配置错误: {0}")]
    Config(String),

    /// 模型构造失败。
    #[error("构建模型失败: {0}")]
    Model(#[from] core::config::ModelError),

    /// 会话数据库打不开。
    #[error("打开会话数据库失败: {0}")]
    Store(#[from] core::StoreError),

    /// 自调用卡片工具构造失败。
    #[error("构造自调用卡片工具失败: {0}")]
    A2a(#[from] A2aToolError),

    /// 默认 MCP 连接失败。
    #[error("默认 MCP 出错: {0}")]
    Mcp(#[from] McpError),

    /// Unix 套接字绑定失败。
    #[error("绑定 Unix 套接字失败: {0}")]
    Socket(#[from] core::daemon::DaemonError),

    /// 服务运行出错。
    #[error("服务出错: {0}")]
    Serve(std::io::Error),
}

/// 构建好的 infer 服务。
pub struct InferServer {
    router: Router,
    socket: PathBuf,
}

impl InferServer {
    /// 服务监听的 Unix 套接字路径。
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// 服务路由，测试可以直接拿它起服务。
    pub fn router(&self) -> Router {
        self.router.clone()
    }

    /// 在 Unix 域套接字上启动服务，收到 Ctrl-C 或 SIGTERM 时优雅退出。
    ///
    /// 套接字固定 `0660`，属组依赖父目录的 setgid 继承，不再做可调配置。
    pub async fn run(self) -> Result<(), InferError> {
        let listener = bind_unix_with(
            &self.socket,
            SocketOptions {
                mode: 0o660,
                group: None,
            },
        )
        .await?;
        axum::serve(listener, self.router.into_make_service())
            .with_graceful_shutdown(shutdown_signal("infer"))
            .await
            .map_err(InferError::Serve)
    }
}

/// 终态任务记录在内存里保留多少条；只是内存回收，不是推理上限。
const TERMINAL_TASK_LIMIT: usize = 256;

/// 按配置构建服务。至少要有一个智能体。
pub async fn build(config: &Config) -> Result<InferServer, InferError> {
    if config.agents.is_empty() {
        return Err(InferError::Config("infer.agents 为空".to_string()));
    }
    check_defaults(&config.agents)?;
    let socket = config.socket_path();
    if config.socket.trim().is_empty() {
        return Err(InferError::Config("infer.socket 不能为空".to_string()));
    }

    let store = SessionStore::open(config.db_path()).await?;
    let shared = Arc::new(Shared {
        store,
        lineage: Mutex::new(HashMap::new()),
        task_owners: Mutex::new(HashSet::new()),
        terminal_task_limit: Some(TERMINAL_TASK_LIMIT),
    });
    let base = config.base_url();
    let default_tools = connect_default_mcp(config).await?;

    let mut runtimes = Vec::new();
    let mut default_card: Option<AgentCard> = None;
    let mut seen = HashSet::new();

    for spec in &config.agents {
        let id = spec.id.trim();
        validate_agent_id(id)?;
        if !seen.insert(id.to_string()) {
            return Err(InferError::Config(format!("智能体 id 重复: {id}")));
        }
        let card = build_card(spec, &base, id);
        let runtime = build_runtime(config, spec, card.clone(), &default_tools, &socket).await?;
        runtimes.push(runtime);
        if spec.default || default_card.is_none() {
            default_card = Some(card);
        }
    }

    Ok(assemble(shared, runtimes, default_card, socket))
}

/// 连接配置里的默认 MCP，取回工具供所有智能体共享。
async fn connect_default_mcp(config: &Config) -> Result<Vec<DynamicTool>, InferError> {
    let mut tools = Vec::new();
    for mcp in &config.default_mcp {
        let prefix = mcp.prefix_tools;
        let server = McpServer::connect(mcp.clone()).await?;
        tools.extend(server.tools(prefix).await?);
    }
    Ok(tools)
}

/// 任务存储包装：任务记录落盘与读出都先清掉敏感 metadata。
struct SanitizingTaskStore<S> {
    inner: S,
}

impl<S> SanitizingTaskStore<S> {
    fn new(inner: S) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl<S: TaskStore> TaskStore for SanitizingTaskStore<S> {
    async fn create(&self, mut task: Task) -> Result<TaskVersion, A2AError> {
        sanitize_task(&mut task);
        self.inner.create(task).await
    }

    async fn update(&self, mut task: Task) -> Result<TaskVersion, A2AError> {
        sanitize_task(&mut task);
        self.inner.update(task).await
    }

    async fn get(&self, task_id: &str) -> Result<Option<Task>, A2AError> {
        Ok(self.inner.get(task_id).await?.map(|mut task| {
            sanitize_task(&mut task);
            task
        }))
    }

    async fn list(&self, req: &ListTasksRequest) -> Result<ListTasksResponse, A2AError> {
        let mut response = self.inner.list(req).await?;
        for task in &mut response.tasks {
            sanitize_task(task);
        }
        Ok(response)
    }

    async fn begin_cancel(&self, task_id: &str) -> Result<Task, A2AError> {
        let mut task = self.inner.begin_cancel(task_id).await?;
        sanitize_task(&mut task);
        Ok(task)
    }
}

/// 用现成的智能体运行部件装配服务。
pub fn assemble(
    shared: Arc<Shared>,
    agents: Vec<AgentRuntime>,
    default_card: Option<AgentCard>,
    socket: PathBuf,
) -> InferServer {
    let mut app = Router::new();
    for runtime in agents {
        let runtime = Arc::new(runtime);
        let id = runtime.id.clone();
        let card = runtime.card.clone();
        let executor = InferExecutor::new(runtime, Arc::clone(&shared));
        let mut task_store = InMemoryTaskStore::new();
        if let Some(limit) = shared.terminal_task_limit {
            task_store = task_store.with_terminal_task_limit(limit);
        }
        let handler = Arc::new(
            DefaultRequestHandler::new(executor, SanitizingTaskStore::new(task_store))
                .with_capabilities(card.capabilities.clone()),
        );
        let agent_router = Router::new()
            .nest("/jsonrpc", jsonrpc_router(handler))
            .merge(agent_card_router(Arc::new(StaticAgentCard::new(card))));
        app = app.nest(&format!("/agents/{id}"), agent_router);
    }

    if let Some(card) = default_card {
        app = app.merge(agent_card_router(Arc::new(StaticAgentCard::new(card))));
    }

    app = app.route("/healthz", axum::routing::get(|| async { "ok" }));

    InferServer {
        router: app,
        socket,
    }
}

/// 校验 `infer.agents` 里的 `default` 标记：最多一个智能体为 true。
fn check_defaults(agents: &[InferAgent]) -> Result<(), InferError> {
    let defaults: Vec<&str> = agents
        .iter()
        .filter(|spec| spec.default)
        .map(|spec| spec.id.trim())
        .collect();
    if defaults.len() > 1 {
        return Err(InferError::Config(format!(
            "有 {} 个智能体标了 default = true: {}（只能有一个）",
            defaults.len(),
            defaults.join(", ")
        )));
    }
    Ok(())
}

/// 校验智能体 id：小写字母、数字与连字符，不能为空。
fn validate_agent_id(id: &str) -> Result<(), InferError> {
    let valid = !id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        && !id.starts_with('-')
        && !id.ends_with('-');
    if valid {
        Ok(())
    } else {
        Err(InferError::Config(format!(
            "智能体 id 不合法: {id}（只能是小写字母、数字与连字符）"
        )))
    }
}

/// 构造一个智能体的固定运行部件。
async fn build_runtime(
    config: &Config,
    spec: &InferAgent,
    card: AgentCard,
    default_tools: &[DynamicTool],
    socket: &Path,
) -> Result<AgentRuntime, InferError> {
    let id = spec.id.trim().to_string();
    let model = config.build_model(&spec.model)?;
    let tools = default_tools.to_vec();

    let mut self_tool = None;
    if spec.allow_self {
        let self_base = format!("{}/agents/{id}", config.base_url());
        let taken: HashSet<String> = HashSet::new();
        let name = A2aCardBuilder::new(card.clone())
            .allow_self(true)
            .self_url(self_base)
            .unique_name(&taken);
        let tool = A2aCardBuilder::new(card.clone())
            .allow_self(true)
            .self_url(format!("{}/agents/{id}", config.base_url()))
            .unix_socket(socket.to_path_buf())
            .name(name)
            .build()
            .await?;
        self_tool = Some(tool);
    }

    let system_prompt = if spec.system_prompt.trim().is_empty() {
        let mut listed = tools.clone();
        if let Some(tool) = &self_tool {
            listed.push(tool.clone());
        }
        default_prompt(spec, &id, &listed)
    } else {
        spec.system_prompt.clone()
    };

    Ok(AgentRuntime {
        id,
        card,
        model,
        tools,
        self_tool,
        system_prompt,
        temperature: spec.temperature,
    })
}

/// 构造 AgentCard。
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
    AgentCard {
        name: name.clone(),
        description: spec.description.clone(),
        version,
        supported_interfaces: vec![AgentInterface::new(jsonrpc, TRANSPORT_PROTOCOL_JSONRPC)],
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
    use super::check_defaults;
    use crate::config::InferAgent;

    fn agent(id: &str, default: bool) -> InferAgent {
        InferAgent {
            id: id.to_string(),
            default,
            ..Default::default()
        }
    }

    #[test]
    fn 多个_default_智能体在启动时报错() {
        let error = check_defaults(&[agent("a", false), agent("b", true), agent("c", true)])
            .expect_err("两个 default 该报错");
        let message = error.to_string();
        assert!(message.contains("b, c"), "错误要指出是哪几个: {message}");
        assert!(check_defaults(&[agent("a", false), agent("b", true)]).is_ok());
        assert!(check_defaults(&[agent("a", false), agent("b", false)]).is_ok());
    }
}
