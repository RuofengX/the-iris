//! 底层上下文折叠（compact）：纯 Rust 自研，受 billion-context 主动上下文管理理念启发。
//!
//! - 原始 `Context` 与 `infer.db` 持久化日志只追加、不被折叠改写；
//! - 折叠账本 [`CompactState`] 从 `Context` 中已落盘的 `compress` 工具结果确定性重放派生，
//!   不建额外表、不落第二份账本文件；
//! - 视图只存在于当次模型请求的临时消息列表中，配对安全、保护当前意图。

use serde::{Deserialize, Serialize};

use crate::context::Context;
use rig_core::completion::Message;
use rig_core::tool::DynamicTool;

mod tools;
mod units;
mod view;

pub(crate) use units::{compressible_ranges, protected_units, split_units};
pub(crate) use view::build_view;

/// 模型可见的四个折叠工具名（保留名，与业务工具冲突时按 DuplicateTool 处理）。
pub const COMPACT_TOOL_NAMES: [&str; 4] =
    ["compress", "decompress", "search_context", "context_status"];

/// 静态折叠规则提示段（拼在头部 system 消息末尾，会话内字节固定以保护前缀缓存）。
pub const COMPACT_SYSTEM_PROMPT: &str = "\n\n【上下文折叠规则】\n\
你可以通过 compress 工具把已完成、结论明确、不再逐字需要原始输出的任务阶段折叠成带主题的块。\
参数 start_ref/end_ref 使用消息前缀 [m000012] 中的编号（格式 m000012）。\
摘要必须自足保留：目标与当前结论、关键决策及理由、完整文件路径与关键符号、精确错误原因与修复方法、重要数值与参数、未决事项与下一步。\
不要折叠当前正在处理的最新用户请求及其直接相关工作；大批量试错优先用 delegate 子代理。\
折叠后原文未丢失：需要细节用 decompress(block_id) 查看，记不清位置用 search_context 检索，不确定可折叠区间用 context_status 查询。";

/// 折叠配置（纯参数，可持久化在应用配置 JSON 中，不写入推理上下文存储）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CompactConfig {
    pub enabled: bool,
    pub model_context_limit: u64,
    pub nudge_start_ratio: f64,
    pub nudge_growth_ratio: f64,
    pub keep_recent_turns: usize,
    pub min_range_chars: usize,
    pub min_summary_chars: usize,
    pub max_summary_chars: usize,
    pub tier2_suggest_chars: usize,
    pub max_decompress_chars: usize,
}

impl Default for CompactConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            model_context_limit: 128_000,
            nudge_start_ratio: 0.45,
            nudge_growth_ratio: 0.15,
            keep_recent_turns: 4,
            min_range_chars: 2_000,
            min_summary_chars: 30,
            max_summary_chars: 20_000,
            tier2_suggest_chars: 60_000,
            max_decompress_chars: 30_000,
        }
    }
}

/// 折叠块层级。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum CompactTier {
    #[serde(rename = "T1")]
    T1,
    #[serde(rename = "T2")]
    T2,
    #[serde(rename = "T3")]
    T3,
}

impl CompactTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::T1 => "T1",
            Self::T2 => "T2",
            Self::T3 => "T3",
        }
    }

    pub(crate) fn number(self) -> u8 {
        match self {
            Self::T1 => 1,
            Self::T2 => 2,
            Self::T3 => 3,
        }
    }

    pub(crate) fn from_value(value: &serde_json::Value) -> Option<Self> {
        match value {
            serde_json::Value::Number(n) => match n.as_u64()? {
                1 => Some(Self::T1),
                2 => Some(Self::T2),
                3 => Some(Self::T3),
                _ => None,
            },
            serde_json::Value::String(s) => match s.as_str() {
                "1" | "T1" | "t1" => Some(Self::T1),
                "2" | "T2" | "t2" => Some(Self::T2),
                "3" | "T3" | "t3" => Some(Self::T3),
                _ => None,
            },
            _ => None,
        }
    }
}

