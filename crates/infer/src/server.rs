//! infer 服务端：按配置搭出卡片注册表、两个入口与共享状态。
//!
//! 两个入口共用同一套 A2A 路由，区别只在外面包的东西：
//!
//! - 本机 Unix 域套接字：不做鉴权，供 irish/khala 等本机客户端使用；
//! - 对外 HTTP（配置了 `http.listen` 才开启）：Bearer 鉴权、卡片增删改查
//!   （`/cards`），并给没自带 `iris.mcp` 的推理请求注入 boxes 沙箱工具。
//!
//! 两个入口各自从可信来源算出调用主体，写进 [`PRINCIPAL_HEADER`] 再交给执行器
//! （见 [`dispatch`]）：本机套接字用连接方 `SO_PEERCRED` 的 uid（由 axum 的
//! `ConnectInfo` 直接从监听套接字读），对外 HTTP 用 Bearer token 的摘要。客户端
//! 自己送的同一个头在转发前就被清掉，伪造不了。
//!
//! 安全边界（设计如此，不做白名单）：本机套接字不做鉴权，对外 HTTP 只有一个
//! token；能连上任一入口的调用方就等同于 `iris-infer` 进程本身，包括让这个进程
//! 向任意可达的 HTTP 服务发请求并带任意请求头。
//!
//! 路由布局（两个入口相同，base 由 `Config::base_url` 给出）：
//!
//! ```text
//! 卡片    = <base>/agents/<id>/.well-known/agent-card.json
//! JSONRPC = <base>/agents/<id>/jsonrpc
//! REST    = <base>/agents/<id>/rest（官方 HTTP+JSON 绑定：/message:send、/tasks/{id} 等）
//! 根卡片  = <base>/.well-known/agent-card.json（指向标为 default 的智能体）
//! 健康检查 = <base>/healthz
//! ```
//!
//! 智能体由 [`Registry`] 在运行时管理：`/agents/<id>/...` 按 id 把请求交给该卡片自己
//! 的官方 `jsonrpc_router` / `rest::rest_router` / `agent_card_router`；卡片增删改查
//! 只对外 HTTP 入口开放。建卡时单个卡片自带的 `mcp` 连不上或列工具失败只记警告
//! 并跳过，不阻断整张卡片创建。
//!
//! 嵌入模式（infer 跑在宿主进程自己的 tokio 运行时里，例如 `iris-app`）：
//! 宿主用 [`crate::config::Config::into_embedded`] 注入内存里的 token 与 boxes MCP
//! 配置，[`build`] 照常建出服务，然后按宿主的需要选启动方式：
//!
//! - [`InferServer::serve_tcp`]：只提供对外 HTTP，监听器由宿主自己绑好（回环端口）
//!   传进来；不绑也不删本机 Unix 域套接字；
//! - [`InferServer::run_with_shutdown`]：与 [`InferServer::run`] 一样本机 UDS 与
//!   （可选的）对外 HTTP 都绑，只是把 Ctrl-C/SIGTERM 换成调用方给的 shutdown
//!   future（例如宿主应用退出时触发）；khala 也跑在宿主进程里、通过
//!   `IRIS_KHALA__A2A__SOCKET` 连 infer 的 UDS 时就用这个。
//!
//! 两种方式的主体规则不变：对外入口用 token 摘要，本机 UDS 用连接方 uid。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Path as AxumPath, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use futures::future::FutureExt;
use rig_core::tool::DynamicTool;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tower::ServiceExt;

#[cfg(unix)]
use core::daemon::shutdown_signal;
#[cfg(unix)]
use core::daemon::{SocketOptions, bind_unix_with};
use core::protocol::META_MCP;
use core::{McpConfig, McpServer, SessionStore};

use crate::cards::{CardError, ModelFactory, Registry, RegistryOptions, validate_agent_id};
use crate::config::{Config, InferAgent};
use crate::executor::{PRINCIPAL_HEADER, Shared};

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
    #[cfg(unix)]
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
///
/// 两个入口的总边界：能连上任一入口的调用方就等同于 `iris-infer` 进程本身——
/// 它可以按请求指定任意 HTTP MCP（任意 host 与任意请求头），所以不要把这个进程
/// 暴露给不受信任的调用方。
pub struct InferServer {
    socket: PathBuf,
    uds: Router,
    http: Option<HttpEndpoint>,
}

/// 连接方进程的 Unix 用户 id（来自 `SO_PEERCRED`），用作本机入口的调用主体。
///
/// 值由 axum 的 `ConnectInfo` 直接从监听套接字读，看不到 URL 也看不到请求头；
/// 读不到时归到固定名，与任何真实 uid 的主体空间互不串。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerUid(pub Option<u32>);

#[cfg(unix)]
impl Connected<axum::serve::IncomingStream<'_, tokio::net::UnixListener>> for PeerUid {
    fn connect_info(stream: axum::serve::IncomingStream<'_, tokio::net::UnixListener>) -> Self {
        Self(stream.io().peer_cred().ok().map(|cred| cred.uid()))
    }
}

/// 非 Unix（Windows）没有 Unix 域套接字。
///
/// 宿主自己绑回环 `TcpListener` 用 [`uds_router`] 跑本机内部入口，并用
/// `into_make_service_with_connect_info::<PeerUid>()` 起服务；这里返回
/// `PeerUid(None)`（TCP 上没有 peer uid），主体落到 `uid:unknown`，与 UDS 入口
/// 的 `UdsOrigin` 标记与卡片视图一致。
#[cfg(not(unix))]
impl Connected<axum::serve::IncomingStream<'_, tokio::net::TcpListener>> for PeerUid {
    fn connect_info(_stream: axum::serve::IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        Self(None)
    }
}

/// 入口算出的调用主体，放在请求扩展里，由 [`dispatch`] 写进 [`PRINCIPAL_HEADER`]。
///
/// 公开可构造：宿主对端网关创建 `Principal::new("peer:<peer_id>")`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal(String);

impl Principal {
    /// 校验并构造主体：非空、无控制字符、长度不超过 128。
    pub fn new(raw: impl Into<String>) -> Result<Self, String> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("主体不能为空".to_string());
        }
        if trimmed.len() > 128 {
            return Err("主体长度不能超过 128".to_string());
        }
        if trimmed.chars().any(|ch| ch.is_control()) {
            return Err("主体不能包含控制字符".to_string());
        }
        Ok(Self(trimmed.to_string()))
    }

    /// 主体字符串。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Principal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 请求级 MCP 注入策略（门控入口用）。
#[derive(Debug, Clone)]
pub enum McpInjection {
    /// 保留客户端请求级的 `iris.mcp`（仅可信内部入口）。
    AllowClient,
    /// 不写：剥掉外部值后不注入新的。
    Deny,
    /// 服务端按当前会话上下文算出的可信 MCP 列表。
    ReplaceWith(Vec<McpConfig>),
}

