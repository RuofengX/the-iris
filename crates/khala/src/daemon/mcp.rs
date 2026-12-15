//! khala 的 MCP 服务端：`graphs` 与 `graph` 两个工具。
//!
//! 工具调用失败返回 `CallToolResult::error`（工具结果里的文本与错误码），
//! 不抛 JSON-RPC 协议错误；客户端能直接读到错误码与说明。

use std::future::Future;
use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::json;

use super::ops;
use super::registry::App;

/// `graphs` 工具名。
pub const TOOL_GRAPHS: &str = "graphs";
/// `graph` 工具名。
pub const TOOL_GRAPH: &str = "graph";

/// khala 的 MCP 服务端，持有共享的 [`App`]。
#[derive(Clone)]
pub struct DaemonHandler {
    app: Arc<App>,
}

impl DaemonHandler {
    /// 用共享的应用状态建服务端；每个连接会克隆一份。
    pub fn new(app: Arc<App>) -> Self {
        Self { app }
    }

    /// 共享的应用状态。
    pub fn app(&self) -> &Arc<App> {
        &self.app
    }
}

fn schema(value: serde_json::Value) -> Arc<serde_json::Map<String, serde_json::Value>> {
    Arc::new(value.as_object().cloned().unwrap_or_default())
}

/// 两个工具的定义，供 `list_tools` 与测试用。
///
/// `graph` 的 op 列表、参数形状与 `rev` 说明来自 `ops::GRAPH_OPS` 与
/// `ops::graph_tool_description`，与节点角色 `graph` 工具共用。
pub fn tool_definitions() -> Vec<Tool> {
    let graph_ops: Vec<&str> = ops::GRAPH_OPS.to_vec();
    vec![
        Tool::new(
            TOOL_GRAPHS,
            "全局图管理。输入形如 {\"op\": \"操作名\", \"args\": {...}}。\n操作：list（不需要参数）；create 需要 id、goal，可选 criteria、model；get、close、delete 需要 id。",
            schema(json!({
                "type": "object",
                "properties": {
                    "op": {
                        "type": "string",
                        "enum": ["list", "create", "get", "close", "delete"],
                        "description": "操作名"
                    },
                    "args": {
                        "type": "object",
                        "description": "操作参数：list 无参数；create {id, goal, criteria?, model?}；get、close、delete {id}"
                    }
                },
                "required": ["op"]
            })),
        ),
        Tool::new(
            TOOL_GRAPH,
            ops::graph_tool_description(),
            schema(json!({
                "type": "object",
                "properties": {
                    "op": {
                        "type": "string",
                        "enum": graph_ops,
                        "description": "操作名"
                    },
                    "args": {
                        "type": "object",
                        "description": "操作参数：所有操作需要 graph（图 id），写操作另需 rev；各 op 的参数形状见工具描述"
                    }
                },
                "required": ["op"]
            })),
        ),
    ]
}

fn format_value(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

impl ServerHandler for DaemonHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("khala", env!("CARGO_PKG_VERSION")))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(tool_definitions())))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        let app = self.app.clone();
        async move {
            let arguments = request.arguments.unwrap_or_default();
            let result = match ops::call(&app, request.name.as_ref(), &arguments).await {
                Ok(value) => {
                    CallToolResult::success(vec![ContentBlock::text(format_value(&value))])
                }
                Err(error) => {
                    CallToolResult::error(vec![ContentBlock::text(format_value(&error.to_json()))])
                }
            };
            Ok(CallToolResponse::Complete(result))
        }
    }
}
