//! MCP 适配：按配置连上服务器，把它的工具接成本项目的工具。
//!
//! 协议本身由官方 Rust SDK `rmcp` 实现，连接后的工具适配由 `rig-rmcp` 的
//! `McpConnection` 与 `McpTool` 实现。这里只做三件上游不接管的事：
//! 读配置、按配置选传输（stdio 子进程或 streamable HTTP）、把
//! `RunningService` 交给 `McpConnection`。
//!
//! 沙箱与系统调用边界不在这里做。MCP 服务器所在的环境就是智能体运行的环境。

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use http::{HeaderName, HeaderValue};
use rig_core::completion::message::ToolName;
use rig_core::tool::DynamicTool;
use rig_rmcp::McpConnection;
use rmcp::model::{ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::{RunningService, Service};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{RoleClient, ServiceExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// 单次工具调用的默认上限。
///
/// `rig-rmcp` 的 `DEFAULT_MCP_TOOL_TIMEOUT` 是 300 秒。这里保留项目自己的
/// 120 秒，配置项 `timeout_secs` 的语义因此不变。
const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// 连接方式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// 启动子进程，走标准输入输出。
    #[default]
    Stdio,
    /// 连一个 streamable HTTP 端点。
    Http,
}

/// 一个 MCP 服务器的连接配置。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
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

    /// 工具与工具箱里已有的工具重名。
    ///
    /// 工具名是模型调用时的唯一标识，重名不静默保留其中一份。
    #[error("工具重名: {0}")]
    Duplicate(String),
}

/// 连上的一个 MCP 服务器。
///
/// 工具各自持有连接，所以丢掉这个句柄不会断掉已经交出去的工具。
pub struct McpServer {
    name: String,
    connection: McpConnection,
    timeout: Duration,
}

impl McpServer {
    /// 起进程、握手，拿到可用的服务器。
    pub async fn connect(config: McpConfig) -> Result<Self, McpError> {
        let name = server_name(&config);
        let timeout = Duration::from_secs(config.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS));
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

