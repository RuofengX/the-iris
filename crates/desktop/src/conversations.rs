//! 多会话存储与每会话运行态。
//!
//! 存 `<数据目录>/conversations/index.json`（`active_id` + 顺序）与
//! `<数据目录>/conversations/<id>.json`（0600，目录 0700）。
//! 每个会话一份运行态（在跑回合的取消令牌、broadcast 事件、正在累积的
//! 助手消息），所以切换/刷新页面不会取消后台回合，多个会话可以同时跑。
//! 只有显式 `cancel` / reset / delete 才取消。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

use crate::session::{ChatMessage, MessagePart};
use crate::state::TurnEvent;

/// 会话记录（落盘）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ConversationRecord {
    /// 会话 id。
    pub id: String,
    /// 对话目标：本机会话统一为 `local:<card_id>`。远端卡通过 `delegate` 工具调用，
    /// 不建独立会话（旧数据里遗留的 `peer:` 目标已不再支持）。
    pub agent_ref: String,
    /// 标题。
    pub title: String,
    /// A2A 会话 id。
    #[serde(alias = "contextId")]
    pub context_id: Option<String>,
    /// 当前未终态任务 id。
    #[serde(alias = "taskId")]
    pub task_id: Option<String>,
    /// 归属：`local`（我发起的）或 `peer`（对端调进来产生的）。
    pub origin: String,
    /// 是否已归档（归档的会话不删除，收进「归档会话」列表，可取消归档恢复）。
    pub archived: bool,
    /// 对端的 peer_id（`origin=peer` 或有对端卡引用时）。
    pub peer_id: Option<String>,
    /// 对端名称。
    pub peer_name: Option<String>,
    /// 界面消息流。
    pub messages: Vec<ChatMessage>,
    /// 创建时间（unix 秒）。
    pub created_at: u64,
    /// 最后更新时间（unix 秒）。
    pub updated_at: u64,
}

impl Default for ConversationRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            agent_ref: "local:iris".to_string(),
            title: String::new(),
            context_id: None,
            task_id: None,
            origin: "local".to_string(),
            archived: false,
            peer_id: None,
            peer_name: None,
            messages: Vec::new(),
            created_at: 0,
            updated_at: 0,
        }
    }
}

impl ConversationRecord {
    /// 是否是远端会话。
    pub fn is_peer_origin(&self) -> bool {
        self.origin == "peer"
    }

    /// 摘要 JSON（列表与快照共用的字段）。
    pub fn summary_json(
        &self,
        pending_approvals: usize,
        running: bool,
        messages: &[ChatMessage],
    ) -> Value {
        serde_json::json!({
            "id": self.id,
            "agent_ref": self.agent_ref,
            "title": self.title,
            "context_id": self.context_id,
            "task_id": self.task_id,
            "origin": self.origin,
            "archived": self.archived,
            "peer_id": self.peer_id,
            "peer_name": self.peer_name,
            "pending_approvals": pending_approvals,
            "running": running,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
            "message_count": messages.len(),
        })
    }
}

/// 单会话运行态（不落盘）。
pub struct ConversationRuntime {
    /// 正在累积的助手消息（文本/思考/工具片段）。
    pub assistant: Option<ChatMessage>,
    /// 当前回合的取消令牌。
    pub cancel: Option<core::Cancel>,
    /// 是否正在跑回合。
    pub running: bool,
    /// 本会话的事件广播发送端。
    pub events: broadcast::Sender<TurnEvent>,
}

impl std::fmt::Debug for ConversationRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConversationRuntime")
            .field("running", &self.running)
            .finish()
    }
}

impl ConversationRuntime {
    fn new() -> Self {
        let (events, _) = broadcast::channel(512);
        Self {
            assistant: None,
            cancel: None,
            running: false,
            events,
        }
    }
}

/// 会话索引文件。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ConversationIndex {
    active_id: Option<String>,
    order: Vec<String>,
}

