//! 单会话的界面状态：消息流、contextId、当前 taskId 与待审批项。
//!
//! 存 `<数据目录>/session.json`；推理上下文本身在 infer 的 `infer.db` 里，
//! 这里只留界面展示用的数据。待审批项不落盘（重启即失效）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 工具调用的界面状态（与前端 `ToolState` 对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolState {
    #[serde(alias = "InputAvailable")]
    InputAvailable,
    #[serde(alias = "ApprovalRequested")]
    ApprovalRequested,
    #[serde(alias = "OutputAvailable")]
    OutputAvailable,
    #[serde(alias = "OutputError")]
    OutputError,
    #[serde(alias = "OutputDenied")]
    OutputDenied,
}

impl ToolState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InputAvailable => "input-available",
            Self::ApprovalRequested => "approval-requested",
            Self::OutputAvailable => "output-available",
            Self::OutputError => "output-error",
            Self::OutputDenied => "output-denied",
        }
    }
}

/// 助手消息里的一个片段。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum MessagePart {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    Tool {
        id: String,
        name: String,
        input: serde_json::Value,
        state: ToolState,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<serde_json::Value>,
        #[serde(rename = "errorText", skip_serializing_if = "Option::is_none")]
        error_text: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        approval: Option<Approval>,
    },
}

/// 待审批记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Approval {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
}

/// 一条消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub role: String,
    pub parts: Vec<MessagePart>,
}

/// 会话文件内容。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionFile {
    /// 界面消息流。
    pub messages: Vec<ChatMessage>,
    /// A2A 会话 id（缺省时由 infer 生成）。
    #[serde(rename = "contextId")]
    pub context_id: Option<String>,
    /// 当前未终态任务 id（下一句续接用）。
    #[serde(rename = "taskId")]
    pub task_id: Option<String>,
}

/// 会话文件路径。
pub fn path(dir: &Path) -> PathBuf {
    dir.join("session.json")
}

/// 读会话文件；没有时给空会话。
pub fn load(dir: &Path) -> SessionFile {
    match std::fs::read_to_string(path(dir)) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => SessionFile::default(),
    }
}

/// 写会话文件（私有目录 + 临时文件改名）。
pub fn save(dir: &Path, session: &SessionFile) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let target = path(dir);
    let tmp = target.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(session)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &target)
}

/// 待审批表：审批 id → 等待中的一次工具调用。
#[derive(Debug, Default)]
pub struct PendingApprovals {
    inner: std::sync::Mutex<BTreeMap<String, PendingApproval>>,
}

/// 一条待审批：工具名、参数与等待结果用的通道。
pub struct PendingApproval {
    pub tool: String,
    pub input: serde_json::Value,
    pub sender: tokio::sync::oneshot::Sender<String>,
}

impl std::fmt::Debug for PendingApproval {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingApproval")
            .field("tool", &self.tool)
            .finish()
    }
}

impl PendingApprovals {
    /// 插入一条待审批，返回接收端等用户决定。
    pub fn insert(
        &self,
        id: String,
        tool: String,
        input: serde_json::Value,
    ) -> tokio::sync::oneshot::Receiver<String> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                id,
                PendingApproval {
                    tool,
                    input,
                    sender,
                },
            );
        receiver
    }

    /// 提交一个审批决定（`once` / `session` / `deny`），返回是否找到该项。
    pub fn resolve(&self, id: &str, decision: &str) -> bool {
        let removed = self
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(id);
        match removed {
            Some(entry) => {
                let _ = entry.sender.send(decision.to_string());
                true
            }
            None => false,
        }
    }

    /// 清空（取消时把所有等待方按拒绝唤醒）。
    pub fn deny_all(&self) {
        let mut map = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        for (_, entry) in std::mem::take(&mut *map) {
            let _ = entry.sender.send("deny".to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ToolState;

    #[test]
    fn tool_state_serializes_kebab_case_and_reads_legacy_pascal_case() {
        assert_eq!(
            serde_json::to_string(&ToolState::InputAvailable).unwrap(),
            "\"input-available\""
        );
        assert_eq!(
            serde_json::to_string(&ToolState::OutputDenied).unwrap(),
            "\"output-denied\""
        );
        for raw in ["\"input-available\"", "\"InputAvailable\""] {
            let parsed: ToolState = serde_json::from_str(raw).unwrap();
            assert_eq!(parsed, ToolState::InputAvailable);
        }
    }
}
