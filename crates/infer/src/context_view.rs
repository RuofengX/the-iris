//! 把底层原生 `Context` 消息投影成界面消息形状的 JSON（只读、不改上下文）。
//!
//! 界面（`iris-app` 宿主）用统一的 `(agent_ref, context_id)` 只读查看任意底层
//! 会话（主会话、子代理会话、独立会话）。消息格式仍是底层 `rig` 的 `Message`：
//! 这里只做一次无损展示投影，形状与宿主 `session::ChatMessage` /`MessagePart`
//! 完全一致（`type` 用 `text` / `reasoning` / `tool`，工具 `state` 用 kebab-case
//! 的 `ToolState` 值），不另立会话消息类型。

use std::collections::HashMap;

use rig_core::completion::Message;
use rig_core::completion::message::{AssistantContent, ToolResult, ToolResultContent, UserContent};
use serde_json::{Value, json};

/// 从 JSON 消息列表构造原生 `Context`（`Message` 的 serde 形状）。
///
/// 用于导入已记录的消息 JSON 或测试夹具，不改变消息格式本身。
pub async fn context_from_json(messages: Vec<Value>) -> Result<core::Context, String> {
    let mut parsed = Vec::with_capacity(messages.len());
    for value in messages {
        let message: Message =
            serde_json::from_value(value).map_err(|error| format!("消息 JSON 不合法：{error}"))?;
        parsed.push(message);
    }
    Ok(core::Context::from_messages(parsed).await)
}

