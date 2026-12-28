//! 即时会话标题：第一次用户消息点「发送」那一刻就触发生成，不等助手回复完成。
//! 1) 同步先用首条用户消息生成简短临时标题并广播 `title` 事件，侧栏立即有可读名字；
//! 2) 后台并发用该会话模型的 provider 做一次轻量文本概括（`core::Inference`），
//!    产出更精炼的标题后覆盖临时标题并再次广播 `title`（期间用户手改标题则不覆盖）。

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::state::HostState;

const DEFAULT_TITLE: &str = "新对话";
const WORKSPACE_TITLE: &str = "主工作台";
const MAX_TITLE_CHARS: usize = 20;

pub fn is_default_title(title: &str) -> bool {
    let t = title.trim();
    t.is_empty() || t == DEFAULT_TITLE || t == WORKSPACE_TITLE
}

/// 去掉首行里常见的 Markdown / 代码装饰与引号，压成单行短标题（跳过代码围栏行）。
fn compact_line(raw: &str, max_chars: usize) -> String {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("```") && !l.starts_with("~~~"))
        .unwrap_or("");
    let cleaned = first_line
        .trim_start_matches(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '#' | '*' | '-' | '+' | '>' | '`' | '"' | '\'' | '「' | '『' | '“'
                )
        })
        .trim_end_matches(|c: char| {
            matches!(
                c,
                '`' | '"'
                    | '\''
                    | '”'
                    | '」'
                    | '』'
                    | '。'
                    | '.'
                    | '，'
                    | ','
                    | '！'
                    | '!'
                    | '？'
                    | '?'
                    | '：'
                    | ':'
            ) || c.is_whitespace()
        });
    cleaned.chars().take(max_chars).collect()
}

pub fn provisional_title(text: &str) -> String {
    let title = compact_line(text, MAX_TITLE_CHARS);
    if title.is_empty() {
        DEFAULT_TITLE.to_string()
    } else {
        title
    }
}

pub fn clean_generated_title(raw: &str) -> String {
    compact_line(raw, MAX_TITLE_CHARS)
}

fn emit_title(state: &HostState, conversation_id: &str, title: &str) {
    state.conversations.set_title(conversation_id, title);
    state.conversations.emit(
        conversation_id,
        "title",
        json!({ "conversation_id": conversation_id, "title": title }),
    );
    // 同步推给同一条底层上下文的窗口事件流（副窗口顶栏、内嵌子会话视图）。
    if let Some(record) = state.conversations.get(conversation_id)
        && let Some(ctx) = record.context_id.as_deref()
    {
        state.context_channels.bind_agent(ctx, &record.agent_ref);
        state
            .context_channels
            .emit(ctx, "title", json!({ "title": title }));
    }
}

/// 在 `begin_turn` 成功后立即调用（用户点击发送的那一刻）：
/// 若当前是第一条用户消息且会话还是默认标题，马上写入临时标题并启动后台模型概括。
pub fn trigger_on_first_send(
    state: &Arc<HostState>,
    conversation_id: &str,
    user_text: &str,
    is_first_user_message: bool,
) {
    if !is_first_user_message {
        return;
    }
    let Some(record) = state.conversations.get(conversation_id) else {
        return;
    };
    if !is_default_title(&record.title) {
        return;
    }

    let provisional = provisional_title(user_text);
    emit_title(state, conversation_id, &provisional);
    spawn_polish(state, conversation_id, provisional, user_text);
}

fn spawn_polish(
    state: &Arc<HostState>,
    conversation_id: &str,
    provisional: String,
    user_text: &str,
) {
    let state = Arc::clone(state);
    let conversation_id = conversation_id.to_string();
    let user_text: String = user_text.chars().take(400).collect();
    tokio::spawn(async move {
        let polished = tokio::time::timeout(
            Duration::from_secs(15),
            summarize_title(&state, &conversation_id, &user_text),
        )
        .await
        .ok()
        .flatten();

        let Some(polished) = polished.filter(|t| !t.is_empty() && t != DEFAULT_TITLE) else {
            return;
        };
        // 只有标题仍是我们写的临时标题时才覆盖，避免覆盖这几秒内用户手动改的标题。
        if state
            .conversations
            .get(&conversation_id)
            .is_some_and(|r| r.title == provisional && !is_default_title(&r.title))
        {
            emit_title(&state, &conversation_id, &polished);
        }
    });
}

