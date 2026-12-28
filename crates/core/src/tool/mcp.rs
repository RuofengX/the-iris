//! MCP 适配：按配置连上 HTTP MCP 服务器，把它的工具接成本项目的工具。
//!
//! 协议本身由官方 Rust SDK `rmcp` 实现，连接后的工具适配由 `rig-rmcp` 的
//! `McpConnection` 与 `McpTool` 实现。这里只做三件上游不接管的事：
//! 读配置、构造 streamable HTTP 客户端（直连 URL 或经 Unix 域套接字）、把
//! `RunningService` 交给 `McpConnection`。
//!
//! 这里不启动子进程：调用者只能传入一个 HTTP MCP 服务（`url`，可选 `socket`），
//! infer 不会以自身身份执行任意 stdio 命令。
//!
//! HTTP 客户端不跟随重定向，避免跨 origin 把 Authorization 等敏感头带到别的
//! 主机。
//!
//! 取消：`rig-rmcp` 0.47.2 的 `McpTool` 在调用 future 被 drop 时只丢掉响应句柄，
//! 不发 `notifications/cancelled`；这里改用 `rmcp` 现成的
//! `ServerSink::call_tool_once`（它带 abandon-on-drop 守卫，会发取消通知），
//! 输出转换仍复用 `rig_rmcp::mcp_result_output` 与 `McpCallToolResult`。
//!
//! # 超时与响应大小
//!
//! - 握手、列工具与工具调用都跟随 [`McpConfig::timeout_secs`]；不填或填 `0` 默认
//!   5 秒上限（[`DEFAULT_TIMEOUT`]），显式大于 0 的值按配置执行。握手用
//!   `tokio::time::timeout` 套住 `serve`；列工具走 `McpConnection::list_tools`，
//!   不继承 `rig-rmcp` 的 30 秒 `DEFAULT_MCP_REFRESH_TIMEOUT`。
//! - HTTP 传输的响应体上限、SSE 单事件上限（上游默认各 16 MiB）与取消/回复控制
//!   POST 的 5 秒上限沿用 `StreamableHttpClientTransportConfig` 的默认值：这些
//!   是传输层单次响应的缓冲保护，不是上下文或 token 预算，也不限制推理轮数；
//!   若实际服务确实返回更大载荷，再在这里显式调大。

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use http::{HeaderName, HeaderValue};
use rig_core::completion::ToolAnnotations;
use rig_core::completion::message::ToolName;
use rig_core::tool::{DynamicTool, ToolContext, ToolExecutionError, ToolOutput};
use rig_rmcp::{McpCallToolResult, McpConnection, McpMeta, mcp_result_output};
use rmcp::model::{CallToolRequestParams, CallToolResponse, CallToolResult};
use rmcp::service::{RunningService, Service};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// MCP 握手、列工具与单次工具调用的默认超时上限（秒）。
pub const DEFAULT_TIMEOUT_SECS: u64 = 5;

/// MCP 默认超时上限：防止不可达地址或静默服务把启动与建卡卡死。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(DEFAULT_TIMEOUT_SECS);

/// 连接方式。只支持 streamable HTTP；保留该字段让旧配置里的 `"transport":"http"`
/// 继续可读，而 `stdio` 会直接报错。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// 连一个 streamable HTTP 端点。
    #[default]
    Http,
}

/// 一个 MCP 服务器的连接配置。
///
/// `Debug` 是手写的：`authorization` 与 `headers` 的值可能是凭据，一律脱敏，
/// 只保留请求头名。
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    /// 服务器名。工具加前缀时也用它。
    pub name: String,
    /// 连接方式，只支持 `http`（默认）。`stdio` 会被拒绝。
    pub transport: Transport,
    /// HTTP 端点的 URL（`http://localhost/...` 或远端地址）。
    pub url: Option<String>,
    /// 可选的 Unix 域套接字路径：给定时 HTTP 客户端通过该 UDS 连接，忽略 URL 的 host。
    pub socket: Option<String>,
    /// 附加请求头。
    pub headers: HashMap<String, String>,
    /// Authorization 头的值（原样发送）。
    pub authorization: Option<String>,
    /// 工具名加 `<服务器名>__` 前缀，避免多个服务器撞名。
    pub prefix_tools: bool,
    /// 握手、列工具与单次工具调用的上限，秒。不填或填 `0` 默认 5 秒；显式大于 `0` 按配置。
    pub timeout_secs: Option<u64>,
}