/// 剥掉模型模仿上下文引用格式输出的 `[m000123]` 标签（它只供模型定位历史消息，不应展示给用户）。
pub fn strip_message_ref_tags(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' && i + 4 < chars.len() && (chars[i + 1] == 'm' || chars[i + 1] == 'M') {
            let mut j = i + 2;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j - (i + 2) >= 4 && j < chars.len() && chars[j] == ']' {
                // 跳过标签后紧跟的一个普通空格（若原本是行首格式「[m000001] 正文」）。
                let next_space = j + 1 < chars.len() && chars[j + 1] == ' ';
                let at_line_start = i == 0 || chars[i - 1] == '\n';
                i = j + 1;
                if at_line_start && next_space {
                    i += 1;
                }
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// 把一段底层消息投影成 `[{id, role, parts}]`（跳过头部 system 消息）。
///
/// 规则：
/// - 头部 `Message::System` 跳过（系统提示词不是对话内容）；
/// - 相邻 `Message::Assistant` 的文本/思考/工具调用按顺序成为 `parts`；
/// - `Message::User` 里的纯文本成为一条 `role: "user"` 消息；
/// - `Message::User` 里的 `ToolResult` 回填到对应 `id` 的工具片段的
///   `output`/`state`/`errorText`（找不到对应调用时按无名工具片段追加）。
pub fn messages_to_chat_json(messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    // 工具调用 id -> (消息下标, 片段下标)：后续工具结果回填用。
    let mut tool_parts: HashMap<String, (usize, usize)> = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        match message {
            Message::System { .. } => {}
            Message::User { content } => {
                let mut texts: Vec<String> = Vec::new();
                for item in content {
                    match item {
                        UserContent::Text(text) => texts.push(text.text.clone()),
                        UserContent::ToolResult(result) => {
                            apply_tool_result(&mut out, &mut tool_parts, result);
                        }
                        // 图片/音频/文档等不可文本还原的片段按占位说明展示。
                        _ => texts.push("[非文本内容]".to_string()),
                    }
                }
                let joined = texts.join("\n");
                if !joined.trim().is_empty() || texts.len() > 1 {
                    out.push(json!({
                        "id": index_id(index),
                        "role": "user",
                        "parts": [{ "type": "text", "text": joined }],
                    }));
                }
            }
            Message::Assistant(assistant) => {
                let mut parts: Vec<Value> = Vec::new();
                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(text) => {
                            if let Some(last) = parts.last_mut()
                                && last["type"] == "text"
                                && let Some(slot) = last.get_mut("text")
                                && let Some(joined) = slot.as_str().map(str::to_string)
                            {
                                *slot = Value::String(strip_message_ref_tags(&format!(
                                    "{joined}{}",
                                    text.text
                                )));
                                continue;
                            }
                            parts.push(json!({ "type": "text", "text": strip_message_ref_tags(&text.text) }));
                        }
                        AssistantContent::Reasoning(reasoning) => {
                            parts.push(json!({ "type": "reasoning", "text": reasoning.text }));
                        }
                        AssistantContent::ToolCall(call) => {
                            let call_id = call.id.to_string();
                            tool_parts.insert(call_id.clone(), (out.len(), parts.len()));
                            parts.push(json!({
                                "type": "tool",
                                "id": call_id,
                                "name": call.function.name.as_str(),
                                "input": call.function.arguments_value(),
                                "state": "input-available",
                            }));
                        }
                        AssistantContent::Image(_) => {
                            parts.push(json!({ "type": "text", "text": "[图片]" }));
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    out.push(json!({
                        "id": index_id(index),
                        "role": "assistant",
                        "parts": parts,
                    }));
                }
            }
        }
    }
    out
}

/// 把一条工具结果回填到对应工具片段。
fn apply_tool_result(
    out: &mut Vec<Value>,
    tool_parts: &mut HashMap<String, (usize, usize)>,
    result: &ToolResult,
) {
    let call_id = result.call.to_string();
    let error_text = result
        .content
        .iter()
        .filter_map(|item| match item {
            ToolResultContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let output = tool_result_output(result);
    let state = if result.is_error {
        "output-error"
    } else {
        "output-available"
    };
    let target = tool_parts.get(&call_id).copied();
    let (message_index, part_index) = match target {
        Some(target) => target,
        None => {
            // 找不到对应调用（孤儿结果）：按工具名补一条独立片段。
            let snippet = json!({
                "type": "tool",
                "id": call_id,
                "name": result.name.as_str(),
                "input": Value::Null,
                "state": "input-available",
            });
            let last_is_assistant = out
                .last()
                .is_some_and(|message| message["role"] == "assistant");
            if last_is_assistant {
                let message_index = out.len() - 1;
                let parts = out[message_index]["parts"]
                    .as_array_mut()
                    .expect("assistant 消息的 parts 是数组");
                let part_index = parts.len();
                parts.push(snippet);
                (message_index, part_index)
            } else {
                out.push(json!({
                    "id": format!("tool-{}", out.len()),
                    "role": "assistant",
                    "parts": [snippet],
                }));
                (out.len() - 1, 0)
            }
        }
    };
    if let Some(part) = out
        .get_mut(message_index)
        .and_then(|message| message["parts"].get_mut(part_index))
        .and_then(Value::as_object_mut)
    {
        part.insert("state".to_string(), Value::String(state.to_string()));
        part.insert("output".to_string(), output);
        if let Some(name) = part.get("name")
            && name.as_str().is_none_or(str::is_empty)
        {
            part.insert("name".to_string(), Value::String(result.name.to_string()));
        }
        if result.is_error && !error_text.trim().is_empty() {
            part.insert("errorText".to_string(), Value::String(error_text));
        }
    }
    tool_parts.insert(call_id, (message_index, part_index));
}

/// 工具结果的展示输出：文本能解析成 JSON 对象/数组时用结构化值，否则用原文。
fn tool_result_output(result: &ToolResult) -> Value {
    for item in &result.content {
        if let ToolResultContent::Json { value } = item {
            return value.clone();
        }
    }
    let text = result
        .content
        .iter()
        .filter_map(|item| match item {
            ToolResultContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if value.is_object() || value.is_array() => value,
        _ => Value::String(text),
    }
}

fn index_id(index: usize) -> String {
    core::compact::message_ref(index)
}

#[cfg(test)]
mod tests {
    use rig_core::completion::AssistantContent;
    use rig_core::completion::message::{
        AssistantMessage, CallId, Text, ToolCall, ToolFunction, ToolName, ToolResultContent,
    };
    use serde_json::json;

    use super::*;

    fn tool_call(id: &str, name: &str, args: Value) -> AssistantContent {
        AssistantContent::ToolCall(ToolCall::new(
            CallId::from_wire(id),
            ToolFunction::new(ToolName::new(name).unwrap(), args),
        ))
    }

    fn tool_result(id: &str, name: &str, text: &str, is_error: bool) -> Message {
        let mut result = ToolResult {
            call: CallId::from_wire(id),
            name: ToolName::new(name).unwrap(),
            content: vec![ToolResultContent::Text(Text::new(text))],
            is_error,
        };
        if is_error {
            result.is_error = true;
        }
        Message::User {
            content: vec![UserContent::ToolResult(result)],
        }
    }

    #[test]
    fn 工具调用与结果回填配对并跳过头部_system() {
        let messages = vec![
            Message::System {
                content: "系统提示".to_string(),
            },
            Message::user("你好"),
            Message::Assistant(AssistantMessage::new(vec![
                AssistantContent::Text(Text::new("我来查一下")),
                tool_call("call_1", "local_fs_list", json!({"path": "."})),
            ])),
            tool_result("call_1", "local_fs_list", "{\"items\":[\"a\"]}", false),
            Message::Assistant(AssistantMessage::new(vec![AssistantContent::Text(
                Text::new("目录里有 a"),
            )])),
        ];
        let json = messages_to_chat_json(&messages);
        assert_eq!(
            json.len(),
            3,
            "跳过 system、工具结果并入调用方消息：{json:?}"
        );
        assert_eq!(json[0]["role"], "user");
        assert_eq!(json[0]["parts"][0]["text"], "你好");
        assert_eq!(json[1]["role"], "assistant");
        assert_eq!(json[1]["parts"][0]["type"], "text");
        let tool = &json[1]["parts"][1];
        assert_eq!(tool["type"], "tool");
        assert_eq!(tool["id"], "call_1");
        assert_eq!(tool["name"], "local_fs_list");
        assert_eq!(tool["input"]["path"], ".");
        assert_eq!(tool["state"], "output-available");
        assert_eq!(tool["output"]["items"][0], "a");
        assert_eq!(json[2]["role"], "assistant");
        assert_eq!(json[2]["parts"][0]["text"], "目录里有 a");
    }

    #[test]
    fn 失败工具结果标记为_output_error_并带错误文本() {
        let messages = vec![
            Message::Assistant(AssistantMessage::new(vec![tool_call(
                "call_9",
                "shell",
                json!({"command": "x"}),
            )])),
            tool_result("call_9", "shell", "权限不足", true),
        ];
        let json = messages_to_chat_json(&messages);
        let tool = &json[0]["parts"][0];
        assert_eq!(tool["state"], "output-error");
        assert_eq!(tool["errorText"], "权限不足");
        assert_eq!(tool["output"], "权限不足");
    }

    #[test]
    fn 思考块投影为_reasoning_片段() {
        let messages = vec![Message::Assistant(AssistantMessage::new(vec![
            AssistantContent::Reasoning(rig_core::completion::message::Reasoning::new("先想")),
            AssistantContent::Text(Text::new("答案")),
        ]))];
        let json = messages_to_chat_json(&messages);
        assert_eq!(json[0]["parts"][0]["type"], "reasoning");
        assert_eq!(json[0]["parts"][0]["text"], "先想");
        assert_eq!(json[0]["parts"][1]["type"], "text");
    }

    #[test]
    fn 展示投影剥离模型输出的引用标签但保留正文() {
        assert_eq!(strip_message_ref_tags("[m000009] 这次成功了"), "这次成功了");
        assert_eq!(strip_message_ref_tags("前面[m000028]后面"), "前面后面");
        assert_eq!(strip_message_ref_tags("正常 [m12] 不剥"), "正常 [m12] 不剥");
    }
}
