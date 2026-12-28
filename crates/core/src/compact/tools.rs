use std::collections::{BTreeMap, BTreeSet};

use rig_core::completion::Message;
use rig_core::completion::message::ToolName;
use rig_core::schemars::JsonSchema;
use rig_core::tool::{DynamicTool, ToolContext, ToolExecutionError, ToolOutput, args_schema};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    CompactBlock, CompactConfig, CompactTier, compressible_ranges, derive_state,
    message_plain_text, message_ref, parse_ref, protected_units, split_units, tool_result_text,
    view_token_estimate,
};

#[derive(Debug, Deserialize, JsonSchema)]
struct CompressArgs {
    /// 待折叠区间列表；每项指定 start_ref、end_ref、summary，可选 topic。
    ranges: Vec<CompressRangeInput>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CompressRangeInput {
    #[serde(alias = "startId", alias = "start")]
    start_ref: String,
    #[serde(alias = "endId", alias = "end")]
    end_ref: String,
    #[serde(default)]
    topic: Option<String>,
    summary: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DecompressArgs {
    #[serde(alias = "blockId")]
    block_id: String,
    #[serde(default)]
    full: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EmptyArgs {}

pub fn build_tools(config: CompactConfig) -> Vec<DynamicTool> {
    vec![
        compress_tool(config.clone()),
        decompress_tool(config.clone()),
        search_tool(config.clone()),
        status_tool(config),
    ]
}

fn json_output(value: &Value) -> ToolOutput {
    ToolOutput::text(serde_json::to_string(value).unwrap_or_else(|_| "{\"ok\":false}".to_string()))
}

fn snapshot_context(
    context: &ToolContext,
) -> Result<std::sync::Arc<super::Context>, ToolExecutionError> {
    context
        .scope::<super::Context>()
        .ok_or_else(|| ToolExecutionError::other("缺少当前会话上下文作用域快照"))
}

fn parse_bound(value: &str, state: &super::CompactState, upper: bool) -> Option<usize> {
    let trimmed = value.trim();
    if trimmed.starts_with('b') || trimmed.starts_with('B') {
        let block = state.blocks.iter().find(|b| b.block_id == trimmed)?;
        if upper {
            block.covered_indices.iter().max().copied()
        } else {
            block.covered_indices.iter().min().copied()
        }
    } else {
        parse_ref(trimmed, state)
    }
}

fn compress_tool(config: CompactConfig) -> DynamicTool {
    DynamicTool::new_with_context(
        ToolName::new("compress").expect("固定工具名合法"),
        "把已完成的一段或多段对话区间折叠成带主题的摘要块。区间 start_ref/end_ref 使用消息前缀 [m000012] 的编号；摘要必须保留结论、关键文件路径、决策、精确错误与解法、未决事项。原文不会从持久历史中删除。",
        args_schema::<CompressArgs>(),
        move |context: &mut ToolContext, arguments: Value| {
            let config = config.clone();
            Box::pin(async move {
                let args: CompressArgs = serde_json::from_value(arguments).map_err(|e| {
                    ToolExecutionError::invalid_args(format!("compress 参数不合法: {e}"))
                })?;
                let ctx = snapshot_context(context)?;
                let out = apply_compress_ranges(&ctx, &config, &args.ranges);
                Ok(json_output(&out))
            })
        },
    )
}

fn apply_compress_ranges(
    context: &super::Context,
    config: &CompactConfig,
    ranges: &[CompressRangeInput],
) -> Value {
    let messages = context.messages();
    let units = split_units(messages);
    let protected = protected_units(&units, messages, config.keep_recent_turns);
    let mut state = derive_state(messages);

    let mut out_blocks: Vec<Value> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for range in ranges {
        let summary = range.summary.trim();
        let summary_len = summary.chars().count();
        if summary_len < config.min_summary_chars || summary_len > config.max_summary_chars {
            errors.push(format!(
                "摘要长度 {} 不在允许范围 [{}, {}] 内，请调整后重试",
                summary_len, config.min_summary_chars, config.max_summary_chars
            ));
            continue;
        }
        let Some(a) = parse_bound(&range.start_ref, &state, false) else {
            errors.push(format!(
                "无法识别 start_ref={}，请使用 m000012 格式或块 id",
                range.start_ref
            ));
            continue;
        };
        let Some(b) = parse_bound(&range.end_ref, &state, true) else {
            errors.push(format!(
                "无法识别 end_ref={}，请使用 m000012 格式或块 id",
                range.end_ref
            ));
            continue;
        };
        let (a, b) = if a <= b { (a, b) } else { (b, a) };

        // 选完整落入 [a, b] 的原子单元（向内收缩，不带半个回合）。
        let mut candidate_units: Vec<usize> = Vec::new();
        for (ui, u) in units.iter().enumerate() {
            if u.start >= a && u.end <= b {
                candidate_units.push(ui);
            }
        }
        if candidate_units.is_empty() {
            errors.push(format!(
                "区间 {}..{} 未覆盖完整回合单元，请对齐消息边界或扩大范围",
                message_ref(a),
                message_ref(b)
            ));
            continue;
        }

        // 完全落在 [a, b] 内的现有 active 块视为被吸收合并对象。
        let consumed: Vec<usize> = state
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, blk)| {
                blk.active
                    && !blk.covered_indices.is_empty()
                    && blk.covered_indices.iter().all(|&idx| idx >= a && idx <= b)
            })
            .map(|(idx, _)| idx)
            .collect();
        let consumed_set: std::collections::HashSet<usize> = consumed.iter().copied().collect();
        let mut other_active_covered = BTreeSet::new();
        for (idx, blk) in state.blocks.iter().enumerate() {
            if blk.active && !consumed_set.contains(&idx) {
                other_active_covered.extend(blk.covered_indices.iter().copied());
            }
        }

        let mut new_indices = BTreeSet::new();
        let mut dropped_protected = false;
        for ui in candidate_units {
            if protected[ui] {
                dropped_protected = true;
                continue;
            }
            for idx in units[ui].start..=units[ui].end {
                if !other_active_covered.contains(&idx) {
                    new_indices.insert(idx);
                }
            }
        }
        if dropped_protected {
            warnings.push(
                "部分受保护内容（尾部近期回合、最新用户消息或折叠调用记录等）已保留在折叠范围之外"
                    .to_string(),
            );
        }

        let mut final_covered: BTreeSet<usize> = new_indices;
        let mut consumed_ids: Vec<String> = Vec::new();
        let mut max_consumed_tier: u8 = 0;
        for &ci in &consumed {
            let blk = &state.blocks[ci];
            consumed_ids.push(blk.block_id.clone());
            max_consumed_tier = max_consumed_tier.max(blk.tier.number());
            final_covered.extend(blk.covered_indices.iter().copied());
        }

        if final_covered.is_empty() {
            errors.push(format!(
                "区间 {}..{} 内全部为受保护或已折叠内容，无可折叠项",
                message_ref(a),
                message_ref(b)
            ));
            continue;
        }
        let covered_vec: Vec<usize> = final_covered.into_iter().collect();
        let folded_chars: usize = covered_vec
            .iter()
            .filter_map(|&idx| messages.get(idx))
            .map(|m| message_plain_text(m).chars().count())
            .sum();
        if consumed.is_empty() && folded_chars < config.min_range_chars {
            errors.push(format!(
                "本次可折叠内容仅 {} 字符，小于最小阈值 {}；请把更多相关已完成内容合并进同一区间再折",
                folded_chars, config.min_range_chars
            ));
            continue;
        }

        let tier = if max_consumed_tier == 0 {
            CompactTier::T1
        } else if max_consumed_tier >= 2 {
            CompactTier::T3
        } else {
            CompactTier::T2
        };
        let block_id = format!("b{}", state.next_block_id);
        state.next_block_id += 1;
        let topic = range
            .topic
            .clone()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                consumed
                    .first()
                    .and_then(|&ci| state.blocks[ci].topic.clone())
            });
        let start_idx = *covered_vec.first().unwrap_or(&0);
        let end_idx = *covered_vec.last().unwrap_or(&0);

