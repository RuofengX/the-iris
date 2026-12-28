//! 底层会话（`context_id`）的实时事件频道：统一订阅、序号防重与直聊运行态。
//!
//! 一条底层上下文（主会话、子代理会话、独立会话都算）一个频道：订阅端
//! （`GET /api/contexts/{id}/events`）先收一帧 `snapshot`，之后收带 `seq` 的增量
//! 事件（`text` / `reasoning` / `tool` / `approval` / `snapshot` / `done`）。
//!
//! 「递增 `seq` + 发送事件」与「构造 snapshot（含当前 `seq` 与流式助手缓冲）」
//! 在同一把锁里完成，保证两边看到的是同一个时刻的状态；客户端按
//! `seq <= lastSeq` 忽略重复事件，`snapshot` 自然重置 `lastSeq`。
//!
//! 频道不落盘：消息本体仍在 `infer` 的会话库里（`SessionStore`），这里只留正在
//! 流式累积的助手消息、运行态与待审批计数。

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::conversations::ToolUpdate;
use crate::session::{ChatMessage, MessagePart, ToolState};
use crate::state::TurnEvent;

/// 单频道事件缓冲（够覆盖一轮的文本分片与工具事件）。
const CHANNEL_CAPACITY: usize = 512;

/// 构造 snapshot 时从频道锁内读到的状态。
#[derive(Debug, Clone)]
pub struct SnapshotInput {
    /// 当前序号（快照反映到这一刻为止的状态）。
    pub seq: u64,
    /// 正在流式累积的助手消息（可能为空）。
    pub live: Option<ChatMessage>,
    /// 直聊回合是否在跑。
    pub running: bool,
    /// 该上下文未决审批数。
    pub pending_approvals: usize,
    /// 回合开始时会话库里的原始消息条数（用于避免与流式缓冲重复）。
    pub base_raw_len: usize,
    /// 回合结束后是否继续保留流式缓冲（取消/失败时要保留已输出的内容）。
    pub keep_live: bool,
    /// 该上下文绑定的 `agent_ref`（快照展示用，可能为空）。
    pub agent_ref: String,
}

struct ChannelState {
    seq: u64,
    events: broadcast::Sender<TurnEvent>,
    live: Option<ChatMessage>,
    running: bool,
    cancel: Option<core::Cancel>,
    pending_approvals: BTreeSet<String>,
    base_raw_len: usize,
    keep_live: bool,
    agent_ref: String,
}

/// 一条上下文的频道（`Arc` 共享，内部一把锁）。
pub struct ContextChannel {
    inner: Mutex<ChannelState>,
}