        Ok(Self::attach_with(name, service, timeout))
    }

    /// 接管一个已经握手完成的连接。
    ///
    /// 用在内存管道上做测试，或者把别人的连接交进来。
    pub fn attach<S: Service<RoleClient>>(
        service: RunningService<RoleClient, S>,
        name: &str,
    ) -> Self {
        Self::attach_with(
            name.to_string(),
            service,
            Duration::from_secs(DEFAULT_TIMEOUT_SECS),
        )
    }

    fn attach_with<S: Service<RoleClient>>(
        name: String,
        service: RunningService<RoleClient, S>,
        timeout: Duration,
    ) -> Self {
        Self {
            name,
            connection: McpConnection::new(service),
            timeout,
        }
    }

    /// 服务器名。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 把服务器上的工具全部取回来，包成 rig 的工具。
    ///
    /// `prefix` 为真时工具名加上 `<服务器名>__` 前缀。前缀只改模型看到的
    /// 名字，调用时仍发给服务器它自己的工具名。
    pub async fn tools(&self, prefix: bool) -> Result<Vec<DynamicTool>, McpError> {
        let tools = self
            .connection
            .tools()
            .await
            .map_err(|error| McpError::ListTools {
                server: self.name.clone(),
                message: error.to_string(),
            })?;

        tools
            .into_iter()
            .map(|tool| {
                let tool = tool.with_timeout(self.timeout);
                let tool = if prefix {
                    let local = format!("{}__{}", self.name, tool.definition().name);
                    let name = ToolName::new(local.clone())
                        .map_err(|_| McpError::ToolName(local.clone()))?;
                    tool.with_name(name)
                } else {
                    tool
                };
                DynamicTool::try_from(tool).map_err(|error| McpError::ToolName(error.to_string()))
            })
            .collect()
    }

    /// 关闭连接。
    pub async fn shutdown(self) {
        self.connection.close().await;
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

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::Arc;

    use rmcp::handler::server::ServerHandler;
    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool as McpTool,
    };
    use rmcp::service::RequestContext;
    use rmcp::transport::async_rw::AsyncRwTransport;
    use rmcp::{RoleServer, ServiceExt};
    use serde_json::json;

    use super::*;

    /// 测试服务器：echo 回显，fail 报错。
    #[derive(Clone)]
    struct Fixture;

    fn schema(value: serde_json::Value) -> Arc<serde_json::Map<String, serde_json::Value>> {
        Arc::new(value.as_object().cloned().unwrap_or_default())
    }

    impl ServerHandler for Fixture {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ListToolsResult, rmcp::ErrorData>> + Send + '_ {
            std::future::ready(Ok(ListToolsResult::with_all_items(vec![
                McpTool::new(
                    "echo",
                    "回声",
                    schema(json!({
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                        "required": ["text"],
                    })),
                ),
                McpTool::new("fail", "总是失败", schema(json!({"type": "object"}))),
            ])))
        }

        fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<CallToolResponse, rmcp::ErrorData>> + Send + '_ {
            let text = match request.name.as_ref() {
                "echo" => {
                    let value = request
                        .arguments
                        .as_ref()
                        .and_then(|arguments| arguments.get("text"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    CallToolResult::success(vec![ContentBlock::text(format!("回声: {value}"))])
                }
                "fail" => CallToolResult::error(vec![ContentBlock::text("故意失败")]),
                other => {
                    CallToolResult::error(vec![ContentBlock::text(format!("未知工具 {other}"))])
                }
            };
            std::future::ready(Ok(CallToolResponse::Complete(text)))
        }
    }

    /// 在内存管道上起一对服务端与客户端。
    async fn pair() -> (
        RunningService<RoleServer, Fixture>,
        RunningService<RoleClient, ClientConfig>,
    ) {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);

        let client_transport = AsyncRwTransport::<RoleClient, _, _>::new(client_read, client_write);
        let server_transport = AsyncRwTransport::<RoleServer, _, _>::new(server_read, server_write);

        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("the-iris-test", "0.1.0"),
        );
        let (server, client) = tokio::join!(
            Fixture.serve(server_transport),
            client.serve(client_transport)
        );
        (
            server.expect("服务器握手失败"),
            client.expect("客户端握手失败"),
        )
    }

    #[tokio::test]
    async fn 列出并调用工具() {
        let (_server, client) = pair().await;
        let mcp = McpServer::attach(client, "fixture");

        let tools = mcp.tools(false).await.unwrap();
        assert_eq!(tools.len(), 2);

        let echo = tools
            .iter()
            .find(|tool| tool.name().as_str() == "echo")
            .expect("要有 echo 工具");
        let output = echo.run(json!({"text": "喂"})).await.unwrap();
        assert_eq!(output.as_text(), Some("回声: 喂"));
    }

    #[tokio::test]
    async fn 失败结果变成错误() {
        let (_server, client) = pair().await;
        let mcp = McpServer::attach(client, "fixture");

        let tools = mcp.tools(false).await.unwrap();
        let fail = tools
            .iter()
            .find(|tool| tool.name().as_str() == "fail")
            .expect("要有 fail 工具");
        let error = fail.run(json!({})).await.unwrap_err();
        // 上游把工具自己的输出放在 model_output，诊断文本只写“报了执行错误”。
        let feedback = error.model_feedback().unwrap_or_default();
        assert!(feedback.contains("故意失败"), "实际: {feedback}");
    }

    #[tokio::test]
    async fn 前缀避免撞名() {
        let (_server, client) = pair().await;
        let mcp = McpServer::attach(client, "fixture");

        let tools = mcp.tools(true).await.unwrap();
        assert!(
            tools
                .iter()
                .all(|tool| tool.name().as_str().starts_with("fixture__"))
        );
    }

    #[test]
    fn 解析传输配置() {
        // 单个对象、数组、带 servers 的包装都能读。
        let one = McpConfig::list(r#"{"name":"a","command":"npx"}"#).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].name, "a");

        let many = McpConfig::list(r#"[{"name":"a"},{"name":"b"}]"#).unwrap();
        assert_eq!(many.len(), 2);

        let wrapped = McpConfig::list(r#"{"servers":[{"name":"c"}]}"#).unwrap();
        assert_eq!(wrapped[0].name, "c");

        // http 传输带 url、授权与额外请求头；没有 url 就是 stdio。
        let configs = McpConfig::list(
            r#"[{"name":"remote","transport":"http","url":"https://example.com/mcp",
                 "authorization":"Bearer token",
                 "headers":{"X-Tenant":"abc"}}]"#,
        )
        .unwrap();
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
}
