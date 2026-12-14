//! MCP 适配：按配置连上服务器，把它的工具接成本项目的工具。
//!
//! 协议本身由官方 Rust SDK `rmcp` 实现，这里只做三件事：读配置、按配置选传输
//! （stdio 子进程或 streamable HTTP）、把 `tools/list` 与 `tools/call` 转成
//! rig 的 `DynamicTool`。
//!
//! 沙箱与系统调用边界不在这里做。MCP 服务器所在的环境就是智能体运行的环境。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderName, HeaderValue};
use rig_core::completion::message::ToolName;
use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use rig_core::wasm_compat::WasmBoxedFuture;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
    Implementation, Tool as McpTool,
};
use rmcp::service::RunningService;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{Peer, RoleClient, ServiceExt};
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use tokio::sync::Mutex;

/// 单次工具调用的默认上限。
const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// 连接方式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// 启动子进程，走标准输入输出。
    #[default]
    Stdio,
    /// 连一个 streamable HTTP 端点。
    Http,
}

/// 一个 MCP 服务器的连接配置。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    /// 服务器名。工具加前缀时也用它。
    pub name: String,
    /// 连接方式，默认 stdio。
    pub transport: Transport,
    /// HTTP 端点的 URL，`transport = "http"` 时必填。
    pub url: Option<String>,
    /// 附加请求头，HTTP 模式用。
    pub headers: HashMap<String, String>,
    /// Authorization 头的值，HTTP 模式用。
    pub authorization: Option<String>,
    /// 启动命令。
    pub command: String,
    /// 命令参数。
    pub args: Vec<String>,
    /// 环境变量。
    pub env: HashMap<String, String>,
    /// 工作目录。
    pub cwd: Option<String>,
    /// 工具名加 `<服务器名>__` 前缀，避免多个服务器撞名。
    pub prefix_tools: bool,
    /// 单次调用上限，秒。
    pub timeout_secs: Option<u64>,
}

impl McpConfig {
    /// 从 JSON 文本读一份配置。数组或 `{"servers": [...]}` 都可以。
    pub fn list(text: &str) -> Result<Vec<Self>, McpError> {
        let value: Value =
            serde_json::from_str(text).map_err(|error| McpError::Config(error.to_string()))?;
        let items = match value {
            Value::Array(items) => items,
            Value::Object(mut map) => match map.remove("servers") {
                Some(Value::Array(items)) => items,
                _ => vec![Value::Object(map)],
            },
            other => {
                return Err(McpError::Config(format!(
                    "配置应当是对象或数组，实得 {other}"
                )));
            }
        };
        items
            .into_iter()
            .map(|item| {
                serde_json::from_value(item).map_err(|error| McpError::Config(error.to_string()))
            })
            .collect()
    }

    /// 是否是 HTTP 模式。
    pub fn is_http(&self) -> bool {
        self.transport == Transport::Http
    }

    /// 从文件读配置。
    pub async fn list_from_path(path: impl AsRef<Path>) -> Result<Vec<Self>, McpError> {
        let text = tokio::fs::read_to_string(path)
            .await
            .map_err(|error| McpError::Config(error.to_string()))?;
        Self::list(&text)
    }
}

/// MCP 相关的错误。
#[derive(Debug, Error)]
pub enum McpError {
    /// 配置读不出来。
    #[error("读 MCP 配置失败: {0}")]
    Config(String),

    /// 进程起不来。
    #[error("启动 MCP 服务器 {server} 失败: {message}")]
    Spawn {
        /// 服务器名。
        server: String,
        /// 原因。
        message: String,
    },

    /// 握手失败。
    #[error("MCP 服务器 {server} 握手失败: {message}")]
    Handshake {
        /// 服务器名。
        server: String,
        /// 原因。
        message: String,
    },

    /// 列工具失败。
    #[error("MCP 服务器 {server} 列工具失败: {message}")]
    ListTools {
        /// 服务器名。
        server: String,
        /// 原因。
        message: String,
    },

    /// 工具名转不成 rig 的名字。
    #[error("MCP 工具名不可用: {0}")]
    ToolName(String),
}

/// 连上的一个 MCP 服务器。
///
/// 工具各自持有连接，所以丢掉这个句柄不会断掉已经交出去的工具。
pub struct McpServer {
    connection: Arc<Connection>,
}

struct Connection {
    name: String,
    peer: Peer<RoleClient>,
    service: Mutex<Option<RunningService<RoleClient, ClientConfig>>>,
    timeout: Duration,
}

impl McpServer {
    /// 起进程、握手，拿到可用的服务器。
    pub async fn connect(config: McpConfig) -> Result<Self, McpError> {
        let name = server_name(&config);
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new(name.clone(), env!("CARGO_PKG_VERSION")),
        );

