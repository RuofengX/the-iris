//! khala 守护进程与传输层。
//!
//! 结构见 `docs/plan/khala.md` 的「结构」一节：
//!
//! ```text
//! MCP 客户端 --stdio--> khala mcp --Unix 套接字--> khala serve
//! ```
//!
//! - `registry`：应用全局状态 [`App`] 与图注册表 [`Registry`]，启动扫描恢复。
//! - `session`：每图会话任务，消息通道串行处理读写与节点结果。
//! - `ops` 与 `mcp`：`graphs`、`graph` 两个 MCP 工具与 [`DaemonHandler`]。
//! - `tools`：节点可用的进程内角色 `graph` 工具、外部 MCP 工具与系统外壳白名单。
//! - `storage`：存储布局、图 id 校验、图文档与派生 `log.jsonl` 镜像的原子落盘。
//! - [`serve_unix`]：每个连接起一个 rmcp 会话任务，用 `AsyncRwTransport`
//!   承载换行分隔的 JSON-RPC；accept 遇到瞬时错误继续循环。
//! - [`proxy_stdio`]：`khala mcp` 的主体。rmcp 的 stdio 与 `AsyncRwTransport`
//!   分帧一致（每行一个 JSON-RPC 消息），所以只做字节级双向拷贝。
//! - [`PlaceholderHandler`]：最小 `ServerHandler`，仅保留给传输层测试与占位用，
//!   生产用 [`DaemonHandler`]。
//!
//! 标准输出是 MCP 协议通道；本模块只往 stderr 写日志与错误。

use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::service::ServiceExt;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::stdio_pipes;
use rmcp::{RoleServer, ServerHandler};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{UnixListener, UnixStream};

mod error;
mod mcp;
mod ops;
mod registry;
mod session;
mod storage;
mod tools;

#[cfg(test)]
mod core_tests;

pub use error::{AppError, OpError};
pub use mcp::{DaemonHandler, TOOL_GRAPH, TOOL_GRAPHS, tool_definitions};
pub use registry::{App, Registry};
pub use session::{
    GraphHandle, GraphToolsFactory, GraphView, NodeToolsContext, StepReport, no_graph_tools,
};
pub use storage::{MAX_CONTEXTS, MAX_ID_LEN, MAX_LOG, MAX_NODES, validate_graph_id};
pub use tools::graph_tools;

/// 可失败模型工厂，便于从 daemon 入口直接引用。
pub use crate::graph::TryModelFactory;

/// 占位 MCP 服务端：能完成握手，工具列表为空。
///
/// 仅保留给传输层测试与占位用；生产服务端是 [`DaemonHandler`]。需要共享状态时
/// 把状态放进 `Arc` 并让 handler 可 `Clone`；[`serve_unix`] 会给每个连接克隆一份。
#[derive(Debug, Clone, Default)]
pub struct PlaceholderHandler;

impl ServerHandler for PlaceholderHandler {
    // 只声明 tools 能力；list_tools 走默认实现，返回空表。
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("khala", env!("CARGO_PKG_VERSION")))
    }
}

/// 传输层错误。
#[derive(Debug, Error)]
pub enum DaemonError {
    /// 套接字路径被一个正在运行的服务占用。
    #[error("已有 khala 正在监听 {path}，请先停掉它或换一个套接字路径")]
    AlreadyRunning {
        /// 套接字路径。
        path: PathBuf,
    },

    /// 路径已存在但不是套接字文件，不覆盖。
    #[error("{path} 已存在且不是套接字文件，拒绝覆盖")]
    NotASocket {
        /// 路径。
        path: PathBuf,
    },

    /// 绑定套接字失败。
    #[error("绑定套接字 {path} 失败: {source}")]
    Bind {
        /// 套接字路径。
        path: PathBuf,
        /// 原因。
        #[source]
        source: io::Error,
    },

    /// 连不上守护进程。
    #[error("连不上 khala（{path}）: {source}。请先运行 khala serve。")]
    Connect {
        /// 套接字路径。
        path: PathBuf,
        /// 原因。
        #[source]
        source: io::Error,
    },

    /// 其他读写错误。
    #[error("读写失败: {0}")]
    Io(#[from] io::Error),

    /// MCP 会话失败。
    #[error("MCP 会话失败: {0}")]
    Session(String),
}

/// 绑定 Unix 域套接字：建父目录，清理遗留套接字，权限设为 0600。
///
/// 路径上已有活着的服务时返回 [`DaemonError::AlreadyRunning`]；已有普通文件
/// 或目录时返回 [`DaemonError::NotASocket`]，不删用户文件。
pub async fn bind_unix(path: impl AsRef<Path>) -> Result<UnixListener, DaemonError> {
    let path = path.as_ref();
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| DaemonError::Bind {
                path: path.to_path_buf(),
                source,
            })?;
    }

    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(DaemonError::NotASocket {
                    path: path.to_path_buf(),
                });
            }
            // 连得上说明服务还活着；连不上且是拒绝连接就是上次留下的套接字文件。
            match UnixStream::connect(path).await {
                Ok(_) => {
                    return Err(DaemonError::AlreadyRunning {
                        path: path.to_path_buf(),
                    });
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                    ) =>
                {
                    match tokio::fs::remove_file(path).await {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(source) => {
                            return Err(DaemonError::Bind {
                                path: path.to_path_buf(),
                                source,
                            });
                        }
                    }
                }
                Err(source) => {
                    return Err(DaemonError::Bind {
                        path: path.to_path_buf(),
                        source,
                    });
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(DaemonError::Bind {
                path: path.to_path_buf(),
                source,
            });
        }
    }

    let listener = UnixListener::bind(path).map_err(|source| DaemonError::Bind {
        path: path.to_path_buf(),
        source,
    })?;

    if let Err(source) =
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await
    {
        let _ = tokio::fs::remove_file(path).await;
        return Err(DaemonError::Bind {
            path: path.to_path_buf(),
            source,
        });
    }

    Ok(listener)
}