        let superseded = consumed_ids.clone();
        for sid in &superseded {
            if let Some(old) = state.blocks.iter_mut().find(|blk| &blk.block_id == sid) {
                old.active = false;
            }
        }
        state.blocks.push(CompactBlock {
            block_id: block_id.clone(),
            tier,
            topic: topic.clone(),
            summary: summary.to_string(),
            start_idx,
            end_idx,
            covered_indices: covered_vec.clone(),
            direct_block_ids: consumed_ids.clone(),
            active: true,
            folded_chars,
        });

        out_blocks.push(json!({
            "block_id": block_id,
            "tier": tier.number(),
            "topic": topic,
            "summary": summary,
            "covered_indices": covered_vec,
            "direct_block_ids": consumed_ids,
            "superseded_block_ids": superseded,
            "folded_chars": folded_chars,
        }));
    }

    json!({
        "ok": !out_blocks.is_empty(),
        "blocks": out_blocks,
        "errors": errors,
        "warnings": warnings,
    })
}

fn decompress_tool(config: CompactConfig) -> DynamicTool {
    DynamicTool::new_with_context(
        ToolName::new("decompress").expect("固定工具名合法"),
        "按块 id（如 b1）只读查看一个折叠块的内容，不改变折叠状态。默认 full=false 返回摘要与下一层内容，full=true 返回覆盖的全部原始消息。",
        args_schema::<DecompressArgs>(),
        move |context: &mut ToolContext, arguments: Value| {
            let config = config.clone();
            Box::pin(async move {
                let args: DecompressArgs = serde_json::from_value(arguments).map_err(|e| {
                    ToolExecutionError::invalid_args(format!("decompress 参数不合法: {e}"))
                })?;
                let ctx = snapshot_context(context)?;
                let state = derive_state(ctx.messages());
                let Some(block) = state.blocks.iter().find(|b| b.block_id == args.block_id) else {
                    return Ok(json_output(
                        &json!({ "ok": false, "error": format!("找不到折叠块 {}", args.block_id) }),
                    ));
                };
                let full = args.full.unwrap_or(false);
                let active_other: Vec<&CompactBlock> = state
                    .blocks
                    .iter()
                    .filter(|b| b.active && b.block_id != block.block_id)
                    .collect();
                let mut active_owner: BTreeMap<usize, &CompactBlock> = BTreeMap::new();
                for ob in &active_other {
                    for &idx in &ob.covered_indices {
                        active_owner.entry(idx).or_insert(ob);
                    }
                }
                let mut parts: Vec<String> = Vec::new();
                let mut seen_nested: BTreeSet<String> = BTreeSet::new();
                for &idx in &block.covered_indices {
                    if let Some(owner) = active_owner.get(&idx) {
                        let is_owner_min = owner.covered_indices.iter().min().copied() == Some(idx);
                        if is_owner_min && seen_nested.insert(owner.block_id.clone()) {
                            parts.push(format!(
                                "[下层折叠块 {} · {} · {}]\n{}",
                                owner.block_id,
                                owner.tier.as_str(),
                                owner.topic.as_deref().unwrap_or("未命名"),
                                owner.summary
                            ));
                        }
                        continue;
                    }
                    if let Some(msg) = ctx.get(idx) {
                        parts.push(format_message(msg));
                    }
                }
                if !full {
                    parts.insert(0, format!("[块摘要] {}", block.summary));
                }
                let full_text = parts.join("\n\n");
                let total_chars = full_text.chars().count();
                let truncated = total_chars > config.max_decompress_chars;
                let shown: String = full_text
                    .chars()
                    .take(config.max_decompress_chars)
                    .collect();
                let text = if truncated {
                    format!(
                        "{shown}\n\n…（已截断显示：共 {total_chars} 字，上限 {} 字；可调小范围或用 full=false 先看一层）",
                        config.max_decompress_chars
                    )
                } else {
                    shown
                };
                Ok(json_output(&json!({
                    "block_id": block.block_id,
                    "tier": block.tier.as_str(),
                    "topic": block.topic,
                    "summary": block.summary,
                    "text": text,
                    "truncated": truncated,
                    "total_chars": total_chars,
                })))
            })
        },
    )
}