/// 多会话存储 + 运行态。
pub struct ConversationStore {
    /// 存储目录（`<数据目录>/conversations`）。
    dir: PathBuf,
    /// 旧单会话文件所在目录（迁移用）。
    data_dir: PathBuf,
    inner: Mutex<StoreInner>,
}

struct StoreInner {
    index: ConversationIndex,
    records: BTreeMap<String, ConversationRecord>,
    runtimes: BTreeMap<String, ConversationRuntime>,
}

impl ConversationStore {
    /// 打开存储：建目录、迁旧单会话、保证至少一条 `local:iris` 会话。
    pub fn open(data_dir: &Path) -> Arc<Self> {
        let dir = data_dir.join("conversations");
        let _ = ensure_private_dir(&dir);
        let mut inner = StoreInner {
            index: ConversationIndex::default(),
            records: BTreeMap::new(),
            runtimes: BTreeMap::new(),
        };
        // 读索引与全部会话文件。
        if let Ok(text) = std::fs::read_to_string(dir.join("index.json"))
            && let Ok(index) = serde_json::from_str::<ConversationIndex>(&text)
        {
            inner.index = index;
        }
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            if path.file_name().and_then(|name| name.to_str()) == Some("index.json") {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path)
                && let Ok(record) = serde_json::from_str::<ConversationRecord>(&text)
                && !record.id.is_empty()
            {
                inner.records.insert(record.id.clone(), record);
            }
        }
        // 只保留索引里仍存在的 id，并把文件里孤立的 id 补到后面。
        let mut order: Vec<String> = inner
            .index
            .order
            .iter()
            .filter(|id| inner.records.contains_key(*id))
            .cloned()
            .collect();
        for id in inner.records.keys() {
            if !order.contains(id) {
                order.push(id.clone());
            }
        }
        inner.index.order = order;
        if inner
            .index
            .active_id
            .as_ref()
            .is_some_and(|id| inner.records.contains_key(id))
        {
            // 保持原 active
        } else {
            inner.index.active_id = inner.index.order.first().cloned();
        }
        let store = Arc::new(Self {
            dir,
            data_dir: data_dir.to_path_buf(),
            inner: Mutex::new(inner),
        });
        let _ = store.migrate_legacy_session();
        store.ensure_default_conversation();
        store
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StoreInner> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// 旧 `session.json` 迁成一条 `local:iris` 会话，原文件改名 `.migrated`。
    fn migrate_legacy_session(&self) -> std::io::Result<()> {
        let legacy = self.data_dir.join("session.json");
        if !legacy.is_file() {
            return Ok(());
        }
        let file = crate::session::load(&self.data_dir);
        let now = now_secs();
        let record = ConversationRecord {
            id: format!("cv_{}", crate::scope::random_hex(8)),
            agent_ref: "local:iris".to_string(),
            title: "迁移的会话".to_string(),
            context_id: file.context_id,
            task_id: file.task_id,
            origin: "local".to_string(),
            archived: false,
            peer_id: None,
            peer_name: None,
            messages: file.messages,
            created_at: now,
            updated_at: now,
        };
        self.persist_record(&record);
        {
            let mut inner = self.lock();
            inner.records.insert(record.id.clone(), record.clone());
            inner.index.order.push(record.id.clone());
            if inner.index.active_id.is_none() {
                inner.index.active_id = Some(record.id);
            }
        }
        let _ = self.save_index();
        let migrated = self.data_dir.join("session.json.migrated");
        std::fs::rename(&legacy, migrated)?;
        Ok(())
    }

    /// 首次没有任何会话时建一条默认会话。
    fn ensure_default_conversation(&self) {
        let empty = self.lock().records.is_empty();
        if empty {
            self.create("local:iris", "新对话");
        }
    }