impl ContextChannel {
    fn new() -> Self {
        let (events, _) = broadcast::channel(CHANNEL_CAPACITY);
        Self {
            inner: Mutex::new(ChannelState {
                seq: 0,
                events,
                live: None,
                running: false,
                cancel: None,
                pending_approvals: BTreeSet::new(),
                base_raw_len: 0,
                keep_live: false,
                agent_ref: String::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ChannelState> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// 全部上下文频道（`HostState` 持有一份）。
pub struct ContextChannels {
    channels: Mutex<HashMap<String, Arc<ContextChannel>>>,
    scope_contexts: Mutex<HashMap<String, String>>,
}

impl Default for ContextChannels {
    fn default() -> Self {
        Self::new()
    }
}

impl ContextChannels {
    /// 建空表。
    pub fn new() -> Self {
        Self {
            channels: Mutex::new(HashMap::new()),
            scope_contexts: Mutex::new(HashMap::new()),
        }
    }

    /// 取（必要时建）某条上下文的频道。
    pub fn channel(&self, context_id: &str) -> Arc<ContextChannel> {
        self.channels
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(context_id.to_string())
            .or_insert_with(|| Arc::new(ContextChannel::new()))
            .clone()
    }

    /// 记下某条上下文对应的 `agent_ref`（快照与广播用）。
    pub fn bind_agent(&self, context_id: &str, agent_ref: &str) {
        if agent_ref.trim().is_empty() {
            return;
        }
        let channel = self.channel(context_id);
        channel.lock().agent_ref = agent_ref.to_string();
    }

    /// 某条上下文已绑定的 `agent_ref`。
    pub fn agent_ref(&self, context_id: &str) -> Option<String> {
        let channel = self.channel(context_id);
        let agent_ref = channel.lock().agent_ref.clone();
        (!agent_ref.is_empty()).then_some(agent_ref)
    }

    /// 记下某个 scope 对应哪条底层上下文（审批跨窗口同步用）。
    pub fn bind_scope(&self, scope_id: &str, context_id: &str) {
        self.scope_contexts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(scope_id.to_string(), context_id.to_string());
    }

    /// 按 scope id 反查上下文 id。
    pub fn context_for_scope(&self, scope_id: &str) -> Option<String> {
        self.scope_contexts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(scope_id)
            .cloned()
    }

    /// 递增 `seq` 并广播事件（自动写入 `seq` 与 `context_id`），返回新序号。
    pub fn emit(&self, context_id: &str, event: &str, data: Value) -> u64 {
        let channel = self.channel(context_id);
        let mut state = channel.lock();
        state.seq += 1;
        let seq = state.seq;
        let mut data = data;
        if let Some(object) = data.as_object_mut() {
            object.insert("seq".to_string(), json!(seq));
            object.insert("context_id".to_string(), json!(context_id));
        }
        let _ = state.events.send(TurnEvent {
            event: event.to_string(),
            data,
        });
        seq
    }

    /// 订阅某条上下文的事件流。
    pub fn subscribe(&self, context_id: &str) -> broadcast::Receiver<TurnEvent> {
        let channel = self.channel(context_id);
        channel.lock().events.subscribe()
    }

    /// 在频道锁内读一份快照状态（不广播）。
    pub fn snapshot_input(&self, context_id: &str) -> SnapshotInput {
        let channel = self.channel(context_id);
        let state = channel.lock();
        SnapshotInput {
            seq: state.seq,
            live: state.live.clone(),
            running: state.running,
            pending_approvals: state.pending_approvals.len(),
            base_raw_len: state.base_raw_len,
            keep_live: state.keep_live,
            agent_ref: state.agent_ref.clone(),
        }
    }

    /// 在频道锁内构造并广播一帧 `snapshot`（`seq` 与内容严格一致），返回序号。
    pub fn emit_snapshot<F>(&self, context_id: &str, build: F) -> u64
    where
        F: FnOnce(SnapshotInput) -> Value,
    {
        let channel = self.channel(context_id);
        let mut state = channel.lock();
        state.seq += 1;
        let seq = state.seq;
        let input = SnapshotInput {
            seq,
            live: state.live.clone(),
            running: state.running,
            pending_approvals: state.pending_approvals.len(),
            base_raw_len: state.base_raw_len,
            keep_live: state.keep_live,
            agent_ref: state.agent_ref.clone(),
        };
        let mut data = build(input);
        if let Some(object) = data.as_object_mut() {
            object.insert("seq".to_string(), json!(seq));
            object.insert("context_id".to_string(), json!(context_id));
        }
        let _ = state.events.send(TurnEvent {
            event: "snapshot".to_string(),
            data,
        });
        seq
    }

    /// 开始一个直聊回合：置 `running`、存取消令牌、建空的流式助手消息。
    /// 已在跑时返回 `false`。`base_raw_len` 是回合开始时会话库里的原始消息条数。
    pub fn begin_turn(
        &self,
        context_id: &str,
        cancel: core::Cancel,
        assistant_id: String,
        base_raw_len: usize,
    ) -> bool {
        let channel = self.channel(context_id);
        let mut state = channel.lock();
        if state.running {
            return false;
        }
        state.running = true;
        state.cancel = Some(cancel);
        state.base_raw_len = base_raw_len;
        state.keep_live = false;
        state.live = Some(ChatMessage {
            id: assistant_id,
            role: "assistant".to_string(),
            parts: Vec::new(),
        });
        true
    }

    /// 结束回合：清运行态与取消令牌；`keep_live` 为真时保留已输出的流式内容
    /// （取消或失败时不能把用户已经看到的半截答案抹掉）。
    pub fn finish_turn(&self, context_id: &str, keep_live: bool) {
        let channel = self.channel(context_id);
        let mut state = channel.lock();
        state.running = false;
        state.cancel = None;
        state.keep_live = keep_live;
        if !keep_live && state.live.is_some() {
            // 正常结束：落盘的内容已经在会话库里，清掉缓冲避免重复展示。
            state.live = None;
        }
    }

    /// 显式清掉流式缓冲（外部会话回合落盘完成后调用）。
    pub fn clear_live(&self, context_id: &str) {
        let channel = self.channel(context_id);
        channel.lock().live = None;
    }

    /// 取当前流式缓冲（不广播）。
    pub fn live_message(&self, context_id: &str) -> Option<ChatMessage> {
        let channel = self.channel(context_id);
        channel.lock().live.clone()
    }

    /// 取消该上下文当前活跃的直聊回合（保留已输出的内容）。
    pub fn abort_turn(&self, context_id: &str) -> bool {
        let channel = self.channel(context_id);
        let mut state = channel.lock();
        let Some(cancel) = state.cancel.take() else {
            return false;
        };
        cancel.cancel();
        true
    }

    /// 该上下文是否正在跑直聊回合。
    pub fn running(&self, context_id: &str) -> bool {
        let channel = self.channel(context_id);
        channel.lock().running
    }

    /// 该上下文直聊回合的取消令牌。
    pub fn cancel_token(&self, context_id: &str) -> Option<core::Cancel> {
        let channel = self.channel(context_id);
        channel.lock().cancel.clone()
    }

    /// 往流式助手消息追加文本/思考（相邻同类型合并）。
    pub fn push_text(&self, context_id: &str, kind: &str, delta: &str) {
        let channel = self.channel(context_id);
        let mut state = channel.lock();
        let message = state.live.get_or_insert_with(|| ChatMessage {
            id: format!("live-{}", context_id),
            role: "assistant".to_string(),
            parts: Vec::new(),
        });
        match (kind, message.parts.last_mut()) {
            ("text", Some(MessagePart::Text { text })) => text.push_str(delta),
            ("reasoning", Some(MessagePart::Reasoning { text })) => text.push_str(delta),
            ("text", _) => message.parts.push(MessagePart::Text {
                text: delta.to_string(),
            }),
            ("reasoning", _) => message.parts.push(MessagePart::Reasoning {
                text: delta.to_string(),
            }),
            _ => {}
        }
    }

    /// 用整段替换流式助手消息里的文本/思考。
    pub fn replace_text(&self, context_id: &str, kind: &str, text: String) {
        let channel = self.channel(context_id);
        let mut state = channel.lock();
        let message = state.live.get_or_insert_with(|| ChatMessage {
            id: format!("live-{}", context_id),
            role: "assistant".to_string(),
            parts: Vec::new(),
        });
        match kind {
            "text" => match message.parts.last_mut() {
                Some(MessagePart::Text { text: slot }) => *slot = text,
                _ => message.parts.push(MessagePart::Text { text }),
            },
            "reasoning" => match message.parts.last_mut() {
                Some(MessagePart::Reasoning { text: slot }) => *slot = text,
                _ => message.parts.push(MessagePart::Reasoning { text }),
            },
            _ => {}
        }
    }

    /// 按工具调用 id 新建或更新流式助手消息里的工具片段。
    pub fn upsert_tool(&self, context_id: &str, id: &str, update: ToolUpdate) {
        let channel = self.channel(context_id);
        let mut state = channel.lock();
        let message = state.live.get_or_insert_with(|| ChatMessage {
            id: format!("live-{}", context_id),
            role: "assistant".to_string(),
            parts: Vec::new(),
        });
        upsert_tool_part(&mut message.parts, id, update);
    }

    /// 记一条待决审批。
    pub fn add_pending_approval(&self, context_id: &str, approval_id: &str) {
        let channel = self.channel(context_id);
        channel
            .lock()
            .pending_approvals
            .insert(approval_id.to_string());
    }

    /// 清掉一条已处理的审批。
    pub fn resolve_approval(&self, context_id: &str, approval_id: &str) {
        let channel = self.channel(context_id);
        channel.lock().pending_approvals.remove(approval_id);
    }

    /// 该上下文当前未决审批数。
    pub fn pending_approvals(&self, context_id: &str) -> usize {
        let channel = self.channel(context_id);
        channel.lock().pending_approvals.len()
    }
}

/// 把一次工具片段更新应用到 `parts`（按 id 配对，新建或合并）。
pub fn upsert_tool_part(parts: &mut Vec<MessagePart>, id: &str, update: ToolUpdate) {
    if let Some(MessagePart::Tool {
        name,
        input,
        state,
        output,
        error_text,
        approval,
        ..
    }) = parts
        .iter_mut()
        .find(|part| matches!(part, MessagePart::Tool { id: existing, .. } if existing == id))
    {
        if let Some(next) = update.name {
            *name = next;
        }
        if let Some(next) = update.input {
            *input = next;
        }
        if let Some(next) = update.state {
            *state = next;
        }
        if let Some(next) = update.output {
            *output = Some(next);
        }
        if let Some(next) = update.error_text {
            *error_text = Some(next);
        }
        if let Some(next) = update.approval {
            *approval = Some(next);
        }
        return;
    }
    parts.push(MessagePart::Tool {
        id: id.to_string(),
        name: update.name.unwrap_or_else(|| id.to_string()),
        input: update.input.unwrap_or(Value::Null),
        state: update.state.unwrap_or(ToolState::InputAvailable),
        output: update.output,
        error_text: update.error_text,
        approval: update.approval,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 事件序号严格递增并带上下文_id() {
        let channels = ContextChannels::new();
        let mut receiver = channels.subscribe("ctx-1");
        let seq1 = channels.emit("ctx-1", "text", json!({"delta": "a"}));
        let seq2 = channels.emit("ctx-1", "text", json!({"delta": "b"}));
        assert_eq!((seq1, seq2), (1, 2));
        let first = receiver.try_recv().expect("收到第一条");
        assert_eq!(first.event, "text");
        assert_eq!(first.data["seq"], 1);
        assert_eq!(first.data["context_id"], "ctx-1");
        assert_eq!(first.data["delta"], "a");
        let second = receiver.try_recv().expect("收到第二条");
        assert_eq!(second.data["seq"], 2);
        // 另一条上下文用自己的序号，不互相影响。
        assert_eq!(channels.emit("ctx-2", "text", json!({"delta": "x"})), 1);
    }

    #[test]
    fn 快照与事件在同一把锁内保持序号一致() {
        let channels = ContextChannels::new();
        let mut receiver = channels.subscribe("ctx");
        assert!(channels.begin_turn("ctx", core::Cancel::new(), "msg-1".to_string(), 0));
        assert!(!channels.begin_turn("ctx", core::Cancel::new(), "msg-2".to_string(), 0));
        channels.push_text("ctx", "text", "你好");
        let seq = channels.emit("ctx", "text", json!({"delta": "你好"}));
        let snap_seq = channels.emit_snapshot("ctx", |input| {
            let mut messages = Vec::new();
            if let Some(live) = &input.live {
                messages.push(live.clone());
            }
            json!({
                "messages": messages,
                "running": input.running,
                "pending_approvals": input.pending_approvals,
            })
        });
        assert_eq!(snap_seq, seq + 1);
        // 排掉第一条事件后是快照帧。
        let _ = receiver.try_recv().unwrap();
        let snapshot = receiver.try_recv().unwrap();
        assert_eq!(snapshot.event, "snapshot");
        assert_eq!(snapshot.data["seq"], snap_seq);
        assert_eq!(snapshot.data["running"], true);
        assert_eq!(snapshot.data["messages"][0]["parts"][0]["text"], "你好");
        // 结束回合后运行态清掉。
        channels.finish_turn("ctx", false);
        assert!(!channels.running("ctx"));
        assert!(channels.snapshot_input("ctx").live.is_none());
        // 取消结束保留流式内容。
        channels.begin_turn("ctx", core::Cancel::new(), "msg-3".to_string(), 0);
        channels.push_text("ctx", "text", "半截");
        channels.finish_turn("ctx", true);
        assert_eq!(
            channels.snapshot_input("ctx").live.unwrap().parts.len(),
            1,
            "取消后保留已输出内容"
        );
    }

    #[test]
    fn 审批计数按上下文记录与清除() {
        let channels = ContextChannels::new();
        channels.add_pending_approval("ctx", "ap-1");
        channels.add_pending_approval("ctx", "ap-2");
        assert_eq!(channels.pending_approvals("ctx"), 2);
        channels.resolve_approval("ctx", "ap-1");
        assert_eq!(channels.pending_approvals("ctx"), 1);
        assert_eq!(channels.pending_approvals("other"), 0);
    }
}