/// accept 的瞬时错误：继续循环，不结束服务。
fn is_transient_accept_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::WouldBlock
    )
}

/// 在 Unix 监听套接字上为每个连接跑一个 MCP 会话，直到监听出错。
///
/// `handler` 会克隆给每个连接；把共享状态放进 handler 的 `Arc` 字段即可。
/// 调用方通常先用 [`bind_unix`] 得到 listener，再把自己的 `ServerHandler`
/// 传进来。每个会话在独立 tokio 任务里运行，连接断开或握手失败时结束。
/// accept 遇到 `Interrupted`、`ConnectionAborted`、`ConnectionReset`、
/// `WouldBlock` 等瞬时错误时继续循环；其他错误返回。
pub async fn serve_unix<H>(listener: UnixListener, handler: H) -> Result<(), DaemonError>
where
    H: ServerHandler + Clone,
{
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _address)) => stream,
            Err(error) if is_transient_accept_error(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        let handler = handler.clone();
        tokio::spawn(async move {
            if let Err(error) = serve_connection(stream, handler).await {
                eprintln!("MCP 连接结束：{error}");
            }
        });
    }
}

/// 在一条连接上完成 MCP 握手并跑到对端断开。
async fn serve_connection<H>(stream: UnixStream, handler: H) -> Result<(), DaemonError>
where
    H: ServerHandler,
{
    // UnixStream 直接拆成读写两半交给 rmcp 的 AsyncRwTransport。
    let (read, write) = stream.into_split();
    let transport = AsyncRwTransport::<RoleServer, _, _>::new(read, write);
    let running = handler
        .serve(transport)
        .await
        .map_err(|error| DaemonError::Session(error.to_string()))?;
    running
        .waiting()
        .await
        .map_err(|error| DaemonError::Session(error.to_string()))?;
    Ok(())
}

/// 把标准输入输出桥接到正在运行的 khala。
///
/// 两端都用换行分隔的 JSON-RPC：rmcp 的 `AsyncRwTransport` 每帧写一行 JSON，
/// `transport-io` 的 stdio 是同一套传输的裸字节流，所以这里只做字节级双向
/// 拷贝，不解析消息。
/// 守护进程没启动时返回 [`DaemonError::Connect`]，调用方据此以非零码退出。
pub async fn proxy_stdio(socket_path: impl AsRef<Path>) -> Result<(), DaemonError> {
    // 复用 rmcp 的标准流处理：Linux 管道走非阻塞 IO，其余情况退回阻塞句柄。
    let (reader, writer) = stdio_pipes();
    bridge(reader, writer, socket_path.as_ref()).await
}

