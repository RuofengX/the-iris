//! 连接器模式的 boxes 配置：沙箱条目以 `command` 为唯一必填项。

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// 命令行规格：字符串（按 POSIX 规则切分）或参数数组。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CommandSpec {
    /// 字符串命令行，如 `"podman exec -i box"`。
    Str(String),
    /// 直接 argv 数组，如 `["podman", "exec", "-i", "box"]`。
    Argv(Vec<String>),
}

impl CommandSpec {
    /// 切分为 argv 并展开 `~` 路径前缀；拒绝空命令与控制字符。
    pub fn to_argv(&self) -> Result<Vec<String>, String> {
        let raw: Vec<String> = match self {
            Self::Str(s) => {
                shlex::split(s).ok_or_else(|| "命令行引号不配对，无法解析".to_string())?
            }
            Self::Argv(v) => v.clone(),
        };
        if raw.is_empty() || raw[0].trim().is_empty() {
            return Err("command 不能为空".to_string());
        }
        let mut out = Vec::with_capacity(raw.len());
        for mut item in raw {
            if item.chars().any(|c| c.is_control()) {
                return Err("command 参数不能包含控制字符或换行".to_string());
            }
            if item.starts_with('~') {
                item = shellexpand::tilde(&item).into_owned();
            } else if let Some((k, v)) = item.split_once('=')
                && v.starts_with('~')
            {
                item = format!("{k}={}", shellexpand::tilde(v));
            }
            out.push(item);
        }
        Ok(out)
    }

    /// 可读的命令行文本（列表展示用）。
    pub fn display(&self) -> String {
        match self {
            Self::Str(s) => s.clone(),
            Self::Argv(v) => v.join(" "),
        }
    }
}

impl From<&str> for CommandSpec {
    fn from(s: &str) -> Self {
        Self::Str(s.to_string())
    }
}

impl From<String> for CommandSpec {
    fn from(s: String) -> Self {
        Self::Str(s)
    }
}

impl From<Vec<String>> for CommandSpec {
    fn from(v: Vec<String>) -> Self {
        Self::Argv(v)
    }
}

/// 可选高级配置：自定义二进制复制命令模板（支持 `{local}` 与 `{remote}` 占位符）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyConfig {
    /// 上传模板（宿主 → 目标）：`{local}` 为本机源文件，`{remote}` 为目标路径。
    #[serde(default)]
    pub upload: Option<CommandSpec>,
    /// 下载模板（目标 → 宿主）：`{remote}` 为目标源路径，`{local}` 为本机目标临时路径。
    #[serde(default)]
    pub download: Option<CommandSpec>,
}

/// 单个沙箱配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxProfileConfig {
    /// 唯一必填连接命令行。
    pub command: CommandSpec,
    /// 可选高级项：目标内工作目录覆盖（默认用目标 shell 启动后的默认目录）。
    #[serde(default)]
    pub cwd: Option<String>,
    /// 可选高级项：自定义二进制复制模板。
    #[serde(default)]
    pub copy: Option<CopyConfig>,
}

/// `shell` 工具默认超时配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct ShellConfig {
    /// 默认超时秒数，0 表示不限。
    pub default_timeout_secs: u64,
}

/// boxes 连接器配置（全部字段有默认值）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 静态声明的沙箱表：沙箱名 → 配置（其中只有 `command` 必填）。
    pub sandboxes: HashMap<String, SandboxProfileConfig>,
    /// shell 默认超时。
    pub shell: ShellConfig,
    /// 宿主工作目录根（`fs_push`/`fs_pull` 的 `local_path` 默认根；桌面宿主会显式设置）。
    pub local_root: Option<PathBuf>,
    /// runtime 沙箱持久化目录（保存 `sandboxes.json`；为 `None` 时不落盘只存内存）。
    pub state_dir: Option<PathBuf>,
    /// 可选全局对端沙箱命令模板（支持 `{name}` 占位符替换为沙箱名）。
    pub peer_command_template: Option<CommandSpec>,
    /// 是否启用常驻元数据命令通道（默认 true；`IRIS_BOXES__PERSISTENT_SHELL=off` 可关）。
    pub persistent_shell: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            sandboxes: HashMap::new(),
            shell: ShellConfig::default(),
            local_root: None,
            state_dir: None,
            peer_command_template: None,
            persistent_shell: true,
        }
    }
}

impl Config {
    /// 从 `IRIS_BOXES__*` 环境变量读取连接器配置。
    pub fn load() -> Result<Self, String> {
        let mut cfg = Self::default();
        if let Ok(raw) = std::env::var("IRIS_BOXES__SANDBOXES") {
            cfg.sandboxes = serde_json::from_str(&raw)
                .map_err(|e| format!("IRIS_BOXES__SANDBOXES JSON 解析失败：{e}"))?;
        }
        if let Ok(v) = std::env::var("IRIS_BOXES__LOCAL_ROOT")
            && !v.trim().is_empty()
        {
            cfg.local_root = Some(PathBuf::from(v));
        }
        if let Ok(v) = std::env::var("IRIS_BOXES__STATE_DIR")
            && !v.trim().is_empty()
        {
            cfg.state_dir = Some(PathBuf::from(v));
        }
        if let Ok(v) = std::env::var("IRIS_BOXES__PERSISTENT_SHELL") {
            cfg.persistent_shell = !v.trim().eq_ignore_ascii_case("off") && v.trim() != "0";
        }
        if let Ok(v) = std::env::var("IRIS_BOXES__PEER_COMMAND_TEMPLATE")
            && !v.trim().is_empty()
        {
            cfg.peer_command_template = Some(CommandSpec::Str(v));
        }
        if let Ok(v) = std::env::var("IRIS_BOXES__DEFAULT_TIMEOUT_SECS")
            && let Ok(secs) = v.trim().parse::<u64>()
        {
            cfg.shell.default_timeout_secs = secs;
        }
        // 迁移提醒：旧引擎/镜像配置不再生效。
        for legacy in [
            "IRIS_BOXES__ENGINE_ENDPOINT",
            "IRIS_BOXES__ENGINE_CLI",
            "IRIS_BOXES__IMAGE",
            "IRIS_BOXES__IMAGE_ARCHIVE",
            "IRIS_BOXES__TENANTS",
        ] {
            if std::env::var(legacy).is_ok() {
                eprintln!(
                    "boxes 提示：{legacy} 属于旧的容器引擎模式，现已改为按 command 连接目标沙箱，该变量不再使用"
                );
            }
        }
        cfg.validate()?;
        Ok(cfg)
    }

    /// 校验沙箱名与命令合法性。
    pub fn validate(&self) -> Result<(), String> {
        for (name, entry) in &self.sandboxes {
            crate::tenant::validate_tenant(name)?;
            crate::probe::normalize_command_argv(entry.command.to_argv()?)?;
        }
        if let Some(tpl) = &self.peer_command_template {
            tpl.to_argv()?;
        }
        Ok(())
    }
}
