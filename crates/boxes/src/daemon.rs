//! boxes 守护进程与传输层。
//!
//! ```text
//! MCP 客户端 --stdio--> boxes mcp --tenant <id> --Unix 套接字--> boxes serve
//! ```
//!
//! 每条 Unix 连接先发一行 JSON 前言 `{"tenant":"<id>"}`，守护进程校验租户
//! id、并用连接方的 Unix peer credentials（`SO_PEERCRED` 里的 uid）校验它有没有
//! 权限访问这个租户，然后把该连接上的 rmcp 会话绑定到该租户；后续工具参数无法
//! 更改租户。租户默认只允许守护进程自身的 uid 访问（即每用户只能用自己的租户），
//! 跨 UID 接入要把对端 uid 写进配置的 `[tenants.<id>] uids = [...]`。
//! 套接字权限默认 0660（可用 `socket_mode`/`socket_dir`/`socket_group` 配置），
//! 便于同组服务（如系统服务 infer）访问；但套接字可读写不等于能访问任意租户。
//! 标准输出是 MCP 协议通道；本模块只往 stderr 写日志与错误。

use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rmcp::RoleServer;
use rmcp::service::ServiceExt;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::stdio_pipes;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

use crate::mcp::BoxesHandler;
use crate::service::Service;
use crate::tenant::{TenantAccess, validate_tenant};

/// 连接前言最大字节数。
const MAX_HELLO_BYTES: usize = 1024;

/// 连接前言。
#[derive(Debug, Serialize, Deserialize)]
struct Hello {
    tenant: String,
}

/// 传输层错误。
#[derive(Debug, Error)]
pub enum DaemonError {
    /// 套接字路径被一个正在运行的服务占用。
    #[error("已有 boxes 正在监听 {path}，请先停掉它或换一个套接字路径")]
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
    #[error("连不上 boxes（{path}）: {source}。请先运行 boxes serve。")]
    Connect {
        /// 套接字路径。
        path: PathBuf,
        /// 原因。
        #[source]
        source: io::Error,
    },

    /// 读写错误。
    #[error("读写失败: {0}")]
    Io(#[from] io::Error),

    /// MCP 会话失败。
    #[error("MCP 会话失败: {0}")]
    Session(String),

    /// 连接前言协议错误。
    #[error("连接前言不合法: {0}")]
    Protocol(String),

    /// 租户 id 不合法。
    #[error("租户 id 不合法: {0}")]
    InvalidTenant(String),

    /// 读连接方凭据（`SO_PEERCRED`）失败。
    #[error("读取连接方凭据失败: {0}")]
    PeerCred(#[source] io::Error),

    /// 连接方 uid 无权访问该租户。
    #[error("无权访问：{0}")]
    Forbidden(String),
}

/// 套接字文件权限与所属组选项。
#[derive(Debug, Clone, Copy)]
pub struct SocketOptions {
    /// 文件权限位（如 `0o660`）。
    pub mode: u32,
    /// 所属组 gid；`None` 表示不改组。
    pub group: Option<u32>,
}

impl Default for SocketOptions {
    fn default() -> Self {
        // 默认 0660：配合共享组允许同组服务（如 iris-infer）连接。
        Self {
            mode: 0o660,
            group: None,
        }
    }
}

/// 绑定 Unix 域套接字（旧接口，保持 0600 兼容）。
pub async fn bind_unix(path: impl AsRef<Path>) -> Result<UnixListener, DaemonError> {
    bind_unix_with(
        path,
        SocketOptions {
            mode: 0o600,
            group: None,
        },
    )
    .await
}

/// 绑定 Unix 域套接字：建父目录，清理遗留套接字，按选项设置权限与组。
///
/// 路径上已有活着的服务时返回 [`DaemonError::AlreadyRunning`]；已有普通文件
/// 或目录时返回 [`DaemonError::NotASocket`]，不删用户文件。
pub async fn bind_unix_with(
    path: impl AsRef<Path>,
    options: SocketOptions,
) -> Result<UnixListener, DaemonError> {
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

    if let Some(gid) = options.group
        && let Err(source) = std::os::unix::fs::chown(path, None, Some(gid))
    {
        let _ = tokio::fs::remove_file(path).await;
        return Err(DaemonError::Bind {
            path: path.to_path_buf(),
            source,
        });
    }
    if let Err(source) =
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(options.mode)).await
    {
        let _ = tokio::fs::remove_file(path).await;
        return Err(DaemonError::Bind {
            path: path.to_path_buf(),
            source,
        });
    }

    Ok(listener)
}

fn is_transient_accept_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::WouldBlock
    )
}

