//! 宿主对模型暴露的聚合 MCP 端点：一个 `/api/mcp`，把本机层、沙箱层、记忆层、
//! 设置层、卡片管理与上游（skill / khala / boxes）的工具统一成一套 `iris.mcp`。
//!
//! 权限按**本次 HTTP 请求的 Bearer token** 查 `ScopeRegistry`：
//! `off` 的工具不进 `tools/list`，也调不到；`ask` 的工具先弹审批卡片（写回该
//! scope 对应的会话）再执行。绝不按 MCP 连接缓存权限。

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
use crate::scope::ScopeSnapshot;
use crate::session::{Approval, ToolState};
use crate::state::{HostState, ToolUpdate, UpstreamTool};
use crate::tools::{builtin_specs, call_local, call_memory, call_settings};

/// 从 `RequestContext` 的扩展里取本次 HTTP 请求的某个头。
fn header_from_context(context: &RequestContext<RoleServer>, name: &str) -> Option<String> {
    let parts = context.extensions.get::<axum::http::request::Parts>()?;
    let value = parts.headers.get(name)?.to_str().ok()?.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// 本次 MCP 请求携带的底层上下文 id（infer 只在回环 MCP 上注入）。
const CONTEXT_ID_HEADER: &str = "x-iris-context-id";

/// 从 `RequestContext` 的扩展里取本次 HTTP 请求的 Bearer token。
fn bearer_from_context(context: &RequestContext<RoleServer>) -> Option<String> {
    let parts = context.extensions.get::<axum::http::request::Parts>()?;
    let raw = parts
        .headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let rest = raw
        .trim()
        .strip_prefix("Bearer ")
        .or_else(|| raw.trim().strip_prefix("bearer "))?;
    let token = rest.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// 聚合 MCP 处理器。
#[derive(Clone)]
pub struct HostHandler {
    state: Arc<HostState>,
}

impl HostHandler {
    pub fn new(state: Arc<HostState>) -> Self {
        Self { state }
    }

    /// 某个 scope 下可见的工具定义（`off` 的不在列表里）。
    pub fn available_tools_for(&self, scope: &ScopeSnapshot) -> Vec<Tool> {
        let mut tools = Vec::new();
        for (name, description, schema) in builtin_specs() {
            if self.state.scope_registry.policy_value(scope, name) != PolicyValue::Off {
                tools.push(make_tool(name, description, schema));
            }
        }
        let upstream = self
            .state
            .upstream_defs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        for (server_name, list) in upstream {
            for tool in list {
                if self.state.scope_registry.policy_value(scope, &tool.name) == PolicyValue::Off {
                    continue;
                }
                let (desc, schema) = if server_name == "boxes" {
                    {
                        let summaries = self.state.boxes_service.sandbox_prompt_summaries();
                        let mut pairs: Vec<String> =
                            summaries.iter().map(|(n, d)| format!("{n}={d}")).collect();
                        if pairs.len() > 30 {
                            let total = pairs.len();
                            pairs.truncate(30);
                            pairs.push(format!("等共 {total} 个（可用 sandbox_list 查询全部）"));
                        }
                        let param_desc = format!(
                            "目标沙箱名（省略时用当前会话默认沙箱；各沙箱解释器：{}）",
                            pairs.join("，")
                        );
                        let prefix = if tool.name == "shell" {
                            "各沙箱命令解释器不同（Bash/POSIX sh、Fish 或 PowerShell），先看 sandbox 参数说明里目标沙箱的解释器类型并按其语法写 command。"
                        } else {
                            ""
                        };
                        let base_desc = tool.description.clone();
                        let joined_desc = if prefix.is_empty() {
                            format!("{base_desc}（可用 sandbox 参数指定沙箱名）")
                        } else {
                            format!("{prefix}{base_desc}（可用 sandbox 参数指定沙箱名）")
                        };
                        (
                            joined_desc,
                            with_sandbox_param(tool.schema.clone(), &param_desc),
                        )
                    }
                } else {
                    (tool.description.clone(), tool.schema.clone())
                };
                tools.push(make_tool(&tool.name, &desc, schema));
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

/// 给沙箱工具 schema 注入宿主层的 `sandbox` 路由参数（转发给 boxes 前会剥掉）。
fn with_sandbox_param(mut schema: Value, param_desc: &str) -> Value {
    if let Some(obj) = schema.as_object_mut() {
        let props = obj
            .entry("properties".to_string())
            .or_insert_with(|| json!({}));
        if let Some(p) = props.as_object_mut() {
            p.insert(
                "sandbox".to_string(),
                json!({"type": "string", "description": param_desc}),
            );
        }
    }
    schema
}

/// 把上游工具定义装进状态（启动时或刷新时调用）。
pub fn install_upstream(state: &Arc<HostState>, server: &str, tools: &[Tool]) {
    let list: Vec<UpstreamTool> = tools
        .iter()
        .map(|tool| UpstreamTool {
            server: server.to_string(),
            name: tool.name.to_string(),
            description: tool.description.as_deref().unwrap_or_default().to_string(),
            schema: Value::Object((*tool.input_schema).clone()),
        })
        .collect();
    state
        .upstream_defs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(server.to_string(), list);
}

// __REPLACE_MARKER__
impl ServerHandler for HostHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("iris-host", env!("CARGO_PKG_VERSION")))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        let Some(token) = bearer_from_context(&context) else {
            return std::future::ready(Ok(ListToolsResult::with_all_items(Vec::new())));
        };
        let tools = match self.state.scope_registry.lookup_token(&token) {
            Some(scope) => self.available_tools_for(&scope),
            None => Vec::new(),
        };
        std::future::ready(Ok(ListToolsResult::with_all_items(tools)))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        let state = Arc::clone(&self.state);
        let token = bearer_from_context(&context);
        async move {
            let name = request.name.to_string();
            let input = Value::Object(request.arguments.unwrap_or_default());
            let context_id = header_from_context(&context, CONTEXT_ID_HEADER);
            let outcome = match token {
                Some(token) => match state.scope_registry.lookup_token(&token) {
                    Some(scope) => {
                        run_scoped_call(
                            &state,
                            &token,
                            &scope,
                            &name,
                            &input,
                            context_id.as_deref(),
                        )
                        .await
                    }
                    None => Err(format!("权限错误：scope token 无效（{name}）")),
                },
                None => Err(format!("权限错误：缺少 Bearer 凭据（{name}）")),
            };
            match outcome {
                Ok(text) => Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                    ContentBlock::text(text),
                ]))),
                Err(message) => Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                    ContentBlock::text(message),
                ]))),
            }
        }
    }
}