impl fmt::Debug for McpConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: HashMap<&str, &str> = self
            .headers
            .keys()
            .map(|name| (name.as_str(), "***"))
            .collect();
        formatter
            .debug_struct("McpConfig")
            .field("name", &self.name)
            .field("transport", &self.transport)
            .field("url", &self.url)
            .field("socket", &self.socket)
            .field("headers", &headers)
            .field("authorization", &self.authorization.as_ref().map(|_| "***"))
            .field("prefix_tools", &self.prefix_tools)
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

/// 秒数超时配置归一化：不填与 `0` 都返回 `None`，由调用方套默认上限。
fn timeout_from_secs(secs: Option<u64>) -> Option<Duration> {
    secs.filter(|secs| *secs > 0).map(Duration::from_secs)
}

/// 配置文本的三种形状（数组、`{"servers": [...]}` 包装、单个对象）加两种
/// 解析失败的情形；用 untagged 一次 `from_str` 接住。
#[derive(Deserialize)]
#[serde(untagged)]
enum ConfigList {
    /// 对象数组。
    Items(Vec<McpConfig>),
    /// `{"servers": [...]}` 包装。
    Wrapped { servers: Vec<McpConfig> },
    /// 有 `servers` 键但值不是合法的服务器列表。
    BadServers { servers: Value },
    /// 单个服务器对象。
    One(Box<McpConfig>),
    /// 其它形状：留给调用方报错。
    Other(Value),
}

impl McpConfig {
    /// 从 JSON 文本读一份配置。数组、`{"servers": [...]}` 或单个对象都可以。
    pub fn list(text: &str) -> Result<Vec<Self>, McpError> {
        let list: ConfigList =
            serde_json::from_str(text).map_err(|error| McpError::Config(error.to_string()))?;
        match list {
            ConfigList::Items(items) | ConfigList::Wrapped { servers: items } => Ok(items),
            ConfigList::One(one) => Ok(vec![*one]),
            ConfigList::BadServers { servers } => serde_json::from_value::<Vec<McpConfig>>(servers)
                .map_err(|error| McpError::Config(error.to_string())),
            ConfigList::Other(value) => Err(McpError::Config(match &value {
                // 对象或数组形状对但里面某项不合法：把具体解析错误报出来。
                Value::Array(_) => serde_json::from_value::<Vec<McpConfig>>(value)
                    .err()
                    .map_or_else(|| "配置不合法".to_string(), |error| error.to_string()),
                Value::Object(_) => serde_json::from_value::<McpConfig>(value)
                    .err()
                    .map_or_else(|| "配置不合法".to_string(), |error| error.to_string()),
                other => format!("配置应当是对象或数组，实得 {other}"),
            })),
        }
    }

    /// 是否是 HTTP 模式（现在总是）。
    pub fn is_http(&self) -> bool {
        self.transport == Transport::Http
    }

    /// 生效的超时（握手、列工具与工具调用共用）：不填或填 `0` 默认 5 秒，
    /// 显式大于 `0` 的配置原样保留。
    pub fn timeout(&self) -> Option<Duration> {
        Some(timeout_from_secs(self.timeout_secs).unwrap_or(DEFAULT_TIMEOUT))
    }
}

/// MCP 相关的错误。
#[derive(Debug, Error)]
pub enum McpError {
    /// 配置读不出来。
    #[error("读 MCP 配置失败: {0}")]
    Config(String),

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
    /// 工具重名。
    ///
    /// 工具名是模型调用时的唯一标识，重名不静默保留其中一份。
    #[error("工具重名: {0}")]
    Duplicate(String),

    /// HTTP 客户端建不起来。
    #[error("构造 HTTP MCP 客户端失败: {0}")]
    HttpClient(String),