/// 门控对单次请求的准入决定。
#[derive(Debug, Clone)]
pub struct GateDecision {
    /// 调用主体（已认证）。
    pub principal: Principal,
    /// 允许访问的卡片集合；`None` 不按集合过滤本地卡（可信内部入口）。
    pub allowed_cards: Option<std::collections::BTreeSet<String>>,
    /// 请求级 `iris.mcp` 的处理方式。
    pub mcp_injection: McpInjection,
    /// 是否允许本请求携带 `iris.parent_task_id`。
    pub allow_parent_task_id: bool,
    /// 本作用域是否允许 `delegate` 与 `allow_self`。
    pub scope_allow_delegate: bool,
}

/// 门控：根据已认证请求给出准入决定。
#[async_trait::async_trait]
pub trait AgentAccessGate: Send + Sync {
    /// 根据请求（扩展里可能有网关已放入的 [`Principal`]、也可能要看头）给出
    /// 决定；`None` 表示拒绝（401）。
    async fn decide(&self, request: &Request<Body>) -> Option<GateDecision>;
}

/// 本机入口的主体名：`uid:<n>`；读不到 peer 凭据时是 `uid:unknown`。
fn uid_principal(peer: Option<PeerUid>) -> Principal {
    Principal(match peer.and_then(|peer| peer.0) {
        Some(uid) => format!("uid:{uid}"),
        None => "uid:unknown".to_string(),
    })
}

/// 取进程的有效用户 id（POSIX `geteuid`）。
///
/// infer 没有直接依赖 libc，只为这一个稳定 ABI 函数声明外部符号，不为其改
/// workspace 依赖。
#[cfg(unix)]
pub(crate) fn own_uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

/// infer 自己在本机 UDS 上的主体名（`uid:<自己的 euid>`）。
///
/// 本机入口上 peer uid 等于它的连接方只能是 infer 进程自己（单进程）；执行器把
/// 这类请求当内部调用：自调用工具能引用任何父任务、子任务主体继承父任务主体，也
/// 能取消/读取这些任务（见 [`crate::executor`]）。
pub(crate) fn self_principal() -> String {
    #[cfg(unix)]
    {
        uid_principal(Some(PeerUid(Some(own_uid())))).0
    }
    #[cfg(not(unix))]
    {
        "uid:unknown".to_string()
    }
}

/// 对外 HTTP 入口的主体名：token 的摘要。
///
/// 只有一个 token，所以对外入口只有一个主体；用摘要而不是明文，是为了不让
/// 主体名（会出现在会话键与错误文本里）带出 token。
fn token_principal(token: &[u8]) -> Principal {
    let digest = Sha256::digest(token);
    Principal(format!("token:{}", hex::encode(&digest[..8])))
}

/// 对外 HTTP 入口的 Bearer token 对应的主体名（`token:<sha256 前 8 字节 hex>`）。
///
/// 与推理请求走对外入口（带同一个 token）时的主体一字不差：宿主用它算出会话键
/// （`infer::session_key`）去只读读取 `SessionStore` 里的原生上下文。
pub fn local_principal_for_token(token: &str) -> String {
    token_principal(token.as_bytes()).0
}

/// 等退出信号：Ctrl-C（Unix 还等 SIGTERM）。`label` 是日志里的进程名。
///
/// `core::daemon::shutdown_signal` 只在 Unix 提供（`core::daemon` 整体挂了
/// `#[cfg(unix)]`），非 Unix 在这里用本地的小实现。
#[cfg(unix)]
async fn wait_exit_signal(label: &str) {
    shutdown_signal(label).await;
}

#[cfg(not(unix))]
async fn wait_exit_signal(label: &str) {
    if let Err(error) = tokio::signal::ctrl_c().await {
        eprintln!("{label}：监听 Ctrl-C 失败：{error}");
        std::future::pending::<()>().await;
    }
}