    /// 建一条会话并落盘。
    pub fn create(&self, agent_ref: &str, title: &str) -> ConversationRecord {
        let now = now_secs();
        let record = ConversationRecord {
            id: format!("cv_{}", crate::scope::random_hex(8)),
            agent_ref: agent_ref.to_string(),
            title: if title.trim().is_empty() {
                "新对话".to_string()
            } else {
                title.trim().to_string()
            },
            context_id: None,
            task_id: None,
            origin: "local".to_string(),
            archived: false,
            peer_id: None,
            peer_name: None,
            messages: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        self.persist_record(&record);
        {
            let mut inner = self.lock();
            inner.records.insert(record.id.clone(), record.clone());
            inner.index.order.push(record.id.clone());
            inner.index.active_id = Some(record.id.clone());
            inner
                .runtimes
                .entry(record.id.clone())
                .or_insert_with(ConversationRuntime::new);
        }
        let _ = self.save_index();
        record
    }

    /// 找或建一条对端来源会话（`origin=peer`）。
    pub fn find_or_create_peer(
        &self,
        peer_id: &str,
        peer_name: Option<&str>,
        context_id: &str,
        agent_ref: &str,
        title: &str,
    ) -> ConversationRecord {
        {
            let inner = self.lock();
            if let Some(record) = inner.records.values().find(|record| {
                record.is_peer_origin()
                    && record.peer_id.as_deref() == Some(peer_id)
                    && record.context_id.as_deref() == Some(context_id)
            }) {
                return record.clone();
            }
        }
        let now = now_secs();
        let trimmed: String = title.chars().take(24).collect();
        let record = ConversationRecord {
            id: format!("cv_{}", crate::scope::random_hex(8)),
            agent_ref: agent_ref.to_string(),
            title: if trimmed.trim().is_empty() {
                format!("来自 {peer_id}")
            } else {
                trimmed
            },
            context_id: Some(context_id.to_string()),
            task_id: None,
            origin: "peer".to_string(),
            archived: false,
            peer_id: Some(peer_id.to_string()),
            peer_name: peer_name.map(str::to_string),
            messages: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        self.persist_record(&record);
        {
            let mut inner = self.lock();
            inner.records.insert(record.id.clone(), record.clone());
            inner.index.order.push(record.id.clone());
            inner
                .runtimes
                .entry(record.id.clone())
                .or_insert_with(ConversationRuntime::new);
        }
        let _ = self.save_index();
        record
    }

    /// 全部会话（按创建/索引顺序）。
    pub fn list(&self) -> Vec<ConversationRecord> {
        let inner = self.lock();
        inner
            .index
            .order
            .iter()
            .filter_map(|id| inner.records.get(id).cloned())
            .collect()
    }

    /// 取一条会话。
    pub fn get(&self, id: &str) -> Option<ConversationRecord> {
        self.lock().records.get(id).cloned()
    }

    /// 当前激活（默认）会话 id。
    pub fn active_id(&self) -> Option<String> {
        self.lock().index.active_id.clone()
    }

    /// 设置激活会话（`/api/state` 的 session 字段用它）。
    pub fn set_active(&self, id: &str) -> bool {
        let mut inner = self.lock();
        if !inner.records.contains_key(id) {
            return false;
        }
        inner.index.active_id = Some(id.to_string());
        drop(inner);
        let _ = self.save_index();
        true
    }

    /// 改标题。
    pub fn set_title(&self, id: &str, title: &str) -> Option<ConversationRecord> {
        let mut inner = self.lock();
        let record = inner.records.get_mut(id)?;
        record.title = title.trim().to_string();
        record.updated_at = now_secs();
        let cloned = record.clone();
        drop(inner);
        self.persist_record(&cloned);
        Some(cloned)
    }

    /// 归档或取消归档一条会话：保留全部消息与上下文，不改动原 `updated_at`（不打乱列表时间排序）。
    pub fn set_archived(&self, id: &str, archived: bool) -> Option<ConversationRecord> {
        let mut inner = self.lock();
        let record = inner.records.get_mut(id)?;
        record.archived = archived;
        let cloned = record.clone();
        drop(inner);
        self.persist_record(&cloned);
        Some(cloned)
    }

    /// 写回整条会话（消息、context_id、task_id、updated_at）。
    pub fn save_record(&self, record: &ConversationRecord) {
        self.persist_record(record);
        let mut inner = self.lock();
        inner.records.insert(record.id.clone(), record.clone());
    }

    /// 删除一条会话（并扔掩它的运行态）。
    pub fn delete(&self, id: &str) -> Option<ConversationRecord> {
        let mut inner = self.lock();
        let record = inner.records.remove(id)?;
        inner.index.order.retain(|item| item != id);
        if inner.index.active_id.as_deref() == Some(id) {
            inner.index.active_id = inner.index.order.first().cloned();
        }
        inner.runtimes.remove(id);
        drop(inner);
        let _ = std::fs::remove_file(self.dir.join(format!("{id}.json")));
        let _ = self.save_index();
        Some(record)
    }

    fn persist_record(&self, record: &ConversationRecord) {
        let _ = ensure_private_dir(&self.dir);
        let path = self.dir.join(format!("{}.json", record.id));
        if let Ok(text) = serde_json::to_string_pretty(record) {
            write_private(&path, &text);
        }
    }

    fn save_index(&self) -> std::io::Result<()> {
        let index = self.lock().index.clone();
        let text = serde_json::to_string_pretty(&index)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        write_private(&self.dir.join("index.json"), &text);
        Ok(())
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_private(path: &Path, text: &str) {
    if std::fs::write(path, text).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

impl ConversationStore {
    /// 订阅某会话的事件流（还没建运行态时建一份）。
    pub fn subscribe(&self, conversation_id: &str) -> broadcast::Receiver<TurnEvent> {
        let mut inner = self.lock();
        inner
            .runtimes
            .entry(conversation_id.to_string())
            .or_insert_with(ConversationRuntime::new)
            .events
            .subscribe()
    }

    /// 该会话是否正在跑回合。
    pub fn is_running(&self, conversation_id: &str) -> bool {
        self.lock()
            .runtimes
            .get(conversation_id)
            .is_some_and(|runtime| runtime.running)
    }

    /// 取该会话的取消令牌。
    pub fn cancel_token(&self, conversation_id: &str) -> Option<core::Cancel> {
        self.lock()
            .runtimes
            .get(conversation_id)
            .and_then(|runtime| runtime.cancel.clone())
    }

    /// 取该会话的广播发送端（外部事件，如 MCP 工具卡与审批，用它推）。
    pub fn emitter(&self, conversation_id: &str) -> Option<broadcast::Sender<TurnEvent>> {
        self.lock()
            .runtimes
            .get(conversation_id)
            .map(|runtime| runtime.events.clone())
    }

    /// 开始一个回合：置 `running`、存取消令牌、建助手消息、返回订阅端。
    /// 已在跑时返回 `None`。
    pub fn begin_turn(
        &self,
        conversation_id: &str,
        cancel: core::Cancel,
        assistant_id: String,
    ) -> Option<broadcast::Receiver<TurnEvent>> {
        let mut inner = self.lock();
        let runtime = inner
            .runtimes
            .entry(conversation_id.to_string())
            .or_insert_with(ConversationRuntime::new);
        if runtime.running {
            return None;
        }
        runtime.running = true;
        runtime.cancel = Some(cancel);
        runtime.assistant = Some(ChatMessage {
            id: assistant_id,
            role: "assistant".to_string(),
            parts: Vec::new(),
        });
        Some(runtime.events.subscribe())
    }

    /// 结束回合：清取消令牌与助手缓冲，置 `running=false`。
    pub fn end_turn(&self, conversation_id: &str) -> Option<ChatMessage> {
        let mut inner = self.lock();
        let runtime = inner.runtimes.get_mut(conversation_id)?;
        runtime.running = false;
        runtime.cancel = None;
        runtime.assistant.take()
    }

    /// 取消某会话的回合并把助手缓冲丢弃（reset/delete/cancel 用）。
    pub fn abort_turn(&self, conversation_id: &str) {
        let mut inner = self.lock();
        if let Some(runtime) = inner.runtimes.get_mut(conversation_id) {
            if let Some(cancel) = runtime.cancel.take() {
                cancel.cancel();
            }
            runtime.running = false;
            runtime.assistant = None;
        }
    }

    /// 推一条事件给该会话的全部订阅端；没有订阅端也不影响回合继续。
    pub fn emit(&self, conversation_id: &str, event: &str, data: Value) {
        let sender = self.emitter(conversation_id);
        if let Some(sender) = sender {
            let _ = sender.send(TurnEvent {
                event: event.to_string(),
                data,
            });
        }
    }

    /// 向助手消息追加文本/思考（相邻同类型合并）。
    pub fn push_text(&self, conversation_id: &str, kind: &str, delta: &str) {
        let mut inner = self.lock();
        let Some(runtime) = inner.runtimes.get_mut(conversation_id) else {
            return;
        };
        let Some(message) = runtime.assistant.as_mut() else {
            return;
        };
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

    /// 覆盖助手消息里的文本/思考整段（服务端 Replace）。
    pub fn replace_text(&self, conversation_id: &str, kind: &str, text: String) {
        let mut inner = self.lock();
        let Some(runtime) = inner.runtimes.get_mut(conversation_id) else {
            return;
        };
        let Some(message) = runtime.assistant.as_mut() else {
            return;
        };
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

    /// 按工具调用 id 新建或更新一个工具片段。
    pub fn upsert_tool(&self, conversation_id: &str, id: &str, update: ToolUpdate) {
        let mut inner = self.lock();
        let Some(runtime) = inner.runtimes.get_mut(conversation_id) else {
            return;
        };
        let Some(message) = runtime.assistant.as_mut() else {
            return;
        };
        if let Some(MessagePart::Tool {
            name,
            input,
            state,
            output,
            error_text,
            approval,
            ..
        }) = message
            .parts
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
        message.parts.push(MessagePart::Tool {
            id: id.to_string(),
            name: update.name.unwrap_or_else(|| id.to_string()),
            input: update.input.unwrap_or(Value::Null),
            state: update
                .state
                .unwrap_or(crate::session::ToolState::InputAvailable),
            output: update.output,
            error_text: update.error_text,
            approval: update.approval,
        });
    }

    /// 当前助手消息快照。
    pub fn assistant_snapshot(&self, conversation_id: &str) -> Option<ChatMessage> {
        self.lock()
            .runtimes
            .get(conversation_id)
            .and_then(|runtime| runtime.assistant.clone())
    }

    /// 该会话内未决审批数（工具片段里 `approval` 的 decision 为空）。
    pub fn pending_approvals(&self, conversation_id: &str) -> usize {
        self.assistant_snapshot(conversation_id)
            .map(|message| {
                message
                    .parts
                    .iter()
                    .filter(|part| match part {
                        MessagePart::Tool {
                            state: crate::session::ToolState::ApprovalRequested,
                            approval,
                            ..
                        } => approval.as_ref().is_none_or(|item| item.decision.is_none()),
                        _ => false,
                    })
                    .count()
            })
            .unwrap_or(0)
    }
}

/// 工具片段的一次更新（只改有值的字段）。
#[derive(Debug, Clone, Default)]
pub struct ToolUpdate {
    pub name: Option<String>,
    pub input: Option<Value>,
    pub state: Option<crate::session::ToolState>,
    pub output: Option<Value>,
    pub error_text: Option<String>,
    pub approval: Option<crate::session::Approval>,
}