        let service = match config.transport {
            Transport::Stdio => {
                let transport = stdio_transport(&config, &name)?;
                client
                    .serve(transport)
                    .await
                    .map_err(|error| McpError::Handshake {
                        server: name.clone(),
                        message: error.to_string(),
                    })?
            }
            Transport::Http => {
                let transport = StreamableHttpClientTransport::from_config(http_config(&config)?);
                client
                    .serve(transport)
                    .await
                    .map_err(|error| McpError::Handshake {
                        server: name.clone(),
                        message: error.to_string(),
                    })?
            }
        };

        let peer = service.peer().clone();
        Ok(Self {
            connection: Arc::new(Connection {
                name,
                peer,
                service: Mutex::new(Some(service)),
                timeout: Duration::from_secs(config.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS)),
            }),
        })
    }

    /// 服务器名。
    pub fn name(&self) -> &str {
        &self.connection.name
    }

    /// 把服务器上的工具全部取回来，包成 rig 的工具。
    pub async fn tools(&self, prefix: bool) -> Result<Vec<DynamicTool>, McpError> {
        let tools = self
            .connection
            .peer
            .list_all_tools()
            .await
            .map_err(|error| McpError::ListTools {
                server: self.connection.name.clone(),
                message: error.to_string(),
            })?;

        tools
            .into_iter()
            .map(|tool| self.wrap(tool, prefix))
            .collect()
    }

    /// 关闭连接。
    pub async fn shutdown(self) -> Result<(), McpError> {
        let mut service = self.connection.service.lock().await.take();
        if let Some(service) = service.as_mut() {
            service.close().await.map_err(|error| McpError::Handshake {
                server: self.connection.name.clone(),
                message: error.to_string(),
            })?;
        }
        Ok(())
    }

    fn wrap(&self, tool: McpTool, prefix: bool) -> Result<DynamicTool, McpError> {
        let local = if prefix {
            format!("{}__{}", self.connection.name, tool.name)
        } else {
            tool.name.to_string()
        };
        let name = ToolName::new(local.clone()).map_err(|_| McpError::ToolName(local.clone()))?;
        let description = tool
            .description
            .as_deref()
            .map(str::to_string)
            .unwrap_or_default();
        let schema = Value::Object((*tool.input_schema).clone());

        let connection = Arc::clone(&self.connection);
        let remote = tool.name.to_string();
        Ok(DynamicTool::new(
            name,
            description,
            schema,
            move |arguments: Value| -> WasmBoxedFuture<
                'static,
                Result<ToolOutput, ToolExecutionError>,
            > {
                let connection = Arc::clone(&connection);
                let remote = remote.clone();
                Box::pin(async move { connection.call(&remote, arguments).await })
            },
        ))
    }
}

/// 服务器名。没写就用命令或 URL。
fn server_name(config: &McpConfig) -> String {
    if !config.name.trim().is_empty() {
        return config.name.clone();
    }
    if config.transport == Transport::Http {
        return config.url.clone().unwrap_or_else(|| "mcp".to_string());
    }
    config.command.clone()
}

/// stdio：起子进程当传输。
fn stdio_transport(config: &McpConfig, name: &str) -> Result<TokioChildProcess, McpError> {
    if config.command.trim().is_empty() {
        return Err(McpError::Config("stdio 模式需要 command".to_string()));
    }

    let mut command = tokio::process::Command::new(&config.command);
    command.args(&config.args);
    if let Some(cwd) = &config.cwd {
        command.current_dir(cwd);
    }
    for (key, value) in &config.env {
        command.env(key, value);
    }

    TokioChildProcess::new(command).map_err(|error| McpError::Spawn {
        server: name.to_string(),
        message: error.to_string(),
    })
}

/// HTTP：拼好传输配置。
fn http_config(config: &McpConfig) -> Result<StreamableHttpClientTransportConfig, McpError> {
    let url = config
        .url
        .as_deref()
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| McpError::Config("http 模式需要 url".to_string()))?;

    let mut transport = StreamableHttpClientTransportConfig::with_uri(url);
    if let Some(authorization) = &config.authorization {
        transport.auth_header = Some(authorization.clone());
    }
    for (name, value) in &config.headers {
        let header = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| McpError::Config(format!("请求头名不合法 {name}: {error}")))?;
        let value = HeaderValue::from_str(value)
            .map_err(|error| McpError::Config(format!("请求头值不合法 {name}: {error}")))?;
        transport.custom_headers.insert(header, value);
    }

    Ok(transport)
}