/// 本机入口中间件：把连接方的 uid 记进请求扩展。
async fn uds_principal(mut request: Request<Body>, next: Next) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<PeerUid>>()
        .map(|info| info.0);
    request.extensions_mut().insert(uid_principal(peer));
    request.extensions_mut().insert(UdsOrigin);
    next.run(request).await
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

    /// 对外 HTTP 路由；没开启对外入口时为 `None`。
    pub fn http_router(&self) -> Option<Router> {
        self.http.as_ref().map(|http| http.router.clone())
    }

    /// 对外 HTTP 监听地址；没开启对外入口或没给监听地址（嵌入模式由宿主自己绑）
    /// 时为 `None`。
    pub fn http_listen(&self) -> Option<&str> {
        self.http
            .as_ref()
            .map(|http| http.listen.as_str())
            .filter(|listen| !listen.is_empty())
    }

    /// 启动服务，收到 Ctrl-C 或 SIGTERM 时优雅退出，并删掉自己绑的 UDS 文件
    /// （与 khala / boxes 一致，不留死套接字）。
    ///
    /// 套接字固定 `0660`，属组依赖父目录的 setgid 继承，不再做可调配置。
    ///
    /// 本机入口必须带 `ConnectInfo<PeerUid>` 起服务，否则取不到调用方的 uid，
    /// 所有本机请求会落到同一个 `uid:unknown` 主体。
    pub async fn run(self) -> Result<(), InferError> {
        self.serve(None, true, wait_exit_signal("infer")).await
    }

    /// 与 [`InferServer::run`] 相同（绑本机 UDS，开启了对外入口时再绑 `http.listen`），
    /// 但不装信号处理：`shutdown` 到时优雅退出，并删掉自己绑的 UDS 文件。
    ///
    /// 嵌入模式用这个：宿主在自己的 tokio 运行时里跑 infer，应用退出时用这个 future
    /// 收掉它；khala 也在宿主进程里时，卡片自调用与 `IRIS_KHALA__A2A__SOCKET` 都靠
    /// 这条 UDS。对外端口要自己先定（用 [`InferServer::run_on`] 可以把宿主绑好的
    /// 监听器交给它）。
    ///
    /// `shutdown` 要求 `'static`：axum 的 `with_graceful_shutdown` 的硬要求；
    /// 宿主通常传 `CancellationToken::cancelled_owned()` 或 `move` 进一个通道的 future。
    ///
    /// 开了对外入口但 `http.listen` 为空时报 [`InferError::Config`]：没有地址就没法绑。
    pub async fn run_with_shutdown(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), InferError> {
        self.serve(None, true, shutdown).await
    }

    /// 同 [`InferServer::run_with_shutdown`]，但对外 HTTP 的监听器由宿主自己绑好
    /// 传进来（宿主自己申请回环端口，才能把端口号告诉客户端）；仍然绑本机 UDS。
    ///
    /// 没开启对外入口（没 token）时报 [`InferError::Config`]。
    pub async fn run_on(
        self,
        listener: tokio::net::TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), InferError> {
        self.serve(Some(listener), true, shutdown).await
    }

    /// 在已有的 TCP 监听上只提供对外 HTTP 入口（Bearer 鉴权、`/cards`、boxes 注入）。
    ///
    /// 用于把 infer 嵌进宿主进程：宿主自己申请回环端口、自己持有 shutdown（应用退出
    /// 时触发）。不绑也不删本机 Unix 域套接字（要同时提供本机 UDS 就用
    /// [`InferServer::run_on`]）。
    ///
    /// 主体仍用 token 摘要（[`token_principal`]），与 [`InferServer::run`] 一致。
    /// `build` 时没有开启对外入口（既没 `http.listen` 也没注入 token）时报
    /// [`InferError::Config`]。
    pub async fn serve_tcp(
        self,
        listener: tokio::net::TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), InferError> {
        self.serve(Some(listener), false, shutdown).await
    }

    /// 只绑定并服务本机 UDS（`0660`、带 `ConnectInfo<PeerUid>`、退出删套接字）。
    ///
    /// 不要求 `http.listen` 非空，也不开对外 HTTP 入口：嵌入宿主用它跑内部
    /// 委派与 `allow_self`。
    #[cfg(unix)]
    pub async fn serve_uds(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), InferError> {
        let InferServer { socket, uds, .. } = self;
        let listener = bind_unix_with(
            &socket,
            SocketOptions {
                mode: 0o660,
                group: None,
            },
        )
        .await?;
        let result = axum::serve(
            listener,
            uds.into_make_service_with_connect_info::<PeerUid>(),
        )
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(InferError::Serve);
        match tokio::fs::remove_file(&socket).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("infer：删除套接字 {} 失败：{error}", socket.display()),
        }
        result
    }

    /// [`run`](Self::run) / [`run_with_shutdown`](Self::run_with_shutdown) /
    /// [`run_on`](Self::run_on) / [`serve_tcp`](Self::serve_tcp) 的共同实现。
    ///
    /// `tcp` 是宿主绑好的对外 HTTP 监听器；`None` 时按 `http.listen` 自己绑
    /// （没开对外入口就不绑）。`with_uds` 决定要不要绑本机 UDS（绑了就负责退出时删）。
    async fn serve(
        self,
        tcp: Option<tokio::net::TcpListener>,
        with_uds: bool,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), InferError> {
        let InferServer { socket, uds, http } = self;
        let http = match (http, tcp) {
            (Some(http), Some(listener)) => Some((http.router, listener)),
            (Some(http), None) => {
                let listen = http.listen.trim();
                if listen.is_empty() {
                    return Err(InferError::Config(
                        "开了对外 HTTP 入口但没有监听地址：请设 IRIS_INFER__HTTP__LISTEN；\
                         嵌入模式下由宿主绑监听器的，用 InferServer::serve_tcp 或 run_on"
                            .to_string(),
                    ));
                }
                let listener = tokio::net::TcpListener::bind(listen)
                    .await
                    .map_err(|source| InferError::Bind {
                        addr: listen.to_string(),
                        source,
                    })?;
                Some((http.router, listener))
            }
            (None, Some(_)) => {
                return Err(InferError::Config(
                    "没开启对外 HTTP 入口：嵌入模式下要给 Config 注入 token（Config::into_embedded）\
                     ，或设 IRIS_INFER__HTTP__LISTEN"
                        .to_string(),
                ));
            }
            (None, None) => None,
        };

        #[cfg(unix)]
        let uds_listener = if with_uds {
            Some(
                bind_unix_with(
                    &socket,
                    SocketOptions {
                        mode: 0o660,
                        group: None,
                    },
                )
                .await?,
            )
        } else {
            None
        };
        #[cfg(not(unix))]
        let uds_listener: Option<tokio::net::TcpListener> = None;
        #[cfg(not(unix))]
        let _ = (&socket, &uds, with_uds, &uds_listener);

        // 两个入口共用同一个 shutdown：`Shared` 让多个等待方共用一次完成。
        let shutdown = shutdown.fuse().shared();
        #[cfg(unix)]
        let uds: Option<
            std::pin::Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>,
        > = {
            let uds_shutdown = shutdown.clone();
            uds_listener.map(|listener| {
                Box::pin(async move {
                    axum::serve(
                        listener,
                        uds.into_make_service_with_connect_info::<PeerUid>(),
                    )
                    .with_graceful_shutdown(uds_shutdown)
                    .await
                })
                    as std::pin::Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>
            })
        };
        #[cfg(not(unix))]
        let uds: Option<
            std::pin::Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>,
        > = None;
        let http = http.map(|(router, listener)| {
            axum::serve(listener, router.into_make_service())
                .with_graceful_shutdown(shutdown.clone())
        });

        let result = match (uds, http) {
            (Some(uds), Some(http)) => tokio::select! {
                result = uds => result.map_err(InferError::Serve),
                result = http => result.map_err(InferError::Serve),
            },
            (Some(uds), None) => uds.await.map_err(InferError::Serve),
            (None, Some(http)) => http.await.map_err(InferError::Serve),
            (None, None) => Ok(()),
        };
        if with_uds {
            // 与 boxes / khala 一致：自己绑的套接字在退出时删掉，不留死文件。
            #[cfg(unix)]
            match tokio::fs::remove_file(&socket).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => eprintln!("infer：删除套接字 {} 失败：{error}", socket.display()),
            }
        }
        result
    }
}

/// 每个卡片视图保留多少条终态任务记录；只是记录回收，不是推理上限。
const TERMINAL_TASK_LIMIT: usize = 256;