/// 一个折叠块（账本记录，含摘要与覆盖下标，不含原文副本）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CompactBlock {
    pub block_id: String,
    pub tier: CompactTier,
    pub topic: Option<String>,
    pub summary: String,
    pub start_idx: usize,
    pub end_idx: usize,
    pub covered_indices: Vec<usize>,
    pub direct_block_ids: Vec<String>,
    pub active: bool,
    pub folded_chars: usize,
}

/// 从 Context 重放派生的折叠账本（只在内存中使用，不单独落盘）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CompactState {
    pub blocks: Vec<CompactBlock>,
    pub next_block_id: u64,
}

impl Default for CompactState {
    fn default() -> Self {
        Self {
            blocks: Vec::new(),
            next_block_id: 1,
        }
    }
}

/// 消息下标对应的稳定引用（如 12 -> "m000012"）。
pub fn message_ref(index: usize) -> String {
    format!("m{index:06}")
}

/// 解析 ref（支持 "m000012"、"12" 或块 id "b3"），返回消息下标。
pub(crate) fn parse_ref(value: &str, state: &CompactState) -> Option<usize> {
    let trimmed = value.trim();
    if trimmed.starts_with('b') || trimmed.starts_with('B') {
        let id = format!("b{}", &trimmed[1..]);
        let block = state.blocks.iter().find(|b| b.block_id == id)?;
        return block.covered_indices.iter().min().copied();
    }
    let digits = trimmed
        .strip_prefix('m')
        .or_else(|| trimmed.strip_prefix('M'))
        .unwrap_or(trimmed);
    digits.parse::<usize>().ok()
}

/// 中文友好的轻量 token 估算（纯函数）。
pub fn estimate_tokens(text: &str) -> u64 {
    let mut cjk = 0u64;
    let mut other = 0u64;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        let u = ch as u32;
        if (0x4E00..=0x9FFF).contains(&u)
            || (0x3040..=0x30FF).contains(&u)
            || (0xAC00..=0xD7AF).contains(&u)
            || (0x3000..=0x303F).contains(&u)
            || (0xFF00..=0xFFEF).contains(&u)
        {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    cjk + other.div_ceil(4)
}

pub(crate) fn tool_result_text(
    content: &[rig_core::completion::message::ToolResultContent],
) -> String {
    use rig_core::completion::message::ToolResultContent;
    let mut out = String::new();
    for part in content {
        match part {
            ToolResultContent::Text(t) => out.push_str(&t.text),
            ToolResultContent::Json { value } => out.push_str(&value.to_string()),
            _ => {}
        }
    }
    out
}

pub(crate) fn message_plain_text(message: &Message) -> String {
    match message {
        Message::System { content } => content.clone(),
        Message::User { content } => {
            let mut s = String::new();
            for part in content {
                match part {
                    rig_core::completion::message::UserContent::Text(t) => s.push_str(&t.text),
                    rig_core::completion::message::UserContent::ToolResult(r) => {
                        s.push_str(&tool_result_text(&r.content));
                    }
                    _ => {}
                }
            }
            s
        }
        Message::Assistant(a) => {
            let mut s = String::new();
            for part in &a.content {
                match part {
                    rig_core::completion::message::AssistantContent::Text(t) => s.push_str(&t.text),
                    rig_core::completion::message::AssistantContent::ToolCall(tc) => {
                        s.push_str(&tc.function.arguments_value().to_string());
                    }
                    _ => {}
                }
            }
            s
        }
    }
}

pub(crate) fn estimate_message_tokens(message: &Message) -> u64 {
    estimate_tokens(&message_plain_text(message)) + 4
}

/// 从 Context 消息列表中的 compress 工具调用与结果重放折叠账本（纯函数、幂等）。
pub fn derive_state(messages: &[Message]) -> CompactState {
    let mut tool_names = std::collections::HashMap::new();
    for m in messages {
        if let Message::Assistant(a) = m {
            for part in &a.content {
                if let rig_core::completion::message::AssistantContent::ToolCall(tc) = part {
                    tool_names.insert(format!("{}", tc.id), tc.function.name.as_str().to_string());
                }
            }
        }
    }

    let mut state = CompactState::default();
    for m in messages {
        let Message::User { content } = m else {
            continue;
        };
        for part in content {
            let rig_core::completion::message::UserContent::ToolResult(tr) = part else {
                continue;
            };
            let key = format!("{}", tr.call);
            if tool_names.get(&key).map(String::as_str) != Some("compress") {
                continue;
            }
            let text = tool_result_text(&tr.content);
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            if value.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                continue;
            }
            let mut items: Vec<&serde_json::Value> = Vec::new();
            if let Some(arr) = value.get("blocks").and_then(|b| b.as_array()) {
                for item in arr {
                    items.push(item);
                }
            } else if value.get("block_id").is_some() {
                items.push(&value);
            }
            for item in items {
                apply_replayed_block(&mut state, item);
            }
        }
    }
    state
}