/// 按 scope 执行一次工具调用：权限、审批卡片、工具卡更新都在这里。
///
/// `context_id` 是请求头带来的底层上下文（infer 在回环 MCP 上注入）：有值时额外
/// 把 `tool`/`approval` 事件推入该上下文的频道，让副窗口/子会话视图看到工具进度。
async fn run_scoped_call(
    state: &Arc<HostState>,
    token: &str,
    scope: &ScopeSnapshot,
    name: &str,
    input: &Value,
    context_id: Option<&str>,
) -> Result<String, String> {
    let conversation_id = scope.conversation_id.clone();
    // 子代理继承了主会话的 MCP token，但请求头带有它自己的底层 context_id：
    // 此时事件只进子上下文频道，不写入主会话会话记录（不刷屏主代理）。
    let scope_context_id = state.context_for_conversation(&conversation_id);
    let publish_conversation = match context_id {
        Some(cid) => scope_context_id.as_deref() == Some(cid),
        None => true,
    };
    let call_id = state.next_call_id();
    let policy = state.scope_registry.policy_value(scope, name);
    if policy == PolicyValue::Off {
        let message = format!("工具已关闭：{name}");
        emit_tool(
            state,
            ToolEvent {
                conversation_id: &conversation_id,
                publish_conversation,
                context_id,
                call_id: &call_id,
                name,
                input,
                sse_state: "output-error",
                output: None,
                error_text: Some(&message),
            },
        );
        if publish_conversation {
            state.conversations.upsert_tool(
                &conversation_id,
                &call_id,
                ToolUpdate {
                    name: Some(name.to_string()),
                    input: Some(input.clone()),
                    state: Some(ToolState::OutputError),
                    error_text: Some(message.clone()),
                    ..Default::default()
                },
            );
        }
        return Err(message);
    }
    let needs_approval =
        policy == PolicyValue::Ask && !state.scope_registry.is_session_allowed(token, name);
    if needs_approval {
        let decision = ask_approval(
            state,
            scope,
            &call_id,
            name,
            input,
            context_id,
            publish_conversation,
        )
        .await;
        if decision == "deny" {
            emit_tool(
                state,
                ToolEvent {
                    conversation_id: &conversation_id,
                    publish_conversation,
                    context_id,
                    call_id: &call_id,
                    name,
                    input,
                    sse_state: "output-denied",
                    output: None,
                    error_text: Some("用户拒绝"),
                },
            );
            if publish_conversation {
                state.conversations.upsert_tool(
                    &conversation_id,
                    &call_id,
                    ToolUpdate {
                        state: Some(ToolState::OutputDenied),
                        error_text: Some("用户拒绝".to_string()),
                        ..Default::default()
                    },
                );
            }
            return Err("用户拒绝".to_string());
        }
        if decision == "session" {
            state.scope_registry.allow_for_session(token, name);
        }
    }
    emit_tool(
        state,
        ToolEvent {
            conversation_id: &conversation_id,
            publish_conversation,
            context_id,
            call_id: &call_id,
            name,
            input,
            sse_state: "input-available",
            output: None,
            error_text: None,
        },
    );
    if publish_conversation {
        state.conversations.upsert_tool(
            &conversation_id,
            &call_id,
            ToolUpdate {
                name: Some(name.to_string()),
                input: Some(input.clone()),
                state: Some(ToolState::InputAvailable),
                ..Default::default()
            },
        );
    }
    match execute_tool(state, token, name, input).await {
        Ok(text) => {
            // 若工具输出是合法 JSON（对象或数组），ToolPart.output 与 SSE output 直接携带结构化
            // JSON 供生成式 UI 卡片渲染；回给模型的 MCP 文本仍是紧凑字符串。
            let structured = serde_json::from_str::<Value>(&text)
                .ok()
                .filter(|v| v.is_object() || v.is_array());
            emit_tool(
                state,
                ToolEvent {
                    conversation_id: &conversation_id,
                    publish_conversation,
                    context_id,
                    call_id: &call_id,
                    name,
                    input,
                    sse_state: "output-available",
                    output: Some(match &structured {
                        Some(value) => value.clone(),
                        None => Value::String(text.clone()),
                    }),
                    error_text: None,
                },
            );
            if publish_conversation {
                state.conversations.upsert_tool(
                    &conversation_id,
                    &call_id,
                    ToolUpdate {
                        state: Some(ToolState::OutputAvailable),
                        output: Some(
                            structured
                                .clone()
                                .unwrap_or_else(|| Value::String(text.clone())),
                        ),
                        ..Default::default()
                    },
                );
            }
            // render_ui 给模型回简短确认即可，避免整段卡片 HTML 重复进模型上下文；
            // 界面快照与 SSE 里已经带上完整结构化 JSON 供渲染。
            let model_text = if name == "render_ui" {
                let title = structured
                    .as_ref()
                    .and_then(|v| v.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                format!("已把卡片展示在对话中（标题：{title}），用户可直接查看并在卡片里点击交互。")
            } else {
                text
            };
            Ok(model_text)
        }
        Err(message) => {
            emit_tool(
                state,
                ToolEvent {
                    conversation_id: &conversation_id,
                    publish_conversation,
                    context_id,
                    call_id: &call_id,
                    name,
                    input,
                    sse_state: "output-error",
                    output: None,
                    error_text: Some(&message),
                },
            );
            if publish_conversation {
                state.conversations.upsert_tool(
                    &conversation_id,
                    &call_id,
                    ToolUpdate {
                        state: Some(ToolState::OutputError),
                        error_text: Some(message.clone()),
                        ..Default::default()
                    },
                );
            }
            Err(message)
        }
    }
}

/// 一次工具调用事件的内容。
struct ToolEvent<'a> {
    /// 目标会话。
    conversation_id: &'a str,
    /// 是否同步发到所属会话记录（子代理工具事件为 false，避免刷屏主会话）。
    publish_conversation: bool,
    /// 目标底层上下文（可选，带 `x-iris-context-id` 头时才有）。
    context_id: Option<&'a str>,
    /// 工具调用 id。
    call_id: &'a str,
    /// 工具名。
    name: &'a str,
    /// 参数。
    input: &'a Value,
    /// 界面的工具状态（kebab-case）。
    sse_state: &'a str,
    /// 成功输出（纯文本字符串或供生成式 UI 渲染的结构化 JSON）。
    output: Option<Value>,
    /// 失败/拒绝原因。
    error_text: Option<&'a str>,
}

