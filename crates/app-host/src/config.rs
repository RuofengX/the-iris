//! app 自己的配置：数据目录、策略集、工具开关、界面偏好。
//!
//! 存 `<数据目录>/config.json`（不含任何密钥）；数据目录默认
//! `<XDG_DATA_HOME>/iris-app/`，可用 `IRIS_APP_DATA_DIR` 覆盖。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::policy::PolicyConfig;

/// 应用配置（`config.json`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// 策略配置。
    pub policy: PolicyConfig,
    /// 工具开关：工具名 → 是否在本轮启用。缺省按分组默认值。
    pub tools: BTreeMap<String, bool>,
    /// 本机层工作目录的根（默认 `<数据目录>/workspace/`）。
    pub workspace_root: String,
    /// 自动归档阈值（模型窗口的百分比，1-99）。
    pub archive_threshold: u8,
    /// 是否在会话里显示模型的思考过程（`reasoning` 片段）。
    pub show_reasoning: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            policy: PolicyConfig::default(),
            tools: BTreeMap::new(),
            workspace_root: String::new(),
            archive_threshold: 80,
            show_reasoning: true,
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
pub fn load(dir: &Path) -> AppConfig {
    let path = dir.join("config.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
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
