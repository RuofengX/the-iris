//! 策略集：逐工具 `allow / ask / off`（开 / 审查 / 关），四套预设 + 用户自定义。
//!
//! 工具名就是模型看到的最终工具名（`local_shell`、`shell`、`memory_write`、
//! `sandbox_create`、`settings_set`、`policy_create`、`skills_list`、`list_graphs`…）。
//! 未列出的工具按 `"*"` 默认值处理。`off` 的工具不交给模型（不出现在
//! `tools/list` 里）；旧配置里的 `deny` 读成 `off`。
//!
//! 沙箱工具（`shell`、`fs_*`、`sandbox_*`）默认放行是明确产品决策：连接器不做容器隔离，
//! 默认 `allow` 让模型开箱即用，用户可在策略集里自行改为 `ask`/`off`。模型可以 `policy_create`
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
    sets.insert("strict".to_string(), with_ui_defaults(strict(), "strict"));
    sets.insert(
        "standard".to_string(),
        with_ui_defaults(standard(), "standard"),
    );
    sets.insert(
        "relaxed".to_string(),
        with_ui_defaults(relaxed(), "relaxed"),
    );
    sets.insert("open".to_string(), with_ui_defaults(open(), "open"));
    sets
}

/// 界面工具预设默认：`ui_get` 全放行，`ui_update` 仅严格模式审查，其余放行。
fn with_ui_defaults(
    mut set: BTreeMap<String, PolicyValue>,
    preset: &str,
) -> BTreeMap<String, PolicyValue> {
    use PolicyValue::*;
    set.insert("ui_get".to_string(), Allow);
    set.insert(
        "ui_update".to_string(),
        if preset == "strict" { Ask } else { Allow },
    );
    set
}

fn set(entries: &[(&str, PolicyValue)]) -> BTreeMap<String, PolicyValue> {
    entries
        .iter()
        .map(|(name, value)| (name.to_string(), *value))
        .collect()
}

/// 18 个浏览器工具名（`docs/prd/browser.md` 5.1，按预设写入策略集）。
pub const BROWSER_TOOLS: &[&str] = &[
    "browser_open",
    "browser_list",
    "browser_close",
    "browser_focus",
    "browser_tabs",
    "browser_open_tab",
    "browser_switch_tab",
    "browser_close_tab",
    "browser_goto",
    "browser_read",
    "browser_click",
    "browser_type",
    "browser_press",
    "browser_screenshot",
    "browser_save",
    "browser_handoff",
    "browser_fill_password",
    "browser_cdp",
];

/// 卡片管理工具（`card_*`）的默认策略：读默认开，写默认审查。
const CARD_TOOLS: &[(&str, PolicyValue)] = &[
    ("card_list", PolicyValue::Allow),
    ("card_get", PolicyValue::Allow),
    ("card_create", PolicyValue::Ask),
    ("card_update", PolicyValue::Ask),
    ("card_delete", PolicyValue::Ask),
];

fn with_card_ask(mut set: BTreeMap<String, PolicyValue>) -> BTreeMap<String, PolicyValue> {
    for (name, value) in CARD_TOOLS {
        set.insert((*name).to_string(), *value);
    }
    set
}

/// 按 `browser.md` 5.1 把浏览器工具默认值写进预设。
fn with_browser_defaults(
    mut set: BTreeMap<String, PolicyValue>,
    preset: &str,
) -> BTreeMap<String, PolicyValue> {
    use PolicyValue::*;
    for name in BROWSER_TOOLS {
        let value = match (preset, *name) {
            (_, "browser_cdp") => Off,
            ("open", _) => Allow,
            (_, "browser_fill_password") => Ask,
            ("strict", "browser_click" | "browser_type" | "browser_press" | "browser_goto") => Ask,
            _ => Allow,
        };
        set.insert((*name).to_string(), value);
    }
    set
}

fn strict() -> BTreeMap<String, PolicyValue> {
    use PolicyValue::*;
    with_browser_defaults(
        with_card_ask(with_upstream_ask(set(&[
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
        ]))),
        "strict",
    )
}

/// 外部组件（技能库、知识图谱）的写/删工具清单：在 `standard` 与 `strict` 默认策略下
/// 都需要用户审批（`ask`）；沙箱容器内的 `shell`/`fs_*` 仍保持默认放行。
pub const UPSTREAM_WRITE_TOOLS: &[&str] = &[
    "skill_create",
    "skill_write",
    "skill_write_file",
    "skill_delete",
    "create_graph",
    "delete_graph",
    "add_agent",
    "add_node",
    "link_nodes",
    "write_entry",
    "claim_node",
    "submit_node",
    "fail_node",
    "cancel_node",
    "retry_node",
    "supersede_node",
    "revise_node",
    "accept_graph",
    "finish_graph",
    "run_graph",
    "pause_graph",
    "step_graph",
    "write_experience",
    "verify_experience",
    "expand_method",
    "export_replay",
    "create_method",
    "add_method_node",
    "link_method_nodes",
    "update_method_status",
];

