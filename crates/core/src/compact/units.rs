use std::collections::BTreeSet;

use rig_core::completion::Message;
use rig_core::completion::message::{AssistantContent, UserContent};

#[derive(Debug, Clone)]
pub struct Unit {
    pub start: usize,
    pub end: usize,
    pub system: bool,
    pub user_text: bool,
    pub has_tool_result: bool,
    pub has_compress: bool,
    pub has_media: bool,
}

fn is_tool_result_msg(content: &[UserContent]) -> bool {
    content
        .iter()
        .any(|c| matches!(c, UserContent::ToolResult(_)))
}

fn user_media(content: &[UserContent]) -> bool {
    content
        .iter()
        .any(|c| !matches!(c, UserContent::Text(_) | UserContent::ToolResult(_)))
}

fn assistant_flags(msg: &Message) -> (bool, bool) {
    let Message::Assistant(a) = msg else {
        return (false, false);
    };
    let mut has_compress = false;
    let mut has_media = false;
    for part in &a.content {
        match part {
            AssistantContent::Text(_) | AssistantContent::Reasoning(_) => {}
            AssistantContent::ToolCall(tc) => {
                if tc.function.name.as_str() == "compress" {
                    has_compress = true;
                }
            }
            _ => has_media = true,
        }
    }
    (has_compress, has_media)
}

pub fn split_units(messages: &[Message]) -> Vec<Unit> {
    let mut units = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        match &messages[i] {
            Message::System { .. } => {
                units.push(Unit {
                    start: i,
                    end: i,
                    system: true,
                    user_text: false,
                    has_tool_result: false,
                    has_compress: false,
                    has_media: false,
                });
                i += 1;
            }
            Message::Assistant(_) => {
                let start = i;
                let mut end = i;
                let mut j = i + 1;
                while j < messages.len() {
                    if let Message::User { content } = &messages[j]
                        && is_tool_result_msg(content)
                    {
                        end = j;
                        j += 1;
                    } else {
                        break;
                    }
                }
                let mut has_compress = false;
                let mut has_media = false;
                for msg in &messages[start..=end] {
                    match msg {
                        Message::Assistant(_) => {
                            let (c, m) = assistant_flags(msg);
                            has_compress |= c;
                            has_media |= m;
                        }
                        Message::User { content } => {
                            has_media |= user_media(content);
                        }
                        Message::System { .. } => {}
                    }
                }
                units.push(Unit {
                    start,
                    end,
                    system: false,
                    user_text: false,
                    has_tool_result: false,
                    has_compress,
                    has_media,
                });
                i = end + 1;
            }
            Message::User { content } => {
                let tr = is_tool_result_msg(content);
                units.push(Unit {
                    start: i,
                    end: i,
                    system: false,
                    user_text: !tr,
                    has_tool_result: tr,
                    has_compress: false,
                    has_media: user_media(content),
                });
                i += 1;
            }
        }
    }
    units
}

/// 计算保护单元掩码（与 units 等长）。
pub fn protected_units(
    units: &[Unit],
    messages: &[Message],
    keep_recent_turns: usize,
) -> Vec<bool> {
    let mut flags = vec![false; units.len()];
    let non_system: Vec<usize> = units
        .iter()
        .enumerate()
        .filter(|(_, u)| !u.system)
        .map(|(i, _)| i)
        .collect();
    let keep_from = non_system.len().saturating_sub(keep_recent_turns);
    for &idx in &non_system[keep_from..] {
        flags[idx] = true;
    }
    let mut last_user_text = None;
    for (i, u) in units.iter().enumerate() {
        let is_orphan_result =
            u.has_tool_result && matches!(messages.get(u.start), Some(Message::User { .. }));
        if u.system || u.has_compress || u.has_media || is_orphan_result {
            flags[i] = true;
        }
        if u.user_text {
            last_user_text = Some(i);
        }
    }
    if let Some(idx) = last_user_text {
        flags[idx] = true;
    }
    flags
}

/// 未折叠且未被保护的可压连续区间：`[(start_idx, end_idx, chars)]`。
pub fn compressible_ranges(
    messages: &[Message],
    keep_recent_turns: usize,
    covered: &BTreeSet<usize>,
) -> Vec<(usize, usize, usize)> {
    let units = split_units(messages);
    let protected = protected_units(&units, messages, keep_recent_turns);
    let mut ranges: Vec<(usize, usize, usize)> = Vec::new();
    let mut cur: Option<(usize, usize, usize)> = None;
    for (i, u) in units.iter().enumerate() {
        let covered_count = (u.start..=u.end)
            .filter(|idx| covered.contains(idx))
            .count();
        let unit_len = u.end - u.start + 1;
        if protected[i] || covered_count == unit_len || covered_count > 0 {
            if let Some(done) = cur.take() {
                ranges.push(done);
            }
            continue;
        }
        let chars: usize = messages[u.start..=u.end]
            .iter()
            .map(|m| crate::compact::message_plain_text(m).chars().count())
            .sum();
        if let Some((_, ref mut e, ref mut c)) = cur
            && *e + 1 == u.start
        {
            *e = u.end;
            *c += chars;
            continue;
        }
        if let Some(done) = cur.take() {
            ranges.push(done);
        }
        cur = Some((u.start, u.end, chars));
    }
    if let Some(done) = cur {
        ranges.push(done);
    }
    ranges
}