/// 按配置构建服务。启动时允许一张卡片都没有（可以后续经对外 HTTP 的 `/cards`
/// 创建）；配置里的 `agents` 只在卡片库里缺该 id 时作为种子写入。
///
/// `IRIS_INFER__SOCKET` 为空串时用默认路径（`Config::socket_path`）：本机 UDS
/// 入口是必需的，没有关掉它的配置项，所以这里也不做空串检查。
pub async fn build(config: &Config) -> Result<InferServer, InferError> {
    check_agents(&config.agents)?;
    let socket = config.socket_path();
    let store = SessionStore::open(config.db_path()).await?;
    let shared = Arc::new(Shared::new(store, Some(TERMINAL_TASK_LIMIT)));
    let tools = connect_default_mcp(config).await?;

    // 对外 HTTP 入口的 token 先读出来：配置不完整时不要在服务起来之后才发现。
    let auth = http_auth(config)?;

    let model_config = config.clone();
    // 运行时 provider 槽：`/provider` 写它，模型工厂每次读它。
    let runtime_provider: Arc<std::sync::RwLock<Option<crate::cards::RuntimeProvider>>> =
        Arc::new(std::sync::RwLock::new(None));
    let provider_key_file = config
        .cards_db_path()
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.join("provider.key"))
        .unwrap_or_else(|| PathBuf::from("provider.key"));
    let model_runtime = Arc::clone(&runtime_provider);
    let model_key_file = provider_key_file.clone();
    let model: ModelFactory = Arc::new(move |reference: &str| {
        // 有运行时配置时优先：模型名与 base_url 来自 `/provider`，密钥来自 provider.key。
        let runtime = model_runtime
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        match runtime {
            Some(provider) if !provider.model.trim().is_empty() => {
                let mut resolved = model_config.provider.clone();
                if !provider.base_url.trim().is_empty() {
                    resolved.base_url = Some(provider.base_url.clone());
                }
                if model_key_file.is_file() {
                    resolved.api_key_file = Some(model_key_file.display().to_string());
                }
                // 命名 provider 表（`fast/chat` 之类）照旧生效。
                let providers = model_config.providers.clone();
                let reference = if reference.trim().is_empty() {
                    provider.model.clone()
                } else {
                    reference.to_string()
                };
                core::config::build_model(&resolved, &providers, &reference)
                    .map_err(|error| error.to_string())
            }
            _ => model_config
                .build_model(reference)
                .map_err(|error| error.to_string()),
        }
    });
    let registry = Registry::open_with_tasks(
        RegistryOptions {
            store_path: config.cards_db_path(),
            seed: config.agents.clone(),
            base: config.base_url(),
            socket: socket.clone(),
            tools,
            model,
            shared,
            provider_key_file,
            runtime_provider,
        },
        config.tasks_db_path(),
    )
    .await?;

    let uds = uds_router(Arc::clone(&registry));
    let http = auth.map(|auth| HttpEndpoint {
        listen: config.http.listen.trim().to_string(),
        router: external_router(registry, auth),
    });
    Ok(InferServer { socket, uds, http })
}

/// 按配置算出对外 HTTP 入口的鉴权；不开该入口时返回 `None`。
///
/// 对外入口开不开看两处：`http.listen`（本机 `run` 自己绑端口）与 `http.token`
/// （嵌入模式下宿主内存里的 token）。`http.token` 非空时即使没 `http.listen`
/// 也开：监听器由宿主绑好交给 [`InferServer::serve_tcp`]。只配了 `token_file`
/// 而没 `http.listen` 时不开（与旧行为一致：没有监听地址就不存在对外入口）。
///
/// token 优先读 `http.token_file`，为空时用内存里的 `http.token`。boxes 注入用
/// [`Config::boxes_mcp`]（内存里的 `http.boxes_mcp` 优先于 `http.boxes` 的套接字）。
fn http_auth(config: &Config) -> Result<Option<Arc<ExternalAuth>>, InferError> {
    let listen = config.http.listen.trim();
    let token_file = config.http.token_file.trim();
    let memory = config.http.token.trim();
    if listen.is_empty() && memory.is_empty() {
        return Ok(None);
    }
    let token = if !token_file.is_empty() {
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
        token
    } else if !memory.is_empty() {
        memory.to_string()
    } else {
        return Err(InferError::Config(
            "开了对外 HTTP（IRIS_INFER__HTTP__LISTEN 非空）就必须配 IRIS_INFER__HTTP__TOKEN_FILE\
             ，或在嵌入模式下用 Config::into_embedded 注入 token"
                .to_string(),
        ));
    };
    Ok(Some(Arc::new(ExternalAuth::new(token, config.boxes_mcp()))))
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

/// 请求扩展标记：这个请求来自本机入口（Unix 是 UDS，卡片地址基址用
/// `http://localhost`；非 Unix 是宿主的回环 TCP，基址用 `local_tcp_url`）。
#[derive(Debug, Clone, Copy)]
pub struct UdsOrigin;

/// 请求扩展：门控入口带入的准入决定（见 [`gated_agents_router`]）。
#[derive(Debug, Clone)]
struct GateContext {
    allowed_cards: Option<std::collections::BTreeSet<String>>,
    mcp_injection: McpInjection,
    allow_parent_task_id: bool,
    scope_allow_delegate: bool,
    public_base: String,
}

/// 本机 UDS 路由：全部卡片的 A2A 路由、健康检查，加上把连接方 uid 算成主体的
/// 中间件（见 [`uds_principal`]）。
///
/// 非 Unix（Windows）上宿主在回环 `TcpListener` 上跟同一份路由，配
/// `into_make_service_with_connect_info::<PeerUid>()`（见 [`PeerUid`]）。
pub fn uds_router(registry: Arc<Registry>) -> Router {
    agents_router(registry)
        .route("/healthz", get(|| async { "ok" }))
        .layer(middleware::from_fn(uds_principal))
}

/// 所有卡片的动态路由（不含 `/healthz`）。
///
/// `/agents/{id}/...` 按 id 交给该卡片自己的单智能体路由：剩余路径原样转发，
/// 所以官方 `jsonrpc_router`、`rest::rest_router` 与 `agent_card_router` 不用重写。
pub fn agents_router(registry: Arc<Registry>) -> Router {
    Router::new()
        .route("/agents", get(list_agents))
        .route(
            "/agents/{id}/.well-known/agent-card.json",
            get(serve_agent_card),
        )
        .route("/agents/{id}/{*rest}", any(dispatch))
        .route("/.well-known/agent-card.json", get(root_card))
        .with_state(registry)
}

/// `GET /agents`：列出当前入口可见的卡片（门控按 `allowed_cards` 过滤；默认全部本地卡）。
async fn list_agents(State(registry): State<Arc<Registry>>, request: Request<Body>) -> Response {
    let gate = request.extensions().get::<GateContext>().cloned();
    let uds = request.extensions().get::<UdsOrigin>().is_some();
    let mut cards = Vec::new();
    for spec in registry.list().await {
        if let Some(gate) = &gate
            && let Some(allowed) = &gate.allowed_cards
            && !allowed.contains(&spec.id)
        {
            continue;
        }
        cards.push(card_for(&registry, &spec, gate.as_ref(), uds));
    }
    Json(cards).into_response()
}

/// `GET /agents/{id}/.well-known/agent-card.json`：按入口基址与 ACL 返回单卡。
async fn serve_agent_card(
    State(registry): State<Arc<Registry>>,
    AxumPath(id): AxumPath<String>,
    request: Request<Body>,
) -> Response {
    let gate = request.extensions().get::<GateContext>().cloned();
    let uds = request.extensions().get::<UdsOrigin>().is_some();
    if let Some(gate) = &gate
        && let Some(allowed) = &gate.allowed_cards
        && !allowed.contains(&id)
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(spec) = registry.get(&id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    Json(card_for(&registry, &spec, gate.as_ref(), uds)).into_response()
}

/// 门控的 A2A 路由（供对端 HTTPS 入口复用）：按 `AgentAccessGate` 过滤卡片，
/// 入站 `iris.mcp` / 保留 metadata 统一在这里清洗，入口写入内部开关。
///
/// `public_base` 必须是规范化 base（纯 https origin，测试可用本机 loopback http），
/// 尾部 `/` 在这里去掉；非法时 panic（启动期配置错误）。
pub fn gated_agents_router(
    registry: Arc<Registry>,
    gate: Arc<dyn AgentAccessGate>,
    public_base: String,
) -> Router {
    let public_base = normalize_public_base(&public_base);
    let state = GatedState {
        registry,
        gate,
        public_base,
    };
    Router::new()
        .route("/agents", get(list_agents))
        .route(
            "/agents/{id}/.well-known/agent-card.json",
            get(serve_agent_card),
        )
        .route("/agents/{id}/{*rest}", any(dispatch))
        .route("/.well-known/agent-card.json", get(root_card))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            gated_middleware,
        ))
        .with_state(state.registry)
}