/// 在 Unix 监听套接字上为每个连接跑一个绑定租户的 MCP 会话，直到监听出错。
///
/// 每条连接先按 [`TenantAccess`] 校验对端 uid 能不能访问前言的租户，拒绝时
/// 直接关连接。
pub async fn serve_unix(
    listener: UnixListener,
    service: Arc<Service>,
    access: Arc<TenantAccess>,
) -> Result<(), DaemonError> {
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _address)) => stream,
            Err(error) if is_transient_accept_error(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        let service = Arc::clone(&service);
        let access = Arc::clone(&access);
        tokio::spawn(async move {
            if let Err(error) = serve_connection(stream, service, access).await {
                eprintln!("boxes：MCP 连接结束：{error}");
            }
        });
    }
}

/// 读取一行 JSON 前言，返回租户 id 与已读超前的剩余字节。
async fn read_hello(stream: &mut UnixStream) -> Result<(String, Vec<u8>), DaemonError> {
    let mut buffer = Vec::with_capacity(128);
    let mut chunk = [0u8; 512];
    let newline = loop {
        if let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
            break position;
        }
        if buffer.len() > MAX_HELLO_BYTES {
            return Err(DaemonError::Protocol(format!(
                "连接前言超过 {MAX_HELLO_BYTES} 字节"
            )));
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(DaemonError::Protocol(
                "连接在发送租户前言前关闭".to_string(),
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    if newline > MAX_HELLO_BYTES {
        return Err(DaemonError::Protocol(format!(
            "连接前言超过 {MAX_HELLO_BYTES} 字节"
        )));
    }
    let hello: Hello = serde_json::from_slice(&buffer[..newline])
        .map_err(|error| DaemonError::Protocol(format!("前言不是合法 JSON: {error}")))?;
    validate_tenant(&hello.tenant).map_err(DaemonError::InvalidTenant)?;
    let rest = buffer[newline + 1..].to_vec();
    Ok((hello.tenant, rest))
}

/// 在一条连接上完成租户校验、授权与 MCP 握手，跑到对端断开。
async fn serve_connection(
    mut stream: UnixStream,
    service: Arc<Service>,
    access: Arc<TenantAccess>,
) -> Result<(), DaemonError> {
    let uid = peer_uid(&stream)?;
    let (tenant, rest) = read_hello(&mut stream).await?;
    if !access.allows(&tenant, uid) {
        return Err(DaemonError::Forbidden(format!(
            "uid {uid} 无权访问租户 {tenant}"
        )));
    }
    let handler = BoxesHandler::new(service, tenant).map_err(DaemonError::InvalidTenant)?;
    let (read_half, write_half) = stream.into_split();
    let reader = AsyncReadExt::chain(std::io::Cursor::new(rest), read_half);
    let transport = AsyncRwTransport::<RoleServer, _, _>::new(reader, write_half);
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

/// 读连接方进程的 uid（Unix 域套接字的 `SO_PEERCRED`，由 tokio 封装）。
fn peer_uid(stream: &UnixStream) -> Result<u32, DaemonError> {
    stream
        .peer_cred()
        .map(|credentials| credentials.uid())
        .map_err(DaemonError::PeerCred)
}

/// 把标准输入输出桥接到正在运行的 boxes，并声明绑定租户。
pub async fn proxy_stdio(socket_path: impl AsRef<Path>, tenant: &str) -> Result<(), DaemonError> {
    validate_tenant(tenant).map_err(DaemonError::InvalidTenant)?;
    let (reader, writer) = stdio_pipes();
    bridge(reader, writer, socket_path.as_ref(), tenant).await
}

async fn bridge<R, W>(
    reader: R,
    writer: W,
    socket_path: &Path,
    tenant: &str,
) -> Result<(), DaemonError>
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
    let hello = Hello {
        tenant: tenant.to_string(),
    };
    let line = serde_json::to_vec(&hello)
        .map_err(|error| DaemonError::Protocol(format!("序列化连接前言失败: {error}")))?;
    remote.write_all(&line).await?;
    remote.write_all(b"\n").await?;
    remote.flush().await?;

    let mut local = tokio::io::join(reader, writer);
    tokio::io::copy_bidirectional(&mut remote, &mut local).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use rmcp::RoleClient;
    use rmcp::model::{
        CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
        Implementation,
    };
    use rmcp::service::{RunningService, ServiceExt};
    use rmcp::transport::async_rw::AsyncRwTransport;
    use serde_json::{Value, json};

    use super::*;
    use crate::backend::mock::{MockBackend, MockPlan};
    use crate::config::{Config, TenantConfig, current_uid_gid};
    use crate::test_util::{TempDir, test_config};

    /// 默认测试环境：守护进程 uid 就是当前进程 uid，未配置租户列表。
    async fn setup() -> (TempDir, Arc<MockBackend>, Arc<Service>, Arc<TenantAccess>) {
        setup_with(|_| {}).await
    }

    /// 按需要改配置后再建服务与访问控制。
    async fn setup_with(
        tweak: impl FnOnce(&mut Config),
    ) -> (TempDir, Arc<MockBackend>, Arc<Service>, Arc<TenantAccess>) {
        let dir = TempDir::new("daemon");
        let mut config = test_config(&dir);
        tweak(&mut config);
        let access = Arc::new(TenantAccess::new(current_uid_gid().0, &config.tenants));
        let backend = Arc::new(MockBackend::new());
        let service = Arc::new(Service::new(config, backend.clone()).unwrap());
        (dir, backend, service, access)
    }

    /// 当前测试进程的 uid。
    fn my_uid() -> u32 {
        current_uid_gid().0
    }

    async fn connect_bound(
        socket: &Path,
        tenant: &str,
    ) -> RunningService<RoleClient, ClientConfig> {
        let mut stream = UnixStream::connect(socket).await.expect("连接套接字失败");
        let hello = format!("{{\"tenant\":\"{tenant}\"}}\n");
        stream.write_all(hello.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let (read, write) = stream.into_split();
        let transport = AsyncRwTransport::<RoleClient, _, _>::new(read, write);
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("boxes-test", "0.1.0"),
        );
        client.serve(transport).await.expect("握手失败")
    }

    async fn call_tool(
        client: &RunningService<RoleClient, ClientConfig>,
        name: &str,
        arguments: Value,
    ) -> CallToolResult {
        let arguments = arguments.as_object().cloned().unwrap_or_default();
        client
            .peer()
            .call_tool(CallToolRequestParams::new(name.to_string()).with_arguments(arguments))
            .await
            .unwrap()
    }

    fn text(result: &CallToolResult) -> String {
        result
            .content
            .first()
            .and_then(ContentBlock::as_text)
            .map(|text| text.text.clone())
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn 套接字文件权限是_0600_且不覆盖普通文件() {
        let dir = TempDir::new("daemon-perm");
        let socket = dir.0.join("boxes.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // 活着的监听不能同时绑两次。
        let error = bind_unix(&socket).await.unwrap_err();
        assert!(matches!(error, DaemonError::AlreadyRunning { .. }));
        drop(listener);

        // 遗留套接字文件会被清理后重新绑定。
        assert!(socket.exists());
        let listener = bind_unix(&socket).await.unwrap();
        drop(listener);

        // 普通文件不删。
        let file = dir.0.join("not-a-socket");
        std::fs::write(&file, "keep").unwrap();
        let error = bind_unix(&file).await.unwrap_err();
        assert!(matches!(error, DaemonError::NotASocket { .. }));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    }

    #[tokio::test]
    async fn unix_套接字上绑定租户并调用工具() {
        let (dir, backend, service, access) = setup().await;
        backend.add_plan("echo", MockPlan::stdout("ok\n", 0));
        let socket = dir.0.join("boxes.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(serve_unix(listener, service, access));

        let alice = connect_bound(&socket, "alice").await;
        let info = alice.peer().peer_info().expect("缺少握手信息");
        assert_eq!(
            info.server_info.as_ref().map(|info| info.name.as_str()),
            Some("boxes")
        );
        let tools = alice.peer().list_tools(None).await.unwrap();
        assert_eq!(tools.tools.len(), 8);

        let result = call_tool(
            &alice,
            "fs_write",
            json!({"path": "note.txt", "content": "hello"}),
        )
        .await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        let result = call_tool(
            &alice,
            "shell",
            json!({"action": "run", "command": "echo", "mode": "foreground"}),
        )
        .await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert!(text(&result).contains("ok"), "实际: {}", text(&result));
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);

        // 另一条连接绑定 bob，看不到 alice 的文件。
        let bob = connect_bound(&socket, "bob").await;
        let result = call_tool(&bob, "fs_read", json!({"path": "note.txt"})).await;
        assert_eq!(result.is_error, Some(true));
        assert!(
            text(&result).contains("路径不存在"),
            "实际: {}",
            text(&result)
        );
        assert_eq!(backend.container_names(), vec!["boxes-alice", "boxes-bob"]);

        alice.cancel().await.unwrap();
        bob.cancel().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn 非法连接前言被拒绝并关闭连接() {
        let (dir, _backend, service, access) = setup().await;
        let socket = dir.0.join("boxes.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(serve_unix(listener, service, access));

        for hello in ["{\"tenant\":\"../bad\"}\n", "not-json\n", "\n"] {
            let mut stream = UnixStream::connect(&socket).await.unwrap();
            stream.write_all(hello.as_bytes()).await.unwrap();
            let mut buffer = [0u8; 64];
            let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buffer))
                .await
                .expect("等待关闭超时")
                .unwrap_or(0);
            assert_eq!(read, 0, "前言 {hello:?} 应导致连接关闭");
        }
        server.abort();
    }

    #[tokio::test]
    async fn 代理桥接把_duplex_上的_mcp_绑定租户() {
        let (dir, backend, service, access) = setup().await;
        let socket = dir.0.join("boxes.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(serve_unix(listener, service, access));

        let (client_io, proxy_io) = tokio::io::duplex(256 * 1024);
        let (proxy_read, proxy_write) = tokio::io::split(proxy_io);
        let proxy_socket = socket.clone();
        let proxy =
            tokio::spawn(
                async move { bridge(proxy_read, proxy_write, &proxy_socket, "alice").await },
            );

        let (client_read, client_write) = tokio::io::split(client_io);
        let transport = AsyncRwTransport::<RoleClient, _, _>::new(client_read, client_write);
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("boxes-test", "0.1.0"),
        );
        let client = client.serve(transport).await.expect("握手失败");

        let tools = client.peer().list_tools(None).await.unwrap();
        assert_eq!(tools.tools.len(), 8);
        let result = call_tool(
            &client,
            "fs_write",
            json!({"path": "via-proxy.txt", "content": "hi"}),
        )
        .await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);

        client.cancel().await.unwrap();
        let proxy_result = tokio::time::timeout(Duration::from_secs(5), proxy)
            .await
            .expect("代理没有退出")
            .expect("代理任务失败");
        assert!(proxy_result.is_ok(), "代理失败: {proxy_result:?}");
        server.abort();
    }

    #[tokio::test]
    async fn 连接方_uid_由_so_peercred_给出() {
        let dir = TempDir::new("peercred");
        let socket = dir.0.join("boxes.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let client = UnixStream::connect(&socket).await.unwrap();
        let (server_side, _peer) = listener.accept().await.unwrap();
        assert_eq!(peer_uid(&server_side).unwrap(), my_uid());
        drop(client);
    }

    #[tokio::test]
    async fn 不在允许列表里的租户连接被拒绝() {
        let (dir, _backend, service, access) = setup_with(|config| {
            // alice 只授权给另一个 uid，当前进程（连接方）不该能访问。
            config.tenants.insert(
                "alice".to_string(),
                TenantConfig {
                    uids: vec![my_uid().wrapping_add(1)],
                },
            );
        })
        .await;
        let socket = dir.0.join("boxes.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(serve_unix(listener, service, access));

        let mut stream = UnixStream::connect(&socket).await.unwrap();
        stream.write_all(b"{\"tenant\":\"alice\"}\n").await.unwrap();
        let mut buffer = [0u8; 64];
        let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buffer))
            .await
            .expect("等待关闭超时")
            .unwrap_or(0);
        assert_eq!(read, 0, "无权访问租户的连接应被关闭");

        // bob 没写进允许列表，走默认规则：守护进程自身 uid 可以访问。
        let bob = connect_bound(&socket, "bob").await;
        assert_eq!(bob.peer().list_tools(None).await.unwrap().tools.len(), 8);
        bob.cancel().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn 允许列表里写下当前_uid_就能访问租户() {
        let (dir, backend, service, access) = setup_with(|config| {
            config.tenants.insert(
                "alice".to_string(),
                TenantConfig {
                    uids: vec![my_uid()],
                },
            );
        })
        .await;
        let socket = dir.0.join("boxes.sock");
        let listener = bind_unix(&socket).await.unwrap();
        let server = tokio::spawn(serve_unix(listener, service, access));

        let alice = connect_bound(&socket, "alice").await;
        let result = call_tool(
            &alice,
            "fs_write",
            json!({"path": "note.txt", "content": "hello"}),
        )
        .await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);
        alice.cancel().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn 守护进程没启动时桥接报清楚错误() {
        let dir = TempDir::new("daemon-missing");
        let socket = dir.0.join("nope.sock");
        let (io, _keep) = tokio::io::duplex(64);
        let (read, write) = tokio::io::split(io);
        let error = bridge(read, write, &socket, "alice").await.unwrap_err();
        assert!(matches!(error, DaemonError::Connect { .. }));
        let message = error.to_string();
        assert!(message.contains("boxes serve"), "实际: {message}");
    }

    #[tokio::test]
    async fn 代理_stdio_先校验租户() {
        let error = proxy_stdio("/tmp/boxes-does-not-exist.sock", "../bad")
            .await
            .unwrap_err();
        assert!(matches!(error, DaemonError::InvalidTenant(_)));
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
    async fn bind_unix_with_支持自定义权限() {
        let dir = TempDir::new("daemon-mode");
        let socket = dir.0.join("boxes.sock");
        let listener = bind_unix_with(
            &socket,
            SocketOptions {
                mode: 0o660,
                group: None,
            },
        )
        .await
        .unwrap();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);
        drop(listener);
    }
}