fn apply_replayed_block(state: &mut CompactState, item: &serde_json::Value) {
    let Some(block_id) = item
        .get("block_id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
    else {
        return;
    };
    let Some(tier) = item.get("tier").and_then(CompactTier::from_value) else {
        return;
    };
    let covered: Vec<usize> = item
        .get("covered_indices")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_u64().map(|n| n as usize))
                .collect()
        })
        .unwrap_or_default();
    if covered.is_empty() {
        return;
    }
    if let Some(superseded) = item.get("superseded_block_ids").and_then(|v| v.as_array()) {
        for s in superseded {
            if let Some(old_id) = s.as_str()
                && let Some(old) = state.blocks.iter_mut().find(|b| b.block_id == old_id)
            {
                old.active = false;
            }
        }
    }
    let topic = item
        .get("topic")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let direct_block_ids = item
        .get("direct_block_ids")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let folded_chars = item
        .get("folded_chars")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let start_idx = *covered.iter().min().unwrap_or(&0);
    let end_idx = *covered.iter().max().unwrap_or(&0);
    if let Some(num) = block_id
        .strip_prefix('b')
        .and_then(|s| s.parse::<u64>().ok())
    {
        state.next_block_id = state.next_block_id.max(num + 1);
    }
    let block = CompactBlock {
        block_id,
        tier,
        topic,
        summary: item
            .get("summary")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        start_idx,
        end_idx,
        covered_indices: covered,
        direct_block_ids,
        active: true,
        folded_chars,
    };
    if let Some(existing) = state
        .blocks
        .iter_mut()
        .find(|b| b.block_id == block.block_id)
    {
        *existing = block;
    } else {
        state.blocks.push(block);
    }
}

/// 生成当次模型请求用的折叠视图（纯函数，绝不修改原始 context；含必要的临时 nudge）。
pub fn render_view(context: &Context, config: &CompactConfig) -> Vec<Message> {
    build_view(context, config, true)
}

/// 估算折叠后视图 token 数（不含临时 nudge，口径稳定）。
pub fn view_token_estimate(context: &Context, config: &CompactConfig) -> u64 {
    let msgs = build_view(context, config, false);
    msgs.iter().map(estimate_message_tokens).sum()
}

/// 构造四个无状态折叠 DynamicTool（compress / decompress / search_context / context_status）。
pub fn compact_tools(config: CompactConfig) -> Vec<DynamicTool> {
    tools::build_tools(config)
}

/// 按块 id 取该块覆盖的原始 Context 切片（只读，供界面查看原文）。
pub fn compact_block_messages(
    context: &Context,
    block_id: &str,
) -> Option<(CompactBlock, Vec<Message>)> {
    let state = derive_state(context.messages());
    let block = state
        .blocks
        .iter()
        .find(|b| b.block_id == block_id)?
        .clone();
    let msgs = block
        .covered_indices
        .iter()
        .filter_map(|&idx| context.get(idx).cloned())
        .collect();
    Some((block, msgs))
}

#[cfg(test)]
mod tests;
