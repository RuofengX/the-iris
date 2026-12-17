//! infer 服务端：按配置搭出卡片注册表、两个入口与共享状态。
//!
//! 两个入口共用同一套 A2A 路由，区别只在外面包的东西：
//!
//! - 本机 Unix 域套接字：不做鉴权，供 irish/khala 等本机客户端使用；
//! - 对外 HTTP（配置了 `http.listen` 才开启）：Bearer 鉴权、卡片增删改查
//!   （`/cards`），并给没自带 `iris.mcp` 的推理请求注入 boxes 沙箱工具。
//!
//! 路由布局（两个入口相同，base 由 `Config::base_url` 给出）：
//!
//! ```text
//! 卡片    = <base>/agents/<id>/.well-known/agent-card.json
//! JSONRPC = <base>/agents/<id>/jsonrpc
//! 根卡片  = <base>/.well-known/agent-card.json（指向标为 default 的智能体）
//! 健康检查 = <base>/healthz
//! ```
//!
//! 智能体由 [`Registry`] 在运行时管理：`/agents/<id>/...` 按 id 把请求交给该卡片自己
//! 的官方 `jsonrpc_router` / `agent_card_router`；卡片增删改查只对外 HTTP 入口开放。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use rig_core::tool::DynamicTool;
use serde_json::{Value, json};
use thiserror::Error;
use tower::ServiceExt;

use core::daemon::{SocketOptions, bind_unix_with, shutdown_signal};
use core::protocol::META_MCP;
use core::{McpConfig, McpServer, SessionStore};

use crate::cards::{CardError, ModelFactory, Registry, RegistryOptions, validate_agent_id};
use crate::config::{Config, InferAgent};
use crate::executor::Shared;

/// infer 启动或运行时的错误。
#[derive(Debug, Error)]
pub enum InferError {
    /// 配置不合法。
    #[error("配置错误: {0}")]
    Config(String),