#[derive(Clone)]
struct GatedState {
    registry: Arc<Registry>,
    gate: Arc<dyn AgentAccessGate>,
    public_base: String,
}

fn normalize_public_base(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let url = url::Url::parse(trimmed).unwrap_or_else(|error| {
        panic!("public_base 不是合法 URL: {trimmed} ({error})");
    });
    assert!(
        url.username().is_empty() && url.password().is_none(),
        "public_base 不能带 userinfo"
    );
    assert!(url.query().is_none(), "public_base 不能带 query");
    assert!(url.fragment().is_none(), "public_base 不能带 fragment");
    let scheme = url.scheme();
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    assert!(
        scheme == "https" || (scheme == "http" && loopback),
        "public_base 必须是 https origin（测试可为本机 loopback http）: {trimmed}"
    );
    trimmed.to_string()
}

/// 门控中间件：调 `gate.decide`、清洗 metadata、写入请求扩展。
async fn gated_middleware(
    State(state): State<GatedState>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let decision = state.gate.decide(&request).await;
    let Some(decision) = decision else {
        let mut response = (StatusCode::UNAUTHORIZED, "未认证").into_response();
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
        return response;
    };
    let gate_context = GateContext {
        allowed_cards: decision.allowed_cards,
        mcp_injection: decision.mcp_injection,
        allow_parent_task_id: decision.allow_parent_task_id,
        scope_allow_delegate: decision.scope_allow_delegate,
        public_base: state.public_base.clone(),
    };
    request.extensions_mut().insert(decision.principal);
    request.extensions_mut().insert(gate_context);
    // 只在发消息类请求上统一重写 metadata；其它请求原样放行。
    let is_send = is_send_request(&request);
    if !is_send {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_REQUEST_BODY_BYTES).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, "请求体过大").into_response();
    };
    let body = match rewrite_metadata(&bytes, &parts) {
        Some(rewritten) => Body::from(rewritten),
        None => Body::from(bytes),
    };
    next.run(Request::from_parts(parts, body)).await
}

/// 请求是否是发消息类请求（JSON-RPC 的 Send* 或 REST 的 message:send/stream）。
fn is_send_request(request: &Request<Body>) -> bool {
    if request.extensions().get::<GateContext>().is_none()
        && request.extensions().get::<UdsOrigin>().is_none()
        && request.extensions().get::<Principal>().is_none()
    {
        return true;
    }
    let path = request.uri().path();
    if path.ends_with("/message:send")
        || path.ends_with("/message:stream")
        || path.ends_with("/message/send")
        || path.ends_with("/message/stream")
    {
        return true;
    }
    // JSON-RPC 一律 POST 到 /agents/<id>/jsonrpc；其它路径只在 body 里有 method 时处理。
    path.ends_with("/jsonrpc")
}

/// 从门控扩展里取请求级 metadata 改写结果；`None` 表示 body 不用改。
fn rewrite_metadata(body: &[u8], parts: &axum::http::request::Parts) -> Option<Vec<u8>> {
    let gate = parts.extensions.get::<GateContext>()?;
    let mut value: Value = serde_json::from_slice(body).ok()?;
    // JSON-RPC 请求：params 里有 message；REST：整个 body 就是 SendMessageRequest。
    let params: &mut serde_json::Map<String, Value> = if value.get("method").is_some() {
        let method = value.get("method")?.as_str()?;
        if method != a2a::jsonrpc::methods::SEND_MESSAGE
            && method != a2a::jsonrpc::methods::SEND_STREAMING_MESSAGE
        {
            return None;
        }
        value.get_mut("params")?.as_object_mut()?
    } else {
        value.as_object_mut()?
    };
    let message = params.entry("message").or_insert_with(|| json!({}));
    if let Some(message) = message.as_object_mut() {
        let empty = message
            .get("contextId")
            .and_then(Value::as_str)
            .is_none_or(|text| text.trim().is_empty());
        if empty {
            message.insert(
                "contextId".to_string(),
                json!(crate::delegate::new_trace_id()),
            );
        }
        if let Some(metadata) = message.get_mut("metadata").and_then(Value::as_object_mut) {
            sanitize_inbound_metadata(metadata);
        }
    }
    let request_metadata = params
        .entry("metadata")
        .or_insert_with(|| Value::Object(Default::default()));
    let request_metadata = request_metadata.as_object_mut()?;
    sanitize_inbound_metadata(request_metadata);
    match &gate.mcp_injection {
        McpInjection::AllowClient => {}
        McpInjection::Deny => {
            request_metadata.remove(META_MCP);
        }
        McpInjection::ReplaceWith(list) => match serde_json::to_value(list) {
            Ok(value) => {
                request_metadata.insert(META_MCP.to_string(), value);
            }
            Err(_) => {
                request_metadata.remove(META_MCP);
            }
        },
    }
    serde_json::to_vec(&value).ok()
}

/// 删除保留键：`iris.mcp`、`iris.parent_task_id`、`iris.usage`、`iris.system_instructions`、
/// `khala.*` 前缀，以及格式不合法的 `iris.trace_id`。
fn sanitize_inbound_metadata(metadata: &mut serde_json::Map<String, Value>) {
    metadata.remove(META_MCP);
    metadata.remove(core::protocol::META_PARENT_TASK_ID);
    metadata.remove(core::protocol::META_USAGE);
    metadata.remove(core::protocol::META_SYSTEM_INSTRUCTIONS);
    metadata.retain(|key, _| !key.starts_with("khala."));
    if let Some(trace) = metadata.get(core::protocol::META_TRACE_ID) {
        let valid = trace.as_str().is_some_and(crate::delegate::valid_trace_id);
        if !valid {
            metadata.remove(core::protocol::META_TRACE_ID);
        }
    }
}

