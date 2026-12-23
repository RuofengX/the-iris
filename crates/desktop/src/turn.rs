//! 一轮对话：把用户消息经 A2A 发给 infer 的 `iris` 卡片，把推理流折成界面事件。
//!
//! 请求走进程内回环 HTTP（`/infer/agents/iris/jsonrpc`），带本轮工具端点
//! `iris.mcp`（宿主聚合 MCP）与 `contextId`。流式事件由 `core::a2a::Emitter`
//! 折叠成 `reasoning` / `text`；工具片段的 `tool` / `approval` 事件由宿主
//! 聚合 MCP 处理器在工具调用时直接推给前端。

use std::collections::HashMap;
use std::sync::Arc;

use ::a2a::{Message, Part, Role};
use core::a2a::{Call, Emitter, Reply, Update, client_from_card, resolve_card};
use core::protocol::META_MCP;

use crate::state::HostState;

/// 跑一轮对话。SSE 通道与取消令牌由调用方（`POST /api/chat`）先建好并
/// `state.begin_turn`；这里负责发请求、折事件、落会话、发 `done`。
pub async fn run_turn(state: Arc<HostState>, text: String) {
    let epoch = state.current_turn_epoch();
    // 无论回合正常结束、提前失败还是任务被中止，离开时把残留待审批全部按拒绝唤醒。
    struct DenyPendingOnDrop(Arc<HostState>);
    impl Drop for DenyPendingOnDrop {
        fn drop(&mut self) {
            self.0.pending.deny_all();
        }
    }
    let _pending_guard = DenyPendingOnDrop(Arc::clone(&state));
    let assistant_id = format!("msg-{}", state.next_call_id());
    state.begin_assistant(assistant_id);

    // 本轮工具端点：宿主聚合 MCP（`/api/mcp`）。
    let mcp = core::McpConfig {
        name: "iris-host".to_string(),
        url: Some(format!("{}/api/mcp", state.base_url)),
        authorization: Some(format!("Bearer {}", state.host_token)),
        ..core::McpConfig::default()
    };
    let mut metadata = HashMap::new();
    metadata.insert(
        META_MCP.to_string(),
        serde_json::to_value(vec![mcp]).unwrap_or_default(),
    );

    let base = format!("{}/infer", state.base_url);
    let card = match resolve_card(&format!("{base}/agents/iris"), Some(&state.infer_token)).await {
        Ok(card) => card,
        Err(error) => {
            fail(&state, &text, format!("读取卡片失败：{error}"));
            return;
        }
    };
    let client = match client_from_card(&card, Some(&state.infer_token)).await {
        Ok(client) => Arc::new(client),
        Err(error) => {
            fail(&state, &text, format!("建立 A2A 客户端失败：{error}"));
            return;
        }
    };

    let session = state.session_snapshot();
    let mut message = Message::new(Role::User, vec![Part::text(text.clone())]);
    message.context_id = session.context_id.clone();
    message.task_id = session.task_id.clone();

    let cancel = match state.turn_cancel() {
        Some(cancel) => cancel,
        None => core::Cancel::new(),
    };
    let call = Call::new(message)
        .streaming(true)
        .metadata(Some(metadata))
        .cancel(cancel.clone());

    let state_for_emit = Arc::clone(&state);
    let mut on_update = |update: Update| {
        if state_for_emit.current_turn_epoch() != epoch {
            return;
        }
        match update {
        Update::Text(delta) => {
            state_for_emit.push_text("text", &delta);
            state_for_emit.emit("text", serde_json::json!({"delta": delta}));
        }
        Update::Replace(text) => {
            state_for_emit.replace_text("text", text.clone());
                state_for_emit.emit("replace", serde_json::json!({"kind": "text", "text": text}));
        }
        Update::Reasoning(delta) => {
            state_for_emit.push_text("reasoning", &delta);
            state_for_emit.emit("reasoning", serde_json::json!({"delta": delta}));
        }
        Update::ReplaceReasoning(text) => {
            state_for_emit.replace_text("reasoning", text.clone());
            state_for_emit.emit(
                "replace",
                serde_json::json!({"kind": "reasoning", "text": text}),
            );
        }
        Update::Progress(_) => {}
        }
    };
    let mut emitter = Emitter::new(true, &mut on_update);
    let reply = core::a2a::call(&client, call, |event| emitter.apply(event)).await;
    if let Ok(reply) = &reply {
        emitter.finish(reply);
    }
    drop(emitter);

    // 若期间执行了清空会话或开启了新回合，旧回合不得再写入 session.json 或清掉新回合句柄。
    if state.current_turn_epoch() != epoch {
        return;
    }
    let mut session = state.session_snapshot();
    session.messages.push(crate::session::ChatMessage {
        id: format!("user-{}", state.next_call_id()),
        role: "user".to_string(),
        parts: vec![crate::session::MessagePart::Text { text: text.clone() }],
    });
    if let Some(assistant) = state.take_assistant()
        && !assistant.parts.is_empty()
    {
        session.messages.push(assistant);
    }
    match reply {
        Ok(reply) => {
            remember_context(&mut session, &reply);
            let context_id = session.context_id.clone();
            let _ = state.save_session(session);
            state.emit("done", serde_json::json!({"contextId": context_id}));
        }
        Err(error) => {
            let _ = state.save_session(session);
            if cancel.is_cancelled() {
                state.emit("done", serde_json::json!({"cancelled": true}));
            } else {
            state.emit("error", serde_json::json!({"message": error.to_string()}));
                state.emit("done", serde_json::json!({}));
            }
        }
    }
    state.end_turn();
}

fn remember_context(session: &mut crate::session::SessionFile, reply: &Reply) {
    if let Some(context_id) = reply.context_id.clone() {
        session.context_id = Some(context_id);
    }
    session.task_id = None;
}

fn fail(state: &Arc<HostState>, text: &str, message: String) {
    let mut session = state.session_snapshot();
    session.messages.push(crate::session::ChatMessage {
        id: format!("user-{}", state.next_call_id()),
        role: "user".to_string(),
        parts: vec![crate::session::MessagePart::Text {
            text: text.to_string(),
        }],
    });
    // 失败的助手回合不留空消息。
    if let Some(assistant) = state.take_assistant()
        && !assistant.parts.is_empty()
    {
        session.messages.push(assistant);
    }
    let _ = state.save_session(session);
    state.emit("error", serde_json::json!({"message": message}));
    state.emit("done", serde_json::json!({}));
    state.end_turn();
}
