//! 本地对话会话存储：每个会话一个 JSON 文件，保存在数据目录的 `sessions/` 下。
//!
//! 服务端的对话上下文由 infer 的 `contextId` 持有；本地只保存界面展示用的消息
//! 与服务端给的 `contextId`/终态续接的 `taskId`。存不存会话都不影响推理。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 一条本地对话消息。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatMessage {
    /// `user` 或 `assistant`。
    pub role: String,
    /// 回答正文（或用户提问）。
    pub text: String,
    /// 思考内容（reasoning artifact）。
    pub reasoning: String,
    /// 工作状态进度行。
    pub progress: Vec<String>,
    /// 终态状态名（如 `TASK_STATE_COMPLETED`）。
    pub state: Option<String>,
    /// 错误文本；成功后为 `None`。
    pub error: Option<String>,
}

impl ChatMessage {
    /// 用户消息。
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            text: text.into(),
            ..Self::default()
        }
    }

    /// 助手消息占位（流式期间不断更新）。
    pub fn assistant_placeholder() -> Self {
        Self {
            role: "assistant".to_string(),
            ..Self::default()
        }
    }

    /// 是否是用户消息。
    pub fn is_user(&self) -> bool {
        self.role == "user"
    }
}

/// 一个本地对话会话。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatSession {
    /// 本地会话 id。
    pub id: String,
    /// 标题（首条用户提问截断）。
    pub title: String,
    /// 使用的智能体卡片 id。
    pub agent_id: String,
    /// 服务端会话上下文 id。
    pub context_id: Option<String>,
    /// 续接中的任务 id（仅服务端在等输入时记录）。
    pub task_id: Option<String>,
    /// 消息列表。
    pub messages: Vec<ChatMessage>,
    /// 最后更新时间（Unix 秒）。
    pub updated_at: u64,
}

impl ChatSession {
    /// 新建空会话。
    pub fn new(agent_id: impl Into<String>) -> Self {
        Self {
            id: new_id(),
            title: "新对话".to_string(),
            agent_id: agent_id.into(),
            updated_at: now_unix(),
            ..Self::default()
        }
    }

    /// 取标题：首条用户消息的前 24 个字符。
    pub fn derive_title(&mut self) {
        if let Some(first) = self
            .messages
            .iter()
            .find(|message| message.is_user())
            .map(|message| message.text.trim())
            .filter(|text| !text.is_empty())
        {
            let mut title: String = first.chars().take(24).collect();
            if first.chars().count() > 24 {
                title.push('…');
            }
            self.title = title;
        }
    }

    /// 最后一轮是不是还在等助手回答（最后一条是助手且没有终态状态也未报错）。
    pub fn in_progress(&self) -> bool {
        self.messages.last().is_some_and(|message| {
            !message.is_user() && message.state.is_none() && message.error.is_none()
        })
    }
}

/// 会话存储：一个目录，一个会话一个 JSON 文件。
#[derive(Clone, Debug)]
pub struct SessionStore {
    dir: PathBuf,
}

impl SessionStore {
    /// 指定目录。
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// 数据目录下的 `sessions/`。
    pub fn default_location(data_dir: &Path) -> Self {
        Self::new(data_dir.join("sessions"))
    }

    /// 会话目录。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path_for(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// 读全部会话，按更新时间倒序；坏文件跳过。
    pub fn load_all(&self) -> Vec<ChatSession> {
        let mut sessions = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return sessions;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(session) = serde_json::from_str::<ChatSession>(&text)
                && !session.id.is_empty()
            {
                sessions.push(session);
            }
        }
        sessions.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        sessions
    }

    /// 保存一个会话（先写临时文件再替换，失败不毁旧文件）。
    pub fn save(&self, session: &ChatSession) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir)
            .map_err(|error| format!("创建会话目录 {} 失败：{error}", self.dir.display()))?;
        let path = self.path_for(&session.id);
        let tmp = self.dir.join(format!("{}.json.tmp", session.id));
        let text = serde_json::to_string_pretty(session)
            .map_err(|error| format!("序列化会话失败：{error}"))?;
        std::fs::write(&tmp, text)
            .map_err(|error| format!("写会话文件 {} 失败：{error}", tmp.display()))?;
        #[cfg(windows)]
        {
            // Windows 上 rename 不覆盖已有文件；先删旧文件再改名。失败时至少临时文件还在。
            let _ = std::fs::remove_file(&path);
        }
        std::fs::rename(&tmp, &path)
            .map_err(|error| format!("替换会话文件 {} 失败：{error}", path.display()))?;
        Ok(())
    }

    /// 删除一个会话。
    pub fn delete(&self, id: &str) -> Result<(), String> {
        let path = self.path_for(id);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("删除会话文件 {} 失败：{error}", path.display())),
        }
    }
}

/// 当前 Unix 秒。
pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// 新的会话 id：8 字节随机数的十六进制。
pub fn new_id() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        // 拿不到随机源时退回时间戳，至少不会撞成空 id。
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        bytes = nanos.to_le_bytes();
    }
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "iris-app-sessions-{}-{label}-{}",
            std::process::id(),
            new_id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn 会话保存读取删除与排序() {
        let dir = temp_dir("crud");
        let store = SessionStore::new(dir.join("sessions"));
        let mut first = ChatSession::new("iris");
        first
            .messages
            .push(ChatMessage::user("你好，请帮我看看这个报错信息怎么处理"));
        first.derive_title();
        assert_eq!(first.title, "你好，请帮我看看这个报错信息怎么处理"); // 17 chars
        first.updated_at = 100;
        store.save(&first).unwrap();

        let mut second = ChatSession::new("worker");
        second.messages.push(ChatMessage::user(
            "a very long first message that will be truncated",
        ));
        second.derive_title();
        assert!(second.title.ends_with('…'));
        second.updated_at = 200;
        store.save(&second).unwrap();

        let loaded = store.load_all();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].id, second.id, "更新的会话排前面");
        assert_eq!(loaded[1].id, first.id);

        store.delete(&first.id).unwrap();
        assert_eq!(store.load_all().len(), 1);
        store.delete("nonexistent").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 坏文件跳过不影响其他会话() {
        let dir = temp_dir("corrupt");
        let store = SessionStore::new(dir.join("sessions"));
        let session = ChatSession::new("iris");
        store.save(&session).unwrap();
        std::fs::write(store.dir().join("broken.json"), "not json").unwrap();
        let loaded = store.load_all();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, session.id);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
