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
            "写文本文件：默认写本机工作目录相对路径；也可传寻址路径 local/<路径>（宿主工作目录）或 sandbox/<沙箱名>/<路径>（写入指定沙箱默认工作目录）",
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
            "读当前应用设置（当前策略集、工作目录与只读 ui_mode / ui_style）",
            json!({"type": "object", "additionalProperties": false, "properties": {}}),
        ),
        (
            "settings_set",
            "改应用设置（当前没有可通过工具修改的设置；界面主题只能在设置界面人工切换）",
            json!({"type": "object", "additionalProperties": false, "properties": {}}),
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
            "注册一个沙箱连接（只连接不创建容器）：name 为沙箱名，command 为进入该环境的命令行（如 `podman exec -i 容器名`、`ssh user@host`、本机 `bash`/`powershell`）。之后可在 shell / fs_* 的 sandbox 参数里传这个名字",
            json!({"type": "object", "properties": {"name": {"type": "string"}, "command": {"anyOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]}}, "required": ["name", "command"]}),
        ),
        (
            "sandbox_info",
            "查看某个沙箱的信息",
            json!({"type": "object", "properties": {"name": {"type": "string"}}}),
        ),
        (
            "sandbox_delete",
            "移除一个沙箱连接配置（default 不能删；只断开 Boxes 连接，不删除目标文件或容器）",
            json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}),
        ),
        (
            "card_list",
            "列出全部智能体卡片（敏感 MCP 凭据已抹去）",
            json!({"type": "object", "properties": {"include_mcp": {"type": "boolean"}}}),
        ),
        (
            "card_get",
            "读取一张智能体卡片的当前定义",
            json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]}),
        ),
        (
            "card_create",
            "新建一张智能体卡片（字段对齐 infer 卡片定义；icon 优先用内置图标 key：bot/cat/code/flask/palette/rocket/sparkles/pen 等，也可填 emoji）",
            json!({"type": "object", "properties": {"id": {"type": "string"}, "name": {"type": "string"}, "icon": {"type": "string", "description": "头像图标：内置图标 key（如 bot、cat、code、flask、palette、rocket、pen）或 emoji，留空用默认机器人图标"}, "description": {"type": "string"}, "system_prompt": {"type": "string"}, "model": {"type": "string"}, "temperature": {"type": "number"}, "shared": {"type": "boolean"}, "allow_delegate": {"type": "boolean"}, "allow_self": {"type": "boolean"}, "default": {"type": "boolean"}}, "required": ["id", "name"]}),
        ),
        (
            "card_update",
            "局部修改一张智能体卡片（patch 为 JSON 对象，可改 icon 头像、name、system_prompt 等；可带 revision 防并发覆盖）",
            json!({"type": "object", "properties": {"id": {"type": "string"}, "patch": {"type": "object"}, "revision": {"type": "number"}}, "required": ["id", "patch"]}),
        ),
        (
            "card_delete",
            "删除一张智能体卡片（默认卡 iris 不可删）",
            json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]}),
        ),
        (
            "render_ui",
            "生成式 UI 纯展示工具：把你自己编写的 HTML+CSS 卡片在对话流里渲染出来给用户看（不执行网络请求）。html 写语义化卡片内容（可带内联 <style>），宿主会自动套用 Iris 原生主题变量与紧凑基础类（.card/.row/.col/.grid/.metric/.badge/.btn 等）；沙箱禁联网，交互按钮可调用 irisCard.send('文本') 把指令作为用户可见消息发回当前对话。",
            json!({"type": "object", "additionalProperties": false, "properties": {"title": {"type": "string"}, "html": {"type": "string"}}, "required": ["html"]}),
        ),
        (
            "ui_get",
            "读取当前界面模式、二级 A2UI 风格、主工作区 revision 与组件树摘要（不含完整 dataModel）",
            json!({"type": "object", "additionalProperties": false, "properties": {"include_summary": {"type": "boolean"}}}),
        ),
        (
            "ui_update",
            "按 A2UI v1.0 增量消息修改主工作区（仅 A2UI 响应式模式下可用；携带 ui_get 读到的 expected_revision）",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["expected_revision", "messages"],
                "properties": {
                    "expected_revision": {"type": "integer", "minimum": 0},
                    "reason": {"type": "string", "maxLength": 200},
                    "messages": {"type": "array", "minItems": 1, "maxItems": 100, "items": {"type": "object"}}
                }
            }),
        ),
    ]
}

