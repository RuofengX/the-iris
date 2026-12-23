//! app 自己的配置：数据目录、策略集、工具开关、界面偏好。
//!
//! 存 `<数据目录>/config.json`（不含任何密钥）；数据目录默认
//! `<XDG_DATA_HOME>/iris-app/`，可用 `IRIS_APP_DATA_DIR` 覆盖。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::policy::PolicyConfig;

/// 应用配置（`config.json`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// 配置文件结构版本（当前 2：内置策略补入上游写工具默认审查项）。
    #[serde(default = "legacy_version")]
    pub version: u32,
    /// 策略配置：工具的三元状态（开 / 审查 / 关）也在 `policy` 里。
    pub policy: PolicyConfig,
    /// 本机层工作目录的根（默认 `<数据目录>/workspace/`）。
    pub workspace_root: String,
    /// 自动归档阈值（模型窗口的百分比，1-99）。
    pub archive_threshold: u8,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            policy: PolicyConfig::default(),
            workspace_root: String::new(),
            archive_threshold: 80,
        }
    }
}

/// 数据目录。
pub fn data_dir() -> PathBuf {
    if let Some(raw) = std::env::var_os("IRIS_APP_DATA_DIR") {
        let text = raw.to_string_lossy().trim().to_string();
        if !text.is_empty() {
            return core::config::expand_home(&text);
        }
    }
    let base = std::env::var("XDG_DATA_HOME")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_default();
            PathBuf::from(home).join(".local/share")
        });
    base.join("iris-app")
}

/// 读 `config.json`；不存在或坏文件时退回默认值（并写回一份正常的）。
const CONFIG_VERSION: u32 = 2;

fn legacy_version() -> u32 {
    0
}

pub fn load(dir: &Path) -> AppConfig {
    let path = dir.join("config.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let mut parsed: AppConfig = serde_json::from_str(&text).unwrap_or_default();
            if parsed.version < CONFIG_VERSION {
                parsed.policy.upgrade_builtin_entries();
                parsed.version = CONFIG_VERSION;
                let _ = save(dir, &parsed);
            }
            parsed
        }
        Err(_) => AppConfig::default(),
    }
}

/// 写 `config.json`（先写临时文件再改名）。
pub fn save(dir: &Path, config: &AppConfig) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("config.json");
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(config)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn legacy_config_migrates_without_overwriting_explicit_choices() {
        let dir = std::env::temp_dir().join(format!("iris-cfg-mig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), r#"{"policy":{"active":"standard","sets":{"standard":{"*":"allow","skill_write":"allow"}}},"archive_threshold":70}"#).unwrap();
        let cfg = super::load(&dir);
        assert_eq!((cfg.version, cfg.archive_threshold), (2, 70));
        assert_eq!(cfg.policy.value_for("skill_write"), crate::policy::PolicyValue::Allow);
        assert_eq!(cfg.policy.value_for("skill_delete"), crate::policy::PolicyValue::Ask);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
