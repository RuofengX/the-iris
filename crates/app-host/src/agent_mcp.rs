//! 宿主对模型暴露的聚合 MCP 端点：一个 `/mcp`，把本机层、沙箱层、记忆层、
//! 设置层与上游（skill / khala / boxes）的工具统一成一套 `iris.mcp`。
//!
//! infer 按请求的 `iris.mcp` 连这个端点取工具；每个工具的三元状态就是策略值：
//! `allow` 开（直接执行）、`ask` 审查（推 `approval` 事件等用户决定）、
//! `off` 关（不出现在 `tools/list` 里，模型看不到也调不到）。

use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
    Tool,
};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler};
use serde_json::{Value, json};

use crate::policy::PolicyValue;
use crate::session::{Approval, ToolState};
use crate::state::{HostState, ToolUpdate, UpstreamTool};
use crate::tools::{builtin_specs, call_local, call_memory, call_settings};

/// 聚合 MCP 处理器。
#[derive(Clone)]
pub struct HostHandler {
    state: Arc<HostState>,
}

impl HostHandler {
    pub fn new(state: Arc<HostState>) -> Self {
        Self { state }
    }

    /// 当前可用工具定义（本机 / 记忆 / 设置 / 沙箱管理 + 上游），
    /// 已按策略过滤：`off` 的工具不在这里。
    pub fn available_tools(&self) -> Vec<Tool> {
        let config = self.state.config_snapshot();
        let mut tools = Vec::new();
        for (name, description, schema) in builtin_specs() {
            if config.policy.value_for(name) != PolicyValue::Off {
                tools.push(make_tool(name, description, schema));
            }
        }
        let upstream = self
            .state
            .upstream_defs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        for (_, list) in upstream {
            for tool in list {
                if config.policy.value_for(&tool.name) != PolicyValue::Off {
                    tools.push(make_tool(&tool.name, &tool.description, tool.schema.clone()));
                }
            }
        }
        tools
    }
}

fn schema_object(value: Value) -> Arc<serde_json::Map<String, Value>> {
    Arc::new(value.as_object().cloned().unwrap_or_default())
}

fn make_tool(name: &str, description: &str, schema: Value) -> Tool {
    Tool::new(
        name.to_string(),
        description.to_string(),
        schema_object(schema),
    )
}

/// 把上游工具定义装进状态（启动时或刷新时调用）。
pub fn install_upstream(state: &Arc<HostState>, server: &str, tools: &[Tool]) {
    let list: Vec<UpstreamTool> = tools
        .iter()
        .map(|tool| UpstreamTool {
            server: server.to_string(),
            name: tool.name.to_string(),
            description: tool
                .description
                .as_deref()
                .unwrap_or_default()
                .to_string(),
            schema: Value::Object((*tool.input_schema).clone()),
        })
        .collect();
    state
        .upstream_defs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(server.to_string(), list);
}

impl ServerHandler for HostHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("iris-host", env!("CARGO_PKG_VERSION")))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(
            self.available_tools(),
        )))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        let state = Arc::clone(&self.state);
        async move {
            let name = request.name.to_string();
            let input = Value::Object(request.arguments.unwrap_or_default());
            let call_id = state.next_call_id();

            // 推 tool 事件（input-available），前端看到卡片。
            state.emit(
                "tool",
                json!({
                    "id": call_id,
                    "name": name,
                    "input": input,
                    "state": "input-available",
                }),
            );
            state.upsert_tool(
                &call_id,
                ToolUpdate {
                    name: Some(name.clone()),
                    input: Some(input.clone()),
                    state: Some(ToolState::InputAvailable),
                    ..Default::default()
                },
            );

            let outcome = execute_tool(&state, &call_id, &name, &input).await;
            match outcome {
                Ok(text) => {
                    state.emit(
                        "tool",
                        json!({"id": call_id, "state": "output-available", "output": text}),
                    );
                    state.upsert_tool(
                        &call_id,
                        ToolUpdate {
                            state: Some(ToolState::OutputAvailable),
                            output: Some(Value::String(text.clone())),
                            ..Default::default()
                        },
                    );
                    Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                        ContentBlock::text(text),
                    ])))
                }
                Err(message) => {
                    state.emit(
                        "tool",
                        json!({"id": call_id, "state": "output-error", "errorText": message}),
                    );
                    state.upsert_tool(
                        &call_id,
                        ToolUpdate {
                            state: Some(ToolState::OutputError),
                            error_text: Some(message.clone()),
                            ..Default::default()
                        },
                    );
                    Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                        ContentBlock::text(format!("{{\"error\": {:?}}}", message)),
                    ])))
                }
            }
        }
    }
}

