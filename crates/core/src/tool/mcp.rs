//! MCP 适配：按配置连上服务器，把它的工具接成本项目的工具。
//!
//! 协议本身由官方 Rust SDK `rmcp` 实现，连接后的工具适配由 `rig-rmcp` 的
//! `McpConnection` 与 `McpTool` 实现。这里只做三件上游不接管的事：
//! 读配置、按配置选传输（stdio 子进程或 streamable HTTP）、把
//! `RunningService` 交给 `McpConnection`。
//!
//! 沙箱与系统调用边界不在这里做。MCP 服务器所在的环境就是智能体运行的环境；
//! stdio 子进程不继承本进程的环境变量，只拿 `PATH`/`HOME` 与配置里显式允许的
//! 变量，凭据与加载器变量（`LD_*`、`IRIS_API_KEY_FILE`、`CREDENTIALS_DIRECTORY`、
//! `IRIS_INFER__*`）一律拒绝。HTTP 客户端不跟随重定向，避免跨 origin 与绕过
//! URL 白名单。
//!
//! 取消：`rig-rmcp` 0.47.2 的 `McpTool` 在调用 future 被 drop 时只丢掉响应句柄，
//! 不发 `notifications/cancelled`；这里改用 `rmcp` 现成的
//! `ServerSink::call_tool_once`（它带 abandon-on-drop 守卫，会发取消通知），
//! 输出转换仍复用 `rig_rmcp::mcp_result_output` 与 `McpCallToolResult`。

use std::collections::HashMap;
use std::time::Duration;

use http::{HeaderName, HeaderValue};
use rig_core::completion::ToolAnnotations;
use rig_core::completion::message::ToolName;
use rig_core::tool::{DynamicTool, ToolContext, ToolExecutionError, ToolOutput};
use rig_rmcp::{McpCallToolResult, McpConnection, McpMeta, mcp_result_output};
use rmcp::model::{CallToolRequestParams, CallToolResponse};
use rmcp::service::{RunningService, Service};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{RoleClient, ServiceExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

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
    /// 单次调用上限，秒。不填就不设超时。
    pub timeout_secs: Option<u64>,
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
                // 数组形状对但里面某项不合法：把具体解析错误报出来。
                Value::Array(_) => serde_json::from_value::<Vec<McpConfig>>(value)
                    .err()
                    .map_or_else(|| "配置不合法".to_string(), |error| error.to_string()),
                other => format!("配置应当是对象或数组，实得 {other}"),
            })),
        }
    }

    /// 是否是 HTTP 模式。
    pub fn is_http(&self) -> bool {
        self.transport == Transport::Http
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
    /// 工具重名。
    ///
    /// 工具名是模型调用时的唯一标识，重名不静默保留其中一份。
    #[error("工具重名: {0}")]
    Duplicate(String),

    /// HTTP 客户端建不起来。
    #[error("构造 HTTP MCP 客户端失败: {0}")]
    HttpClient(String),
}

/// 连上的一个 MCP 服务器。
///
/// 工具各自持有连接，所以丢掉这个句柄不会断掉已经交出去的工具。
pub struct McpServer {
    name: String,
    connection: McpConnection,
    /// 单次调用超时；`None` 表示不设超时。
    timeout: Option<Duration>,
}

