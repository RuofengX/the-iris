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
//!
//! 任务再按主体（bearer token 对应的客户端名）分区：每个主体一套官方
//! `DefaultRequestHandler` 与 `InMemoryTaskStore`，JSON-RPC 请求按 token 分发
//! 到对应主体的 handler。所以主体之间读不到、列不出、取消不了对方的任务。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use a2a::{
    A2AError, AgentCapabilities, AgentCard, AgentInterface, AgentSkill, HttpAuthSecurityScheme,
    SecurityRequirement, SecurityScheme, TRANSPORT_PROTOCOL_JSONRPC,
};
use a2a_server::agent_card::agent_card_router;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::{
    DefaultRequestHandler, InMemoryTaskStore, RequestAuthorizer, ServiceParams, StaticAgentCard,
};
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use rig_core::tool::DynamicTool;
use thiserror::Error;
use tower::ServiceExt;

use crate::config::{Config, InferAgent};
use core::{A2aCardBuilder, A2aToolError, McpError, SessionStore, Toolbox};

use crate::executor::{AgentRuntime, InferExecutor, Shared, TaskMcpPolicy};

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
/// 配置里的 `IRIS_INFER__CLIENTS` 是 bearer token 列表，`IRIS_INFER__AGENTS`
/// 是智能体列表；至少要有一个带 token 的客户端和一个智能体。
pub async fn build(config: &Config) -> Result<InferServer, InferError> {
    let infer = config;
    if infer.agents.is_empty() {
        return Err(InferError::Config("infer.agents 为空".to_string()));
    }
    check_defaults(&infer.agents)?;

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
        task_owners: Mutex::new(HashMap::new()),
        task_tools: Mutex::new(HashMap::new()),
        task_mcp: task_mcp_policy(infer),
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
        if spec.default || default_card.is_none() {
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

/// 按配置里的命令名单与节点套接字目录得出按任务 MCP 的允许范围。
///
/// 套接字目录展开 `~` 并去掉结尾斜杠，跟 khala 放进 `iris.mcp` 的路径对得上；
/// 没配目录时保持 `None`，不接受任何按任务 MCP。
fn task_mcp_policy(config: &Config) -> TaskMcpPolicy {
    let dir = config.node_socket_dir.trim().trim_end_matches('/');
    TaskMcpPolicy {
        commands: config.task_mcp_commands.clone(),
        node_socket_dir: (!dir.is_empty()).then(|| core::config::expand_home(dir)),
    }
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
        let runtime = Arc::new(runtime);
        let id = runtime.id.clone();
        let card = runtime.card.clone();
        // 每个主体一套官方 handler 与任务存储：任务按 (主体, 智能体) 分区，
        // 同一个 token 集里的多个 token 若指向同一主体也共用一套。
        let mut per_principal: HashMap<String, Router> = HashMap::new();
        let mut by_token: HashMap<String, Router> = HashMap::new();
        for (token, principal) in &shared.tokens {
            let router = per_principal.entry(principal.clone()).or_insert_with(|| {
                let executor = InferExecutor::new(
                    Arc::clone(&runtime),
                    Arc::clone(&shared),
                    principal.clone(),
                );
                let handler = Arc::new(
                    DefaultRequestHandler::new(executor, InMemoryTaskStore::new())
                        .with_capabilities(card.capabilities.clone())
                        .with_authorizer(BearerAuthorizer {
                            shared: Arc::clone(&shared),
                        }),
                );
                jsonrpc_router(handler)
            });
            by_token.insert(token.clone(), router.clone());
        }
        let agent_router = Router::new()
            .nest("/jsonrpc", jsonrpc_dispatch(by_token))
            .merge(agent_card_router(Arc::new(StaticAgentCard::new(card))));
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

/// 校验 `infer.agents` 里的 `default` 标记：最多一个智能体为 true。
///
/// 根路径 `/.well-known/agent-card.json` 只能指向一张卡片。两个都标
/// `default = true` 时如果静默选后者，写错配置的人只会看到不符合预期的根卡片。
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

    // 自调用：卡片指向本智能体自己，按主体各建一个，带那个主体自己的
    // token，子任务就以它的身份执行。默认关闭。
    let mut self_tools = HashMap::new();
    if spec.allow_self {
        let self_base = format!("{base}/agents/{id}");
        let taken: HashSet<String> = toolbox
            .tools()
            .iter()
            .map(|tool| tool.name().as_str().to_string())
            .collect();
        let name = A2aCardBuilder::new(card.clone())
            .allow_self(true)
            .self_url(self_base.clone())
            .unique_name(&taken);
        for (principal, token) in principal_tokens(&shared.tokens) {
            let tool = A2aCardBuilder::new(card.clone())
                .allow_self(true)
                .self_url(self_base.clone())
                .bearer_token(token)
                .name(name.clone())
                .build()
                .await?;
            self_tools.insert(principal, tool);
        }
    }

    let tools = toolbox.into_tools();
    let system_prompt = if spec.system_prompt.trim().is_empty() {
        let mut listed = tools.clone();
        listed.extend(self_tools.values().next().cloned());
        default_prompt(spec, &id, &listed)
    } else {
        spec.system_prompt.clone()
    };

    Ok(AgentRuntime {
        id,
        card,
        model,
        tools,
        self_tools,
        system_prompt,
        temperature: spec.temperature,
    })
}

/// 每个主体一个 token：同一个主体有多个 token 时取字典序最小的那个，结果稳定。
fn principal_tokens(tokens: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut pairs: Vec<(&str, &str)> = tokens
        .iter()
        .map(|(token, principal)| (principal.as_str(), token.as_str()))
        .collect();
    pairs.sort();
    let mut chosen: Vec<(String, String)> = Vec::new();
    for (principal, token) in pairs {
        if chosen.iter().any(|(seen, _)| seen == principal) {
            continue;
        }
        chosen.push((principal.to_string(), token.to_string()));
    }
    chosen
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
        // 卡片声明了 bearer scheme，就要在顶层也要求它，客户端才知道怎么带凭据。
        security_requirements: Some(vec![SecurityRequirement::from([(
            "bearer".to_string(),
            Vec::new(),
        )])]),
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

/// 把 JSON-RPC 请求按 bearer token 分发给对应主体的官方路由。
///
/// 分发只是路由：隔离靠的是每个主体自己那套 handler 与 TaskStore，
/// 以及 handler 里的 [`BearerAuthorizer`]。token 无效时直接拒绝，不进任何 handler。
fn jsonrpc_dispatch(by_token: HashMap<String, Router>) -> Router {
    Router::new()
        .route("/", post(dispatch_jsonrpc))
        .with_state(Arc::new(by_token))
}

async fn dispatch_jsonrpc(
    State(by_token): State<Arc<HashMap<String, Router>>>,
    request: Request,
) -> Response {
    let Some(token) = bearer_token(request.headers()) else {
        return unauthorized();
    };
    let Some(router) = by_token.get(token) else {
        return unauthorized();
    };
    // 上层 nest 已经把 `/jsonrpc` 前缀从 URI 上剥掉，主体路由里的 `/` 能直接匹配。
    match router.clone().oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

/// 无效或缺失 token 的统一回复。
fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, "bearer token 无效").into_response()
}

/// 从请求头里取出 `Authorization: Bearer <token>` 的 token。
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let header = headers.get("authorization")?.to_str().ok()?;
    parse_bearer(header)
}

/// 解析 `Bearer <token>`，scheme 不区分大小写。
///
/// 路由分发与执行器认主体都走这一个解析。
pub(crate) fn parse_bearer(header: &str) -> Option<&str> {
    let (scheme, token) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

/// 校验 `Authorization: Bearer <token>`，并按任务归属拒绝跨主体访问。
struct BearerAuthorizer {
    shared: Arc<Shared>,
}

impl BearerAuthorizer {
    /// token 对应的主体名。
    fn principal<'a>(&'a self, token: &str) -> Result<&'a str, A2AError> {
        self.shared
            .tokens
            .get(token)
            .map(String::as_str)
            .ok_or_else(|| A2AError::invalid_request("bearer token 无效"))
    }

    /// 任务归属校验：`task_id` 已知时调用者必须是它的主体。
    ///
    /// 任务按主体已经分到各自的 TaskStore，这里再按 `task_id` 查一次归属，
    /// 是防止以后有人把分区改成共享存储时又漏出去。别的主体的任务一律
    /// 报 `TASK_NOT_FOUND`，不复述「存在但不属于你」。
    fn check_owner(&self, principal: &str, task_id: Option<&str>) -> Result<(), A2AError> {
        let Some(task_id) = task_id else {
            return Ok(());
        };
        let owner = self
            .shared
            .task_owners
            .lock()
            .expect("任务归属表锁被毒化")
            .get(task_id)
            .cloned();
        match owner {
            Some(owner) if owner != principal => Err(A2AError::task_not_found(task_id)),
            _ => Ok(()),
        }
    }
}

impl RequestAuthorizer for BearerAuthorizer {
    fn authorize(&self, params: &ServiceParams, task_id: Option<&str>) -> Result<(), A2AError> {
        let header = params
            .get("authorization")
            .and_then(|values| values.first())
            .ok_or_else(|| A2AError::invalid_request("缺少 Authorization 头"))?;
        let token = parse_bearer(header)
            .ok_or_else(|| A2AError::invalid_request("Authorization 头不是 bearer 凭据"))?;
        let principal = self.principal(token)?;
        self.check_owner(principal, task_id)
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
