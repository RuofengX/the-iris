//! 本机 shell MCP：把本机命令执行包装成给 infer 用的工具服务。
//!
//! 与 `irish` 的 `::` 本机 shell MCP 同一套做法：在随机端口上提供 Streamable HTTP
//! MCP（`/mcp/<随机路径令牌>`），每个请求要求 `Authorization: Bearer <随机令牌>`；
//! infer 通过请求 metadata 的 `iris.mcp` 拿到 URL 与令牌，在推理中直接调用本机
//! shell 工具。
//!
//! 密钥边界：路径令牌与 Bearer 令牌都在启动时随机生成，只存在进程内存；
//! `Debug` 不打印令牌。取消：rmcp 的请求取消令牌结束时结束子进程。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::task::JoinHandle;

use crate::connection::Endpoint;

/// `shell` 工具名（与 irish 本机 MCP 保持一致）。
pub const TOOL_SHELL: &str = "shell";

/// 本机 shell 工具参数。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellArgs {
    /// 要执行的命令（Windows 用 PowerShell，其它平台用 sh）。
    pub command: String,
}

/// 本机 shell MCP 的运行配置。
#[derive(Clone, Debug, Default)]
pub struct LocalShellConfig {
    /// 工作目录；`None` 用进程当前目录。
    pub cwd: Option<PathBuf>,
    /// 覆盖 shell 程序（默认 Windows 为 `powershell.exe`，其它为 `sh`）。
    pub shell: Option<String>,
}

/// 已启动的本机 shell MCP 服务句柄；drop 时停止服务。
pub struct LocalShellServer {
    addr: SocketAddr,
    path_token: String,
    token: String,
    task: JoinHandle<()>,
}

impl LocalShellServer {
    /// 在 `bind` 地址上启动服务（端口 0 为随机可用端口）。
    ///
    /// 写给 infer 的 URL 主机名由 [`endpoint`](Self::endpoint) 的调用方传入：本地
    /// WSL2 后端要填 WSL 里能访问到的 Windows 宿主地址（不能用 127.0.0.1）。
    pub async fn start(bind: SocketAddr, config: LocalShellConfig) -> Result<Self, String> {
        let listener = tokio::net::TcpListener::bind(bind)
            .await
            .map_err(|error| format!("绑定本机 shell MCP {bind} 失败：{error}"))?;
        let addr = listener
            .local_addr()
            .map_err(|error| format!("读取本机 shell MCP 监听地址失败：{error}"))?;
        let path_token = random_hex(16)?;
        let token = random_hex(32)?;
        let handler = ShellHandler {
            config: Arc::new(config),
        };
        let service = StreamableHttpService::new(
            move || Ok(handler.clone()),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default(),
        );
        let router = Router::new()
            .route_service(&format!("/mcp/{path_token}"), service)
            .layer(middleware::from_fn_with_state(
                Arc::new(token.clone()),
                guard_bearer,
            ));
        let task = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router.into_make_service()).await {
                eprintln!("iris-app：本机 shell MCP 服务结束：{error}");
            }
        });
        Ok(Self {
            addr,
            path_token,
            token,
            task,
        })
    }

    /// 写给 infer 的 MCP 端点（URL 带随机路径令牌与 Bearer 凭据）。
    pub fn endpoint(&self, advertise_host: &str) -> Endpoint {
        Endpoint {
            url: format!(
                "http://{advertise_host}:{}/mcp/{}",
                self.addr.port(),
                self.path_token
            ),
            token: Some(self.token.clone()),
        }
    }

    /// 监听地址。
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// 给 infer `iris.mcp` 使用的 `McpConfig`。
    pub fn mcp_config(&self, advertise_host: &str) -> core::McpConfig {
        let endpoint = self.endpoint(advertise_host);
        let authorization = endpoint.authorization();
        core::McpConfig {
            name: "local-shell".to_string(),
            url: Some(endpoint.url),
            authorization,
            ..core::McpConfig::default()
        }
    }
}

impl Drop for LocalShellServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 随机十六进制令牌。
fn random_hex(bytes: usize) -> Result<String, String> {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).map_err(|error| format!("生成随机令牌失败：{error}"))?;
    let mut token = String::with_capacity(bytes * 2);
    for byte in buffer {
        use std::fmt::Write as _;
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

/// Bearer 鉴权中间件：缺凭据或凭据不对返回 401，不进入 MCP 会话。
async fn guard_bearer(
    State(token): State<Arc<String>>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let value = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if !core::config::bearer_matches(value, token.as_bytes()) {
        let mut response = (StatusCode::UNAUTHORIZED, "端点需要 Bearer 凭据").into_response();
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
        return response;
    }
    next.run(request).await
}

/// 本机 shell MCP 处理器。
#[derive(Clone)]
struct ShellHandler {
    config: Arc<LocalShellConfig>,
}

#[tool_router]
impl ShellHandler {
    #[tool(
        name = "shell",
        description = "在用户本机 shell 里执行命令（Windows 用 PowerShell，其它平台用 sh），返回退出码与标准输出/标准错误。取消会结束子进程。"
    )]
    async fn shell(
        &self,
        Parameters(args): Parameters<ShellArgs>,
        cancel: core::Cancel,
    ) -> Result<String, String> {
        run_shell(&self.config, &args.command, &cancel).await
    }
}

