//! 工具聚合：宿主自己实现的本机 / 沙箱管理 / 记忆 / 设置工具，加上从
//! boxes、khala、skill 三个 MCP 端点取回的工具（`iris.mcp`）。
//!
//! 模型只看到一套工具：沙箱的 `shell` / `fs_*` 用参数里的沙箱名路由到对应
//! boxes 租户端点；本机层加 `local_` 前缀以免与沙箱层撞名。策略集按最终工具名
//! 逐条配；被关掉的工具不进 `iris.mcp`，模型看不到也调不到。

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::state::HostState;

/// 一组工具的名字（用于 `/api/state` 的 `groups`）。
pub fn groups() -> BTreeMap<String, Vec<String>> {
    let mut map = BTreeMap::new();
    map.insert(
        "local".to_string(),
        vec![
            "local_shell", "local_fs_read", "local_fs_write", "local_fs_edit", "local_fs_list",
            "local_fs_stat", "local_fs_mkdir", "local_fs_remove",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    map.insert(
        "sandbox".to_string(),
        vec![
            "shell", "fs_read", "fs_write", "fs_edit", "fs_list", "fs_stat", "fs_mkdir",
            "fs_remove", "sandbox_list", "sandbox_create", "sandbox_info", "sandbox_delete",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    map.insert(
        "memory".to_string(),
        vec!["memory_write", "memory_search", "memory_read"]
            .into_iter()
            .map(String::from)
            .collect(),
    );
    map.insert(
        "skill".to_string(),
        vec![
            "skills_list",
            "skill_load",
            "skill_read",
            "skill_validate",
            "skill_create",
            "skill_write",
            "skill_write_file",
            "skill_delete",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    map.insert(
        "graph".to_string(),
        vec![
            "list_graphs",
            "get_graph",
            "create_graph",
            "add_node",
            "run_graph",
            "graph_tree",
            "graph_stats",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    map.insert(
        "settings".to_string(),
        vec![
            "settings_get",
            "settings_set",
            "policy_list",
            "policy_get",
            "policy_create",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    map
}

/// 默认启用的工具：沙箱、记忆、技能、图谱、设置开，本机关。
pub fn default_tools() -> BTreeMap<String, bool> {
    let mut map = BTreeMap::new();
    for (group, names) in groups() {
        let enabled = group != "local";
        for name in names {
            map.insert(name, enabled);
        }
    }
    map
}

/// 当前每个工具是否启用（配置里的覆盖默认值）。
pub fn enabled_tools(config: &BTreeMap<String, bool>) -> BTreeMap<String, bool> {
    let mut map = default_tools();
    for (name, value) in config {
        map.insert(name.clone(), *value);
    }
    map
}

/// 本轮实际交给模型的本机工具调用入口：宿主内置实现。
pub fn call_local(state: &Arc<HostState>, name: &str, input: &Value) -> Result<String, String> {
    let args = input;
    match name {
        "local_shell" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            if command.trim().is_empty() {
                return Err("command 不能为空".to_string());
            }
            let timeout = args.get("timeout_secs").and_then(Value::as_u64).unwrap_or(0);
            let local = state.local.clone();
            let command = command.to_string();
            futures::executor::block_on(local.shell(&command, timeout))
        }
        "local_fs_read" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let offset = args.get("offset").and_then(Value::as_u64).map(|v| v as usize);
            let limit = args.get("limit").and_then(Value::as_u64).map(|v| v as usize);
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
            let all = args.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
            state.local.fs_edit(path, old, new, all)
        }
        "local_fs_list" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
            let recursive = args.get("recursive").and_then(Value::as_bool).unwrap_or(false);
            let max_depth = args.get("max_depth").and_then(Value::as_u64).map(|v| v as usize);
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
            let recursive = args.get("recursive").and_then(Value::as_bool).unwrap_or(false);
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
            let offset = input.get("offset").and_then(Value::as_u64).map(|v| v as usize);
            let limit = input.get("limit").and_then(Value::as_u64).map(|v| v as usize);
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
            let tools = enabled_tools(&config.tools);
            Ok(json!({
                "workspace_root": state.workspace_root.display().to_string(),
                "archive_threshold": config.archive_threshold,
                "tools": tools,
                "policy_active": config.policy.active,
            })
            .to_string())
        }
        "settings_set" => {
            let mut config = state.config_snapshot();
            if let Some(tools) = input.get("tools").and_then(Value::as_object) {
                for (key, value) in tools {
                    if let Some(flag) = value.as_bool() {
                        config.tools.insert(key.clone(), flag);
                    }
                }
            }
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
            let name = input.get("name").and_then(Value::as_str).unwrap_or("").trim();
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
            let source = input.get("from").and_then(Value::as_str).unwrap_or(&config.policy.active);
            if let Some(source_set) = config.policy.sets.get(source) {
                set = source_set.clone();
            }
            if let Some(overrides) = input.get("tools").and_then(Value::as_object) {
                for (key, value) in overrides {
                    if let Ok(policy) = serde_json::from_value::<crate::policy::PolicyValue>(value.clone()) {
                        set.insert(key.clone(), policy);
                    }
                }
            }
            config.policy.sets.insert(name.to_string(), set);
            // 模型只能新建策略集，不能自己应用：`active` 保持原样。
            state.save_config(config)?;
            Ok(json!({"created": name, "note": "已保存，需用户在顶栏下拉里切换到它才生效"}).to_string())
        }
        other => Err(format!("未知的设置工具：{other}")),
    }
}