    /// 会话数据库打不开。
    #[error("打开会话数据库失败: {0}")]
    Store(#[from] core::StoreError),

    /// 默认 MCP 连接失败。
    #[error("默认 MCP 出错: {0}")]
    Mcp(#[from] core::McpError),

    /// 卡片库或卡片构造失败。
    #[error("{0}")]
    Card(#[from] CardError),

    /// Unix 套接字绑定失败。
    #[error("绑定 Unix 套接字失败: {0}")]
    Socket(#[from] core::daemon::DaemonError),

    /// 对外 HTTP 监听绑定失败。
    #[error("监听 {addr} 失败: {source}")]
    Bind {
        /// 监听地址。
        addr: String,
        /// 原因。
        #[source]
        source: std::io::Error,
    },

    /// 服务运行出错。
    #[error("服务出错: {0}")]
    Serve(std::io::Error),
}

/// 构建好的 infer 服务。
pub struct InferServer {
    socket: PathBuf,
    uds: Router,
    http: Option<HttpEndpoint>,
}

struct HttpEndpoint {
    listen: String,
    router: Router,
}

impl InferServer {
    /// 服务监听的本机 Unix 套接字路径。
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// 本机 UDS 路由，测试可以直接拿它起服务。
    pub fn router(&self) -> Router {
        self.uds.clone()
    }

    /// 对外 HTTP 路由；没配 `http.listen` 时为 `None`。
    pub fn http_router(&self) -> Option<Router> {
        self.http.as_ref().map(|http| http.router.clone())
    }

    /// 对外 HTTP 监听地址；没开启时为 `None`。
    pub fn http_listen(&self) -> Option<&str> {
        self.http.as_ref().map(|http| http.listen.as_str())
    }

    /// 启动服务，收到 Ctrl-C 或 SIGTERM 时优雅退出。
    ///
    /// 套接字固定 `0660`，属组依赖父目录的 setgid 继承，不再做可调配置。
    pub async fn run(self) -> Result<(), InferError> {
        let tcp = match &self.http {
            Some(http) => Some((
                http.listen.clone(),
                tokio::net::TcpListener::bind(&http.listen)
                    .await
                    .map_err(|source| InferError::Bind {
                        addr: http.listen.clone(),
                        source,
                    })?,
            )),
            None => None,
        };
        let listener = bind_unix_with(
            &self.socket,
            SocketOptions {
                mode: 0o660,
                group: None,
            },
        )
        .await?;

        let uds = axum::serve(listener, self.uds.into_make_service())
            .with_graceful_shutdown(shutdown_signal("infer"));
        let Some(http) = self.http else {
            return uds.await.map_err(InferError::Serve);
        };
        let (_, tcp) = tcp.expect("开启了 HTTP 入口就有绑定好的监听");
        let http = axum::serve(tcp, http.router.into_make_service())
            .with_graceful_shutdown(shutdown_signal("infer"));
        tokio::select! {
            result = uds => result.map_err(InferError::Serve),
            result = http => result.map_err(InferError::Serve),
        }
    }
}

/// 终态任务记录在内存里保留多少条；只是内存回收，不是推理上限。
const TERMINAL_TASK_LIMIT: usize = 256;

/// 按配置构建服务。启动时允许一张卡片都没有（可以后续经对外 HTTP 的 `/cards`
/// 创建）；配置里的 `agents` 只在卡片库里缺该 id 时作为种子写入。
pub async fn build(config: &Config) -> Result<InferServer, InferError> {
    check_agents(&config.agents)?;
    let socket = config.socket_path();
    let store = SessionStore::open(config.db_path()).await?;
    let shared = Arc::new(Shared {
        store,
        lineage: Mutex::new(HashMap::new()),
        task_owners: Mutex::new(HashSet::new()),
        terminal_task_limit: Some(TERMINAL_TASK_LIMIT),
    });
    let tools = connect_default_mcp(config).await?;

    // 对外 HTTP 入口的 token 先读出来：配置不完整时不要在服务起来之后才发现。
    let auth = if config.http.listen.trim().is_empty() {
        None
    } else {
        if config.http.token_file.trim().is_empty() {
            return Err(InferError::Config(
                "开了对外 HTTP（IRIS_INFER__HTTP__LISTEN 非空）就必须配 IRIS_INFER__HTTP__TOKEN_FILE"
                    .to_string(),
            ));
        }
        let path = config.token_file_path();
        let token = std::fs::read_to_string(&path).map_err(|error| {
            InferError::Config(format!(
                "读对外 HTTP token 文件 {} 失败: {error}",
                path.display()
            ))
        })?;
        let token = token.trim().to_string();
        if token.is_empty() {
            return Err(InferError::Config(format!(
                "对外 HTTP token 文件 {} 是空的",
                path.display()
            )));
        }
        Some(Arc::new(ExternalAuth {
            token: token.into_bytes(),
            boxes: config.boxes_mcp(),
        }))
    };

    let model_config = config.clone();
    let model: ModelFactory = Arc::new(move |reference: &str| {
        model_config
            .build_model(reference)
            .map_err(|error| error.to_string())
    });
    let registry = Registry::open(RegistryOptions {
        store_path: config.cards_db_path(),
        seed: config.agents.clone(),
        base: config.base_url(),
        socket: socket.clone(),
        tools,
        model,
        shared,
    })
    .await?;

    let uds = agents_router(Arc::clone(&registry)).route("/healthz", get(|| async { "ok" }));
    let http = auth.map(|auth| HttpEndpoint {
        listen: config.http.listen.trim().to_string(),
        router: external_router(registry, auth),
    });
    Ok(InferServer { socket, uds, http })
}

/// 连接配置里的默认 MCP，取回工具供所有卡片共享。
async fn connect_default_mcp(config: &Config) -> Result<Vec<DynamicTool>, InferError> {
    let mut tools = Vec::new();
    for mcp in &config.default_mcp {
        let prefix = mcp.prefix_tools;
        let server = McpServer::connect(mcp.clone()).await?;
        tools.extend(server.tools(prefix).await?);
    }
    Ok(tools)
}

/// 所有卡片的动态路由（不含 `/healthz`）。
///
/// `/agents/{id}/...` 按 id 交给该卡片自己的单智能体路由：剩余路径原样转发，
/// 所以官方 `jsonrpc_router` 与 `agent_card_router` 不用重写。
pub fn agents_router(registry: Arc<Registry>) -> Router {
    Router::new()
        .route("/agents/{id}/{*rest}", any(dispatch))
        .route("/.well-known/agent-card.json", get(root_card))
        .with_state(registry)
}

/// 对外 HTTP 路由：卡片增删改查加同一套 A2A 路由，统一 Bearer 鉴权。
///
/// `/healthz` 不在这层鉴权里。
pub fn external_router(registry: Arc<Registry>, auth: Arc<ExternalAuth>) -> Router {
    Router::new()
        .route("/cards", get(list_cards).post(create_card))
        .route(
            "/cards/{id}",
            get(get_card).put(update_card).delete(delete_card),
        )
        .with_state(Arc::clone(&registry))
        .merge(agents_router(registry))
        .layer(middleware::from_fn_with_state(auth, guard))
        .route("/healthz", get(|| async { "ok" }))
}

/// 对外 HTTP 入口的鉴权与 boxes 注入。
pub struct ExternalAuth {
    /// Bearer token 的明文。
    token: Vec<u8>,
    /// 推理请求没自带 `iris.mcp` 时默认注入的 boxes 沙箱工具。
    boxes: Option<McpConfig>,
}

impl ExternalAuth {
    /// 用一个 token 与可选的 boxes MCP 配置建鉴权上下文。
    pub fn new(token: impl Into<String>, boxes: Option<McpConfig>) -> Self {
        Self {
            token: token.into().into_bytes(),
            boxes,
        }
    }
}

/// 验 Bearer token；过了就转给下游，有 boxes 配置时顺便注入 `iris.mcp`。
async fn guard(
    State(auth): State<Arc<ExternalAuth>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if !authorized(request.headers(), &auth.token) {
        let mut response = (StatusCode::UNAUTHORIZED, "需要 Bearer token").into_response();
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
        return response;
    }
    let Some(boxes) = &auth.boxes else {
        return next.run(request).await;
    };
    let Ok(boxes) = serde_json::to_value(boxes) else {
        return next.run(request).await;
    };
    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_REQUEST_BODY_BYTES).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, "请求体过大").into_response();
    };
    let body = match inject_boxes(&bytes, &boxes) {
        Some(rewritten) => Body::from(rewritten),
        None => Body::from(bytes),
    };
    next.run(Request::from_parts(parts, body)).await
}

/// 对外 HTTP 入口接受的请求体上限，与官方 JSON-RPC 绑定一致。
const MAX_REQUEST_BODY_BYTES: usize = a2a_server::jsonrpc::MAX_REQUEST_BODY_BYTES;

fn authorized(headers: &HeaderMap, token: &[u8]) -> bool {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some((scheme, credential)) = value.split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer") && constant_time_eq(credential.trim().as_bytes(), token)
}

/// 不提前退出的字节比较，避免用响应时间试探 token。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// 给 JSON-RPC 的 `SendMessage` / `SendStreamingMessage` 请求补上 boxes 的 `iris.mcp`。
///
/// 调用方已经在 `params.metadata` 里自带 `iris.mcp`、或者请求不是这两种方法时，
/// 返回 `None` 表示原样放行。
fn inject_boxes(body: &[u8], mcp: &Value) -> Option<Vec<u8>> {
    let mut value: Value = serde_json::from_slice(body).ok()?;
    let method = value.get("method")?.as_str()?;
    if method != a2a::jsonrpc::methods::SEND_MESSAGE
        && method != a2a::jsonrpc::methods::SEND_STREAMING_MESSAGE
    {
        return None;
    }
    let params = value.get_mut("params")?.as_object_mut()?;
    let metadata = params
        .entry("metadata")
        .or_insert_with(|| Value::Object(Default::default()));
    let map = metadata.as_object_mut()?;
    if map.contains_key(META_MCP) {
        return None;
    }
    map.insert(META_MCP.to_string(), json!([mcp]));
    serde_json::to_vec(&value).ok()
}

/// 按 id 把 `/agents/{id}/...` 交给该卡片自己的路由。
async fn dispatch(
    State(registry): State<Arc<Registry>>,
    AxumPath((id, rest)): AxumPath<(String, String)>,
    request: Request<Body>,
) -> Response {
    let Some(entry) = registry.entry(&id).await else {
        return (StatusCode::NOT_FOUND, "未知智能体").into_response();
    };
    let (mut parts, body) = request.into_parts();
    let target = match parts.uri.query() {
        Some(query) => format!("/{rest}?{query}"),
        None => format!("/{rest}"),
    };
    let Ok(uri) = target.parse::<Uri>() else {
        return (StatusCode::BAD_REQUEST, "路径不合法").into_response();
    };
    parts.uri = uri;
    match entry
        .router()
        .oneshot(Request::from_parts(parts, body))
        .await
    {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

/// 根卡片：当前默认智能体的卡片；一张卡片都没有时 404。
async fn root_card(State(registry): State<Arc<Registry>>) -> Response {
    match registry.default_card().await {
        Some(card) => (StatusCode::OK, Json(card)).into_response(),
        None => (StatusCode::NOT_FOUND, "没有可用卡片").into_response(),
    }
}

async fn list_cards(State(registry): State<Arc<Registry>>) -> Json<Vec<InferAgent>> {
    Json(registry.list().await)
}

async fn get_card(
    State(registry): State<Arc<Registry>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match registry.get(&id).await {
        Some(spec) => Json(spec).into_response(),
        None => card_error(CardError::NotFound(id)),
    }
}

async fn create_card(
    State(registry): State<Arc<Registry>>,
    Json(spec): Json<InferAgent>,
) -> Response {
    match registry.create(spec).await {
        Ok(spec) => (StatusCode::CREATED, Json(spec)).into_response(),
        Err(error) => card_error(error),
    }
}

async fn update_card(
    State(registry): State<Arc<Registry>>,
    AxumPath(id): AxumPath<String>,
    Json(spec): Json<InferAgent>,
) -> Response {
    match registry.update(&id, spec).await {
        Ok(spec) => Json(spec).into_response(),
        Err(error) => card_error(error),
    }
}

async fn delete_card(
    State(registry): State<Arc<Registry>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match registry.delete(&id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => card_error(error),
    }
}

fn card_error(error: CardError) -> Response {
    let status = match &error {
        CardError::Invalid(_) => StatusCode::BAD_REQUEST,
        CardError::NotFound(_) => StatusCode::NOT_FOUND,
        CardError::Conflict(_) => StatusCode::CONFLICT,
        CardError::Build(_) | CardError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json!({ "error": error.to_string() }))).into_response()
}

/// 校验配置里的智能体：id 合法且不重复，`default` 最多一个。
fn check_agents(agents: &[InferAgent]) -> Result<(), InferError> {
    let mut seen = HashSet::new();
    for spec in agents {
        let id = spec.id.trim();
        validate_agent_id(id).map_err(InferError::Config)?;
        if !seen.insert(id.to_string()) {
            return Err(InferError::Config(format!("智能体 id 重复: {id}")));
        }
    }
    check_defaults(agents)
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

#[cfg(test)]
mod tests {
    use super::{check_defaults, constant_time_eq, inject_boxes};
    use crate::config::InferAgent;
    use core::protocol::META_MCP;
    use serde_json::{Value, json};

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

    #[test]
    fn 常量时间比较只对相等字节返回真() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn 只给_send_类请求注入_boxes_且不覆盖自带的_iris_mcp() {
        let mcp = json!({"name": "boxes", "url": "http://localhost/tenants/iris/mcp"});
        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "SendMessage",
            "params": {"message": {"role": "ROLE_USER"}}
        }))
        .unwrap();
        let rewritten = inject_boxes(&body, &mcp).expect("应注入 boxes");
        let value: Value = serde_json::from_slice(&rewritten).unwrap();
        assert_eq!(
            value["params"]["metadata"][META_MCP],
            json!([{"name": "boxes", "url": "http://localhost/tenants/iris/mcp"}])
        );

        // 调用方自带 iris.mcp：不动它。
        let mut params = serde_json::Map::new();
        params.insert("message".to_string(), json!({}));
        params.insert(
            "metadata".to_string(),
            json!({ "iris.mcp": [{ "name": "own" }] }),
        );
        let own = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "SendStreamingMessage",
            "params": params
        }))
        .unwrap();
        assert!(inject_boxes(&own, &mcp).is_none());

        // 其他方法与非法请求体：原样放行。
        let other = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "GetTask",
            "params": {"id": "t1"}
        }))
        .unwrap();
        assert!(inject_boxes(&other, &mcp).is_none());
        assert!(inject_boxes(b"not json", &mcp).is_none());
    }
}
