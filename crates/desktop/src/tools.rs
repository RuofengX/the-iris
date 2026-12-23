//! 工具目录：宿主自己实现的本机 / 沙箱管理 / 记忆 / 设置工具，加上从
//! boxes、khala、skill 三个 MCP 端点取回的工具（`iris.mcp`）。
//!
//! 模型只看到一套工具：沙箱的 `shell` / `fs_*` 用参数里的沙箱名路由到对应
//! boxes 租户端点；本机层加 `local_` 前缀以免与沙箱层撞名。每个工具的三元
//! 状态（`allow` 开 / `ask` 审查 / `off` 关）就是策略值——`off` 的工具不进
//! `iris.mcp`，模型看不到也调不到。

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::state::HostState;

/// 工具目录里的一条：分组、名字、给模型看的说明。
#[derive(Debug, Clone)]
pub struct ToolEntry {
    /// 分组（界面上的大标题）：`local` / `sandbox` / `memory` / `skill` / `graph` / `settings`。
    pub group: &'static str,
    /// 工具名（模型看到的最终名字）。
    pub name: String,
    /// 工具说明。
    pub description: String,
}

/// 本机 / 记忆 / 设置的参数 schema 与说明（与 `tools.rs` 的调用分支一致）。
pub fn builtin_specs() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        (
            "local_shell",
            "在本机执行 shell 命令（受 Landlock 限制，只能写本机工作目录与 /tmp）",
            json!({"type": "object", "properties": {"command": {"type": "string"}, "timeout_secs": {"type": "number"}}, "required": ["command"]}),
        ),
        (
            "local_fs_read",
            "读本机工作目录内的文件",
            json!({"type": "object", "properties": {"path": {"type": "string"}, "offset": {"type": "number"}, "limit": {"type": "number"}}, "required": ["path"]}),
        ),
        (
            "local_fs_write",
            "写本机工作目录内的文件",
            json!({"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}, "required": ["path", "content"]}),
        ),
        (
            "local_fs_edit",
            "编辑本机工作目录内的文本文件（把 old_string 换成 new_string）",
            json!({"type": "object", "properties": {"path": {"type": "string"}, "old_string": {"type": "string"}, "new_string": {"type": "string"}, "replace_all": {"type": "boolean"}}, "required": ["path", "old_string", "new_string"]}),
        ),
        (
            "local_fs_list",
            "列出本机工作目录",
            json!({"type": "object", "properties": {"path": {"type": "string"}, "recursive": {"type": "boolean"}, "max_depth": {"type": "number"}}}),
        ),
        (
            "local_fs_stat",
            "查看本机路径元数据",
            json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
        ),
        (
            "local_fs_mkdir",
            "在本机工作目录建目录",
            json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
        ),
        (
            "local_fs_remove",
            "删除本机工作目录内的文件或目录",
            json!({"type": "object", "properties": {"path": {"type": "string"}, "recursive": {"type": "boolean"}}, "required": ["path"]}),
        ),
        (
            "memory_write",
            "把一段内容归档到 memory/ 目录（按话题写或追加 Markdown）",
            json!({"type": "object", "properties": {"topic": {"type": "string"}, "title": {"type": "string"}, "content": {"type": "string"}}, "required": ["topic", "content"]}),
        ),
        (
            "memory_search",
            "在 memory/ 归档里按关键词检索",
            json!({"type": "object", "properties": {"query": {"type": "string"}, "limit": {"type": "number"}}, "required": ["query"]}),
        ),
        (
            "memory_read",
            "读 memory/ 归档里的一个话题文件",
            json!({"type": "object", "properties": {"topic": {"type": "string"}, "offset": {"type": "number"}, "limit": {"type": "number"}}, "required": ["topic"]}),
        ),
        (
            "settings_get",
            "读当前应用设置（归档阈值、当前策略集）",
            json!({"type": "object", "properties": {}}),
        ),
        (
            "settings_set",
            "改应用设置（归档阈值）",
            json!({"type": "object", "properties": {"archive_threshold": {"type": "number"}}}),
        ),
        (
            "policy_list",
            "列出全部策略集与当前生效的名字",
            json!({"type": "object", "properties": {}}),
        ),
        (
            "policy_get",
            "查看某个策略集的内容",
            json!({"type": "object", "properties": {"name": {"type": "string"}}}),
        ),
        (
            "policy_create",
            "新建一个策略集（存进 config.json，需用户在工具弹窗里切换才会生效）",
            json!({"type": "object", "properties": {"name": {"type": "string"}, "from": {"type": "string"}, "tools": {"type": "object"}}, "required": ["name"]}),
        ),
        (
            "sandbox_list",
            "列出所有沙箱及状态",
            json!({"type": "object", "properties": {}}),
        ),
        (
            "sandbox_create",
            "新建一个沙箱（给语义化的名字）；之后可在 shell / fs_* 的 sandbox 参数里传这个名字在该沙箱中执行",
            json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}),
        ),
        (
            "sandbox_info",
            "查看某个沙箱的信息",
            json!({"type": "object", "properties": {"name": {"type": "string"}}}),
        ),
        (
            "sandbox_delete",
            "删除一个沙箱（default 不能删）",
            json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}),
        ),
    ]
}