impl Connection {
    async fn call(&self, tool: &str, arguments: Value) -> Result<ToolOutput, ToolExecutionError> {
        let Value::Object(arguments) = arguments else {
            return Err(ToolExecutionError::other("参数必须是 JSON 对象"));
        };

        let params = CallToolRequestParams::new(tool.to_string()).with_arguments(arguments);
        let pending = self.peer.call_tool(params);
        let result = match tokio::time::timeout(self.timeout, pending).await {
            Err(_) => {
                return Err(ToolExecutionError::other(format!(
                    "MCP 工具 {tool} 超过 {} 秒没有返回",
                    self.timeout.as_secs()
                )));
            }
            Ok(Err(error)) => {
                return Err(ToolExecutionError::other(format!(
                    "MCP 服务器 {} 调用 {tool} 失败: {}",
                    self.name,
                    describe(&error)
                )));
            }
            Ok(Ok(result)) => result,
        };

        let text = result_text(&result);
        if result.is_error.unwrap_or(false) {
            Err(ToolExecutionError::other(text))
        } else {
            Ok(ToolOutput::text(text))
        }
    }
}

/// 把 MCP 的返回内容拼成一段文本。
fn result_text(result: &CallToolResult) -> String {
    let mut parts: Vec<String> = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.clone()),
            ContentBlock::Resource(resource) => Some(resource.get_text()),
            _ => None,
        })
        .collect();

    if parts.is_empty()
        && let Some(structured) = &result.structured_content
    {
        parts.push(structured.to_string());
    }

    if parts.is_empty() {
        "（工具没有返回可读内容）".to_string()
    } else {
        parts.join("\n")
    }
}

/// MCP 错误转成一句人话。
fn describe(error: &rmcp::ServiceError) -> String {
    match error {
        rmcp::ServiceError::McpError(data) => format!("{}: {}", data.code.0, data.message),
        rmcp::ServiceError::Timeout { timeout } => format!("超时 {timeout:?}"),
        rmcp::ServiceError::TransportClosed => "连接已断开".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn python() -> Option<String> {
        for candidate in ["python3", "python"] {
            let ok = std::process::Command::new(candidate)
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success());
            if ok {
                return Some(candidate.to_string());
            }
        }
        None
    }

    fn fixture() -> std::path::PathBuf {
        let path = std::env::temp_dir().join("the-iris-mcp-fixture.py");
        std::fs::write(&path, include_str!("mcp_fixture.py")).expect("写测试服务器失败");
        path
    }

    async fn connect(name: &str, prefix: bool) -> Option<McpServer> {
        let interpreter = python()?;
        let config = McpConfig {
            name: name.to_string(),
            command: interpreter,
            args: vec!["-u".to_string(), fixture().display().to_string()],
            prefix_tools: prefix,
            timeout_secs: Some(10),
            ..McpConfig::default()
        };
        Some(McpServer::connect(config).await.expect("连接失败"))
    }

    #[tokio::test]
    async fn 列出并调用工具() {
        let Some(server) = connect("fixture", false).await else {
            return;
        };

        let tools = server.tools(false).await.unwrap();
        assert_eq!(tools.len(), 2);

        let echo = tools
            .iter()
            .find(|tool| tool.name().as_str() == "echo")
            .expect("要有 echo 工具");
        let output = echo.run(json!({"text": "喂"})).await.unwrap();
        assert_eq!(output.as_text(), Some("回声: 喂"));

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn 失败结果变成错误() {
        let Some(server) = connect("fixture", false).await else {
            return;
        };
        let tools = server.tools(false).await.unwrap();
        let fail = tools
            .iter()
            .find(|tool| tool.name().as_str() == "fail")
            .expect("要有 fail 工具");

        let error = fail.run(json!({})).await.unwrap_err();
        assert!(error.to_string().contains("故意失败"), "实际: {error}");

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn 前缀避免撞名() {
        let Some(server) = connect("fixture", true).await else {
            return;
        };
        let tools = server.tools(true).await.unwrap();
        assert!(
            tools
                .iter()
                .all(|tool| tool.name().as_str().starts_with("fixture__"))
        );
        server.shutdown().await.unwrap();
    }

    #[test]
    fn http_配置解析() {
        let configs = McpConfig::list(
            r#"[{"name":"remote","transport":"http","url":"https://example.com/mcp",
                 "authorization":"Bearer token",
                 "headers":{"X-Tenant":"abc"}}]"#,
        )
        .unwrap();
        assert_eq!(configs.len(), 1);
        assert!(configs[0].is_http());
        assert_eq!(configs[0].url.as_deref(), Some("https://example.com/mcp"));
        assert_eq!(configs[0].authorization.as_deref(), Some("Bearer token"));
        assert_eq!(
            configs[0].headers.get("X-Tenant").map(String::as_str),
            Some("abc")
        );

        let stdio = McpConfig::list(r#"{"command":"npx"}"#).unwrap();
        assert!(!stdio[0].is_http());
    }

    #[test]
    fn 配置可以是对象也可以是数组() {
        let one = McpConfig::list(r#"{"name":"a","command":"npx"}"#).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].name, "a");

        let many = McpConfig::list(r#"[{"name":"a"},{"name":"b"}]"#).unwrap();
        assert_eq!(many.len(), 2);

        let wrapped = McpConfig::list(r#"{"servers":[{"name":"c"}]}"#).unwrap();
        assert_eq!(wrapped[0].name, "c");
    }
}
