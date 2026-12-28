use std::collections::{BTreeMap, BTreeSet};

use rig_core::completion::Message;
use rig_core::completion::message::{AssistantContent, Text, UserContent};

use super::{
    CompactConfig, compressible_ranges, derive_state, estimate_message_tokens, message_ref,
};

pub(crate) fn render_summary_text(
    block_id: &str,
    tier: super::CompactTier,
    topic: Option<&str>,
    summary: &str,
) -> String {
    let topic_part = topic.map(|t| format!(" · 主题：{t}")).unwrap_or_default();
    format!(
        "[上下文折叠块 {block_id} · {}{topic_part}]\n{summary}\n（需要原文用 decompress(block_id=\"{block_id}\")，检索用 search_context。）",
        tier.as_str(),
    )
}

pub(crate) fn build_view(
    context: &super::Context,
    config: &CompactConfig,
    include_nudge: bool,
) -> Vec<Message> {
    let original = context.messages();
    let state = derive_state(original);
    let active: Vec<_> = state
        .blocks
        .iter()
        .filter(|b| b.active && !b.covered_indices.is_empty())
        .collect();
    let mut covered_owner: BTreeMap<usize, usize> = BTreeMap::new();
    let mut anchors: BTreeMap<usize, usize> = BTreeMap::new();
    for (bi, b) in active.iter().enumerate() {
        if let Some(&min_idx) = b.covered_indices.iter().min() {
            anchors.entry(min_idx).or_insert(bi);
            for &idx in &b.covered_indices {
                covered_owner.entry(idx).or_insert(bi);
            }
        }
    }
    let first_user_idx = original
        .iter()
        .position(|m| matches!(m, Message::User { content } if !content.iter().any(|c| matches!(c, UserContent::ToolResult(_)))));

    let mut out: Vec<Message> = Vec::with_capacity(original.len() + active.len());
    for (i, msg) in original.iter().enumerate() {
        let is_covered = covered_owner.contains_key(&i);
        let is_anchor = anchors.get(&i).copied();
        if let Some(bi) = is_anchor {
            let b = active[bi];
            out.push(Message::user(render_summary_text(
                &b.block_id,
                b.tier,
                b.topic.as_deref(),
                &b.summary,
            )));
        }
        if is_covered && Some(i) != first_user_idx {
            continue;
        }
        if i == 0
            && let Message::System { content } = msg
        {
            out.push(Message::System {
                content: format!("{content}{}", super::COMPACT_SYSTEM_PROMPT),
            });
        } else {
            out.push(tagged_clone(msg, i));
        }
    }

    if include_nudge && let Some(nudge) = build_nudge(context, config, &out, &state) {
        out.push(Message::user(nudge));
    }
    out
}

fn tagged_clone(msg: &Message, index: usize) -> Message {
    let tag = format!("[{}] ", message_ref(index));
    match msg {
        Message::System { .. } => msg.clone(),
        Message::User { content } => {
            if content
                .iter()
                .any(|c| matches!(c, UserContent::ToolResult(_)))
            {
                return msg.clone();
            }
            let mut new_content = Vec::with_capacity(content.len());
            for part in content {
                match part {
                    UserContent::Text(t) => {
                        let mut nt: Text = t.clone();
                        nt.text = format!("{tag}{}", nt.text);
                        new_content.push(UserContent::Text(nt));
                    }
                    other => new_content.push(other.clone()),
                }
            }
            Message::User {
                content: new_content,
            }
        }
        Message::Assistant(a) => {
            let mut na = a.clone();
            na.content = a
                .content
                .iter()
                .map(|c| match c {
                    AssistantContent::Text(t) => {
                        let mut nt = t.clone();
                        nt.text = format!("{tag}{}", nt.text);
                        AssistantContent::Text(nt)
                    }
                    other => other.clone(),
                })
                .collect();
            Message::Assistant(na)
        }
    }
}

fn build_nudge(
    context: &super::Context,
    config: &CompactConfig,
    view_without_nudge: &[Message],
    state: &super::CompactState,
) -> Option<String> {
    if !config.enabled || config.model_context_limit == 0 {
        return None;
    }
    let view_tokens: u64 = view_without_nudge.iter().map(estimate_message_tokens).sum();
    let threshold = (config.model_context_limit as f64 * config.nudge_start_ratio) as u64;
    if view_tokens < threshold {
        return None;
    }
    let mut covered = BTreeSet::new();
    for b in state.blocks.iter().filter(|b| b.active) {
        covered.extend(b.covered_indices.iter().copied());
    }
    let ranges = compressible_ranges(context.messages(), config.keep_recent_turns, &covered);
    if ranges.is_empty() {
        return None;
    }
    // 增长基线：最后一个 compress 工具结果所在消息下标之后的新增可压内容。
    let base_idx = context
        .messages()
        .iter()
        .enumerate()
        .rev()
        .find(|(_, m)| {
            let Message::User { content } = m else {
                return false;
            };
            content.iter().any(|part| match part {
                UserContent::ToolResult(tr) => {
                    crate::compact::tool_result_text(&tr.content).contains("\"block_id\"")
                }
                _ => false,
            })
        })
        .map(|(idx, _)| idx);
    let growth_floor =
        ((config.model_context_limit as f64 * config.nudge_growth_ratio) as u64).max(200);
    if let Some(base) = base_idx {
        let after_chars: usize = ranges
            .iter()
            .filter(|(s, _, _)| *s > base)
            .map(|(_, _, c)| *c)
            .sum();
        let after_tokens = after_chars as u64 / 4;
        if after_tokens < growth_floor {
            return None;
        }
    }
    let preview: Vec<String> = ranges
        .iter()
        .take(5)
        .map(|(s, e, c)| format!("{}..{}（约 {} 字）", message_ref(*s), message_ref(*e), c))
        .collect();
    Some(format!(
        "【上下文整理提示】当前会话上下文已积累较多内容。请审视哪些任务阶段已完成且不再需要逐字原文，调用 compress 工具将其折叠成带清晰主题与自足摘要的块（区间用消息前缀 [m000012] 的编号如 m000012..m000035，起止可用逗号分隔的两参数传入 start_ref/end_ref）。当前可参考的可整理区间：{}",
        preview.join("；")
    ))
}