/// 工具所属分组（界面大标题）。
fn group_of(name: &str, server: Option<&str>) -> &'static str {
    if name.starts_with("local_") {
        return "local";
    }
    if name.starts_with("memory_") {
        return "memory";
    }
    if name.starts_with("settings_") || name.starts_with("policy_") {
        return "settings";
    }
    if name.starts_with("sandbox_") {
        return "sandbox";
    }
    match server {
        Some("skill") => "skill",
        Some("boxes") => "sandbox",
        Some("khala-read") | Some("khala-write") => "graph",
        _ => "other",
    }
}

/// 完整工具目录：内置工具 + 从上游 MCP 取回的工具（带分组与说明）。
///
/// `state.upstream_defs` 在启动时由 `refresh_upstream` 填好；还没连上时
/// 只有内置工具。
pub fn catalog(state: &HostState) -> Vec<ToolEntry> {
    let mut entries: Vec<ToolEntry> = builtin_specs()
        .into_iter()
        .map(|(name, description, _)| ToolEntry {
            group: group_of(name, None),
            name: name.to_string(),
            description: description.to_string(),
        })
        .collect();
    let upstream = state
        .upstream_defs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    for (server, tools) in upstream {
        for tool in tools {
            entries.push(ToolEntry {
                group: group_of(&tool.name, Some(&server)),
                name: tool.name.clone(),
                description: tool.description.clone(),
            });
        }
    }
    entries.sort_by(|a, b| (group_rank(a.group), &a.name).cmp(&(group_rank(b.group), &b.name)));
    entries
}

fn group_rank(group: &str) -> u8 {
    match group {
        "local" => 0,
        "sandbox" => 1,
        "memory" => 2,
        "skill" => 3,
        "graph" => 4,
        "settings" => 5,
        _ => 6,
    }
}

/// 本轮实际交给模型的本机工具调用入口：宿主内置实现。
pub async fn call_local(
    state: &Arc<HostState>,
    name: &str,
    input: &Value,
) -> Result<String, String> {
    let args = input;
    match name {
        "local_shell" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            if command.trim().is_empty() {
                return Err("command 不能为空".to_string());
            }
            let timeout = args
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let local = state.local.clone();
            let command = command.to_string();
            local.shell(&command, timeout, state.turn_cancel()).await
        }
        "local_fs_read" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let offset = args
                .get("offset")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            state.local.fs_read(path, offset, limit)
        }
        "local_fs_write" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let content = args.get("content").and_then(Value::as_str).unwrap_or("");
            state.local.fs_write(path, content)
        }
        "local_fs_edit" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let old = args.get("old_string").and_then(Value::as_str).unwrap_or("");
            let new = args.get("new_string").and_then(Value::as_str).unwrap_or("");
            let all = args
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            state.local.fs_edit(path, old, new, all)
        }
        "local_fs_list" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
            let recursive = args
                .get("recursive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let max_depth = args
                .get("max_depth")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            state.local.fs_list(path, recursive, max_depth)
        }
        "local_fs_stat" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            state.local.fs_stat(path)
        }
        "local_fs_mkdir" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            state.local.fs_mkdir(path)
        }
        "local_fs_remove" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let recursive = args
                .get("recursive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            state.local.fs_remove(path, recursive)
        }
        other => Err(format!("未知的本机工具：{other}")),
    }
}

