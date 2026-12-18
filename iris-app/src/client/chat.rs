//! 一轮 A2A 对话：流式/非流式统一走 `core::a2a::call`，把事件折成界面增量。
//!
//! 事件累积复用 `core::a2a::Assembly`（artifact 合并、答案取舍与思考分离与最终
//! 回答同一套规则）；增量规则与 irish 的一致（流式路径分片直接发，非流式重算）。

use std::sync::Arc;

use a2a::{Message, Part, Role, StreamResponse, TaskArtifactUpdateEvent, TaskState, TaskStatus};
use a2a_client::{A2AClient, Transport};
use core::Cancel;
use core::a2a::{Assembly, Call, parts_text};
use core::protocol::ARTIFACT_REASONING;

/// 界面增量。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Update {
    /// 回答文本追加。
    TextDelta(String),
    /// 回答整段替换。
    TextReplace(String),
    /// 思考文本追加。
    ReasoningDelta(String),
    /// 思考整段替换。
    ReasoningReplace(String),
    /// 工作态进度文本。
    Progress(String),
}

/// 一轮结束后的结果。
#[derive(Clone, Debug, Default)]
pub struct TurnResult {
    /// 最终回答文本。
    pub text: String,
    /// 思考文本。
    pub reasoning: String,
    /// 终态状态；直接回复 `Message` 时为 `None`。
    pub state: Option<TaskState>,
    /// 服务端会话上下文 id（下一句续接用）。
    pub context_id: Option<String>,
    /// 非终态任务 id（仅 `InputRequired`/`AuthRequired` 时保留）。
    pub task_id: Option<String>,
}

impl TurnResult {
    /// 是否正常完成。
    pub fn completed(&self) -> bool {
        matches!(self.state, None | Some(TaskState::Completed))
    }
}

/// 用一轮结果算出状态名（保存到本地会话与界面显示）。
pub fn state_name(state: &Option<TaskState>) -> String {
    match state {
        Some(state) => core::a2a::state_name(state),
        None => "TASK_STATE_COMPLETED".to_string(),
    }
}

/// 状态的中文展示名。
pub fn state_label(state: &Option<TaskState>) -> &'static str {
    match state {
        None | Some(TaskState::Completed) => "完成",
        Some(TaskState::Submitted) => "已提交",
        Some(TaskState::Working) => "进行中",
        Some(TaskState::Failed) => "失败",
        Some(TaskState::Canceled) => "已取消",
        Some(TaskState::InputRequired) => "等待补充输入",
        Some(TaskState::Rejected) => "被拒绝",
        Some(TaskState::AuthRequired) => "等待鉴权",
        Some(TaskState::Unspecified) => "未指定",
    }
}

/// 状态名的中文展示（从字符串反推，供本地会话展示用）。
pub fn state_label_from_name(name: &str) -> &'static str {
    match name {
        "TASK_STATE_COMPLETED" | "" => "完成",
        "TASK_STATE_SUBMITTED" => "已提交",
        "TASK_STATE_WORKING" => "进行中",
        "TASK_STATE_FAILED" => "失败",
        "TASK_STATE_CANCELED" => "已取消",
        "TASK_STATE_INPUT_REQUIRED" => "等待补充输入",
        "TASK_STATE_REJECTED" => "被拒绝",
        "TASK_STATE_AUTH_REQUIRED" => "等待鉴权",
        _ => "未知",
    }
}

fn call_error(error: core::a2a::CallError) -> String {
    match error {
        core::a2a::CallError::Cancelled => "已取消".to_string(),
        core::a2a::CallError::CancelUnconfirmed(reason) => {
            format!("取消没有确认，远端任务可能还在跑：{reason}")
        }
        core::a2a::CallError::Remote(error) => {
            format!("A2A 请求失败：{}（code {}）", error.message, error.code)
        }
        core::a2a::CallError::Incomplete => {
            "A2A 流在任务结束前中止（连接断开或被拒绝）".to_string()
        }
    }
}

/// 发起一轮对话，直到任务收尾、取消或出错。
///
/// `metadata` 故意留空：infer 对外 HTTP 入口会在请求没有 `iris.mcp` 时自动
/// 注入 boxes 沙箱工具；卡片自带的 `mcp` 与全局 `default_mcp` 也照常生效。
pub async fn run_turn<F>(
    client: Arc<A2AClient<Box<dyn Transport>>>,
    streaming: bool,
    text: String,
    context_id: Option<String>,
    task_id: Option<String>,
    cancel: Cancel,
    mut on_update: F,
) -> Result<TurnResult, String>
where
    F: FnMut(Update) + Send,
{
    let mut message = Message::new(Role::User, vec![Part::text(text)]);
    message.context_id = context_id.clone();
    message.task_id = task_id.clone();
    let call = Call::new(message)
        .streaming(streaming)
        .metadata(None)
        .cancel(cancel);
    let mut emitter = Emitter::new(streaming, &mut on_update);
    let result = core::a2a::call(&client, call, |event| emitter.apply(event)).await;
    match result {
        Ok(reply) => {
            emitter.finish(&reply);
            let state = reply.state.clone();
            let next_task_id = match state {
                Some(TaskState::InputRequired | TaskState::AuthRequired) => reply.task_id.clone(),
                _ => None,
            };
            Ok(TurnResult {
                text: reply.text(),
                reasoning: reply.reasoning.clone(),
                state,
                context_id: reply.context_id.clone().or(context_id),
                task_id: next_task_id,
            })
        }
        Err(error) => Err(call_error(error)),
    }
}