/// 按策略执行一次工具调用：`allow` 直接执行，`ask` 弹审批等决定，`off` 直接拒绝。
async fn execute_tool(
    state: &Arc<HostState>,
    call_id: &str,
    name: &str,
    input: &Value,
) -> Result<String, String> {
    let policy = state.policy_for(name);
    match policy {
        PolicyValue::Off => return Err("工具已关闭".to_string()),
        PolicyValue::Allow => {}
        PolicyValue::Ask => {
            if !state.is_session_allowed(name) {
                let approval_id = state.next_approval_id();
                // 先发 tool 事件（approval-requested）再发 approval 事件，前端渲染审批卡片。
                state.emit(
                    "tool",
                    json!({
                        "id": call_id,
                        "state": "approval-requested",
                        "approval": {"id": approval_id},
                    }),
                );
                state.emit(
                    "approval",
                    json!({"id": approval_id, "tool": name, "input": input}),
                );
                state.upsert_tool(
                    call_id,
                    ToolUpdate {
                        state: Some(ToolState::ApprovalRequested),
                        approval: Some(Approval {
                            id: approval_id.clone(),
                            decision: None,
                        }),
                        ..Default::default()
                    },
                );
                let receiver = state
                    .pending
                    .insert(approval_id.clone(), name.to_string(), input.clone());
                let decision = match receiver.await {
                    Ok(decision) => decision,
                    Err(_) => "deny".to_string(),
                };
                if decision == "deny" {
                    return Err("用户拒绝".to_string());
                }
                if decision == "session" {
                    state.allow_session(name);
                }
                state.emit("tool", json!({"id": call_id, "state": "input-available"}));
                state.upsert_tool(
                    call_id,
                    ToolUpdate {
                        state: Some(ToolState::InputAvailable),
                        ..Default::default()
                    },
                );
            }
        }
    }

    if name.starts_with("local_") {
        return call_local(state, name, input);
    }
    if name.starts_with("memory_") {
        return call_memory(state, name, input);
    }
    if name.starts_with("settings_") || name.starts_with("policy_") {
        return call_settings(state, name, input);
    }
    if name.starts_with("sandbox_") {
        return call_sandbox(state, name, input).await;
    }
    call_upstream(state, name, input).await
}

/// 沙箱管理：`sandbox_list` / `sandbox_create` / `sandbox_info` / `sandbox_delete`。
async fn call_sandbox(state: &Arc<HostState>, name: &str, input: &Value) -> Result<String, String> {
    match name {
        "sandbox_list" => {
            let list = state.boxes_service.list_sandboxes().await?;
            Ok(serde_json::to_string(&list).unwrap_or_default())
        }
        "sandbox_create" => {
            let sandbox = input.get("name").and_then(Value::as_str).unwrap_or("").trim();
            if sandbox.is_empty() {
                return Err("name 不能为空（请给沙箱起一个语义化的名字）".to_string());
            }
            let info = state.boxes_service.create_sandbox(sandbox).await?;
            Ok(serde_json::to_string(&info).unwrap_or_default())
        }
        "sandbox_info" => {
            let sandbox = input.get("name").and_then(Value::as_str).unwrap_or("default");
            let list = state.boxes_service.list_sandboxes().await?;
            let found = list.into_iter().find(|item| item.tenant == sandbox);
            match found {
                Some(info) => Ok(serde_json::to_string(&info).unwrap_or_default()),
                None => Err(format!("沙箱不存在：{sandbox}")),
            }
        }
        "sandbox_delete" => {
            let sandbox = input.get("name").and_then(Value::as_str).unwrap_or("").trim();
            if sandbox.is_empty() || sandbox == "default" {
                return Err("default 沙箱不能删除".to_string());
            }
            state.boxes_service.delete_sandbox(sandbox).await?;
            Ok(json!({"deleted": sandbox}).to_string())
        }
        other => Err(format!("未知的沙箱工具：{other}")),
    }
}

/// 调上游 MCP（skill / khala / boxes / 宿主自己聚合端点里的远程工具）。
async fn call_upstream(state: &Arc<HostState>, name: &str, input: &Value) -> Result<String, String> {
    let tool = state
        .upstream_defs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .flatten()
        .find(|tool| tool.name == name)
        .cloned();
    let Some(tool) = tool else {
        return Err(format!("未知工具：{name}"));
    };
    let config = upstream_mcp_config(state, &tool.server)
        .ok_or_else(|| format!("上游端点不可用：{}", tool.server))?;
    let server = core::McpServer::connect(config)
        .await
        .map_err(|error| error.to_string())?;
    let result = server
        .call_tool(&tool.name, input.clone())
        .await
        .map_err(|error| error.to_string())?;
    // 把 MCP 结果的内容块拼成文本。
    let text = result
        .content
        .iter()
        .filter_map(|item| item.as_text().map(|text| text.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    let is_error = result.is_error == Some(true);
    server.shutdown().await;
    if is_error {
        Err(text)
    } else {
        Ok(text)
    }
}

/// 各上游服务器的 `McpConfig`（`http://127.0.0.1:<port>/<prefix>/mcp` + Bearer）。
pub fn upstream_mcp_config(state: &Arc<HostState>, server: &str) -> Option<core::McpConfig> {
    let (path, token): (String, &str) = match server {
        "skill" => ("/skill/mcp".to_string(), state.skill_token.as_str()),
        "khala-read" => ("/khala/mcp".to_string(), state.khala_read_token.as_str()),
        "khala-write" => ("/khala/write/mcp".to_string(), state.khala_write_token.as_str()),
        "boxes" => (
            format!("/boxes/tenants/{}/mcp", sandbox_for_boxes()),
            state.boxes_token.as_str(),
        ),
        _ => return None,
    };
    Some(core::McpConfig {
        name: server.to_string(),
        url: Some(format!("{}{}", state.base_url, path)),
        authorization: Some(format!("Bearer {token}")),
        ..core::McpConfig::default()
    })
}

fn sandbox_for_boxes() -> String {
    "default".to_string()
}
