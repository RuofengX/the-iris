//! 一轮对话：按 `agent_ref` 把用户消息经 A2A 发给本地卡或已配对对端卡，
//! 把推理流折成界面事件写进该会话的运行态与事件广播。
//!
//! 回合不再依赖 SSE 接收端存活：切换会话或刷新页面不取消后台回合；只有显式
//! `cancel`、reset、delete 才会取消。工具卡与审批事件由聚合 MCP 处理器按
//! scope 写回对应会话。

use std::collections::HashMap;
use std::sync::Arc;

use ::a2a::{Message, Part, Role};
use core::a2a::{Call, Emitter, Reply, Update};
use core::protocol::{META_MCP, META_TOOL_EVENT};
use serde_json::{Value, json};

use crate::conversations::{ConversationRecord, ToolUpdate};
use crate::session::{Approval, ChatMessage, MessagePart, ToolState};
use crate::state::HostState;

/// 跑一轮对话（由 `POST /api/chat` 或对端会话操作员入口调度）。
///
/// 调用方已用 `conversations.begin_turn` 置好运行态；这里负责按路由发请求、
/// 折事件、落会话、发 `done` 并结束运行态。
pub async fn run_turn(state: Arc<HostState>, conversation_id: String, text: String) {
    let Some(record) = state.conversations.get(&conversation_id) else {
        return;
    };
    let agent_ref = record.agent_ref.clone();
    let cancel = state
        .conversations
        .cancel_token(&conversation_id)
        .unwrap_or_default();

    // 本机会话统一对话本机卡（`local:<card_id>`）；旧数据遗留的 `peer:` 目标不再作为
    // 独立会话，改用本地会话里的 `delegate` 子代理工具调远端卡。
    let outcome = if agent_ref.starts_with("peer:") {
        Outcome::Err(
            "远端智能体已改为在本机会话里通过 delegate 子代理调用，不再作为独立会话；请新建一条本机会话，让模型用 delegate 调该远端卡。"
                .to_string(),
        )
    } else {
        call_local_agent(&state, &conversation_id, &record, &text, cancel.clone()).await
    };
    finish_turn(&state, &conversation_id, &text, outcome, &cancel).await;
}

/// 一轮调用的结果。
enum Outcome {
    /// 成功：回复（可能带新 contextId）。
    Ok(Option<Reply>),
    /// 失败：给用户看的错误文本。
    Err(String),
}

/// 收尾：把用户消息与助手消息写进会话记录并落盘，广播 `done`。
async fn finish_turn(
    state: &Arc<HostState>,
    conversation_id: &str,
    text: &str,
    outcome: Outcome,
    cancel: &core::Cancel,
) {
    let assistant = state.conversations.end_turn(conversation_id);
    let mut record = state.conversations.get(conversation_id).unwrap_or_default();
    record.messages.push(ChatMessage {
        id: format!("user-{}", state.next_call_id()),
        role: "user".to_string(),
        parts: vec![MessagePart::Text {
            text: text.to_string(),
        }],
    });
    if let Some(assistant) = assistant
        && !assistant.parts.is_empty()
    {
        record.messages.push(assistant);
    }
    match outcome {
        Outcome::Ok(reply) => {
            if let Some(reply) = &reply
                && let Some(context_id) = reply.context_id.clone()
            {
                record.context_id = Some(context_id);
            }
            record.task_id = None;
            record.updated_at = now_secs();
            state.conversations.save_record(&record);
            let context_id = record.context_id.clone();
            state.conversations.emit(
                conversation_id,
                "done",
                json!({"conversation_id": conversation_id, "context_id": context_id}),
            );
        }
        Outcome::Err(message) => {
            record.updated_at = now_secs();
            state.conversations.save_record(&record);
            if cancel.is_cancelled() {
                state.conversations.emit(
                    conversation_id,
                    "done",
                    json!({"conversation_id": conversation_id, "cancelled": true}),
                );
            } else {
                state.conversations.emit(
                    conversation_id,
                    "error",
                    json!({"conversation_id": conversation_id, "message": message}),
                );
                state.conversations.emit(
                    conversation_id,
                    "done",
                    json!({"conversation_id": conversation_id}),
                );
            }
        }
    }
    state.pending.deny_for_conversation(conversation_id);
    // 同一条底层上下文也可能有副窗口在订阅：收尾对齐发一帧新快照与 `done`。
    if let Some(record) = state.conversations.get(conversation_id)
        && let Some(context_id) = record.context_id
    {
        state
            .context_channels
            .bind_agent(&context_id, &record.agent_ref);
        state.context_channels.clear_live(&context_id);
        let context = load_context(state, &record.agent_ref, &context_id).await;
        let snapshot =
            crate::context_api::snapshot_json(state, &record.agent_ref, &context_id, &context);
        state
            .context_channels
            .emit(&context_id, "snapshot", snapshot);
        let mut done = json!({ "context_id": context_id });
        if cancel.is_cancelled() {
            done["cancelled"] = json!(true);
        }
        state.context_channels.emit(&context_id, "done", done);
    }
}