fn format_message(msg: &Message) -> String {
    match msg {
        Message::System { content } => format!("[system]\n{content}"),
        Message::User { content } => {
            let mut s = String::new();
            for part in content {
                match part {
                    rig_core::completion::message::UserContent::Text(t) => {
                        if !s.is_empty() {
                            s.push('\n');
                        }
                        s.push_str(&t.text);
                    }
                    rig_core::completion::message::UserContent::ToolResult(tr) => {
                        if !s.is_empty() {
                            s.push('\n');
                        }
                        s.push_str(&format!(
                            "[工具结果 {}] {}",
                            tr.name.as_str(),
                            tool_result_text(&tr.content)
                        ));
                    }
                    _ => {}
                }
            }
            format!("[user]\n{s}")
        }
        Message::Assistant(a) => {
            let mut lines = Vec::new();
            for part in &a.content {
                match part {
                    rig_core::completion::message::AssistantContent::Text(t) => {
                        lines.push(format!("[assistant]\n{}", t.text))
                    }
                    rig_core::completion::message::AssistantContent::Reasoning(r) => {
                        lines.push(format!("[思考] {}", r.text))
                    }
                    rig_core::completion::message::AssistantContent::ToolCall(tc) => {
                        lines.push(format!(
                            "[工具调用 {}] {}",
                            tc.function.name.as_str(),
                            tc.function.arguments_value()
                        ));
                    }
                    _ => {}
                }
            }
            lines.join("\n")
        }
    }
}