/// 按入口基址生成 AgentCard：门控用 `public_base` 并声明 Bearer；本机入口用
/// `Registry::local_base`（Unix 是 `http://localhost`，非 Unix 是回环 TCP 基址）；
/// 其它用注册表自身的 base。
fn card_for(
    registry: &Registry,
    spec: &InferAgent,
    gate: Option<&GateContext>,
    uds: bool,
) -> a2a::AgentCard {
    if let Some(gate) = gate {
        let mut card = crate::cards::build_card(spec, &gate.public_base, &spec.id);
        let scheme = a2a::SecurityScheme::HttpAuth(a2a::HttpAuthSecurityScheme {
            scheme: "bearer".to_string(),
            description: None,
            bearer_format: None,
        });
        card.security_schemes = Some(HashMap::from([("bearerAuth".to_string(), scheme)]));
        card.security_requirements = Some(vec![HashMap::from([(
            "bearerAuth".to_string(),
            Vec::<String>::new(),
        )])]);
        return card;
    }
    if uds {
        return crate::cards::build_card(spec, &registry.local_base(), &spec.id);
    }
    crate::cards::build_card(spec, registry.base_url(), &spec.id)
}

/// 对外 HTTP 路由：卡片增删改查加同一套 A2A 路由，统一 Bearer 鉴权。
///
/// `/healthz` 不在这层鉴权里。
///
/// 鉴权只有一个 token：它既是调用资格，也是对外入口的主体名（见
/// [`token_principal`]）；能拿到 token 的调用方彼此不隔离。
pub fn external_router(registry: Arc<Registry>, auth: Arc<ExternalAuth>) -> Router {
    Router::new()
        .route("/cards", get(list_cards).post(create_card))
        .route(
            "/cards/{id}",
            get(get_card)
                .put(update_card)
                .patch(patch_card)
                .delete(delete_card),
        )
        .route("/provider", get(get_provider).put(put_provider))
        .with_state(Arc::clone(&registry))
        .merge(agents_router(registry))
        .layer(middleware::from_fn_with_state(auth, guard))
        .route("/healthz", get(|| async { "ok" }))
}

/// 对外 HTTP 入口的鉴权与 boxes 注入。
///
/// 安全边界：能连上开了的对外入口（拿到 token）就等于能连上本机入口，也就等于
/// 能以 `iris-infer` 的身份向任意可达的 HTTP 服务发请求（按请求 MCP）并带任意
/// 请求头。token 只能当一道门，不是把入口变成沙箱。
pub struct ExternalAuth {
    /// Bearer token 的明文。
    token: Vec<u8>,
    /// 这个入口的主体名（token 的摘要）。
    principal: String,
    /// 推理请求没自带 `iris.mcp` 时默认注入的 boxes 沙箱工具。
    boxes: Option<McpConfig>,
}

impl ExternalAuth {
    /// 用一个 token 与可选的 boxes MCP 配置建鉴权上下文。
    pub fn new(token: impl Into<String>, boxes: Option<McpConfig>) -> Self {
        let token = token.into().into_bytes();
        let principal = token_principal(&token).0;
        Self {
            token,
            principal,
            boxes,
        }
    }

    /// 对外入口的主体名：会话键、任务归属与取消权限都按它分。
    ///
    /// 只有一个 token，所以对外入口只有一个主体；拿到 token 的调用方彼此不隔离。
    pub fn principal(&self) -> &str {
        &self.principal
    }
}

