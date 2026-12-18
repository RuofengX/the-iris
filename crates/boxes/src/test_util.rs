//! 测试共用工具：临时目录、环境变量锁、测试配置与真实 UDS HTTP MCP 服务。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::task::JoinHandle;

use crate::backend::mock::MockBackend;
use crate::config::{Config, current_uid_gid};
use crate::daemon::{self, SocketOptions};
use crate::service::Service;
use crate::tenant::TenantAccess;

/// 环境变量是进程级状态，相关测试必须串行。
pub static ENV_LOCK: Mutex<()> = Mutex::new(());

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// 每个测试独立的临时目录，结束时删除。
pub struct TempDir(pub PathBuf);

impl TempDir {
    /// 新建临时目录。
    pub fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from("/tmp").join(format!(
            "the-iris-boxes-{}-{label}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录失败");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 测试用配置：工作目录与套接字都在临时目录下。
pub fn test_config(dir: &TempDir) -> Config {
    Config {
        workspace_root: dir.0.join("workspaces").to_string_lossy().into_owned(),
        socket_path: dir.0.join("boxes.sock").to_string_lossy().into_owned(),
        engine_endpoint: "unix:///run/user/0/podman/podman.sock".to_string(),
        ..Config::default()
    }
}

/// 跑在真实 Unix 域套接字上的 boxes MCP 服务。
pub struct TestEnv {
    /// 临时目录（套接字与工作目录都在里面），最后释放。
    _dir: TempDir,
    /// mock 容器后端。
    pub backend: Arc<MockBackend>,
    /// 服务状态。
    pub service: Arc<Service>,
    /// 监听套接字路径。
    pub socket: PathBuf,
    server: JoinHandle<()>,
}

impl TestEnv {
    /// 用默认配置启动测试服务。
    pub async fn new(label: &str) -> Self {
        Self::with_config(label, |_| {}).await
    }

    /// 先改配置再启动测试服务。
    pub async fn with_config(label: &str, tweak: impl FnOnce(&mut Config)) -> Self {
        let dir = TempDir::new(label);
        let mut config = test_config(&dir);
        tweak(&mut config);
        let access = Arc::new(TenantAccess::new(current_uid_gid().0, &config.tenants));
        let backend = Arc::new(MockBackend::new());
        let service = Arc::new(Service::new(config, backend.clone()).unwrap());
        let socket = dir.0.join("boxes.sock");
        let listener = daemon::bind_unix_with(
            &socket,
            SocketOptions {
                mode: 0o660,
                group: None,
            },
        )
        .await
        .expect("绑定 boxes 套接字失败");
        let server = tokio::spawn({
            let service = Arc::clone(&service);
            let access = Arc::clone(&access);
            async move {
                let backend = daemon::DaemonBackend::local(service);
                let _ = daemon::serve_unix(listener, backend, access).await;
            }
        });
        Self {
            _dir: dir,
            backend,
            service,
            socket,
            server,
        }
    }

    /// 通过 core 的 MCP 客户端连上指定租户的 UDS HTTP 端点。
    pub async fn connect(&self, tenant: &str) -> core::McpServer {
        connect_mcp(&self.socket, tenant).await
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// 直接用 UDS HTTP MCP 客户端连接指定租户端点。
pub async fn connect_mcp(socket: &Path, tenant: &str) -> core::McpServer {
    core::McpServer::connect(core::McpConfig {
        name: "boxes-test".to_string(),
        url: Some(format!("http://localhost/tenants/{tenant}/mcp")),
        socket: Some(socket.to_string_lossy().into_owned()),
        ..core::McpConfig::default()
    })
    .await
    .expect("连接 UDS HTTP MCP 失败")
}

/// 用 core 的 MCP 客户端列出工具名（排序后返回）。
pub async fn tool_names(mcp: &core::McpServer) -> Vec<String> {
    let mut names: Vec<String> = mcp
        .tools(false)
        .await
        .expect("列工具失败")
        .iter()
        .map(|tool| tool.name().as_str().to_string())
        .collect();
    names.sort();
    names
}

/// 用 core 的 MCP 客户端调用工具：成功返回文本，失败返回模型可见的错误文本。
pub async fn call_tool(
    mcp: &core::McpServer,
    name: &str,
    arguments: Value,
) -> Result<String, String> {
    let tools = mcp.tools(false).await.expect("列工具失败");
    let tool = tools
        .into_iter()
        .find(|tool| tool.name().as_str() == name)
        .unwrap_or_else(|| panic!("缺少工具 {name}"));
    match tool.run(arguments).await {
        Ok(output) => Ok(output.as_text().unwrap_or_default().to_string()),
        Err(error) => Err(error
            .model_feedback()
            .map(str::to_string)
            .unwrap_or_else(|| error.to_string())),
    }
}