/// 推一条 `tool` 事件（带 `conversation_id`）。
fn emit_tool(state: &HostState, event: ToolEvent<'_>) {
    let mut payload = json!({
        "conversation_id": event.conversation_id,
        "id": event.call_id,
        "name": event.name,
        "input": event.input,
        "state": event.sse_state,
    });
    if let Some(output) = &event.output {
        payload["output"] = output.clone();
    }
    if let Some(error_text) = event.error_text {
        payload["errorText"] = Value::String(error_text.to_string());
    }
    if event.publish_conversation {
        state
            .conversations
            .emit(event.conversation_id, "tool", payload);
    }
    if let Some(context_id) = event.context_id {
        let output = event.output.clone();
        state.context_channels.upsert_tool(
            context_id,
            event.call_id,
            ToolUpdate {
                name: Some(event.name.to_string()),
                input: Some(event.input.clone()),
                state: tool_state_of(event.sse_state),
                output: output.clone(),
                error_text: event.error_text.map(str::to_string),
                ..Default::default()
            },
        );
        let mut data = serde_json::json!({
            "id": event.call_id,
            "name": event.name,
            "input": event.input,
            "state": event.sse_state,
        });
        if let Some(output) = output {
            data["output"] = output;
        }
        if let Some(error_text) = event.error_text {
            data["errorText"] = Value::String(error_text.to_string());
        }
        state.context_channels.emit(context_id, "tool", data);
    }
}