/// 把流事件折成界面增量，并记住已发出去的内容。
struct Emitter<'a, F> {
    on: &'a mut F,
    streaming: bool,
    assembly: Assembly,
    emitted: String,
    emitted_reasoning: String,
}

impl<'a, F> Emitter<'a, F>
where
    F: FnMut(Update),
{
    fn new(streaming: bool, on: &'a mut F) -> Self {
        Self {
            on,
            streaming,
            assembly: Assembly::default(),
            emitted: String::new(),
            emitted_reasoning: String::new(),
        }
    }

    fn apply(&mut self, event: &StreamResponse) {
        match event {
            StreamResponse::Task(task) => {
                self.progress(&task.status);
                if self.streaming {
                    return;
                }
            }
            StreamResponse::StatusUpdate(update) => {
                self.progress(&update.status);
                if self.streaming {
                    return;
                }
            }
            StreamResponse::ArtifactUpdate(update) if self.streaming => {
                self.chunk(update);
                return;
            }
            _ => {}
        }
        self.assembly.apply(event);
        self.emit();
    }

    fn finish(&mut self, reply: &core::a2a::Reply) {
        self.set_text(reply.text());
        self.set_reasoning(reply.reasoning.clone());
    }

    fn progress(&mut self, status: &TaskStatus) {
        if !matches!(status.state, TaskState::Working | TaskState::Submitted) {
            return;
        }
        let Some(message) = &status.message else {
            return;
        };
        let text = parts_text(&message.parts);
        if !text.trim().is_empty() {
            (self.on)(Update::Progress(text));
        }
    }

    fn chunk(&mut self, update: &TaskArtifactUpdateEvent) {
        let text = parts_text(&update.artifact.parts);
        if text.is_empty() {
            return;
        }
        let append = update.append.unwrap_or(false);
        if update.artifact.artifact_id == ARTIFACT_REASONING {
            if append {
                self.add_reasoning(&text);
            } else {
                self.set_reasoning(text);
            }
        } else if append {
            self.add_text(&text);
        } else {
            self.set_text(text);
        }
    }

    fn emit(&mut self) {
        let reply = self.assembly.current();
        self.set_text(reply.text());
        self.set_reasoning(reply.reasoning);
    }

    fn add_text(&mut self, delta: &str) {
        (self.on)(Update::TextDelta(delta.to_string()));
        self.emitted.push_str(delta);
    }

    fn set_text(&mut self, text: String) {
        if text == self.emitted {
            return;
        }
        match text.strip_prefix(self.emitted.as_str()) {
            Some(suffix) => {
                let suffix = suffix.to_string();
                if !suffix.is_empty() {
                    (self.on)(Update::TextDelta(suffix));
                }
            }
            None => (self.on)(Update::TextReplace(text.clone())),
        }
        self.emitted = text;
    }

    fn add_reasoning(&mut self, delta: &str) {
        (self.on)(Update::ReasoningDelta(delta.to_string()));
        self.emitted_reasoning.push_str(delta);
    }

    fn set_reasoning(&mut self, text: String) {
        if text == self.emitted_reasoning {
            return;
        }
        match text.strip_prefix(self.emitted_reasoning.as_str()) {
            Some(suffix) => {
                let suffix = suffix.to_string();
                if !suffix.is_empty() {
                    (self.on)(Update::ReasoningDelta(suffix));
                }
            }
            None => (self.on)(Update::ReasoningReplace(text.clone())),
        }
        self.emitted_reasoning = text;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 增量规则与状态标签() {
        let mut updates = Vec::new();
        let mut sink = |update| updates.push(update);
        let mut emitter = Emitter::new(true, &mut sink);
        // 流式分片直接追加。
        let update = TaskArtifactUpdateEvent {
            task_id: "t".to_string(),
            context_id: "c".to_string(),
            artifact: a2a::Artifact {
                artifact_id: "response".to_string(),
                name: None,
                description: None,
                parts: vec![Part::text("你好")],
                metadata: None,
                extensions: None,
            },
            append: Some(true),
            last_chunk: Some(false),
            metadata: None,
        };
        emitter.apply(&StreamResponse::ArtifactUpdate(update));
        assert_eq!(updates, vec![Update::TextDelta("你好".to_string())]);
        assert_eq!(state_label(&Some(TaskState::Completed)), "完成");
        assert_eq!(state_label_from_name("TASK_STATE_CANCELED"), "已取消");
    }
}
