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
//! 套接字绑定、accept 循环与 stdio 桥接直接用 [`core::daemon`] 的共享实现；
//! 这里只保留租户前言、`SO_PEERCRED` 授权与按连接建 handler。
//! 标准输出是 MCP 协议通道；本模块只往 stderr 写日志与错误。

use std::io;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::net::{UnixListener, UnixStream};

pub use core::daemon::{SocketOptions, bind_unix_with};

use crate::mcp::BoxesHandler;
use crate::service::Service;
use crate::tenant::{TenantAccess, validate_tenant};

/// 连接前言单行（含换行）的最大字节数。
///
/// 前言只是一行 `{"tenant":"<id>"}`，租户 id 最长也有严格校验；4 KiB
/// 足够任何合法前言，同时挡住同组进程一直发送不换行字节耗尽内存。这是协议
/// framing 保护，不是推理上限。
const MAX_HELLO_BYTES: usize = 4 * 1024;

/// 连接前言。
#[derive(Debug, Serialize, Deserialize)]
struct Hello {
    tenant: String,
}

/// 传输层错误：core 的通用传输错误，加上租户前言与授权专属的错误。
#[derive(Debug, Error)]
pub enum DaemonError {
    /// core 的通用传输错误（绑定、连接、MCP 会话）。
    #[error(transparent)]
    Transport(#[from] core::DaemonError),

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

impl From<io::Error> for DaemonError {
    fn from(error: io::Error) -> Self {
        Self::Transport(error.into())
    }
}

impl DaemonError {
    /// 交给 core 的 accept 循环记日志：core 错误原样透传，其余归入 `Session`。
    fn into_core(self) -> core::DaemonError {
        match self {
            Self::Transport(error) => error,
            other => core::DaemonError::Session(other.to_string()),
        }
    }
}

/// 在 Unix 监听套接字上为每个连接跑一个绑定租户的 MCP 会话，直到监听出错。
///
/// 每条连接先按 [`TenantAccess`] 校验对端 uid 能不能访问前言的租户，拒绝时
/// 直接关连接。
pub async fn serve_unix(
    listener: UnixListener,
    service: Arc<Service>,
    access: Arc<TenantAccess>,
) -> Result<(), core::DaemonError> {
    core::daemon::serve_unix_with(listener, "boxes", move |stream| {
        let service = Arc::clone(&service);
        let access = Arc::clone(&access);
        async move {
            serve_connection(stream, service, access)
                .await
                .map_err(DaemonError::into_core)
        }
    })
    .await
}

/// 读取一行 JSON 前言，返回租户 id 与已读超前的剩余字节。
///
/// 单行前言超过 [`MAX_HELLO_BYTES`] 时立即返回 [`DaemonError::Protocol`]，
/// 不把无换行的字节无限收进内存；调用方收到错误后关闭连接。
async fn read_hello(stream: &mut UnixStream) -> Result<(String, Vec<u8>), DaemonError> {
    let mut buffer = Vec::with_capacity(128);
    let mut chunk = [0u8; 512];
    let newline = loop {
        if let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
            break position;
        }
        if buffer.len() >= MAX_HELLO_BYTES {
            return Err(DaemonError::Protocol(format!(
                "连接前言超过 {MAX_HELLO_BYTES} 字节上限"
            )));
        }
        let remaining = MAX_HELLO_BYTES - buffer.len();
        let limit = chunk.len().min(remaining);
        let read = stream.read(&mut chunk[..limit]).await?;
        if read == 0 {
            return Err(DaemonError::Protocol(
                "连接在发送租户前言前关闭".to_string(),
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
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
    core::daemon::serve_transport(reader, write_half, handler)
        .await
        .map_err(DaemonError::from)
}

/// 读连接方进程的 uid（Unix 域套接字的 `SO_PEERCRED`，由 tokio 封装）。
fn peer_uid(stream: &UnixStream) -> Result<u32, DaemonError> {
    stream
        .peer_cred()
        .map(|credentials| credentials.uid())
        .map_err(DaemonError::PeerCred)
}

/// 连接前言的一行 JSON：`{"tenant":"<id>"}` 加换行。
fn hello_line(tenant: &str) -> Result<Vec<u8>, DaemonError> {
    let hello = Hello {
        tenant: tenant.to_string(),
    };
    let mut line = serde_json::to_vec(&hello)
        .map_err(|error| DaemonError::Protocol(format!("序列化连接前言失败: {error}")))?;
    line.push(b'\n');
    Ok(line)
}

/// 把标准输入输出桥接到正在运行的 boxes，并声明绑定租户。
pub async fn proxy_stdio(socket_path: impl AsRef<Path>, tenant: &str) -> Result<(), DaemonError> {
    validate_tenant(tenant).map_err(DaemonError::InvalidTenant)?;
    let line = hello_line(tenant)?;
    core::daemon::proxy_stdio_with(socket_path, &line)
        .await
        .map_err(DaemonError::from)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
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
    use tokio::io::AsyncWriteExt;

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
    async fn 套接字默认权限_清理遗留套接字_不覆盖普通文件() {
        let dir = TempDir::new("daemon-perm");
        let socket = dir.0.join("boxes.sock");
        let options = SocketOptions::default();
        let listener = bind_unix_with(&socket, options).await.unwrap();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);

        // 活着的监听不能同时绑两次。
        let error = bind_unix_with(&socket, options).await.unwrap_err();
        assert!(matches!(error, core::DaemonError::AlreadyRunning { .. }));
        drop(listener);

        // 遗留套接字文件会被清理后重新绑定。
        assert!(socket.exists());
        let listener = bind_unix_with(&socket, options).await.unwrap();
        drop(listener);

        // 普通文件不删。
        let file = dir.0.join("not-a-socket");
        std::fs::write(&file, "keep").unwrap();
        let error = bind_unix_with(&file, options).await.unwrap_err();
        assert!(matches!(error, core::DaemonError::NotASocket { .. }));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    }

    #[tokio::test]
    async fn unix_套接字上绑定租户并调用工具() {
        let (dir, backend, service, access) = setup().await;
        backend.add_plan("echo", MockPlan::stdout("ok\n", 0));
        let socket = dir.0.join("boxes.sock");
        let listener = bind_unix_with(&socket, SocketOptions::default())
            .await
            .unwrap();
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
    async fn 超长连接前言不换行立即报协议错误() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        // 一直不发送换行，正好写满上限：下一次循环必须立刻报错，不等待更多字节。
        let payload = vec![b'a'; MAX_HELLO_BYTES];
        client.write_all(&payload).await.unwrap();
        let error = tokio::time::timeout(Duration::from_secs(3), read_hello(&mut server))
            .await
            .expect("超长前言应立即返回错误")
            .unwrap_err();
        assert!(matches!(error, DaemonError::Protocol(_)));
        assert!(error.to_string().contains("上限"), "实际: {error}");
    }

    #[tokio::test]
    async fn 超长连接前言被拒绝并关闭连接() {
        let (dir, _backend, service, access) = setup().await;
        let socket = dir.0.join("boxes.sock");
        let listener = bind_unix_with(&socket, SocketOptions::default())
            .await
            .unwrap();
        let server = tokio::spawn(serve_unix(listener, service, access));

        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let payload = vec![b'a'; MAX_HELLO_BYTES + 64];
        stream.write_all(&payload).await.unwrap();
        let mut buffer = [0u8; 64];
        let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buffer))
            .await
            .expect("等待关闭超时")
            .unwrap_or(0);
        assert_eq!(read, 0, "超长前言应导致连接关闭");
        server.abort();
    }

    #[tokio::test]
    async fn 未换行的连接前言在超限前关闭也报协议错误() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.write_all(b"{\"tenant\":\"alice\"}").await.unwrap();
        drop(client);
        let error = read_hello(&mut server).await.unwrap_err();
        assert!(matches!(error, DaemonError::Protocol(_)));
        assert!(error.to_string().contains("关闭"), "实际: {error}");
    }

    #[tokio::test]
    async fn 非法连接前言被拒绝并关闭连接() {
        let (dir, _backend, service, access) = setup().await;
        let socket = dir.0.join("boxes.sock");
        let listener = bind_unix_with(&socket, SocketOptions::default())
            .await
            .unwrap();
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
        let listener = bind_unix_with(&socket, SocketOptions::default())
            .await
            .unwrap();
        let server = tokio::spawn(serve_unix(listener, service, access));

        let (client_io, proxy_io) = tokio::io::duplex(256 * 1024);
        let (proxy_read, proxy_write) = tokio::io::split(proxy_io);
        let proxy_socket = socket.clone();
        let proxy = tokio::spawn(async move {
            let line = hello_line("alice").unwrap();
            core::daemon::bridge(proxy_read, proxy_write, &proxy_socket, &line).await
        });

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
        let listener = bind_unix_with(&socket, SocketOptions::default())
            .await
            .unwrap();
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
        let listener = bind_unix_with(&socket, SocketOptions::default())
            .await
            .unwrap();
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
        let listener = bind_unix_with(&socket, SocketOptions::default())
            .await
            .unwrap();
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
        let line = hello_line("alice").unwrap();
        let error = core::daemon::bridge(read, write, &socket, &line)
            .await
            .unwrap_err();
        assert!(matches!(error, core::DaemonError::Connect { .. }));
        let message = error.to_string();
        assert!(message.contains("请先启动服务"), "实际: {message}");
    }

    #[tokio::test]
    async fn 代理_stdio_先校验租户() {
        let error = proxy_stdio("/tmp/boxes-does-not-exist.sock", "../bad")
            .await
            .unwrap_err();
        assert!(matches!(error, DaemonError::InvalidTenant(_)));
    }
}
