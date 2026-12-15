//! infer 服务端：按配置搭出每个智能体的路由与共享状态。
//!
//! 路由布局：
//!
//! ```text
//! base = <public_url>
//! 卡片    = <base>/agents/<id>/.well-known/agent-card.json
//! JSONRPC = <base>/agents/<id>/jsonrpc
//! 根卡片  = <base>/.well-known/agent-card.json（指向标为 default 的智能体）
//! ```
//!
//! 每个智能体有自己的 handler 与 TaskStore，互相看不到对方的任务。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use a2a::{
    A2AError, AgentCapabilities, AgentCard, AgentInterface, AgentSkill, HttpAuthSecurityScheme,
    SecurityScheme, TRANSPORT_PROTOCOL_JSONRPC,
};
use a2a_server::agent_card::agent_card_router;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::{
    DefaultRequestHandler, InMemoryTaskStore, RequestAuthorizer, ServiceParams, StaticAgentCard,
};
use axum::Router;
use rig_core::tool::DynamicTool;
use thiserror::Error;

use core::config::{Config, InferAgent};
use core::{A2aCardBuilder, A2aToolError, McpError, SessionStore, Toolbox};

use crate::executor::{AgentRuntime, InferExecutor, Shared};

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

    /// 连不上智能体要用的 MCP 服务器。
    #[error("连接 MCP 服务器失败: {0}")]
    Mcp(#[from] McpError),

    /// 自调用卡片工具构造失败。
    #[error("构造自调用卡片工具失败: {0}")]
    A2a(#[from] A2aToolError),

    /// 监听地址打不开。
    #[error("监听 {addr} 失败: {source}")]
    Bind {
        /// 监听的地址。
        addr: String,
        /// 失败原因。
        source: std::io::Error,
    },

    /// 服务运行出错。
    #[error("服务出错: {0}")]
    Serve(std::io::Error),
}

/// 构建好的 infer 服务。
pub struct InferServer {
    router: Router,
    listen: String,
}

impl InferServer {
    /// 服务对外监听的地址。
    pub fn listen(&self) -> &str {
        &self.listen
    }

    /// 服务路由，测试可以直接拿它起服务。
    pub fn router(&self) -> Router {
        self.router.clone()
    }

    /// 启动服务，收到 Ctrl-C 或 SIGTERM 时优雅退出。
    pub async fn run(self) -> Result<(), InferError> {
        let listener = tokio::net::TcpListener::bind(&self.listen)
            .await
            .map_err(|source| InferError::Bind {
                addr: self.listen.clone(),
                source,
            })?;
        axum::serve(listener, self.router)
            .with_graceful_shutdown(shutdown_signal())
            .await
            .map_err(InferError::Serve)
    }
}

/// 按配置构建服务。
///
/// 配置里的 `infer.clients` 是 bearer token 列表，`infer.agents` 是智能体列表；
/// 至少要有一个带 token 的客户端和一个智能体。
pub async fn build(config: &Config) -> Result<InferServer, InferError> {
    let infer = &config.infer;
    if infer.agents.is_empty() {
        return Err(InferError::Config("infer.agents 为空".to_string()));
    }

    let mut tokens = HashMap::new();
    for client in &infer.clients {
        let name = client.name.trim();
        if name.is_empty() {
            return Err(InferError::Config(
                "infer.clients 里的 name 不能为空".to_string(),
            ));
        }
        let token = client.token().ok_or_else(|| {
            InferError::Config(format!(
                "客户端 {name} 没有读到 token（检查 token_file 或 token_env）"
            ))
        })?;
        if tokens.insert(token, name.to_string()).is_some() {
            return Err(InferError::Config(format!(
                "客户端 {name} 的 token 与另一个客户端重复"
            )));
        }
    }
    if tokens.is_empty() {
        return Err(InferError::Config(
            "infer.clients 为空：至少配置一个 bearer token".to_string(),
        ));
    }

    let store = SessionStore::open(infer.db_path()).await?;
    let shared = Arc::new(Shared {
        store,
        tokens,
        lineage: Mutex::new(HashMap::new()),
        task_mcp_commands: infer.task_mcp_commands.clone(),
    });
    let base = infer.base_url();

    let mut runtimes = Vec::new();
    let mut default_card: Option<AgentCard> = None;
    let mut seen = HashSet::new();

    for spec in &infer.agents {
        let id = spec.id.trim();
        validate_agent_id(id)?;
        if !seen.insert(id.to_string()) {
            return Err(InferError::Config(format!("智能体 id 重复: {id}")));
        }
        let card = build_card(spec, &base, id);
        let runtime = build_runtime(config, spec, &base, &shared).await?;
        runtimes.push(runtime);
        if spec.default {
            default_card = Some(card);
        } else if default_card.is_none() {
            default_card = Some(card);
        }
    }

    Ok(assemble(
        shared,
        runtimes,
        default_card,
        infer.listen.clone(),
    ))
}

/// 用现成的智能体运行部件装配服务。
///
/// `default_card` 是根路径 `/.well-known/agent-card.json` 指向的卡片。
pub fn assemble(
    shared: Arc<Shared>,
    agents: Vec<AgentRuntime>,
    default_card: Option<AgentCard>,
    listen: impl Into<String>,
) -> InferServer {
    let mut app = Router::new();
    for runtime in agents {
        let id = runtime.id.clone();
        let card = runtime.card.clone();
        let executor = InferExecutor::new(Arc::new(runtime), Arc::clone(&shared));
        let handler = Arc::new(
            DefaultRequestHandler::new(executor, InMemoryTaskStore::new())
                .with_capabilities(card.capabilities.clone())
                .with_authorizer(BearerAuthorizer {
                    shared: Arc::clone(&shared),
                }),
        );
        let agent_router = Router::new()
            .nest("/jsonrpc", jsonrpc_router(Arc::clone(&handler)))
            .merge(agent_card_router(Arc::new(StaticAgentCard::new(
                card,
            ))));
        app = app.nest(&format!("/agents/{id}"), agent_router);
    }

    if let Some(card) = default_card {
        app = app.merge(agent_card_router(Arc::new(StaticAgentCard::new(card))));
    }

    // 健康检查：不带鉴权，只回 ok。
    app = app.route("/healthz", axum::routing::get(|| async { "ok" }));

    InferServer {
        router: app,
        listen: listen.into(),
    }
}

/// 校验智能体 id：小写字母、数字与连字符，不能为空或超长。
fn validate_agent_id(id: &str) -> Result<(), InferError> {
    let valid = !id.is_empty()
        && id.len() <= 48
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
    base: &str,
    shared: &Arc<Shared>,
) -> Result<AgentRuntime, InferError> {
    let id = spec.id.trim().to_string();
    let model = config.build_model(&spec.model)?;
    let card = build_card(spec, base, &id);

    let mut toolbox = Toolbox::new();
    for mcp in &spec.mcp {
        toolbox = toolbox.mcp(mcp.clone()).await?;
    }

    if spec.allow_self {
        // 自调用：卡片指向本智能体自己，用已配置的任一 token 走本机
        // loopback。默认关闭。
        let Some(token) = shared.tokens.keys().next().cloned() else {
            return Err(InferError::Config(
                "allow_self 需要至少一个已配置的客户端 token".to_string(),
            ));
        };
        let self_base = format!("{base}/agents/{id}");
        let builder = A2aCardBuilder::new(card.clone())
            .allow_self(true)
            .self_url(self_base)
            .bearer_token(token);
        toolbox = toolbox.a2a_tool(builder).await?;
    }

    let tools = toolbox.into_tools();
    let system_prompt = if spec.system_prompt.trim().is_empty() {
        default_prompt(spec, &id, &tools)
    } else {
        spec.system_prompt.clone()
    };

    Ok(AgentRuntime {
        id,
        card,
        model,
        tools,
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
    let mut schemes = HashMap::new();
    schemes.insert(
        "bearer".to_string(),
        SecurityScheme::HttpAuth(HttpAuthSecurityScheme {
            scheme: "bearer".to_string(),
            description: None,
            bearer_format: None,
        }),
    );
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
        security_schemes: Some(schemes),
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
        text.push_str("\n这次没有可用工具。你只能依据已有信息回答。\n");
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

/// 校验 `Authorization: Bearer <token>`。
struct BearerAuthorizer {
    shared: Arc<Shared>,
}

impl RequestAuthorizer for BearerAuthorizer {
    fn authorize(&self, params: &ServiceParams, _task_id: Option<&str>) -> Result<(), A2AError> {
        let header = params
            .get("authorization")
            .and_then(|values| values.first())
            .ok_or_else(|| A2AError::invalid_request("缺少 Authorization 头"))?;
        let (scheme, token) = header
            .split_once(' ')
            .ok_or_else(|| A2AError::invalid_request("Authorization 头格式不对"))?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(A2AError::invalid_request("只支持 bearer 鉴权"));
        }
        if !self.shared.tokens.contains_key(token.trim()) {
            return Err(A2AError::invalid_request("bearer token 无效"));
        }
        Ok(())
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
