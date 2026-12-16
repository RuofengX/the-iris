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

use std::collections::{BTreeSet, HashMap, HashSet};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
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
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Extension, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::serve::IncomingStream;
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

    /// 监听地址或 Unix 套接字打不开。
    #[error("监听 {addr} 失败: {source}")]
    Bind {
        /// 监听的地址或套接字路径。
        addr: String,
        /// 失败原因。
        source: std::io::Error,
    },

    /// 服务运行出错。
    #[error("服务出错: {0}")]
    Serve(std::io::Error),
}

/// Unix 套接字的监听参数。
pub struct SocketConfig {
    /// 套接字路径。
    pub path: PathBuf,
    /// 文件权限位。
    pub mode: u32,
    /// 属组 gid；`None` 表示不改组。
    pub group: Option<u32>,
}

/// 构建好的 infer 服务。
pub struct InferServer {
    router: Router,
    listen: String,
    socket: Option<SocketConfig>,
}

impl InferServer {
    /// 服务对外监听的 TCP 地址。
    pub fn listen(&self) -> &str {
        &self.listen
    }

    /// 服务监听的 Unix 套接字路径；没配置时为 `None`。
    pub fn socket_path(&self) -> Option<&Path> {
        self.socket.as_ref().map(|socket| socket.path.as_path())
    }

    /// 服务路由，测试可以直接拿它起服务。
    pub fn router(&self) -> Router {
        self.router.clone()
    }

    /// 启动服务，收到 Ctrl-C 或 SIGTERM 时优雅退出。
    ///
    /// TCP 与 Unix 套接字（配了路径时）同时监听同一套路由。
    pub async fn run(self) -> Result<(), InferError> {
        let listener = tokio::net::TcpListener::bind(&self.listen)
            .await
            .map_err(|source| InferError::Bind {
                addr: self.listen.clone(),
                source,
            })?;
        let tcp = axum::serve(
            listener,
            self.router
                .clone()
                .into_make_service_with_connect_info::<PeerUid>(),
        );
        let Some(socket) = self.socket else {
            return tcp
                .with_graceful_shutdown(shutdown_signal())
                .await
                .map_err(InferError::Serve);
        };
        let unix = bind_socket(&socket.path, socket.mode, socket.group).await?;
        let uds = axum::serve(
            unix,
            self.router.into_make_service_with_connect_info::<PeerUid>(),
        );
        let (stop, wait) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            shutdown_signal().await;
            let _ = stop.send(true);
        });
        let tcp = tcp.with_graceful_shutdown(wait_shutdown(wait.clone()));
        let uds = uds.with_graceful_shutdown(wait_shutdown(wait));
        tokio::try_join!(tcp, uds)
            .map(|_| ())
            .map_err(InferError::Serve)
    }
}

async fn wait_shutdown(mut wait: tokio::sync::watch::Receiver<bool>) {
    let _ = wait.wait_for(|stopped| *stopped).await;
}

/// 连接的 peer uid（Unix 套接字上由 `SO_PEERCRED` 取到；TCP 时为 `None`）。
#[derive(Clone, Copy, Debug)]
pub struct PeerUid(pub Option<u32>);

impl PeerUid {
    /// peer uid；不是 Unix 套接字连接时为 `None`。
    pub fn uid(self) -> Option<u32> {
        self.0
    }
}

impl Connected<IncomingStream<'_, tokio::net::TcpListener>> for PeerUid {
    fn connect_info(_stream: IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        Self(None)
    }
}