/// 界面工具状态名（kebab-case）→ `ToolState`。
fn tool_state_of(name: &str) -> Option<ToolState> {
    match name {
        "input-available" => Some(ToolState::InputAvailable),
        "approval-requested" => Some(ToolState::ApprovalRequested),
        "output-available" => Some(ToolState::OutputAvailable),
        "output-error" => Some(ToolState::OutputError),
        "output-denied" => Some(ToolState::OutputDenied),
        _ => None,
    }
}

/// 弹审批卡片等用户决定（`once` / `session` / `deny`）；超时或会话取消按 `deny`。
async fn ask_approval(
    state: &Arc<HostState>,
    scope: &ScopeSnapshot,
    call_id: &str,
    name: &str,
    input: &Value,
    context_id: Option<&str>,
    publish_conversation: bool,
) -> String {
    let conversation_id = scope.conversation_id.clone();
    let approval_id = crate::scope::random_hex(16);
    if publish_conversation {
        state.conversations.upsert_tool(
            &conversation_id,
            call_id,
            ToolUpdate {
                name: Some(name.to_string()),
                input: Some(input.clone()),
                state: Some(ToolState::ApprovalRequested),
                approval: Some(Approval {
                    id: approval_id.clone(),
                    decision: None,
                }),
                ..Default::default()
            },
        );
    }
    let mut payload = json!({
        "conversation_id": conversation_id,
        "id": call_id,
        "name": name,
        "input": input,
        "state": "approval-requested",
        "approval": {"id": approval_id},
    });
    payload["approval"] = json!({"id": approval_id});
    if publish_conversation {
        state.conversations.emit(&conversation_id, "tool", payload);
    }
    if publish_conversation {
        state.conversations.emit(
                &conversation_id,
                "approval",
                json!({"conversation_id": conversation_id, "id": approval_id, "tool": name, "input": input}),
            );
    }
    if let Some(context_id) = context_id {
        state
            .context_channels
            .add_pending_approval(context_id, &approval_id);
        state.context_channels.upsert_tool(
            context_id,
            call_id,
            ToolUpdate {
                name: Some(name.to_string()),
                input: Some(input.clone()),
                state: Some(ToolState::ApprovalRequested),
                approval: Some(Approval {
                    id: approval_id.clone(),
                    decision: None,
                }),
                ..Default::default()
            },
        );
        state.context_channels.emit(
            context_id,
            "tool",
            json!({
                "id": call_id,
                "name": name,
                "input": input,
                "state": "approval-requested",
                "approval": {"id": approval_id},
            }),
        );
        state.context_channels.emit(
            context_id,
            "approval",
            json!({"id": approval_id, "tool": name, "input": input}),
        );
    }
    let receiver = state.pending.insert(
        approval_id.clone(),
        name.to_string(),
        input.clone(),
        &conversation_id,
        &scope.scope_id,
    );
    let cancel = state.conversations.cancel_token(&conversation_id);
    let wait = async {
        match receiver.await {
            Ok(decision) => decision,
            Err(_) => "deny".to_string(),
        }
    };
    let decision = tokio::select! {
        decision = tokio::time::timeout(std::time::Duration::from_secs(300), wait) => {
            decision.unwrap_or_else(|_| "deny".to_string())
        }
        _ = async {
            match cancel {
                Some(cancel) => cancel.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        } => "deny".to_string(),
    };
    if publish_conversation {
        state.conversations.upsert_tool(
            &conversation_id,
            call_id,
            ToolUpdate {
                approval: Some(Approval {
                    id: approval_id.clone(),
                    decision: Some(decision.clone()),
                }),
                ..Default::default()
            },
        );
    }
    if let Some(context_id) = context_id {
        state
            .context_channels
            .resolve_approval(context_id, &approval_id);
        state.context_channels.upsert_tool(
            context_id,
            call_id,
            ToolUpdate {
                approval: Some(Approval {
                    id: approval_id.clone(),
                    decision: Some(decision.clone()),
                }),
                ..Default::default()
            },
        );
    }
    decision
}

/// 按工具名分发执行（不含权限判断）。
async fn execute_tool(
    state: &Arc<HostState>,
    token: &str,
    name: &str,
    input: &Value,
) -> Result<String, String> {
    let scope = state
        .scope_registry
        .lookup_token(token)
        .ok_or_else(|| "权限错误：scope token 无效".to_string())?;
    if name == "render_ui" {
        return call_render_ui(input);
    }
    if name.starts_with("card_") {
        return crate::card_tools::call_card(state, name, input).await;
    }
    if name.starts_with("ui_") {
        return crate::ui_workspace::call_ui(state, &scope, name, input).await;
    }
    if name.starts_with("local_") {
        // 取消令牌按 scope 对应会话取：显式取消 / reset 会立刻杀掉进程组。
        let cancel = state
            .scope_registry
            .lookup_token(token)
            .and_then(|scope| state.conversations.cancel_token(&scope.conversation_id));
        return call_local(state, name, input, cancel, &scope).await;
    }
    if name.starts_with("memory_") {
        return call_memory(state, name, input);
    }
    if name.starts_with("settings_") || name.starts_with("policy_") {
        return call_settings(state, name, input);
    }
    if name.starts_with("sandbox_") {
        return call_sandbox(state, name, input, &scope).await;
    }
    call_upstream(state, name, input, &scope).await
}

/// `render_ui`：校验 AI 自写卡片 HTML 并原样打包成结构化 JSON 供前端沙箱渲染。
fn call_render_ui(input: &Value) -> Result<String, String> {
    let html = input
        .get("html")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "html 不能为空（请提供卡片 HTML）".to_string())?;
    // 前后端统一 200 KiB（204800 UTF-8 字节）。
    if html.len() > 200 * 1024 {
        return Err("html 过长（上限 200KB）".to_string());
    }
    let title = input
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(80)
        .collect::<String>();
    Ok(json!({ "title": title, "html": html }).to_string())
}

