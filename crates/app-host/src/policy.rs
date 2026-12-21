//! 策略集：逐工具 `allow / ask / off`（开 / 审查 / 关），四套预设 + 用户自定义。
//!
//! 工具名就是模型看到的最终工具名（`local_shell`、`shell`、`memory_write`、
//! `sandbox_create`、`settings_set`、`policy_create`、`skills_list`、`list_graphs`…）。
//! 未列出的工具按 `"*"` 默认值处理。`off` 的工具不交给模型（不出现在
//! `tools/list` 里）；旧配置里的 `deny` 读成 `off`。模型可以 `policy_create`
//! 新建策略集，但不能把 `active` 改成它——应用与否由用户在工具弹窗里选。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 单个工具的策略值（开 / 审查 / 关）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PolicyValue {
    /// 开：直接执行。
    Allow,
    /// 审查：弹审批卡片等用户决定。
    Ask,
    /// 关：不给模型（不出现在 `tools/list`），调用也会被拒。
    #[serde(alias = "deny")]
    Off,
}

/// 策略配置：当前生效的策略集名 + 所有策略集定义。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PolicyConfig {
    /// 当前生效的策略集名。
    pub active: String,
    /// 策略集名 → 工具名 → 策略值。
    pub sets: BTreeMap<String, BTreeMap<String, PolicyValue>>,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        let sets = builtin_sets();
        Self {
            active: "standard".to_string(),
            sets,
        }
    }
}

/// 四套预设：严格、标准、宽松、全放行。
pub fn builtin_sets() -> BTreeMap<String, BTreeMap<String, PolicyValue>> {
    let mut sets = BTreeMap::new();
    sets.insert("strict".to_string(), strict());
    sets.insert("standard".to_string(), standard());
    sets.insert("relaxed".to_string(), relaxed());
    sets.insert("open".to_string(), open());
    sets
}

fn set(entries: &[(&str, PolicyValue)]) -> BTreeMap<String, PolicyValue> {
    entries
        .iter()
        .map(|(name, value)| (name.to_string(), *value))
        .collect()
}

fn strict() -> BTreeMap<String, PolicyValue> {
    use PolicyValue::*;
    set(&[
        ("*", Allow),
        ("local_shell", Off),
        ("local_fs_write", Off),
        ("local_fs_edit", Off),
        ("local_fs_mkdir", Off),
        ("local_fs_remove", Off),
        ("local_fs_read", Ask),
        ("local_fs_list", Ask),
        ("local_fs_stat", Ask),
        ("settings_get", Allow),
        ("settings_set", Off),
        ("policy_list", Allow),
        ("policy_get", Allow),
        ("policy_create", Off),
    ])
}

fn standard() -> BTreeMap<String, PolicyValue> {
    use PolicyValue::*;
    set(&[
        ("*", Allow),
        ("local_shell", Ask),
        ("local_fs_read", Ask),
        ("local_fs_list", Ask),
        ("local_fs_stat", Ask),
        ("local_fs_write", Ask),
        ("local_fs_edit", Ask),
        ("local_fs_mkdir", Ask),
        ("local_fs_remove", Ask),
        ("settings_get", Allow),
        ("settings_set", Ask),
        ("policy_list", Allow),
        ("policy_get", Allow),
        ("policy_create", Allow),
    ])
}

fn relaxed() -> BTreeMap<String, PolicyValue> {
    use PolicyValue::*;
    set(&[
        ("*", Allow),
        ("settings_get", Allow),
        ("settings_set", Ask),
        ("policy_create", Allow),
    ])
}

fn open() -> BTreeMap<String, PolicyValue> {
    set(&[("*", PolicyValue::Allow)])
}

impl PolicyConfig {
    /// 查某个工具在当前策略集下的策略值。
    pub fn value_for(&self, tool: &str) -> PolicyValue {
        let set = self
            .sets
            .get(&self.active)
            .or_else(|| self.sets.get("standard"));
        let Some(set) = set else {
            return PolicyValue::Allow;
        };
        set.get(tool)
            .copied()
            .or_else(|| set.get("*").copied())
            .unwrap_or(PolicyValue::Allow)
    }
}