    /// 直接调用 MCP 工具失败（握手后的调用或响应形状不对）。
    #[error("MCP 服务器 {server} 的工具 {tool} 调用失败: {message}")]
    Call {
        /// 服务器名。
        server: String,
        /// 工具名。
        tool: String,
        /// 原因。
        message: String,
    },
}

/// 连上的一个 MCP 服务器。
///
/// 工具各自持有连接，所以丢掉这个句柄不会断掉已经交出去的工具。
pub struct McpServer {
    name: String,
    connection: McpConnection,
    /// 单次调用超时；`None` 表示不设超时（仅 `attach` 接管连接时出现）。
    timeout: Option<Duration>,
}

impl McpServer {
    /// 连接 HTTP MCP 端点并握手，拿到可用的服务器。
    ///
    /// 握手跟随 [`McpConfig::timeout_secs`]（默认 [`DEFAULT_TIMEOUT`]），避免
    /// 不回应握手的服务器把建卡或启动卡死。
    pub async fn connect(config: McpConfig) -> Result<Self, McpError> {
        let name = server_name(&config);
        let limit = config.timeout().unwrap_or(DEFAULT_TIMEOUT);
        let client = rig_rmcp::client_config(name.clone(), env!("CARGO_PKG_VERSION"));
        let transport = StreamableHttpClientTransport::with_client(
            http_client(&config)?,
            http_config(&config)?,
        );
        let handshake = client.serve(transport);
        let service = tokio::time::timeout(limit, handshake)
            .await
            .map_err(|_| McpError::Handshake {
                server: name.clone(),
                message: format!("握手超过 {limit:?} 未完成"),
            })?
            .map_err(|error| McpError::Handshake {
                server: name.clone(),
                message: error.to_string(),
            })?;

        Ok(Self {
            name,
            connection: McpConnection::new(service),
            timeout: Some(limit),
        })
    }

    /// 接管一个已经握手完成的连接。
    ///
    /// 用在内存管道上做测试，或者把别人的连接交进来。
    pub fn attach<S: Service<RoleClient>>(
        service: RunningService<RoleClient, S>,
        name: &str,
    ) -> Self {
        Self {
            name: name.to_string(),
            connection: McpConnection::new(service),
            timeout: None,
        }
    }

    /// 服务器声明的原始工具定义（转发的 MCP 服务端直接复用它们）。
    ///
    /// 列工具跟随连接超时（默认 5 秒，不继承 `rig-rmcp` 的 30 秒默认刷新超时）；
    /// 仅 `attach` 接管且未设超时的连接用近似无上限的时长。
    pub async fn tool_definitions(&self) -> Result<Vec<rmcp::model::Tool>, McpError> {
        let timeout = self.timeout.unwrap_or(LIST_TOOLS_UNBOUNDED);
        self.connection
            .list_tools(timeout)
            .await
            .map_err(|error| McpError::ListTools {
                server: self.name.clone(),
                message: error.to_string(),
            })
    }

    /// 把服务器上的工具全部取回来，包成 rig 的工具。
    ///
    /// `prefix` 为真时工具名加上 `<服务器名>__` 前缀。前缀只改模型看到的
    /// 名字，调用时仍发给服务器它自己的工具名。
    pub async fn tools(&self, prefix: bool) -> Result<Vec<DynamicTool>, McpError> {
        let tools = self.tool_definitions().await?;
        let connection = self.connection.clone();

        tools
            .into_iter()
            .map(|definition| self.dynamic_tool(definition, prefix, connection.clone()))
            .collect()
    }