fn search_tool(_config: CompactConfig) -> DynamicTool {
    DynamicTool::new_with_context(
        ToolName::new("search_context").expect("固定工具名合法"),
        "检索折叠块摘要与已被折叠的原始内容，返回命中块、ref 与片段；找到后可用 decompress(block_id) 查看完整内容。",
        args_schema::<SearchArgs>(),
        move |context: &mut ToolContext, arguments: Value| {
            Box::pin(async move {
                let args: SearchArgs = serde_json::from_value(arguments).map_err(|e| {
                    ToolExecutionError::invalid_args(format!("search_context 参数不合法: {e}"))
                })?;
                let ctx = snapshot_context(context)?;
                let query = args.query.trim().to_lowercase();
                if query.is_empty() {
                    return Ok(json_output(&json!({ "results": [] })));
                }
                let limit = args.limit.unwrap_or(5).clamp(1, 20);
                let state = derive_state(ctx.messages());
                let mut active_owner: BTreeMap<usize, &CompactBlock> = BTreeMap::new();
                for b in state.blocks.iter().filter(|b| b.active) {
                    for &idx in &b.covered_indices {
                        active_owner.entry(idx).or_insert(b);
                    }
                }

                struct Doc<'a> {
                    kind: &'a str,
                    block_id: &'a str,
                    ref_id: String,
                    text: String,
                }
                let mut docs: Vec<Doc> = Vec::new();
                for b in &state.blocks {
                    let text = format!("{} {}", b.topic.as_deref().unwrap_or(""), b.summary);
                    docs.push(Doc {
                        kind: "block",
                        block_id: &b.block_id,
                        ref_id: b.block_id.clone(),
                        text,
                    });
                }
                for (&idx, owner) in &active_owner {
                    if let Some(m) = ctx.get(idx) {
                        docs.push(Doc {
                            kind: "message",
                            block_id: &owner.block_id,
                            ref_id: message_ref(idx),
                            text: message_plain_text(m),
                        });
                    }
                }

                let words: Vec<&str> = query.split_whitespace().collect();
                let mut scored: Vec<(i32, &Doc)> = Vec::new();
                for doc in &docs {
                    let lower = doc.text.to_lowercase();
                    let mut score = 0i32;
                    if lower.contains(&query) {
                        score += if doc.kind == "block" { 12 } else { 8 };
                    }
                    for w in &words {
                        let count = lower.matches(w).count() as i32;
                        if count > 0 {
                            score += count * 2;
                        }
                    }
                    if score > 0 {
                        scored.push((score, doc));
                    }
                }
                scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.ref_id.cmp(&b.1.ref_id)));
                let results: Vec<Value> = scored
                    .into_iter()
                    .take(limit)
                    .map(|(score, doc)| {
                        let snippet = make_snippet(&doc.text, &query);
                        json!({
                            "kind": doc.kind,
                            "block_id": doc.block_id,
                            "ref": doc.ref_id,
                            "score": score,
                            "snippet": snippet,
                            "hint": format!("调用 decompress(block_id=\"{}\") 查看完整内容", doc.block_id),
                        })
                    })
                    .collect();
                Ok(json_output(&json!({ "results": results })))
            })
        },
    )
}