/// 沙箱管理：`sandbox_list` / `sandbox_create` / `sandbox_info` / `sandbox_delete`。
async fn call_sandbox(
    state: &Arc<HostState>,
    name: &str,
    input: &Value,
    scope: &ScopeSnapshot,
) -> Result<String, String> {
    if !scope.is_local_conversation {
        return Err("沙箱管理工具只允许本机会话使用".to_string());
    }
    match name {
        "sandbox_list" => {
            let list = state.boxes_service.list_sandboxes().await?;
            Ok(serde_json::to_string(&list).unwrap_or_default())
        }
        "sandbox_create" => {
            let sandbox = input
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if sandbox.is_empty() {
                return Err("name 不能为空（请给沙箱起一个语义化的名字）".to_string());
            }
            let command_val = input.get("command").ok_or("sandbox_create 需要 command（进入目标环境的连接命令行，如 podman exec -i 容器名、ssh user@host 或本机 bash/powershell）")?;
            let command = match command_val {
                Value::String(s) => boxes::config::CommandSpec::from(s.clone()),
                Value::Array(arr) => {
                    let v: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    if v.len() != arr.len() {
                        return Err("command 数组必须全是字符串".to_string());
                    }
                    boxes::config::CommandSpec::from(v)
                }
                _ => return Err("command 必须是字符串或字符串数组".to_string()),
            };
            let info = state.boxes_service.create_sandbox(sandbox, command).await?;
            Ok(serde_json::to_string(&info).unwrap_or_default())
        }
        "sandbox_info" => {
            let sandbox = input
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let list = state.boxes_service.list_sandboxes().await?;
            match list.into_iter().find(|item| item.name == sandbox) {
                Some(info) => Ok(serde_json::to_string(&info).unwrap_or_default()),
                None => Err(format!("沙箱不存在：{sandbox}")),
            }
        }
        "sandbox_delete" => {
            let sandbox = input
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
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
async fn call_upstream(
    state: &Arc<HostState>,
    name: &str,
    input: &Value,
    scope: &ScopeSnapshot,
) -> Result<String, String> {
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

    // 沙箱工具先解析目标租户并剥掉宿主层路由参数 `sandbox`，避免上游 schema 报未知字段。
    let mut call_args = input.clone();
    let config = if tool.server == "boxes" {
        let tenant = crate::scope::resolve_sandbox_name(input, scope)?;
        if let Some(map) = call_args.as_object_mut() {
            map.remove("sandbox");
        }
        upstream_mcp_config_for(state, &tool.server, Some(&tenant))
            .ok_or_else(|| format!("上游端点不可用：{}", tool.server))?
    } else {
        upstream_mcp_config_for(state, &tool.server, None)
            .ok_or_else(|| format!("上游端点不可用：{}", tool.server))?
    };

    let server = core::McpServer::connect(config)
        .await
        .map_err(|error| error.to_string())?;
    let result = server
        .call_tool(&tool.name, call_args)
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
    if is_error { Err(text) } else { Ok(text) }
}

/// 各上游服务器的 `McpConfig`（`http://127.0.0.1:<port>/<prefix>/mcp` + Bearer）。
pub fn upstream_mcp_config_for(
    state: &Arc<HostState>,
    server: &str,
    boxes_tenant: Option<&str>,
) -> Option<core::McpConfig> {
    let (path, token): (String, &str) = match server {
        "skill" => ("/skill/mcp".to_string(), state.skill_token.as_str()),
        "khala-read" => ("/khala/mcp".to_string(), state.khala_read_token.as_str()),
        "khala-write" => (
            "/khala/write/mcp".to_string(),
            state.khala_write_token.as_str(),
        ),
        "boxes" => (
            format!("/boxes/tenants/{}/mcp", boxes_tenant.unwrap_or("default")),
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};

    use super::with_sandbox_param;
    use crate::state::{HostState, Tokens};

    #[test]
    fn sandbox_param_injects_schema() {
        let schema = with_sandbox_param(
            json!({"type": "object", "properties": {"path": {}}, "required": ["path"]}),
            "测试沙箱说明",
        );
        assert!(
            schema["properties"]["sandbox"].is_object()
                && schema["required"] == json!(["path"])
                && schema["properties"]["sandbox"]["description"] == "测试沙箱说明"
        );
    }

    /// 请求头带 `x-iris-context-id` 时，工具事件额外进入该上下文的频道
    /// （原有会话写入不变），供副窗口/子会话视图看到工具进度。
    #[tokio::test]
    async fn 上下文头把工具事件写入对应上下文频道() {
        let dir = std::env::temp_dir().join(format!(
            "iris-agent-mcp-ctx-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let boxes_service = Arc::new(
            boxes::service::Service::new(boxes::config::Config {
                local_root: Some(dir.join("local")),
                ..Default::default()
            })
            .expect("boxes service"),
        );
        let state = HostState::new(
            dir.clone(),
            "http://127.0.0.1:9".to_string(),
            Tokens {
                infer: "infer-token".to_string(),
                host: "host-token".to_string(),
                skill: "skill-token".to_string(),
                khala_read: "kr".to_string(),
                khala_write: "kw".to_string(),
                boxes: "boxes-token".to_string(),
            },
            boxes_service,
        );
        let scope = state.scope_registry.create_local_conversation("conv-hdr");
        let mut receiver = state.context_channels.subscribe("ctx-hdr");
        // 挂真实的 `/api/*` 路由（含 `/api/mcp` 的 Bearer 与聚合 service）。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = crate::api::router(Arc::clone(&state));
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let mut headers = std::collections::HashMap::new();
        headers.insert("X-Iris-Context-Id".to_string(), "ctx-hdr".to_string());
        headers.insert("X-Iris-Task-Id".to_string(), "task-hdr".to_string());
        let server = core::McpServer::connect(core::McpConfig {
            name: "iris-host".to_string(),
            url: Some(format!("http://{addr}/api/mcp")),
            authorization: Some(format!("Bearer {}", scope.token)),
            headers,
            ..core::McpConfig::default()
        })
        .await
        .expect("连 MCP");
        let outcome = server
            .call_tool("memory_write", json!({"topic": "hdr", "content": "内容"}))
            .await
            .expect("memory_write 能调（默认 allow）");
        assert_eq!(outcome.is_error, Some(false));
        server.shutdown().await;

        // 频道里应收到该上下文的 tool 事件（input-available + output-available）。
        let mut events: Vec<Value> = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            if event.event == "tool" {
                assert_eq!(event.data["context_id"], "ctx-hdr");
                assert!(event.data["seq"].as_u64().is_some());
                events.push(event.data);
            }
        }
        assert!(
            events
                .iter()
                .any(|event| event["state"] == "output-available"),
            "上下文频道应收到工具完成事件：{events:?}"
        );
        // 原有会话写入也还在（工具片段在会话的助手缓冲里）。
        let live = state.context_channels.live_message("ctx-hdr");
        assert!(live.is_some(), "上下文频道缓冲记录到工具片段");
        let parts = live.unwrap().parts;
        assert!(parts.iter().any(|part| matches!(part, crate::session::MessagePart::Tool { name, state: crate::session::ToolState::OutputAvailable, .. } if name == "memory_write")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn render_ui_前后端统一按204800_utf8字节截断() {
        let exactly_ok = "中".repeat(204_800 / 3) + &"a".repeat(204_800 % 3);
        assert_eq!(exactly_ok.len(), 204_800);
        assert!(super::call_render_ui(&serde_json::json!({ "html": exactly_ok })).is_ok());
        let too_big = format!("{exactly_ok}a");
        assert!(super::call_render_ui(&serde_json::json!({ "html": too_big })).is_err());
        let in_gap = "a".repeat(200_100);
        assert!(super::call_render_ui(&serde_json::json!({ "html": in_gap })).is_ok());
    }
}