#[tool_handler(router = Self::tool_router())]
impl ServerHandler for ShellHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("iris-app", env!("CARGO_PKG_VERSION")))
    }
}

/// 执行一条本机命令，返回退出码与输出。
async fn run_shell(
    config: &LocalShellConfig,
    command: &str,
    cancel: &core::Cancel,
) -> Result<String, String> {
    if command.trim().is_empty() {
        return Err("命令不能为空".to_string());
    }
    let mut process = if let Some(shell) = &config.shell {
        let mut process = tokio::process::Command::new(shell);
        process.arg("-c").arg(command);
        process
    } else if cfg!(windows) {
        let mut process = tokio::process::Command::new("powershell.exe");
        process
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(command);
        process
    } else {
        let mut process = tokio::process::Command::new("sh");
        process.arg("-c").arg(command);
        process
    };
    if let Some(cwd) = &config.cwd {
        process.current_dir(cwd);
    }
    process.kill_on_drop(true);
    process
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = process
        .spawn()
        .map_err(|error| format!("启动本机 shell 失败：{error}"))?;
    let mut wait = tokio::spawn(async move { child.wait_with_output().await });
    let cancel_watch = cancel.clone();
    let output = tokio::select! {
        biased;
        _ = cancel_watch.cancelled() => {
            wait.abort();
            return Err("命令已取消".to_string());
        }
        result = &mut wait => result
            .map_err(|error| format!("等待本机 shell 失败：{error}"))?
            .map_err(|error| format!("等待本机 shell 失败：{error}"))?,
    };
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut text = format!("exit_code: {code}\n");
    if !stdout.is_empty() {
        text.push_str("stdout:\n");
        text.push_str(&stdout);
        if !stdout.ends_with('\n') {
            text.push('\n');
        }
    }
    if !stderr.is_empty() {
        text.push_str("stderr:\n");
        text.push_str(&stderr);
        if !stderr.ends_with('\n') {
            text.push('\n');
        }
    }
    Ok(text)
}

/// 从 `CallToolResult` 里取全部文本块（测试用）。
#[cfg(test)]
fn tool_text(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            rmcp::model::ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn start_test_server() -> LocalShellServer {
        LocalShellServer::start(
            "127.0.0.1:0".parse().unwrap(),
            LocalShellConfig {
                cwd: None,
                shell: Some("sh".to_string()),
            },
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn 本机_shell_mcp_带凭据可连且缺凭据被拒() {
        let server = start_test_server().await;
        let endpoint = server.endpoint("127.0.0.1");
        let config = server.mcp_config("127.0.0.1");
        assert!(config.url.as_deref().unwrap().contains("/mcp/"));
        assert!(
            config
                .authorization
                .as_deref()
                .unwrap()
                .starts_with("Bearer ")
        );

        // 正确凭据：能握手并调用 shell 工具。
        let client = core::McpServer::connect(config)
            .await
            .expect("连接本机 MCP");
        let result = client
            .call_tool(
                TOOL_SHELL,
                serde_json::json!({"command": "echo hello-local"}),
            )
            .await
            .expect("调用 shell 工具");
        let text = tool_text(&result);
        assert!(text.contains("hello-local"), "实际: {text}");
        assert!(text.contains("exit_code: 0"), "实际: {text}");

        // 缺凭据：401，不放行。
        let response = reqwest::Client::new()
            .post(&endpoint.url)
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 401);
    }

    #[tokio::test]
    async fn 本机_shell_能取到退出码与错误输出() {
        let server = start_test_server().await;
        let client = core::McpServer::connect(server.mcp_config("127.0.0.1"))
            .await
            .unwrap();
        let result = client
            .call_tool(
                TOOL_SHELL,
                serde_json::json!({"command": "echo oops >&2; exit 3"}),
            )
            .await
            .unwrap();
        let text = tool_text(&result);
        assert!(text.contains("exit_code: 3"), "实际: {text}");
        assert!(text.contains("oops"), "实际: {text}");
    }
}