/// 按 `(agent_ref, context_id)` 只读读回 infer 会话库里的原生上下文。
async fn load_context(state: &HostState, agent_ref: &str, context_id: &str) -> core::Context {
    crate::context_api::load_native_context(state, agent_ref, context_id).await
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// 本轮下发给 infer 的 `iris.mcp` 列表。
///
/// 本地会话始终先放宿主聚合 MCP（带本会话 scope token）；浏览器 MCP 条目留给
/// 主线在下方 `BROWSER_MCP_HOOK` 位置追加。对端会话（本机操作员介入）用该对端
/// 会话自己的受限 scope token。
pub fn turn_mcp_configs(state: &Arc<HostState>, conversation_id: &str) -> Vec<core::McpConfig> {
    let Some(scope) = state.scope_registry.lookup_conversation(conversation_id) else {
        return Vec::new();
    };
    let mut configs = vec![core::McpConfig {
        name: "iris-host".to_string(),
        url: Some(format!("{}/api/mcp", state.base_url)),
        authorization: Some(format!("Bearer {}", scope.token)),
        ..core::McpConfig::default()
    }];
    // 本地会话且存在任一非 off 的 browser_* 策略时，把浏览器 MCP 一起下发给 infer；
    // 对端会话绝不挂载本机浏览器 MCP（Bearer 仍是同一会话 scope token）。
    if scope.is_local_conversation
        && crate::browser::BROWSER_TOOL_NAMES.iter().any(|tool| {
            state.scope_registry.policy_for_token(&scope.token, tool)
                != Some(crate::policy::PolicyValue::Off)
        })
    {
        configs.push(core::McpConfig {
            name: "browser".to_string(),
            url: Some(format!("{}/api/browser/mcp", state.base_url)),
            authorization: Some(format!("Bearer {}", scope.token)),
            ..core::McpConfig::default()
        });
    }
    configs
}

/// `local:<card_id>`：走进程内回环 HTTP 调本机 infer 卡。
async fn call_local_agent(
    state: &Arc<HostState>,
    conversation_id: &str,
    record: &ConversationRecord,
    text: &str,
    cancel: core::Cancel,
) -> Outcome {
    let card_id = record
        .agent_ref
        .strip_prefix("local:")
        .unwrap_or("iris")
        .to_string();
    // 权限一律用该会话自己的 scope（对端来源会话的操作员介入仍限在对端范围内）。
    // 权限一律用该会话自己的 scope：本地会话用本地 scope，对端来源会话用它已建好的受限 scope。
    if !record.is_peer_origin() {
        state.ensure_local_scope(conversation_id);
    }
    // 跨重启 token 主体轮换后，若该会话上下文还在旧主体键下，先播种到当前主体键下再续写。
    if let Some(ctx_id) = record.context_id.as_deref() {
        let _ = crate::context_api::ensure_context_seeded(state, &record.agent_ref, ctx_id).await;
    }
    let configs = turn_mcp_configs(state, conversation_id);
    let url = format!("{}/infer/agents/{card_id}", state.base_url);
    let client = match core::a2a::resolve_card(&url, Some(&state.infer_token)).await {
        Ok(card) => card,
        Err(error) => return Outcome::Err(format!("读取卡片失败：{error}")),
    };
    let a2a = match core::a2a::client_from_card(&client, Some(&state.infer_token)).await {
        Ok(client) => Arc::new(client),
        Err(error) => return Outcome::Err(format!("建立 A2A 客户端失败：{error}")),
    };
    let mut metadata = HashMap::new();
    if !configs.is_empty() {
        metadata.insert(
            META_MCP.to_string(),
            serde_json::to_value(&configs).unwrap_or_default(),
        );
    }
    if let Some(instructions) =
        crate::ui_workspace::prompt_instructions(state, !record.is_peer_origin())
    {
        metadata.insert(
            core::protocol::META_SYSTEM_INSTRUCTIONS.to_string(),
            Value::String(instructions),
        );
    }
    let mut message = Message::new(Role::User, vec![Part::text(text.to_string())]);
    message.context_id = record.context_id.clone();
    message.task_id = record.task_id.clone();
    let call = Call::new(message)
        .streaming(true)
        .metadata(Some(metadata))
        .cancel(cancel);
    run_call(state, conversation_id, a2a, call).await
}

/// 发起一次流式 A2A 调用，把事件写进该会话的运行态与广播。
async fn run_call(
    state: &Arc<HostState>,
    conversation_id: &str,
    client: Arc<a2a_client::A2AClient<Box<dyn a2a_client::Transport>>>,
    call: Call,
) -> Outcome {
    let state_for_emit = Arc::clone(state);
    let conversation = conversation_id.to_string();
    // 该会话已绑定的底层上下文：同一条上下文可能同时被副窗口订阅，流式与工具
    // 事件要镜像过去，保证多窗口看到的内容一致。
    let context_id = state.context_for_conversation(&conversation);
    let mut on_update = move |update: Update| {
        let mirror = |kind: &str, delta: &str| {
            if let Some(context_id) = &context_id {
                state_for_emit
                    .context_channels
                    .push_text(context_id, kind, delta);
                state_for_emit
                    .context_channels
                    .emit(context_id, kind, json!({ "delta": delta }));
            }
        };
        match update {
            Update::Text(delta) => {
                state_for_emit
                    .conversations
                    .push_text(&conversation, "text", &delta);
                state_for_emit.conversations.emit(
                    &conversation,
                    "text",
                    json!({"conversation_id": conversation, "delta": delta}),
                );
                mirror("text", &delta);
            }
            Update::Replace(text) => {
                state_for_emit
                    .conversations
                    .replace_text(&conversation, "text", text.clone());
                state_for_emit.conversations.emit(
                    &conversation,
                    "replace",
                    json!({"conversation_id": conversation, "kind": "text", "text": text}),
                );
                if let Some(context_id) = &context_id {
                    state_for_emit
                        .context_channels
                        .replace_text(context_id, "text", text);
                }
            }
            Update::Reasoning(delta) => {
                state_for_emit
                    .conversations
                    .push_text(&conversation, "reasoning", &delta);
                state_for_emit.conversations.emit(
                    &conversation,
                    "reasoning",
                    json!({"conversation_id": conversation, "delta": delta}),
                );
                mirror("reasoning", &delta);
            }
            Update::ReplaceReasoning(text) => {
                state_for_emit
                    .conversations
                    .replace_text(&conversation, "reasoning", text.clone());
                state_for_emit.conversations.emit(
                    &conversation,
                    "replace",
                    json!({"conversation_id": conversation, "kind": "reasoning", "text": text}),
                );
                if let Some(context_id) = &context_id {
                    state_for_emit
                        .context_channels
                        .replace_text(context_id, "reasoning", text);
                }
            }
            Update::Progress(_) => {}
        }
    };
    let mut emitter = Emitter::new(true, &mut on_update);
    let reply = core::a2a::call(&client, call, |event| {
        emitter.apply(event);
        if let ::a2a::StreamResponse::StatusUpdate(update) = event
            && let Some(metadata) = &update.metadata
            && let Some(tool_event) = metadata.get(META_TOOL_EVENT)
        {
            record_tool_event(state, conversation_id, tool_event);
        }
    })
    .await;
    if let Ok(reply) = &reply {
        emitter.finish(reply);
    }
    match reply {
        Ok(reply) => Outcome::Ok(Some(reply)),
        Err(error) => Outcome::Err(error.to_string()),
    }
}

/// 把 infer 原生工具事件（`delegate` / `agent_list`）折成会话 `Tool` 片段与 SSE。
fn record_tool_event(state: &Arc<HostState>, conversation_id: &str, event: &Value) {
    if let Some(parent_ctx) = state.context_for_conversation(conversation_id) {
        crate::context_api::track_delegate_link(state, &parent_ctx, event);
    }
    let id = event
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("native")
        .to_string();
    let name = event
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string();
    let state_name = event.get("state").and_then(Value::as_str).unwrap_or("");
    let ui_state = match state_name {
        "input-available" => ToolState::InputAvailable,
        "approval-requested" => ToolState::ApprovalRequested,
        "output-available" => ToolState::OutputAvailable,
        "output-error" => ToolState::OutputError,
        "output-denied" => ToolState::OutputDenied,
        _ => return,
    };
    let input = event.get("input").cloned();
    let output = event.get("output").cloned();
    let error_text = event
        .get("errorText")
        .and_then(Value::as_str)
        .map(str::to_string);
    state.conversations.upsert_tool(
        conversation_id,
        &id,
        ToolUpdate {
            name: Some(name.clone()),
            input: input.clone(),
            state: Some(ui_state),
            output: output.clone(),
            error_text: error_text.clone(),
            ..Default::default()
        },
    );
    let mut payload = json!({
        "conversation_id": conversation_id,
        "id": id,
        "name": name,
        "state": state_name,
    });
    if let Some(input) = input {
        payload["input"] = input;
    }
    if let Some(output) = output {
        payload["output"] = output;
    }
    if let Some(error_text) = error_text {
        payload["errorText"] = Value::String(error_text);
    }
    state.conversations.emit(conversation_id, "tool", payload);
    // 同一条底层上下文可能也被副窗口订阅：把原生工具事件镜像过去。
    if let Some(context_id) = state.context_for_conversation(conversation_id) {
        crate::context_api::record_context_tool_event(state, &context_id, event);
    }
}

/// 审批决定对应的卡片状态。
pub fn approval_decision_state(decision: &str) -> ToolState {
    if decision == "deny" {
        ToolState::OutputDenied
    } else {
        ToolState::InputAvailable
    }
}

/// 当前会话的取消令牌。
pub fn conversation_cancel(state: &HostState, conversation_id: &str) -> Option<core::Cancel> {
    state.conversations.cancel_token(conversation_id)
}

/// 给会话写一条助手工具片段（供审批拒绝时更新状态）。
pub fn mark_approval(
    state: &HostState,
    conversation_id: &str,
    call_id: &str,
    approval_id: &str,
    decision: &str,
) {
    state.conversations.upsert_tool(
        conversation_id,
        call_id,
        ToolUpdate {
            approval: Some(Approval {
                id: approval_id.to_string(),
                decision: Some(decision.to_string()),
            }),
            ..Default::default()
        },
    );
}

/// 把远端卡片接口 URL 重写为已验证 `base_url` 的 origin + 固定路径。
pub fn rewrite_card_origin_public(
    card: &::a2a::AgentCard,
    base_url: &str,
    card_id: &str,
) -> ::a2a::AgentCard {
    rewrite_card_origin(card, base_url, card_id)
}

/// 把远端卡片接口 URL 重写为已验证 `base_url` 的 origin + 固定路径。
fn rewrite_card_origin(card: &::a2a::AgentCard, base_url: &str, card_id: &str) -> ::a2a::AgentCard {
    use ::a2a::{TRANSPORT_PROTOCOL_HTTP_JSON, TRANSPORT_PROTOCOL_JSONRPC};
    let base = base_url.trim_end_matches('/');
    let mut card = card.clone();
    card.supported_interfaces = vec![
        ::a2a::AgentInterface::new(
            format!("{base}/agents/{card_id}/jsonrpc"),
            TRANSPORT_PROTOCOL_JSONRPC,
        ),
        ::a2a::AgentInterface::new(
            format!("{base}/agents/{card_id}/rest"),
            TRANSPORT_PROTOCOL_HTTP_JSON,
        ),
    ];
    card
}