    /// 把一个 MCP 工具定义包成 `DynamicTool`。
    ///
    /// 调用用 `call_tool_once`：future 被 drop（超时或推理取消）时 rmcp 的
    /// abandon-on-drop 守卫会发 `notifications/cancelled`，服务端的请求取消
    /// 令牌立即收到取消，不用等连接关闭后的 drain。
    fn dynamic_tool(
        &self,
        definition: rmcp::model::Tool,
        prefix: bool,
        connection: McpConnection,
    ) -> Result<DynamicTool, McpError> {
        let local = if prefix {
            format!("{}__{}", self.name, definition.name)
        } else {
            definition.name.to_string()
        };
        let name = ToolName::new(local.clone()).map_err(|_| McpError::ToolName(local))?;
        let description = definition
            .description
            .as_deref()
            .unwrap_or_default()
            .to_string();
        let parameters = definition.schema_as_json_value();
        let annotations = tool_annotations(&definition);
        let output_schema = definition.output_schema.is_some();
        let tool_name = definition.name.to_string();
        let timeout = self.timeout;
        let liveness_connection = connection.clone();
        Ok(DynamicTool::new_with_context(
            name,
            description,
            parameters,
            move |context: &mut ToolContext, args: Value| {
                let connection = connection.clone();
                let tool_name = tool_name.clone();
                Box::pin(async move {
                    let arguments = match args {
                        Value::Null => None,
                        Value::Object(arguments) => Some(arguments),
                        other => {
                            return Err(ToolExecutionError::invalid_args(format!(
                                "MCP 工具 '{tool_name}' 的参数必须是 JSON 对象或 null，实得 {other}"
                            )));
                        }
                    };
                    let meta = context.get::<McpMeta>()?.map(|meta| meta.0);
                    let mut params = CallToolRequestParams::new(tool_name.clone());
                    params.arguments = arguments;
                    params.meta = meta;
                    let peer = connection.peer();
                    let response = match timeout {
                        Some(limit) => {
                            match tokio::time::timeout(limit, peer.call_tool_once(params)).await {
                                Ok(response) => response,
                                Err(_) => {
                                    return Err(ToolExecutionError::timeout(format!(
                                        "MCP 工具 '{tool_name}' 超过 {limit:?} 未返回"
                                    )));
                                }
                            }
                        }
                        None => peer.call_tool_once(params).await,
                    };
                    let result = match response {
                        Ok(CallToolResponse::Complete(result)) => result,
                        Ok(other) => {
                            return Err(ToolExecutionError::provider(format!(
                                "MCP 工具 '{tool_name}' 返回了未支持的响应：{other:?}"
                            )));
                        }
                        Err(error) => {
                            return Err(ToolExecutionError::provider(format!(
                                "MCP 工具 '{tool_name}' 请求失败：{error}"
                            ))
                            .with_source(error));
                        }
                    };
                    let is_error = result.is_error == Some(true);
                    let output = match &result.structured_content {
                        Some(structured) if output_schema && !is_error => {
                            Ok(ToolOutput::json(structured.clone()))
                        }
                        _ => mcp_result_output(&result),
                    };
                    context.insert_result(McpCallToolResult(result))?;
                    let output = output?;
                    if is_error {
                        Err(ToolExecutionError::other(format!(
                            "MCP 工具 '{tool_name}' 报告了执行错误"
                        ))
                        .with_model_output(output))
                    } else {
                        Ok(output)
                    }
                })
            },
        )
        .with_annotations(annotations)
        .with_liveness(move || !liveness_connection.is_closed()))
    }

    /// 关闭连接。
    pub async fn shutdown(self) {
        self.connection.close().await;
    }

    /// 直接调用服务器上的一个 MCP 工具，返回原始 `CallToolResult`。
    ///
    /// 与 [`tools`](Self::tools) 生成的 rig 工具共用同一个连接与超时。
    /// `arguments` 必须是 JSON 对象或 `null`；工具报告 `is_error` 时仍返回结果，
    /// 由调用方决定如何展示（桌面端的图/沙盒面板直接展示错误文本）。
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpError> {
        let arguments = match arguments {
            Value::Null => None,
            Value::Object(arguments) => Some(arguments),
            other => {
                return Err(McpError::Config(format!(
                    "MCP 工具 '{name}' 的参数必须是 JSON 对象或 null，实得 {other}"
                )));
            }
        };
        let mut params = CallToolRequestParams::new(name.to_string());
        params.arguments = arguments;
        let peer = self.connection.peer();
        let response = match self.timeout {
            Some(limit) => match tokio::time::timeout(limit, peer.call_tool_once(params)).await {
                Ok(response) => response,
                Err(_) => {
                    return Err(McpError::Call {
                        server: self.name.clone(),
                        tool: name.to_string(),
                        message: format!("超过 {limit:?} 未返回"),
                    });
                }
            },
            None => peer.call_tool_once(params).await,
        };
        match response {
            Ok(CallToolResponse::Complete(result)) => Ok(result),
            Ok(other) => Err(McpError::Call {
                server: self.name.clone(),
                tool: name.to_string(),
                message: format!("返回了未支持的响应：{other:?}"),
            }),
            Err(error) => Err(McpError::Call {
                server: self.name.clone(),
                tool: name.to_string(),
                message: error.to_string(),
            }),
        }
    }
}

