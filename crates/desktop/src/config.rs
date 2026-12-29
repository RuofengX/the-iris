//! app 自己的配置：数据目录、策略集、工具开关、界面偏好。
//!
//! 存 `<数据目录>/config.json`（不含任何密钥）；数据目录默认取系统本地应用数据目录
//! （Windows `%LOCALAPPDATA%`、macOS `~/Library/Application Support`、Linux `XDG_DATA_HOME` 或
//! `~/.local/share`）下的 `iris-app/`，可用 `IRIS_APP_DATA_DIR` 覆盖。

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
    /// 主工作台对应的会话 id（`GET /api/workspace` 确定并持久化）。
    #[serde(default)]
    pub workspace_main_conversation_id: Option<String>,
    /// 底层上下文折叠配置（`PUT /api/workspace/compact` 修改）。
    pub compact: core::compact::CompactConfig,
    /// 对端配对与 HTTPS 监听配置。
    pub peer: PeerSection,
    /// 浏览器 MCP 配置（默认值即可工作，见 `docs/prd/browser.md`）。
    pub browser: BrowserSection,
}

/// 对端配置节。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerSection {
    /// 是否开启对端 HTTPS 监听。
    pub enabled: bool,
    /// 对端 HTTPS 监听地址。
    pub listen: String,
    /// 显式公网/对内基址（空表示自动）。
    pub public_url: String,
    /// 设备名（空表示系统主机名）。
    pub name: String,
    /// 局域网免配对码直接配对开关（`/api/peers/open-pairing` 改它）。
    pub open_pairing: bool,
}

impl Default for PeerSection {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: "127.0.0.1:47620".to_string(),
            public_url: String::new(),
            name: String::new(),
            open_pairing: false,
        }
    }
}

/// 浏览器配置节。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserSection {
    /// Chromium 兼容浏览器可执行文件绝对路径（空表示自动解析 Chrome/Chromium）。
    pub executable: String,
    /// 等待浏览器 DevTools 端口就绪的超时秒数（安全审计注入环境可调大）。
    pub startup_timeout_secs: u64,
    /// 新实例是否默认无头。
    pub default_headless: bool,
    /// 允许加载的 PKCS#11 模块路径。
    pub pkcs11_modules: Vec<String>,
    /// 允许使用摄像头的来源（origin 列表）。
    pub camera_allowed_origins: Vec<String>,
}

impl Default for BrowserSection {
    fn default() -> Self {
        Self {
            executable: String::new(),
            startup_timeout_secs: 60,
            default_headless: false,
            pkcs11_modules: Vec::new(),
            camera_allowed_origins: Vec::new(),
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            policy: PolicyConfig::default(),
            workspace_root: String::new(),
            workspace_main_conversation_id: None,
            compact: core::compact::CompactConfig::default(),
            peer: PeerSection::default(),
            browser: BrowserSection::default(),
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
    let base = dirs::data_local_dir()
        .or_else(|| {
            let home = std::env::var_os("HOME").filter(|value| !value.is_empty())?;
            Some(PathBuf::from(home).join(".local/share"))
        })
        .unwrap_or_else(std::env::temp_dir);
    base.join("iris-app")
}

/// 读 `config.json`；不存在或坏文件时退回默认值（并写回一份正常的）。
const CONFIG_VERSION: u32 = 3;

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
        // 旧配置里的 archive_threshold 已被移除（折叠取代旧阈值归档），读入时忽略不报错。
        std::fs::write(
            dir.join("config.json"),
            r#"{"policy":{"active":"standard","sets":{"standard":{"*":"allow","skill_write":"allow"}}},"archive_threshold":70}"#,
        )
        .unwrap();
        let cfg = super::load(&dir);
        assert_eq!(cfg.version, 3);
        assert_eq!(
            cfg.policy.value_for("skill_write"),
            crate::policy::PolicyValue::Allow
        );
        assert_eq!(
            cfg.policy.value_for("skill_delete"),
            crate::policy::PolicyValue::Ask
        );
        assert!(cfg.compact.enabled, "折叠默认开启");
        assert_eq!(cfg.peer.listen, "127.0.0.1:47620", "默认仅绑回环地址");
        assert_eq!(cfg.compact.model_context_limit, 128_000);
        assert_eq!(cfg.workspace_main_conversation_id, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 对端默认回环监听且尊重显式非回环配置() {
        assert_eq!(super::PeerSection::default().listen, "127.0.0.1:47620");
        let explicit: super::AppConfig =
            serde_json::from_str(r#"{"peer":{"listen":"0.0.0.0:47620"}}"#)
                .expect("解析显式监听地址");
        assert_eq!(explicit.peer.listen, "0.0.0.0:47620");
    }

    #[test]
    fn 配置能持久化主工作台会话与折叠配置() {
        let dir = std::env::temp_dir().join(format!("iris-cfg-compact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = super::AppConfig {
            workspace_main_conversation_id: Some("cv_main".to_string()),
            ..super::AppConfig::default()
        };
        cfg.compact.enabled = false;
        cfg.compact.model_context_limit = 64_000;
        super::save(&dir, &cfg).unwrap();
        let loaded = super::load(&dir);
        assert_eq!(
            loaded.workspace_main_conversation_id.as_deref(),
            Some("cv_main")
        );
        assert!(!loaded.compact.enabled);
        assert_eq!(loaded.compact.model_context_limit, 64_000);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