/// 记忆层工具。
pub fn call_memory(state: &Arc<HostState>, name: &str, input: &Value) -> Result<String, String> {
    match name {
        "memory_write" => {
            let topic = input.get("topic").and_then(Value::as_str).unwrap_or("");
            let title = input.get("title").and_then(Value::as_str).unwrap_or(topic);
            let content = input.get("content").and_then(Value::as_str).unwrap_or("");
            if topic.trim().is_empty() {
                return Err("topic 不能为空".to_string());
            }
            let file = state.memory.write(topic, title, content)?;
            Ok(json!({"file": file, "topic": topic}).to_string())
        }
        "memory_search" => {
            let query = input.get("query").and_then(Value::as_str).unwrap_or("");
            let limit = input.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
            let hits = state.memory.search(query, limit)?;
            Ok(json!({"hits": hits}).to_string())
        }
        "memory_read" => {
            let topic = input.get("topic").and_then(Value::as_str).unwrap_or("");
            let offset = input
                .get("offset")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let limit = input
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            state.memory.read(topic, offset, limit)
        }
        other => Err(format!("未知的记忆工具：{other}")),
    }
}

/// 设置与策略工具（`settings_*` / `policy_*`）。
pub fn call_settings(state: &Arc<HostState>, name: &str, input: &Value) -> Result<String, String> {
    match name {
        "settings_get" => {
            let config = state.config_snapshot();
            Ok(json!({
                "workspace_root": state.workspace_root.display().to_string(),
                "archive_threshold": config.archive_threshold,
                "policy_active": config.policy.active,
            })
            .to_string())
        }
        "settings_set" => {
            let mut config = state.config_snapshot();
            if let Some(threshold) = input.get("archive_threshold").and_then(Value::as_u64) {
                config.archive_threshold = threshold.clamp(1, 99) as u8;
            }
            state.save_config(config)?;
            Ok("设置已保存".to_string())
        }
        "policy_list" => {
            let config = state.config_snapshot();
            let sets: Vec<String> = config.policy.sets.keys().cloned().collect();
            Ok(json!({"active": config.policy.active, "sets": sets}).to_string())
        }
        "policy_get" => {
            let config = state.config_snapshot();
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&config.policy.active);
            match config.policy.sets.get(name) {
                Some(set) => Ok(json!({"name": name, "tools": set}).to_string()),
                None => Err(format!("策略集不存在：{name}")),
            }
        }
        "policy_create" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if name.is_empty() {
                return Err("name 不能为空".to_string());
            }
            if !name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
            {
                return Err("name 只能用小写字母、数字、连字符与下划线".to_string());
            }
            let mut config = state.config_snapshot();
            if config.policy.sets.contains_key(name) {
                return Err(format!("策略集已存在：{name}"));
            }
            let mut set: BTreeMap<String, crate::policy::PolicyValue> = BTreeMap::new();
            let source = input
                .get("from")
                .and_then(Value::as_str)
                .unwrap_or(&config.policy.active);
            if let Some(source_set) = config.policy.sets.get(source) {
                set = source_set.clone();
            }
            if let Some(overrides) = input.get("tools").and_then(Value::as_object) {
                for (key, value) in overrides {
                    if let Ok(policy) =
                        serde_json::from_value::<crate::policy::PolicyValue>(value.clone())
                    {
                        set.insert(key.clone(), policy);
                    }
                }
            }
            config.policy.sets.insert(name.to_string(), set);
            // 模型只能新建策略集，不能自己应用：`active` 保持原样。
            state.save_config(config)?;
            Ok(
                json!({"created": name, "note": "已保存，需用户在工具弹窗里切换到它才生效"})
                    .to_string(),
            )
        }
        other => Err(format!("未知的设置工具：{other}")),
    }
}