/// 历史遗留默认标题补齐：启动时对「仍是默认标题、已有首条用户消息」的未归档本地会话，
/// 先按首条提问写本地短标题立即显示在左侧栏，再后台模型精炼（不覆盖用户手改的标题）。
pub fn backfill_default_titles(state: &Arc<HostState>) {
    let targets: Vec<(String, String)> = state
        .conversations
        .list()
        .into_iter()
        .filter(|record| {
            !record.archived && !record.is_peer_origin() && is_default_title(&record.title)
        })
        .filter_map(|record| {
            let first_user = record.messages.iter().find_map(|m| {
                if m.role != "user" {
                    return None;
                }
                let text = m
                    .parts
                    .iter()
                    .filter_map(|part| match part {
                        crate::session::MessagePart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            })?;
            Some((record.id, first_user))
        })
        .collect();
    for (id, user_text) in targets {
        let provisional = provisional_title(&user_text);
        emit_title(state, &id, &provisional);
        spawn_polish(state, &id, provisional, &user_text);
    }
}

async fn summarize_title(
    state: &Arc<HostState>,
    conversation_id: &str,
    user_text: &str,
) -> Option<String> {
    let record = state.conversations.get(conversation_id)?;
    if record.is_peer_origin() {
        return None;
    }
    let registry = state.infer_registry.get()?;
    let card_id = record
        .agent_ref
        .strip_prefix("local:")
        .unwrap_or(&record.agent_ref);
    let model_ref = registry
        .get(card_id)
        .await
        .map(|s| s.model)
        .unwrap_or_default();
    let model = (registry.model_factory())(&model_ref).ok()?;

    let prompt = format!(
        "你是会话命名助手。请把用户的第一句话概括成一条简短的会话标题：6 到 14 个字，只输出标题文字本身，不要引号、不要书名号、不要句号结尾、不要解释。\n\n用户的话：\n{user_text}"
    );
    let mut inference = core::Inference::from_prompt(model, prompt)
        .await
        .with_temperature(0.2);
    let run = inference.run().await.ok()?;
    let text = run
        .steps
        .iter()
        .map(|s| s.text())
        .find(|t| !t.trim().is_empty())?;
    let cleaned = clean_generated_title(&text);
    (!cleaned.is_empty()).then_some(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 临时标题_取首行去装饰并限长() {
        assert_eq!(
            provisional_title("  # 帮我写一个 Rust 测试\n第二行"),
            "帮我写一个 Rust 测试"
        );
        assert_eq!(provisional_title("```json\n{\n  \"id\": 1"), "{");
        assert_eq!(provisional_title(""), DEFAULT_TITLE);
        assert_eq!(provisional_title("```"), DEFAULT_TITLE);
    }

    #[test]
    fn 模型标题清洗_去引号句号与换行() {
        assert_eq!(
            clean_generated_title("「会话命名规则」\n解释忽略"),
            "会话命名规则"
        );
        assert_eq!(clean_generated_title("`JSON 渲染修复`。"), "JSON 渲染修复");
        assert_eq!(clean_generated_title("  "), "");
        assert!(is_default_title("新对话"));
        assert!(!is_default_title("JSON 渲染修复"));
    }

    #[test]
    fn 历史默认标题可按首条提问即时补齐() {
        // provisional_title 对常见旧提问直接产出非默认短标题
        assert_eq!(
            provisional_title("浏览器搜索一个雪山的照片"),
            "浏览器搜索一个雪山的照片"
        );
        assert_ne!(provisional_title("查看box配置"), DEFAULT_TITLE);
        assert!(is_default_title("主工作台"));
    }
}
