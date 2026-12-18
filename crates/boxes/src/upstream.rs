//! 上游 boxes MCP 转发处理器。
//!
//! boxes 配置了 `IRIS_BOXES__UPSTREAM__URL` 时不再连本地容器引擎：本进程把
//! `tools/list` 与 `tools/call` 原样转发给另一个 boxes MCP 服务（复用
//! `core::McpServer` 客户端，自己只做协议形状适配与取消）。
//!
//! 这样 irisOS / WSL2 里的 infer 只需看到本机的 boxes 入口，容器实际跑在
//! 上游那台机器上（也可以多台串成一层代理）。

use std::sync::Arc;

use rmcp::ErrorData as McpError;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};

/// 转发到上游 boxes MCP 的服务端处理器。
#[derive(Clone)]
pub struct UpstreamHandler {
    server: Arc<core::McpServer>,
    url: String,
}

impl UpstreamHandler {
    /// 用一个已握手的上游连接构造处理器。
    pub fn new(server: Arc<core::McpServer>, url: impl Into<String>) -> Self {
        Self {
            server,
            url: url.into(),
        }
    }

    /// 上游 boxes 的 MCP URL。
    pub fn url(&self) -> &str {
        &self.url
    }

    /// 上游的工具定义。
    pub async fn fetch_tools(&self) -> Result<ListToolsResult, McpError> {
        let tools = self
            .server
            .tool_definitions()
            .await
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        Ok(ListToolsResult::with_all_items(tools))
    }

    /// 把工具调用转给上游；上游调用失败折成工具错误文本，取消时返回取消文本。
    pub async fn forward_call_tool(
        &self,
        request: CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let arguments = request
            .arguments
            .map(serde_json::Value::Object)
            .unwrap_or(serde_json::Value::Null);
        let call = self.server.call_tool(request.name.as_ref(), arguments);
        let selected = tokio::select! {
            biased;
            _ = context.ct.cancelled() => None,
            result = call => Some(result),
        };
        let result = match selected {
            None => upstream_error("上游 boxes 调用已取消"),
            Some(Ok(result)) => result,
            Some(Err(error)) => upstream_error(&format!("上游 boxes 调用失败：{error}")),
        };
        Ok(CallToolResponse::Complete(result))
    }

    /// 单个工具定义：转发模式下不本地校验，直接由上游回答。
    pub fn get_tool(&self, _name: &str) -> Option<Tool> {
        None
    }
}

impl ServerHandler for UpstreamHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "boxes-upstream",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(format!("把 MCP 请求转发给上游 boxes：{}", self.url))
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        self.fetch_tools().await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        self.forward_call_tool(request, &context).await
    }
}

/// 上游错误折成模型可见的工具错误结果。
fn upstream_error(message: &str) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.to_string())])
}