impl McpServer {
    /// 起进程、握手，拿到可用的服务器。
    pub async fn connect(config: McpConfig) -> Result<Self, McpError> {
        let name = server_name(&config);
        let timeout = config.timeout_secs.map(Duration::from_secs);
        let client = rig_rmcp::client_config(name.clone(), env!("CARGO_PKG_VERSION"));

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
                let transport = StreamableHttpClientTransport::with_client(
                    http_client()?,
                    http_config(&config)?,
                );
                client
                    .serve(transport)
                    .await
                    .map_err(|error| McpError::Handshake {
                        server: name.clone(),
                        message: error.to_string(),
                    })?
            }
        };

        Ok(Self {
            name,
            connection: McpConnection::new(service),
            timeout,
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
        let connection = self.connection.clone();

        tools
            .into_iter()
            .map(|tool| {
                let definition = tool.definition().clone();
                self.dynamic_tool(definition, prefix, connection.clone())
            })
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
}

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

/// stdio 子进程允许继承的最小环境变量白名单。
const MINIMAL_CHILD_ENV: &[&str] = &["PATH", "HOME"];

/// 绝不能传给 stdio 子进程的环境变量：加载器注入、infer 凭据与 infer 配置。
fn forbidden_child_env(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("LD_")
        || upper == "IRIS_API_KEY_FILE"
        || upper == "CREDENTIALS_DIRECTORY"
        || upper.starts_with("IRIS_INFER__")
}

/// 拼 stdio 子进程命令：`env_clear` 后只放最小白名单与显式允许的 MCP 环境变量。
fn stdio_command(config: &McpConfig) -> Result<tokio::process::Command, McpError> {
    if config.command.trim().is_empty() {
        return Err(McpError::Config("stdio 模式需要 command".to_string()));
    }
    for key in config.env.keys() {
        if forbidden_child_env(key) {
            return Err(McpError::Config(format!(
                "stdio MCP 子进程不接受环境变量 {key}（凭据与加载器变量不传给子进程）"
            )));
        }
    }

    let mut command = tokio::process::Command::new(&config.command);
    command.args(&config.args);
    if let Some(cwd) = &config.cwd {
        command.current_dir(cwd);
    }
    // 不继承 infer 的环境：provider 凭据目录与 IRIS_INFER__* 都不能漏给子进程。
    command.env_clear();
    for key in MINIMAL_CHILD_ENV {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for (key, value) in &config.env {
        command.env(key, value);
    }
    Ok(command)
}

/// stdio：起子进程当传输。
fn stdio_transport(config: &McpConfig, name: &str) -> Result<TokioChildProcess, McpError> {
    let command = stdio_command(config)?;
    TokioChildProcess::new(command).map_err(|error| McpError::Spawn {
        server: name.to_string(),
        message: error.to_string(),
    })
}

/// HTTP 客户端：不跟随重定向。
///
/// 跨 origin 重定向会把 Authorization 等敏感头带到别的主机；同 origin 重定向也
/// 可能跳出调用方（infer）的 URL 白名单。直接拿原响应，让上层按失败处理。
fn http_client() -> Result<reqwest::Client, McpError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| McpError::HttpClient(error.to_string()))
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
        CallToolRequestParams, CallToolResponse, CallToolResult, ClientConfig, ContentBlock,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool as McpTool,
    };
    use rmcp::service::RequestContext;
    use rmcp::transport::async_rw::AsyncRwTransport;
    use rmcp::{RoleServer, ServiceExt};
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn stdio_子进程不继承凭据与加载器环境() {
        // 找一个父进程里有、但不在白名单里的环境变量，证明子进程确实拿不到它。
        let sentinel = std::env::vars_os().find_map(|(key, _)| {
            let key = key.into_string().ok()?;
            if key == "PATH" || key == "HOME" {
                return None;
            }
            let valid = !key.is_empty()
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
            valid.then_some(key)
        });
        let script = match &sentinel {
            Some(key) => format!(
                "printf '%s' \"${{{key}-unset}}|${{ALLOWED-unset}}|${{PATH:+has-path}}|${{CREDENTIALS_DIRECTORY-unset}}\""
            ),
            None => {
                "printf '%s' \"${ALLOWED-unset}|${PATH:+has-path}|${CREDENTIALS_DIRECTORY-unset}\""
                    .to_string()
            }
        };
        let config = McpConfig {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), script],
            env: HashMap::from([("ALLOWED".to_string(), "from-config".to_string())]),
            ..McpConfig::default()
        };
        let output = stdio_command(&config)
            .expect("构造命令")
            .output()
            .await
            .expect("跑子进程");
        assert!(output.status.success(), "子进程退出异常: {output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let prefix = if sentinel.is_some() { "unset|" } else { "" };
        assert_eq!(
            stdout,
            format!("{prefix}from-config|has-path|unset"),
            "子进程只该看到白名单与显式允许的环境变量"
        );
    }

    #[test]
    fn 拒绝把凭据与加载器变量传给_stdio_子进程() {
        for key in [
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "IRIS_API_KEY_FILE",
            "CREDENTIALS_DIRECTORY",
            "IRIS_INFER__LISTEN",
        ] {
            let config = McpConfig {
                command: "/bin/sh".to_string(),
                env: HashMap::from([(key.to_string(), "x".to_string())]),
                ..McpConfig::default()
            };
            let error = stdio_command(&config).expect_err("应拒绝敏感环境变量");
            let message = error.to_string();
            assert!(message.contains(key), "错误要指出变量名: {message}");
        }
    }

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

        let response = http_client()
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