fn with_upstream_ask(mut set: BTreeMap<String, PolicyValue>) -> BTreeMap<String, PolicyValue> {
    for name in UPSTREAM_WRITE_TOOLS {
        set.insert((*name).to_string(), PolicyValue::Ask);
    }
    set
}

fn standard() -> BTreeMap<String, PolicyValue> {
    use PolicyValue::*;
    with_browser_defaults(
        with_card_ask(with_upstream_ask(set(&[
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
        ]))),
        "standard",
    )
}

fn relaxed() -> BTreeMap<String, PolicyValue> {
    use PolicyValue::*;
    with_browser_defaults(
        with_card_ask(set(&[
            ("*", Allow),
            ("settings_get", Allow),
            ("settings_set", Ask),
            ("policy_create", Allow),
        ])),
        "relaxed",
    )
}

fn open() -> BTreeMap<String, PolicyValue> {
    with_browser_defaults(with_card_ask(set(&[("*", PolicyValue::Allow)])), "open")
}

impl PolicyConfig {
    /// 配置版本升级时把内置预设里新增的工具键补进已有同名策略集（只补缺失键，
    /// 不覆盖用户对某个工具的显式设置）；缺失的内置策略集整体补上。
    /// 返回是否发生了变更。
    pub fn upgrade_builtin_entries(&mut self) -> bool {
        let mut changed = false;
        for (name, builtin) in builtin_sets() {
            match self.sets.get_mut(&name) {
                Some(existing) => {
                    for (key, value) in builtin {
                        if let std::collections::btree_map::Entry::Vacant(entry) =
                            existing.entry(key)
                        {
                            entry.insert(value);
                            changed = true;
                        }
                    }
                }
                None => {
                    self.sets.insert(name, builtin);
                    changed = true;
                }
            }
        }
        changed
    }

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

#[cfg(test)]
mod tests {
    use super::{PolicyConfig, PolicyValue, UPSTREAM_WRITE_TOOLS};
    use std::collections::BTreeMap;

    #[test]
    fn upstream_writes_ask_and_sandbox_allowed() {
        assert_eq!(UPSTREAM_WRITE_TOOLS.len(), 30);
        let standard = PolicyConfig::default();
        for name in UPSTREAM_WRITE_TOOLS {
            assert_eq!(standard.value_for(name), PolicyValue::Ask);
        }
        for name in [
            "shell",
            "fs_read",
            "sandbox_list",
            "skills_list",
            "skill_load",
            "list_graphs",
            "policy_create",
        ] {
            assert_eq!(standard.value_for(name), PolicyValue::Allow, "{name}");
        }
        assert_eq!(standard.value_for("local_shell"), PolicyValue::Ask);
        let strict = PolicyConfig {
            active: "strict".into(),
            ..standard.clone()
        };
        for name in UPSTREAM_WRITE_TOOLS {
            assert_eq!(strict.value_for(name), PolicyValue::Ask);
        }
        assert_eq!(strict.value_for("local_shell"), PolicyValue::Off);
    }

    #[test]
    fn upgrade_fills_only_missing_keys() {
        let mut cfg = PolicyConfig {
            active: "standard".into(),
            sets: BTreeMap::from([(
                "standard".into(),
                BTreeMap::from([
                    ("*".into(), PolicyValue::Allow),
                    ("skill_write".into(), PolicyValue::Allow),
                ]),
            )]),
        };
        assert!(cfg.upgrade_builtin_entries());
        assert_eq!(cfg.value_for("skill_write"), PolicyValue::Allow);
        assert_eq!(cfg.value_for("skill_delete"), PolicyValue::Ask);
        assert!(cfg.sets.contains_key("open") && !cfg.upgrade_builtin_entries());
    }

    #[test]
    fn ui_工具预设默认与迁移只补缺失键() {
        let mut cfg = PolicyConfig {
            active: "strict".into(),
            sets: BTreeMap::from([(
                "strict".into(),
                BTreeMap::from([
                    ("*".into(), PolicyValue::Allow),
                    ("ui_get".into(), PolicyValue::Off),
                ]),
            )]),
        };
        assert!(cfg.upgrade_builtin_entries());
        assert_eq!(
            cfg.value_for("ui_get"),
            PolicyValue::Off,
            "用户显式设置不覆盖"
        );
        assert_eq!(cfg.value_for("ui_update"), PolicyValue::Ask);

        for preset in ["standard", "relaxed", "open"] {
            cfg.sets = super::builtin_sets();
            cfg.active = preset.to_string();
            assert_eq!(cfg.value_for("ui_get"), PolicyValue::Allow);
            assert_eq!(cfg.value_for("ui_update"), PolicyValue::Allow, "{preset}");
        }
    }
}