/// 验 Bearer token；过了就转给下游，有 boxes 配置时顺便注入 `iris.mcp`。
async fn guard(
    State(auth): State<Arc<ExternalAuth>>,
    mut request: Request<Body>,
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
    // 主体只认 token：后面 [`dispatch`] 会用这个值盖写请求头。
    request
        .extensions_mut()
        .insert(Principal(auth.principal.clone()));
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
    let value = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    core::config::bearer_matches(value, token)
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
///
/// 所有 A2A 请求都要过这里，包括两个入口。这里是主体头的唯一入口：先清掉调用方
/// 自己送的 [`PRINCIPAL_HEADER`]，再把入口中间件放进请求扩展的 [`Principal`]
/// 写成请求头，执行器从头的值算会话键、任务归属与取消权限（见 [`crate::executor`]）。
async fn dispatch(
    State(registry): State<Arc<Registry>>,
    AxumPath((id, _rest)): AxumPath<(String, String)>,
    request: Request<Body>,
) -> Response {
    let gate = request.extensions().get::<GateContext>().cloned();
    if let Some(gate) = &gate
        && let Some(allowed) = &gate.allowed_cards
        && !allowed.contains(&id)
    {
        return (StatusCode::NOT_FOUND, "未知智能体").into_response();
    }
    let Some(entry) = registry.entry(&id).await else {
        return (StatusCode::NOT_FOUND, "未知智能体").into_response();
    };
    let (mut parts, body) = request.into_parts();
    // 先剥外部伪造的内部头，再按扩展写入。
    for name in [
        PRINCIPAL_HEADER,
        crate::executor::ALLOW_PARENT_TASK_HEADER,
        crate::executor::SCOPE_ALLOW_DELEGATE_HEADER,
    ] {
        parts.headers.remove(name);
    }
    let principal = parts.extensions.get::<Principal>().map(|p| p.0.clone());
    if let Some(principal) = principal
        && let Ok(value) = header::HeaderValue::from_str(&principal)
    {
        parts.headers.insert(PRINCIPAL_HEADER, value);
    }
    if let Some(gate) = &gate {
        parts.headers.insert(
            crate::executor::ALLOW_PARENT_TASK_HEADER,
            header::HeaderValue::from_static(if gate.allow_parent_task_id {
                "true"
            } else {
                "false"
            }),
        );
        parts.headers.insert(
            crate::executor::SCOPE_ALLOW_DELEGATE_HEADER,
            header::HeaderValue::from_static(if gate.scope_allow_delegate {
                "true"
            } else {
                "false"
            }),
        );
    }
    // 清掉外层路由留下的扩展（包括 `/agents/{id}/{*rest}` 的路径参数）：内层路由
    // 自己重新匹配并写入路径参数；否则 REST 的 `Path<...>` 会看到外层的两个参数。
    // 只清扩展不动请求头：官方绑定从请求头算 `ServiceParams`，所以刚写入的
    // `PRINCIPAL_HEADER`（以及它给 `RequestAuthorizer` 看的副本）仍然在内层。
    parts.extensions.clear();
    // 不要用 axum `Path` 解码后的捕获重建内层 URI：`%2F` 已变成 `/`、`%20`
    // 已变成空格（后者还会让 `Uri` 解析失败）。从原始 `uri.path()` 按路由结构
    // 切掉 `/agents/<原始 id 段>` 前缀，内层拿到原样百分号编码的路径。`id` 的
    // 合法字符集不含 `/` 与 `%`，所以解码后的 `id` 与原始段等价，不影响卡片查找。
    // （axum 的 `Path<String>` 要求路由只有一个参数，本路由有 `id` 与 `*rest`
    // 两个，所以仍用二元组接住，只用 `id`，忽略解码后的 `rest`。）
    let target = {
        let raw_path = parts.uri.path();
        let inner = raw_path
            .strip_prefix("/agents/")
            .and_then(|after| after.split_once('/'))
            .map_or_else(|| "/".to_string(), |(_id, rest)| format!("/{rest}"));
        match parts.uri.query() {
            Some(query) => format!("{inner}?{query}"),
            None => inner,
        }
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

/// 根卡片：当前默认智能体的卡片（门控按 ACL 过滤，无可见卡时 404）。
async fn root_card(State(registry): State<Arc<Registry>>, request: Request<Body>) -> Response {
    let gate = request.extensions().get::<GateContext>().cloned();
    let uds = request.extensions().get::<UdsOrigin>().is_some();
    let mut specs = registry.list().await;
    specs.sort_by(|a, b| a.id.cmp(&b.id));
    if let Some(gate) = &gate
        && let Some(allowed) = &gate.allowed_cards
    {
        specs.retain(|spec| allowed.contains(&spec.id));
    }
    let chosen = specs
        .iter()
        .find(|spec| spec.default)
        .or_else(|| specs.first())
        .cloned();
    match chosen {
        Some(spec) => (
            StatusCode::OK,
            Json(card_for(&registry, &spec, gate.as_ref(), uds)),
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "没有可用卡片").into_response(),
    }
}

/// `GET /provider`：当前运行时模型配置（不回传密钥）。
async fn get_provider(State(registry): State<Arc<Registry>>) -> Json<Value> {
    let runtime = registry.runtime_provider();
    let has_key = registry.has_provider_key();
    match runtime {
        Some(provider) => Json(json!({
            "model": provider.model,
            "base_url": provider.base_url,
            "has_key": has_key,
        })),
        None => Json(json!({
            "model": Value::Null,
            "base_url": Value::Null,
            "has_key": has_key,
        })),
    }
}

/// `PUT /provider`：写运行时模型配置；`api_key` 缺省或空串表示不改密钥。
async fn put_provider(
    State(registry): State<Arc<Registry>>,
    Json(request): Json<Value>,
) -> Response {
    let model = request.get("model").and_then(Value::as_str).unwrap_or("");
    let base_url = request
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let api_key = request.get("api_key").and_then(Value::as_str);
    let provider = crate::cards::RuntimeProvider {
        model: model.to_string(),
        base_url: base_url.to_string(),
    };
    match registry.set_runtime_provider(provider, api_key).await {
        Ok(provider) => Json(json!({
            "model": provider.model,
            "base_url": provider.base_url,
            "has_key": registry.has_provider_key(),
        }))
        .into_response(),
        Err(error) => {
            let status = match error {
                CardError::Invalid(_) => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, Json(json!({"error": error.to_string()}))).into_response()
        }
    }
}

async fn list_cards(State(registry): State<Arc<Registry>>) -> Response {
    let specs = registry.list().await;
    let mut revisions: Vec<u64> = Vec::new();
    for spec in &specs {
        revisions.push(registry.revision(&spec.id).await.unwrap_or(1));
    }
    let header_value = revisions
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut response = Json(specs).into_response();
    if let Ok(value) = header::HeaderValue::from_str(&header_value) {
        response.headers_mut().insert("x-card-revision", value);
    }
    response
}

async fn get_card(
    State(registry): State<Arc<Registry>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match registry.get(&id).await {
        Some(spec) => {
            let revision = registry.revision(&id).await.unwrap_or(1);
            card_response(spec, revision)
        }
        None => card_error(CardError::NotFound(id)),
    }
}

fn card_response(spec: InferAgent, revision: u64) -> Response {
    let mut response = Json(spec).into_response();
    if let Ok(value) = header::HeaderValue::from_str(&revision.to_string()) {
        response.headers_mut().insert("x-card-revision", value);
    }
    response
}

async fn create_card(
    State(registry): State<Arc<Registry>>,
    Json(spec): Json<InferAgent>,
) -> Response {
    let id = spec.id.clone();
    match registry.create(spec).await {
        Ok(spec) => {
            let revision = registry.revision(&id).await.unwrap_or(1);
            let mut response = (StatusCode::CREATED, Json(spec)).into_response();
            if let Ok(value) = header::HeaderValue::from_str(&revision.to_string()) {
                response.headers_mut().insert("x-card-revision", value);
            }
            response
        }
        Err(error) => card_error(error),
    }
}

async fn update_card(
    State(registry): State<Arc<Registry>>,
    AxumPath(id): AxumPath<String>,
    Json(spec): Json<InferAgent>,
) -> Response {
    // 显式给了非空 spec.id 且不等于路径 id：400。
    let given = spec.id.trim().to_string();
    if !given.is_empty() && given != id {
        return card_error(CardError::Invalid(format!(
            "卡片载荷里的 id（{given}）与路径 id（{id}）不一致"
        )));
    }
    match registry.update(&id, spec).await {
        Ok(spec) => {
            let revision = registry.revision(&id).await.unwrap_or(1);
            card_response(spec, revision)
        }
        Err(error) => card_error(error),
    }
}

async fn patch_card(
    State(registry): State<Arc<Registry>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let patch = body.get("patch").cloned().unwrap_or(Value::Null);
    let expected = body.get("expected_revision").and_then(Value::as_u64);
    match registry.patch(&id, patch, expected).await {
        Ok(spec) => {
            let revision = registry.revision(&id).await.unwrap_or(1);
            card_response(spec, revision)
        }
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
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{PeerUid, build, check_defaults, inject_boxes, token_principal, uid_principal};
    use crate::config::{Config, InferAgent};
    use core::protocol::META_MCP;
    use serde_json::{Value, json};

    fn agent(id: &str, default: bool) -> InferAgent {
        InferAgent {
            id: id.to_string(),
            default,
            ..Default::default()
        }
    }

    /// 一个把状态文件都放在临时目录里的配置：`build` 不会碰到真实路径。
    fn config_in(label: &str) -> Config {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let index = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir: PathBuf = std::path::PathBuf::from("/tmp").join(format!(
            "infer-server-unit-{}-{index}-{label}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        config_at(&dir)
    }

    fn config_at(dir: &Path) -> Config {
        Config {
            db: dir.join("infer.db").display().to_string(),
            cards_db: dir.join("cards.db").display().to_string(),
            socket: dir.join("infer.sock").display().to_string(),
            ..Config::default()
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

    #[test]
    fn 主体名带上_uid_且对外入口用_token_摘要() {
        assert_eq!(uid_principal(Some(PeerUid(Some(1000)))).0, "uid:1000");
        assert_eq!(uid_principal(Some(PeerUid(None))).0, "uid:unknown");
        assert_eq!(uid_principal(None).0, "uid:unknown");

        // 同一个 token 总是同一个主体，不同 token 不会撞；且主体名不带 token 明文。
        let token = b"s3cret-token";
        let principal = token_principal(token).0;
        assert_eq!(principal, token_principal(token).0);
        assert_ne!(principal, token_principal(b"other-token").0);
        assert!(principal.starts_with("token:"), "{principal}");
        assert!(
            !principal.contains("s3cret"),
            "主体名不能带出 token: {principal}"
        );
    }

    /// `build` 的结果只要错误文本（`InferServer` 不实现 `Debug`，不用 `expect_err`）。
    fn error_of(result: Result<super::InferServer, super::InferError>) -> String {
        match result {
            Ok(_) => panic!("本该报错"),
            Err(error) => error.to_string(),
        }
    }

    #[tokio::test]
    async fn 启动时拒绝非法与重复的智能体_id() {
        let mut config = config_in("bad-id");
        config.agents = vec![agent("Bad Id", false)];
        let error = error_of(build(&config).await);
        assert!(error.contains("智能体 id 不合法"), "实际: {error}");

        config.agents = vec![agent("same", false), agent("same", false)];
        let error = error_of(build(&config).await);
        assert!(error.contains("智能体 id 重复"), "实际: {error}");
    }

    #[tokio::test]
    async fn 开了对外入口就必须有非空的_token_文件() {
        let mut config = config_in("token-missing");
        config.http.listen = "127.0.0.1:0".to_string();
        // 没配 token 文件。
        let error = error_of(build(&config).await);
        assert!(error.contains("TOKEN_FILE"), "实际: {error}");

        // 文件不存在。
        let dir = config_in("token-file");
        config.http.token_file = config.db.replace("infer.db", "没有这个文件");
        let error = error_of(build(&config).await);
        assert!(error.contains("读对外 HTTP token 文件"), "实际: {error}");

        // 文件是空的（只有空白）。
        let token_path = dir.db.replace("infer.db", "token");
        std::fs::write(&token_path, " \n\t").expect("写空 token 文件");
        config.http.token_file = token_path;
        let error = error_of(build(&config).await);
        assert!(error.contains("是空的"), "实际: {error}");
    }

    #[tokio::test]
    async fn 没开对外入口时不读_token_文件() {
        let config = config_in("no-http");
        let server = build(&config).await.expect("只开本机入口不该看 token 文件");
        assert!(server.http_listen().is_none());
        assert!(server.http_router().is_none());
        assert!(server.socket_path().ends_with("infer.sock"));
    }

    /// 本机入口按连接方 uid 分主体：同一个 contextId 在不同 uid 下是两段会话。
    #[tokio::test]
    async fn 本机入口按连接方_uid_分主体() {
        use axum::body::Body;
        use axum::extract::{ConnectInfo, Request};
        use axum::http::{Method, StatusCode};
        use rig_core::DynModel;
        use rig_core::completion::Usage;
        use rig_core::operation::Completion;
        use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
        use tower::ServiceExt;

        use super::uds_router;
        use crate::cards::{Registry, RegistryOptions};
        use crate::config::InferAgent;
        use crate::executor::Shared;
        use core::SessionStore;
        use std::sync::Arc;

        let dir = config_in("uds-principal");
        let turns = (0..2)
            .map(|_| {
                vec![
                    MockStreamEvent::text("答"),
                    MockStreamEvent::final_response(Usage::default()),
                ]
            })
            .collect::<Vec<_>>();
        let model: DynModel<Completion> = MockCompletionModel::from_stream_turns(turns).into();
        let store = SessionStore::open(dir.db_path()).await.expect("打开会话库");
        let shared = Arc::new(Shared::new(store, Some(256)));
        let registry = Registry::open(RegistryOptions {
            store_path: dir.cards_db_path(),
            seed: vec![InferAgent {
                id: "test".to_string(),
                ..InferAgent::default()
            }],
            base: "http://localhost".to_string(),
            socket: dir.socket_path(),
            tools: Vec::new(),
            model: Arc::new(move |_reference: &str| Ok(model.clone())),
            shared: Arc::clone(&shared),
            provider_key_file: dir.cards_db_path().with_file_name("provider.key"),
            runtime_provider: Arc::new(std::sync::RwLock::new(None)),
        })
        .await
        .expect("打开卡片注册表");

        // 与 `build` 里的本机路由同形：同一个中间件 + `dispatch`。
        let router = uds_router(registry);
        let send = |uid: u32| {
            let body = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "SendMessage",
                "params": {
                    "message": {
                        "messageId": format!("m-{uid}"),
                        "role": "ROLE_USER",
                        "parts": [{"text": "在吗"}],
                        "contextId": "ctx-uds",
                    }
                }
            });
            let mut request = Request::builder()
                .method(Method::POST)
                .uri("/agents/test/jsonrpc")
                .header("a2a-version", "1.0")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("构造请求");
            // axum 的 `into_make_service_with_connect_info` 就是这样把 peer uid
            // 放进请求扩展的。
            request
                .extensions_mut()
                .insert(ConnectInfo(PeerUid(Some(uid))));
            let router = router.clone();
            async move { router.oneshot(request).await.expect("发请求") }
        };

        for uid in [1000, 1001] {
            let response = send(uid).await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("读响应体");
            let text = String::from_utf8_lossy(&bytes);
            assert!(text.contains("答"), "uid {uid} 应拿到回答: {text}");
        }

        // 同一个 contextId，两个 uid 各一段会话，不串。
        for uid in [1000, 1001] {
            let key = crate::executor::session_key(&format!("uid:{uid}"), "test", "ctx-uds");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let stored = shared.store.load(&key).await.expect("读回上下文");
                if stored.len() == 3 {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "uid {uid} 的会话没落库"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        assert!(
            shared
                .store
                .load(&crate::executor::session_key(
                    crate::executor::NO_PRINCIPAL,
                    "test",
                    "ctx-uds"
                ))
                .await
                .expect("读回上下文")
                .is_empty(),
            "有 peer uid 时不该落到没主体的那一格"
        );
    }

    #[test]
    fn 门控入站一律剥除_iris_system_instructions() {
        let mut map = serde_json::Map::from_iter([
            (
                "iris.system_instructions".to_string(),
                json!("外部伪造提示词"),
            ),
            ("iris.mcp".to_string(), json!([])),
            ("keep".to_string(), json!(1)),
        ]);
        super::sanitize_inbound_metadata(&mut map);
        assert!(!map.contains_key("iris.system_instructions"));
        assert!(!map.contains_key("iris.mcp"));
        assert_eq!(map.get("keep"), Some(&json!(1)));
    }
}