fn make_snippet(text: &str, query: &str) -> String {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let lower = text.to_lowercase();
    let pos = lower
        .find(query)
        .or_else(|| query.split_whitespace().next().and_then(|w| lower.find(w)));
    let Some(byte_pos) = pos else {
        return text.chars().take(120).collect();
    };
    let char_pos = chars.partition_point(|(b, _)| *b < byte_pos);
    let start = char_pos.saturating_sub(40);
    let end = (char_pos + 80).min(chars.len());
    let byte_start = chars.get(start).map(|(b, _)| *b).unwrap_or(0);
    let byte_end = chars.get(end).map(|(b, _)| *b).unwrap_or(text.len());
    format!(
        "{}{}…",
        if start > 0 { "…" } else { "" },
        &text[byte_start..byte_end]
    )
}

fn status_tool(config: CompactConfig) -> DynamicTool {
    DynamicTool::new_with_context(
        ToolName::new("context_status").expect("固定工具名合法"),
        "查看当前会话折叠后上下文估算占用、折叠块统计与当前适合折叠的区间建议（只读）。",
        args_schema::<EmptyArgs>(),
        move |context: &mut ToolContext, _arguments: Value| {
            let config = config.clone();
            Box::pin(async move {
                let ctx = snapshot_context(context)?;
                let state = derive_state(ctx.messages());
                let mut covered = BTreeSet::new();
                for b in state.blocks.iter().filter(|b| b.active) {
                    covered.extend(b.covered_indices.iter().copied());
                }
                let ranges =
                    compressible_ranges(ctx.messages(), config.keep_recent_turns, &covered);
                let range_json: Vec<Value> = ranges
                    .iter()
                    .map(|(s, e, c)| json!({ "start_ref": message_ref(*s), "end_ref": message_ref(*e), "chars": c }))
                    .collect();
                let view_tokens = view_token_estimate(&ctx, &config);
                let limit = config.model_context_limit.max(1);
                let active_blocks: Vec<&CompactBlock> =
                    state.blocks.iter().filter(|b| b.active).collect();
                let folded_chars_total: usize = active_blocks.iter().map(|b| b.folded_chars).sum();
                let suggest_tier2 = folded_chars_total >= config.tier2_suggest_chars;
                Ok(json_output(&json!({
                    "view_tokens_estimate": view_tokens,
                    "model_context_limit": config.model_context_limit,
                    "usage_ratio": (view_tokens as f64 / limit as f64).min(1.0),
                    "total_messages": ctx.len(),
                    "active_block_count": active_blocks.len(),
                    "folded_chars_total": folded_chars_total,
                    "compressible_ranges": range_json,
                    "suggest_tier2": suggest_tier2,
                })))
            })
        },
    )
}