impl Connected<IncomingStream<'_, tokio::net::UnixListener>> for PeerUid {
    fn connect_info(stream: IncomingStream<'_, tokio::net::UnixListener>) -> Self {
        Self(stream.io().peer_cred().ok().map(|cred| cred.uid()))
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
    let mut uids = HashMap::new();
    for client in &infer.clients {
        let name = client.name.trim();
        if name.is_empty() {
            return Err(InferError::Config(
                "infer.clients 里的 name 不能为空".to_string(),
            ));
        }
        if let Some(token) = client.token() {
            if tokens.insert(token, name.to_string()).is_some() {
                return Err(InferError::Config(format!(
                    "客户端 {name} 的 token 与另一个客户端重复"
                )));
            }
        } else if client.uids.is_empty() {
            return Err(InferError::Config(format!(
                "客户端 {name} 没有读到 token（检查 token_file 或 token_env），也没有配置 uids"
            )));
        }
        for &uid in &client.uids {
            if uids.insert(uid, name.to_string()).is_some() {
                return Err(InferError::Config(format!(
                    "客户端 {name} 的 uid {uid} 与另一个客户端重复"
                )));
            }
        }
    }
    if infer.clients.is_empty() {
        return Err(InferError::Config(
            "infer.clients 为空：至少配置一个客户端（bearer token 或 uids）".to_string(),
        ));
    }
    let socket = socket_config(infer)?;

    let store = SessionStore::open(infer.db_path()).await?;
    let shared = Arc::new(Shared {
        store,
        tokens,
        uids,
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

    let mut server = assemble(shared, runtimes, default_card, infer.listen.clone());
    server.socket = socket;
    Ok(server)
}

/// 按配置得出 Unix 套接字监听参数；没配路径时为 `None`。
fn socket_config(config: &Config) -> Result<Option<SocketConfig>, InferError> {
    let mode = crate::config::parse_octal_mode(&config.socket_mode).ok_or_else(|| {
        InferError::Config(format!(
            "infer.socket_mode 不是合法的八进制权限（如 0660）: {:?}",
            config.socket_mode
        ))
    })?;
    let group = match config.socket_group.trim() {
        "" => None,
        name => Some(crate::config::resolve_group(name).ok_or_else(|| {
            InferError::Config(format!("infer.socket_group 不存在或无法解析: {name}"))
        })?),
    };
    let Some(path) = config.socket_path() else {
        return Ok(None);
    };
    Ok(Some(SocketConfig { path, mode, group }))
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
        // 同一个主体的多个 token、多个 uid 都共用一套。
        let principals: BTreeSet<String> = shared
            .tokens
            .values()
            .cloned()
            .chain(shared.uids.values().cloned())
            .collect();
        let mut per_principal: HashMap<String, Router> = HashMap::new();
        for principal in &principals {
            let executor =
                InferExecutor::new(Arc::clone(&runtime), Arc::clone(&shared), principal.clone());
            let handler = Arc::new(
                DefaultRequestHandler::new(executor, InMemoryTaskStore::new())
                    .with_capabilities(card.capabilities.clone())
                    .with_authorizer(PrincipalAuthorizer {
                        shared: Arc::clone(&shared),
                        principal: principal.clone(),
                    }),
            );
            per_principal.insert(principal.clone(), jsonrpc_router(handler));
        }
        let by_token: HashMap<String, Router> = shared
            .tokens
            .iter()
            .map(|(token, principal)| (token.clone(), per_principal[principal].clone()))
            .collect();
        let by_uid: HashMap<u32, Router> = shared
            .uids
            .iter()
            .map(|(uid, principal)| (*uid, per_principal[principal].clone()))
            .collect();
        let agent_router = Router::new()
            .nest("/jsonrpc", jsonrpc_dispatch(by_token, by_uid))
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
        socket: None,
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

/// 内部请求头：分发层在 UDS 上把 `SO_PEERCRED` 的 uid 填进来，handler 里的
/// authorizer 据此复核身份。客户端自带的同名头在分发层无条件删掉，TCP 请求
/// 永远到不了带了该头的 handler。
const PEER_UID_HEADER: &str = "x-iris-peer-uid";

struct DispatchState {
    by_token: HashMap<String, Router>,
    by_uid: HashMap<u32, Router>,
}

/// 把 JSON-RPC 请求按凭据分发给对应主体的官方路由。
///
/// UDS 连接按 `SO_PEERCRED` 的 peer uid 找主体，TCP 连接按 bearer token 找主体。
/// 分发只是路由：隔离靠的是每个主体自己那套 handler 与 TaskStore，以及
/// handler 里的 [`PrincipalAuthorizer`]。凭据无效时直接拒绝，不进任何 handler。
fn jsonrpc_dispatch(by_token: HashMap<String, Router>, by_uid: HashMap<u32, Router>) -> Router {
    Router::new()
        .route("/", post(dispatch_jsonrpc))
        .with_state(Arc::new(DispatchState { by_token, by_uid }))
}

async fn dispatch_jsonrpc(
    State(state): State<Arc<DispatchState>>,
    connect: Option<Extension<ConnectInfo<PeerUid>>>,
    mut request: Request,
) -> Response {
    // 客户端自带的内部头一律丢弃，只信分发层自己填的值。
    request.headers_mut().remove(PEER_UID_HEADER);
    let peer_uid = connect.and_then(|Extension(ConnectInfo(peer))| peer.uid());
    let router = match peer_uid {
        Some(uid) => {
            let Some(router) = state.by_uid.get(&uid) else {
                return forbidden();
            };
            // UDS 上主体只由 peer uid 决定，不认客户端带的 bearer。
            request.headers_mut().remove("authorization");
            request.headers_mut().insert(
                HeaderName::from_static(PEER_UID_HEADER),
                HeaderValue::from_str(&uid.to_string()).expect("uid 是十进制数字"),
            );
            router.clone()
        }
        None => {
            let Some(token) = bearer_token(request.headers()) else {
                return unauthorized();
            };
            let Some(router) = state.by_token.get(token) else {
                return unauthorized();
            };
            router.clone()
        }
    };
    // 上层 nest 已经把 `/jsonrpc` 前缀从 URI 上剥掉，主体路由里的 `/` 能直接匹配。
    match router.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

/// 无效或缺失 token 的统一回复。
fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, "bearer token 无效").into_response()
}

/// UDS 上 peer uid 没有对应客户端的统一回复。
fn forbidden() -> Response {
    (StatusCode::FORBIDDEN, "peer uid 未授权").into_response()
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

/// 按请求凭据识别主体，并按任务归属拒绝跨主体访问。
///
/// TCP 请求校验 `Authorization: Bearer <token>`；UDS 请求（分发层填了
/// [`PEER_UID_HEADER`]）复核该 uid 确实映射到本 handler 的主体。识别出的主体还
/// 必须等于本 handler 的主体。
struct PrincipalAuthorizer {
    shared: Arc<Shared>,
    principal: String,
}

impl PrincipalAuthorizer {
    /// 从请求参数识别主体名。
    fn principal(&self, params: &ServiceParams) -> Result<String, A2AError> {
        if let Some(uid) = params
            .get(PEER_UID_HEADER)
            .and_then(|values| values.first())
            .and_then(|value| value.parse::<u32>().ok())
        {
            return match self.shared.uids.get(&uid) {
                Some(principal) if principal == &self.principal => Ok(principal.clone()),
                _ => Err(A2AError::invalid_request("peer uid 未授权")),
            };
        }
        let header = params
            .get("authorization")
            .and_then(|values| values.first())
            .ok_or_else(|| A2AError::invalid_request("缺少 Authorization 头"))?;
        let token = parse_bearer(header)
            .ok_or_else(|| A2AError::invalid_request("Authorization 头不是 bearer 凭据"))?;
        match self.shared.tokens.get(token) {
            Some(principal) if principal == &self.principal => Ok(principal.clone()),
            _ => Err(A2AError::invalid_request("bearer token 无效")),
        }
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

impl RequestAuthorizer for PrincipalAuthorizer {
    fn authorize(&self, params: &ServiceParams, task_id: Option<&str>) -> Result<(), A2AError> {
        let principal = self.principal(params)?;
        self.check_owner(&principal, task_id)
    }
}

/// 绑定 Unix 域套接字：建父目录、清理上次遗留的套接字，再按选项设置属组与权限。
///
/// 路径上已有活着的服务时不抢占；已有普通文件或目录时不删用户文件。
pub async fn bind_socket(
    path: &Path,
    mode: u32,
    group: Option<u32>,
) -> Result<tokio::net::UnixListener, InferError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| bind_error(path, source))?;
    }

    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(bind_error(
                    path,
                    std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "路径已存在且不是套接字",
                    ),
                ));
            }
            match tokio::net::UnixStream::connect(path).await {
                Ok(_) => {
                    return Err(bind_error(
                        path,
                        std::io::Error::new(
                            std::io::ErrorKind::AddrInUse,
                            "套接字已被另一个进程监听",
                        ),
                    ));
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    match tokio::fs::remove_file(path).await {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(source) => return Err(bind_error(path, source)),
                    }
                }
                Err(source) => return Err(bind_error(path, source)),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => return Err(bind_error(path, source)),
    }

    let listener =
        tokio::net::UnixListener::bind(path).map_err(|source| bind_error(path, source))?;
    if let Err(source) = apply_socket_permissions(path, mode, group) {
        let _ = tokio::fs::remove_file(path).await;
        return Err(bind_error(path, source));
    }
    Ok(listener)
}

/// 先 chown 再 chmod，避免 chown 清掉权限位。
fn apply_socket_permissions(path: &Path, mode: u32, group: Option<u32>) -> std::io::Result<()> {
    if let Some(gid) = group {
        std::os::unix::fs::chown(path, None, Some(gid))?;
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

fn bind_error(path: &Path, source: std::io::Error) -> InferError {
    InferError::Bind {
        addr: path.display().to_string(),
        source,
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