/// 把一对异步读写接到 Unix 套接字上，双向拷贝字节。
async fn bridge<R, W>(reader: R, writer: W, socket_path: &Path) -> Result<(), DaemonError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut remote =
        UnixStream::connect(socket_path)
            .await
            .map_err(|source| DaemonError::Connect {
                path: socket_path.to_path_buf(),
                source,
            })?;
    let mut local = tokio::io::join(reader, writer);
    tokio::io::copy_bidirectional(&mut remote, &mut local).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientConfig,
        ContentBlock, Implementation, ListToolsResult, PaginatedRequestParams, Tool,
    };
    use rmcp::service::{RequestContext, RunningService};
    use rmcp::{RoleClient, ServiceExt};
    use serde_json::json;

    use super::*;

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    /// 每个测试独立的临时目录，结束时清掉。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "the-iris-daemon-{}-{label}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 用 rmcp 客户端经 Unix 套接字完成握手。
    async fn connect_client(socket: &Path) -> RunningService<RoleClient, ClientConfig> {
        let stream = UnixStream::connect(socket).await.expect("连接套接字失败");
        let (read, write) = stream.into_split();
        let transport = AsyncRwTransport::<RoleClient, _, _>::new(read, write);
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("the-iris-test", "0.1.0"),
        );
        client.serve(transport).await.expect("握手失败")
    }

    /// 测试用的真实 handler：一个 echo 工具，验证任意 `ServerHandler` 都能挂上。
    #[derive(Clone)]
    struct EchoHandler;

    fn schema(value: serde_json::Value) -> Arc<serde_json::Map<String, serde_json::Value>> {
        Arc::new(value.as_object().cloned().unwrap_or_default())
    }

    impl ServerHandler for EchoHandler {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ListToolsResult, rmcp::ErrorData>> + Send + '_ {
            std::future::ready(Ok(ListToolsResult::with_all_items(vec![Tool::new(
                "echo",
                "回声",
                schema(json!({
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                })),
            )])))
        }

        fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<CallToolResponse, rmcp::ErrorData>> + Send + '_ {
            let text = request
                .arguments
                .as_ref()
                .and_then(|arguments| arguments.get("text"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            std::future::ready(Ok(CallToolResponse::Complete(CallToolResult::success(
                vec![ContentBlock::text(format!("回声: {text}"))],
            ))))
        }
    }

    #[tokio::test]
    async fn 套接字上能握手并调用工具() {
        let dir = TempDir::new("handshake");
        let socket = dir.0.join("khala.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(serve_unix(listener, EchoHandler));

        let client = connect_client(&socket).await;
        let tools = client.peer().list_tools(None).await.unwrap();
        assert_eq!(tools.tools.len(), 1);
        assert_eq!(tools.tools[0].name.as_ref(), "echo");

        let arguments = json!({"text": "喂"}).as_object().unwrap().clone();
        let result = client
            .peer()
            .call_tool(CallToolRequestParams::new("echo").with_arguments(arguments))
            .await
            .unwrap();
        let text = result
            .content
            .first()
            .and_then(ContentBlock::as_text)
            .map(|text| text.text.as_str());
        assert_eq!(text, Some("回声: 喂"));

        client.cancel().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn 占位服务端握手成功并返回空工具表() {
        let dir = TempDir::new("placeholder");
        let socket = dir.0.join("khala.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(serve_unix(listener, PlaceholderHandler));

        let client = connect_client(&socket).await;
        let info = client.peer().peer_info().expect("缺少握手信息");
        assert_eq!(
            info.server_info.as_ref().map(|info| info.name.as_str()),
            Some("khala")
        );
        let tools = client.peer().list_tools(None).await.unwrap();
        assert!(tools.tools.is_empty());

        client.cancel().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn 套接字文件权限是_0600() {
        let dir = TempDir::new("perm");
        let socket = dir.0.join("khala.sock");
        let _listener = bind_unix(&socket).await.unwrap();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn 旧套接字会被清理_活服务与普通文件不覆盖() {
        let dir = TempDir::new("stale");
        let socket = dir.0.join("khala.sock");

        // 活着的监听不能被顶掉。
        let first = bind_unix(&socket).await.unwrap();
        let error = bind_unix(&socket).await.unwrap_err();
        assert!(matches!(error, DaemonError::AlreadyRunning { .. }));
        drop(first);

        // 文件还在但没人监听：下一次绑定清理掉。
        assert!(socket.exists());
        let _second = bind_unix(&socket).await.unwrap();

        // 普通文件不删。
        let file = dir.0.join("not-a-socket");
        std::fs::write(&file, "keep").unwrap();
        let error = bind_unix(&file).await.unwrap_err();
        assert!(matches!(error, DaemonError::NotASocket { .. }));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    }

    #[tokio::test]
    async fn 桥接把_duplex_上的消息转到套接字并收到响应() {
        let dir = TempDir::new("bridge");
        let socket = dir.0.join("khala.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(serve_unix(listener, PlaceholderHandler));

        let (client_io, bridge_io) = tokio::io::duplex(64 * 1024);
        let (bridge_read, bridge_write) = tokio::io::split(bridge_io);
        let proxy_socket = socket.clone();
        let proxy =
            tokio::spawn(async move { bridge(bridge_read, bridge_write, &proxy_socket).await });

        let (client_read, client_write) = tokio::io::split(client_io);
        let transport = AsyncRwTransport::<RoleClient, _, _>::new(client_read, client_write);
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("the-iris-test", "0.1.0"),
        );
        let client = client.serve(transport).await.expect("握手失败");

        let tools = client.peer().list_tools(None).await.unwrap();
        assert!(tools.tools.is_empty());

        client.cancel().await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), proxy)
            .await
            .expect("代理没有退出")
            .expect("代理任务失败");
        assert!(result.is_ok());
        server.abort();
    }

    #[test]
    fn 瞬时_accept_错误被识别() {
        for kind in [
            io::ErrorKind::Interrupted,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::WouldBlock,
        ] {
            assert!(is_transient_accept_error(&io::Error::new(kind, "x")));
        }
        assert!(!is_transient_accept_error(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "x"
        )));
    }

    #[tokio::test]
    async fn 守护进程没启动时桥接报清楚错误() {
        let dir = TempDir::new("missing");
        let socket = dir.0.join("nope.sock");
        let (io, _keep) = tokio::io::duplex(64);
        let (read, write) = tokio::io::split(io);
        let error = bridge(read, write, &socket).await.unwrap_err();
        assert!(matches!(error, DaemonError::Connect { .. }));
        let message = error.to_string();
        assert!(message.contains("khala serve"), "实际: {message}");
    }
}