/// `attach` 接管且未设超时的连接列工具用的时长：上游 `McpConnection::list_tools`
/// 只接受 `Duration`，不能表达无穷，这里用远大于任何真实响应的 100 年表示
/// 「不设上限」，避开 `rig-rmcp` 内置的 30 秒刷新上限。
const LIST_TOOLS_UNBOUNDED: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// 把 MCP 工具注解换成 rig 的提示字段（只是 hints，不参与执行约束）。
fn tool_annotations(definition: &rmcp::model::Tool) -> ToolAnnotations {
    let Some(hints) = &definition.annotations else {
        return ToolAnnotations::default();
    };
    ToolAnnotations {
        title: hints.title.clone(),
        read_only_hint: hints.read_only_hint,
        destructive_hint: hints.destructive_hint,
        idempotent_hint: hints.idempotent_hint,
        open_world_hint: hints.open_world_hint,
    }
}

/// 服务器名。没写就用 URL。
fn server_name(config: &McpConfig) -> String {
    if !config.name.trim().is_empty() {
        return config.name.clone();
    }
    config.url.clone().unwrap_or_else(|| "mcp".to_string())
}

/// HTTP 客户端：不跟随重定向；配置了 `socket` 时走该 Unix 域套接字。
///
/// 跨 origin 重定向会把 Authorization 等敏感头带到别的主机；直接拿原响应，
/// 让上层按失败处理。
fn http_client(config: &McpConfig) -> Result<reqwest::Client, McpError> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if let Some(socket) = config
        .socket
        .as_deref()
        .map(str::trim)
        .filter(|socket| !socket.is_empty())
    {
        #[cfg(unix)]
        {
            let socket = crate::config::expand_home(socket);
            builder = builder.unix_socket(socket);
        }
        #[cfg(not(unix))]
        {
            let _ = socket;
            return Err(McpError::Config(
                "MCP 配置里的 socket 只在 Unix 上可用；Windows 客户端请用 http(s) URL".to_string(),
            ));
        }
    }
    builder
        .build()
        .map_err(|error| McpError::HttpClient(error.to_string()))
}