/// 仅供工具目录展示、不在宿主聚合 MCP 里提供的工具（由其他模块提供）。
///
/// `browser_*` 由 `/api/browser/mcp` 提供，`delegate`/`agent_list` 是 infer
/// 原生工具；这里列出只为设置弹窗能展示并配置它们的策略。
fn catalog_only_specs() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        (
            "agent",
            "delegate",
            "委派给其他本地卡或已配对对端卡执行子任务",
        ),
        (
            "agent",
            "agent_list",
            "列出当前可委派的本地卡与已配对远端卡",
        ),
        (
            "browser",
            "browser_open",
            "打开一个主机浏览器实例并返回 instance_id",
        ),
        ("browser", "browser_list", "列出当前会话可用的浏览器实例"),
        ("browser", "browser_close", "关闭一个浏览器实例"),
        ("browser", "browser_focus", "把浏览器实例切到前台"),
        ("browser", "browser_tabs", "列出实例的标签页"),
        ("browser", "browser_open_tab", "在实例里新建标签页"),
        ("browser", "browser_switch_tab", "切换活动标签页"),
        ("browser", "browser_close_tab", "关闭标签页"),
        ("browser", "browser_goto", "导航到指定地址"),
        ("browser", "browser_read", "读取当前页面文本与可操作元素"),
        ("browser", "browser_click", "点击页面元素或坐标"),
        ("browser", "browser_type", "向页面输入框输入文本"),
        ("browser", "browser_press", "发送按键或组合键"),
        ("browser", "browser_screenshot", "截取网页画面"),
        (
            "browser",
            "browser_handoff",
            "把浏览器解锁交给用户处理弹窗/验证",
        ),
        (
            "browser",
            "browser_fill_password",
            "从密码库代填登录密码（默认需审批）",
        ),
        ("browser", "browser_cdp", "受限 CDP 直通（默认关闭）"),
    ]
}

/// 只在目录里出现的名字：不在宿主聚合 MCP 的 `tools/list` 里返回。
pub fn catalog_only_names() -> Vec<&'static str> {
    catalog_only_specs()
        .into_iter()
        .map(|(_, name, _)| name)
        .collect()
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
    if name.starts_with("card_") {
        return "card";
    }
    if name.starts_with("ui_") {
        return "ui";
    }
    if name.starts_with("browser_") {
        return "browser";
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
    for (group, name, description) in catalog_only_specs() {
        entries.push(ToolEntry {
            group,
            name: name.to_string(),
            description: description.to_string(),
        });
    }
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
        "card" => 5,
        "browser" => 6,
        "settings" => 7,
        "ui" => 8,
        _ => 9,
    }
}

/// 本轮实际交给模型的本机工具调用入口：宿主内置实现。
///
/// `cancel` 是该会话当前回合的取消令牌（取消后立即杀掉 `local_shell` 进程组）。
pub async fn call_local(
    state: &Arc<HostState>,
    name: &str,
    input: &Value,
    cancel: Option<core::Cancel>,
    scope: &crate::scope::ScopeSnapshot,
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
            local.shell(&command, timeout, cancel).await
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
            // 统一目录空间命名法：带显式前缀时写宿主或任意指定沙箱（本工具调用前已通过 local_fs_write 策略权限门控）；
            // 不带前缀保持原有本机工作目录相对路径语义。
            if path.trim_start().starts_with("local/") || path.trim_start().starts_with("sandbox/")
            {
                let trimmed = path.trim_start();
                if let Some(rest) = trimmed.strip_prefix("sandbox/") {
                    let tenant = rest.split('/').next().unwrap_or("");
                    crate::scope::check_tenant_allowed(scope, tenant)?;
                }
                let space = state.save_space();
                space
                    .write_file(trimmed, content.as_bytes())
                    .await
                    .map(|saved| format!("已写入 {}（{} 字节）", saved.logical_path, saved.size))
            } else {
                state.local.fs_write(path, content)
            }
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
                "policy_active": config.policy.active,
                "ui_mode": config.ui.mode.as_str(),
                "ui_style": config.ui.a2ui_style.as_str(),
            })
            .to_string())
        }
        "settings_set" => {
            // 当前没有可通过工具修改的设置；拒绝任何参数键（防止模型改 ui.mode 等）。
            let empty = input.as_object().is_some_and(|object| object.is_empty());
            if !empty {
                return Err("settings_set 当前不接受任何参数键（无工具可改设置）".to_string());
            }
            Ok("当前没有可通过工具修改的设置".to_string())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 内置界面工具恰好两个且分组与_schema_正确() {
        let specs = builtin_specs();
        let ui: Vec<_> = specs
            .iter()
            .filter(|(name, _, _)| name.starts_with("ui_"))
            .collect();
        assert_eq!(ui.len(), 2);
        assert_eq!(ui[0].0, "ui_get");
        assert_eq!(ui[1].0, "ui_update");
        assert_eq!(group_of("ui_get", None), "ui");
        assert_eq!(group_of("ui_update", None), "ui");

        let settings_set = specs.iter().find(|(n, _, _)| *n == "settings_set").unwrap();
        assert_eq!(settings_set.2["additionalProperties"], json!(false));
        assert_eq!(settings_set.2["properties"], json!({}));
        assert!(settings_set.1.contains("无") || settings_set.1.contains("没有"));
    }
}