/// HTTP：拼好传输配置。
fn http_config(config: &McpConfig) -> Result<StreamableHttpClientTransportConfig, McpError> {
    let url = config
        .url
        .as_deref()
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| McpError::Config("HTTP MCP 需要 url".to_string()))?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(McpError::Config(format!(
            "HTTP MCP 的 url 必须是 http:// 或 https:// 开头: {url}"
        )));
    }

    // 传输层响应大小（JSON / SSE 各 16 MiB）与控制请求 5 秒超时沿用上游
    // `StreamableHttpClientTransportConfig` 默认值：这是单次响应的缓冲保护，不是
    // 本项目「不设上下文/token 预算」所指的推理预算；实际需要更大载荷时再调大。
    let mut transport = StreamableHttpClientTransportConfig::with_uri(url);
    for (name, value) in &config.headers {
        let header = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| McpError::Config(format!("请求头名不合法 {name}: {error}")))?;
        let value = HeaderValue::from_str(value)
            .map_err(|error| McpError::Config(format!("请求头值不合法 {name}: {error}")))?;
        transport.custom_headers.insert(header, value);
    }
    if let Some(authorization) = &config.authorization {
        // 原样写 Authorization 头；不走 rmcp 的 bearer_auth，避免把调用方已经写好的
        // `Bearer xxx` 变成 `Bearer Bearer xxx`。
        let value = HeaderValue::from_str(authorization)
            .map_err(|error| McpError::Config(format!("authorization 值不合法: {error}")))?;
        transport
            .custom_headers
            .insert(HeaderName::from_static("authorization"), value);
    }

    Ok(transport)
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::Arc;

    use rmcp::handler::server::ServerHandler;
    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ClientConfig, ContentBlock,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool as McpTool,
    };
    use rmcp::service::RequestContext;
    use rmcp::transport::async_rw::AsyncRwTransport;
    use rmcp::{RoleServer, ServiceExt};
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn http_客户端不跟随重定向也不把鉴权头带给跳转目标() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();

        let origin_task = tokio::spawn(async move {
            let (mut stream, _) = origin.accept().await.unwrap();
            let mut request = vec![0u8; 4096];
            let read = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..read]).to_string();
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/mcp\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            request
        });

        let response = http_client(&McpConfig::default())
            .unwrap()
            .get(format!("http://{origin_addr}/mcp"))
            .header("authorization", "Bearer test-secret")
            .send()
            .await
            .expect("请求起点");
        assert_eq!(response.status().as_u16(), 302, "重定向应原样返回，不跟随");
        let request = origin_task.await.unwrap();
        assert!(
            request.to_ascii_lowercase().contains("bearer test-secret"),
            "起点应正常收到鉴权头: {request}"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), target.accept())
                .await
                .is_err(),
            "不应连接重定向目标"
        );
    }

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

    /// 测试服务器：block 工具阻塞到收到请求取消通知（ctx.ct 被取消）。
    #[derive(Clone)]
    struct SlowFixture {
        started: Arc<tokio::sync::Notify>,
        cancelled: Arc<tokio::sync::Notify>,
    }

    impl ServerHandler for SlowFixture {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ListToolsResult, rmcp::ErrorData>> + Send + '_ {
            std::future::ready(Ok(ListToolsResult::with_all_items(vec![McpTool::new(
                "block",
                "阻塞直到收到取消通知",
                schema(json!({"type": "object", "properties": {}})),
            )])))
        }

        fn call_tool(
            &self,
            _request: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<CallToolResponse, rmcp::ErrorData>> + Send + '_ {
            let started = Arc::clone(&self.started);
            let cancelled = Arc::clone(&self.cancelled);
            let ct = context.ct.clone();
            async move {
                started.notify_one();
                ct.cancelled().await;
                cancelled.notify_one();
                Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                    ContentBlock::text("已取消"),
                ])))
            }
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

        let client = rig_rmcp::client_config("the-iris-test", "0.1.0");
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
    async fn 调用_future_被丢弃时发_notifications_cancelled() {
        let started = Arc::new(tokio::sync::Notify::new());
        let cancelled = Arc::new(tokio::sync::Notify::new());
        let fixture = SlowFixture {
            started: Arc::clone(&started),
            cancelled: Arc::clone(&cancelled),
        };
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let client_transport = AsyncRwTransport::<RoleClient, _, _>::new(client_read, client_write);
        let server_transport = AsyncRwTransport::<RoleServer, _, _>::new(server_read, server_write);
        let client = rig_rmcp::client_config("the-iris-test", "0.1.0");
        let (server, client) = tokio::join!(
            fixture.serve(server_transport),
            client.serve(client_transport)
        );
        let server = server.expect("服务端握手失败");
        let client = client.expect("客户端握手失败");

        let mcp = McpServer::attach(client, "slow");
        let tools = mcp.tools(false).await.unwrap();
        let block = tools
            .into_iter()
            .find(|tool| tool.name().as_str() == "block")
            .expect("要有 block 工具");
        let call = tokio::spawn(async move { block.run(json!({})).await });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("block 工具该开始执行");
        // 丢弃调用 future（推理取消就是这个形状），不用等连接关闭。
        call.abort();
        let _ = call.await;
        tokio::time::timeout(Duration::from_secs(2), cancelled.notified())
            .await
            .expect("服务端请求取消令牌该收到 notifications/cancelled");

        mcp.shutdown().await;
        let _ = server.cancel().await;
    }

    #[tokio::test]
    async fn 丢弃服务器句柄后工具仍可调用() {
        let (_server, client) = pair().await;
        let tools = {
            let mcp = McpServer::attach(client, "fixture");
            mcp.tools(false).await.unwrap()
        };
        let echo = tools
            .iter()
            .find(|tool| tool.name().as_str() == "echo")
            .expect("要有 echo 工具");
        let output = echo.run(json!({"text": "仍活着"})).await.unwrap();
        assert_eq!(output.as_text(), Some("回声: 仍活着"));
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
    fn 解析_http_配置并拒绝_stdio() {
        // 单个对象、数组、带 servers 的包装都能读。
        let one = McpConfig::list(r#"{"name":"a","url":"http://localhost/mcp"}"#).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].name, "a");

        let many = McpConfig::list(
            r#"[{"name":"a","url":"http://localhost/a"},{"name":"b","url":"http://localhost/b","socket":"/tmp/mcp.sock"}]"#,
        )
        .unwrap();
        assert_eq!(many.len(), 2);
        assert_eq!(many[1].socket.as_deref(), Some("/tmp/mcp.sock"));

        let wrapped =
            McpConfig::list(r#"{"servers":[{"name":"c","url":"http://localhost/c"}]}"#).unwrap();
        assert_eq!(wrapped[0].name, "c");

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

        // 旧的 stdio 配置被明确拒绝。
        for text in [
            r#"{"name":"a","command":"npx"}"#,
            r#"{"name":"a","transport":"stdio","command":"npx"}"#,
        ] {
            let error = McpConfig::list(text).expect_err("stdio 配置应被拒绝");
            let message = error.to_string();
            assert!(
                message.contains("command")
                    || message.contains("stdio")
                    || message.contains("unknown"),
                "错误应指出不支持的字段/传输: {message}"
            );
        }
    }

    #[tokio::test]
    async fn http_配置拒绝空_url_并支持_uds_路径解析() {
        let config = McpConfig::default();
        let error = http_config(&config).expect_err("缺少 url 应报错");
        assert!(error.to_string().contains("url"));
        let config = McpConfig {
            url: Some("http://localhost/mcp".to_string()),
            socket: Some("/tmp/nonexistent-mcp.sock".to_string()),
            ..McpConfig::default()
        };
        let client = http_client(&config).expect("UDS 客户端应能构造");
        drop(client);
        let config = McpConfig {
            url: Some("ftp://example.com".to_string()),
            ..McpConfig::default()
        };
        assert!(http_config(&config).is_err());
    }

    #[test]
    fn debug_不泄露凭据() {
        let config = McpConfig {
            name: "remote".to_string(),
            url: Some("https://example.com/mcp".to_string()),
            headers: HashMap::from([("X-Api-Key".to_string(), "header-secret".to_string())]),
            authorization: Some("Bearer token-secret".to_string()),
            ..McpConfig::default()
        };
        let text = format!("{config:?}");
        assert!(!text.contains("token-secret"), "实际: {text}");
        assert!(!text.contains("header-secret"), "实际: {text}");
        assert!(text.contains("X-Api-Key"), "保留请求头名便于排查: {text}");
        assert!(text.contains("authorization"), "实际: {text}");
        assert!(text.contains("***"), "实际: {text}");
    }

    #[test]
    fn 超时缺省或填零默认五秒且显式配置保留() {
        assert_eq!(timeout_from_secs(None), None);
        assert_eq!(timeout_from_secs(Some(0)), None);
        assert_eq!(timeout_from_secs(Some(7)), Some(Duration::from_secs(7)));
        assert_eq!(McpConfig::default().timeout(), Some(Duration::from_secs(5)));

        let zero =
            McpConfig::list(r#"[{"name":"a","url":"http://localhost/mcp","timeout_secs":0}]"#)
                .unwrap();
        assert_eq!(zero[0].timeout(), Some(Duration::from_secs(5)));
        let default_cfg =
            McpConfig::list(r#"[{"name":"a","url":"http://localhost/mcp"}]"#).unwrap();
        assert_eq!(default_cfg[0].timeout(), Some(DEFAULT_TIMEOUT));
        let three =
            McpConfig::list(r#"[{"name":"a","url":"http://localhost/mcp","timeout_secs":30}]"#)
                .unwrap();
        assert_eq!(three[0].timeout(), Some(Duration::from_secs(30)));
    }

    /// HTTP 传输配置沿用上游默认响应上限与控制请求超时（不是推理预算）。
    #[test]
    fn http_传输沿用上游默认响应上限与控制超时() {
        let config = McpConfig {
            url: Some("http://localhost/mcp".to_string()),
            ..McpConfig::default()
        };
        let transport = http_config(&config).unwrap();
        let defaults = StreamableHttpClientTransportConfig::default();
        assert_eq!(
            transport.max_json_response_size,
            defaults.max_json_response_size
        );
        assert_eq!(transport.max_sse_event_size, defaults.max_sse_event_size);
        assert_eq!(
            transport.control_request_timeout,
            defaults.control_request_timeout
        );
    }

    /// 列工具响应很慢的服务器。
    #[derive(Clone)]
    struct SlowListFixture {
        delay: Duration,
    }

    impl ServerHandler for SlowListFixture {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ListToolsResult, rmcp::ErrorData>> + Send + '_ {
            let delay = self.delay;
            async move {
                tokio::time::sleep(delay).await;
                Ok(ListToolsResult::with_all_items(vec![McpTool::new(
                    "slow",
                    "慢工具",
                    schema(json!({"type": "object", "properties": {}})),
                )]))
            }
        }
    }

    async fn slow_pair(
        delay: Duration,
    ) -> (
        RunningService<RoleServer, SlowListFixture>,
        RunningService<RoleClient, ClientConfig>,
    ) {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let client_transport = AsyncRwTransport::<RoleClient, _, _>::new(client_read, client_write);
        let server_transport = AsyncRwTransport::<RoleServer, _, _>::new(server_read, server_write);
        let client = rig_rmcp::client_config("the-iris-test", "0.1.0");
        let (server, client) = tokio::join!(
            SlowListFixture { delay }.serve(server_transport),
            client.serve(client_transport)
        );
        (
            server.expect("服务器握手失败"),
            client.expect("客户端握手失败"),
        )
    }

    #[tokio::test]
    async fn 列工具跟随配置超时且接管连接默认不设上限() {
        // 配了超时就按它卡位。
        let (_server, client) = slow_pair(Duration::from_millis(300)).await;
        let mcp = McpServer {
            name: "slow".to_string(),
            connection: McpConnection::new(client),
            timeout: Some(Duration::from_millis(50)),
        };
        let error = mcp.tools(false).await.expect_err("列工具应超时");
        assert!(
            matches!(error, McpError::ListTools { .. }),
            "实际: {error:?}"
        );

        // `attach` 接管的连接 timeout 为 None，不设列工具上限。
        let (_server, client) = slow_pair(Duration::from_millis(300)).await;
        let mcp = McpServer {
            name: "slow".to_string(),
            connection: McpConnection::new(client),
            timeout: None,
        };
        let tools = mcp.tools(false).await.expect("未配置超时不应卡位");
        assert_eq!(tools.len(), 1);
    }

    /// 握手也跟随 `timeout_secs`：只接受连接、从不回应的服务器不能把 `connect`
    /// 挂死；不填超时则由默认 5 秒上限兜底。
    #[tokio::test]
    async fn 握手跟随配置超时() {
        // 只接受连接、从不回应的 HTTP 桩。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stub = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let config = McpConfig {
            name: "silent".to_string(),
            url: Some(format!("http://{addr}/mcp")),
            timeout_secs: Some(1),
            ..McpConfig::default()
        };
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(5), McpServer::connect(config))
            .await
            .expect("connect 应在超时内返回，不该挂死");
        let error = match result {
            Ok(_) => panic!("不回应握手的服务器应报错"),
            Err(error) => error,
        };
        assert!(
            matches!(error, McpError::Handshake { .. }),
            "应报握手失败，实际: {error:?}"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(900) && elapsed < Duration::from_secs(5),
            "握手应在配置的 timeout_secs（约 1 秒）处收手，实际 {elapsed:?}"
        );
        stub.abort();
    }
}
