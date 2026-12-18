//! 应用设置（不含任何密钥）：保存到用户配置目录的 `settings.json`。
//!
//! 设置只留普通人需要填的几项：容器引擎（一个输入框：命令或引擎地址）、模型名与
//! 接口地址（密钥只写不读）、界面主题与 WSL2 工具选项。infer / boxes / khala 都跑在
//! iris-app 进程里，没有地址、端口或「连接方式」可配。

use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

/// 模型提供方的非敏感配置。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    /// 模型名。
    pub model: String,
    /// OpenAI 兼容接口地址（填到 `/v1`）；空用官方地址。
    pub base_url: String,
}

/// 容器引擎的输入：命令（`docker`、`podman`、`wsl -d iris-app -u iris podman`）或
/// 引擎地址（`unix://...`、`npipe://...`）；留空自动探测。
///
/// 用户在设置里只填一个字段，程序按内容分到两种接线：看起来像地址就直连引擎，
/// 否则当做命令调。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerEngine {
    /// 用户填的原文；留空表示自动探测。
    pub value: String,
}

impl Default for ContainerEngine {
    fn default() -> Self {
        Self {
            value: String::new(),
        }
    }
}

impl ContainerEngine {
    /// 填的是不是引擎地址（`unix://`、`npipe://`、`ssh://` 或绝对路径）。
    pub fn looks_like_address(&self) -> bool {
        let raw = self.value.trim();
        raw.starts_with("unix://")
            || raw.starts_with("npipe://")
            || raw.starts_with("ssh://")
            || raw.starts_with('/')
    }

    /// 命令形式的引擎（地址形式或自动探测时返回 `None`）。
    pub fn command(&self) -> Option<&str> {
        let raw = self.value.trim();
        (!raw.is_empty() && !self.looks_like_address()).then_some(raw)
    }

    /// 自动探测时依次尝试的命令（docker 优先，然后 podman）。
    pub fn candidates(&self) -> Vec<String> {
        match self.command() {
            Some(command) => vec![command.to_string()],
            None => vec!["docker".to_string(), "podman".to_string()],
        }
    }
}

/// WSL2 工具选项（不含密钥）。
///
/// 这是与沙盒无关的独立小工具：在新系统里联网部署 WSL2 + AlmaLinux 10 +
/// podman，装好后把容器引擎填成 `wsl -d <发行版> -u iris podman`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WslDeployConfig {
    /// 部署到哪条 WSL 发行版（默认 `iris-app`）。
    pub distro: String,
}

impl Default for WslDeployConfig {
    fn default() -> Self {
        Self {
            distro: "iris-app".to_string(),
        }
    }
}

/// 界面主题选择。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeChoice {
    /// 跟随系统。
    #[default]
    System,
    /// 亮色。
    Light,
    /// 暗色。
    Dark,
}

/// 应用全部持久化设置。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// 容器引擎。
    pub engine: ContainerEngine,
    /// 模型提供方（非敏感部分）。
    pub provider: ProviderConfig,
    /// 主题。
    pub theme: ThemeChoice,
    /// 上次使用的智能体 id。
    pub last_agent: Option<String>,
    /// 是否允许模型在本机执行 shell 命令（默认关闭；高风险）。
    pub local_shell: bool,
    /// WSL2 工具选项。
    pub wsl_deploy: WslDeployConfig,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            engine: ContainerEngine::default(),
            provider: ProviderConfig::default(),
            theme: ThemeChoice::System,
            last_agent: None,
            local_shell: false,
            wsl_deploy: WslDeployConfig::default(),
        }
    }
}

/// 数据目录：可用 `IRIS_APP_DATA_DIR` 覆盖（便携部署与测试）。
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("IRIS_APP_DATA_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    project_dirs()
        .map(|dirs| dirs.data_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".iris-app"))
}

/// 设置文件默认路径（在数据目录里，与历史会话同目录）。
pub fn default_settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

fn project_dirs() -> Option<ProjectDirs> {
    ProjectDirs::from("io", "the-iris", "iris-app")
}

/// `settings.json` 的读写。
#[derive(Clone, Debug)]
pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    /// 指定路径的设置存储。
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// 默认位置的设置存储。
    pub fn default_location() -> Self {
        Self::new(default_settings_path())
    }

    /// 设置文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 读取设置；文件不存在或解析失败时返回默认值（不覆盖坏文件）。
    pub fn load(&self) -> Settings {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Settings::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    /// 保存设置（pretty JSON，自动建父目录）。
    pub fn save(&self, settings: &Settings) -> Result<(), String> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建设置目录 {} 失败：{error}", parent.display()))?;
        }
        let text = serde_json::to_string_pretty(settings)
            .map_err(|error| format!("序列化设置失败：{error}"))?;
        std::fs::write(&self.path, text)
            .map_err(|error| format!("写入设置文件 {} 失败：{error}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "iris-app-settings-{}-{label}-{}",
            std::process::id(),
            unique()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn unique() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
    }

    #[test]
    fn 默认设置不包含任何密钥字段() {
        let settings = Settings::default();
        assert_eq!(settings.engine.value, "");
        assert_eq!(settings.wsl_deploy.distro, "iris-app");
        let text = serde_json::to_string(&settings).unwrap();
        assert!(!text.contains("api_key"));
        assert!(!text.contains("token\""));
    }

    #[test]
    fn 设置可往返并且未知字段忽略() {
        let dir = temp_dir("roundtrip");
        let store = SettingsStore::new(dir.join("settings.json"));
        let mut settings = Settings::default();
        settings.provider.model = "gpt-4o-mini".to_string();
        settings.theme = ThemeChoice::Dark;
        settings.engine.value = "npipe:////./pipe/docker_engine".to_string();
        store.save(&settings).unwrap();
        assert_eq!(store.load(), settings);

        std::fs::write(store.path(), r#"{"theme":"light","unknown_field":123}"#).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.theme, ThemeChoice::Light);
        assert_eq!(loaded.engine.value, "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 坏文件回退默认值不覆盖() {
        let dir = temp_dir("broken");
        let store = SettingsStore::new(dir.join("settings.json"));
        std::fs::write(store.path(), "not json").unwrap();
        assert_eq!(store.load(), Settings::default());
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), "not json");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 容器引擎按填写内容分成命令与地址() {
        // 留空：自动探测 docker、podman。
        let auto = ContainerEngine::default();
        assert!(!auto.looks_like_address());
        assert_eq!(auto.command(), None);
        assert_eq!(
            auto.candidates(),
            vec!["docker".to_string(), "podman".to_string()]
        );

        // 命令。
        let cli = ContainerEngine {
            value: "wsl -d iris-app -u iris podman".to_string(),
        };
        assert!(!cli.looks_like_address());
        assert_eq!(cli.command(), Some("wsl -d iris-app -u iris podman"));
        assert_eq!(cli.candidates(), vec!["wsl -d iris-app -u iris podman"]);

        // 地址。
        for address in [
            "unix:///var/run/docker.sock",
            "npipe:////./pipe/docker_engine",
            "ssh://user@host:22",
            "/var/run/docker.sock",
        ] {
            let engine = ContainerEngine {
                value: address.to_string(),
            };
            assert!(engine.looks_like_address(), "应识别为地址：{address}");
            assert_eq!(engine.command(), None);
        }
    }

    #[test]
    fn 容器引擎能往返且不含密钥值() {
        let dir = temp_dir("boxes-engine");
        let store = SettingsStore::new(dir.join("settings.json"));
        for value in [
            "unix:///var/run/docker.sock",
            "wsl -d iris-app -u iris podman",
            "",
        ] {
            let settings = Settings {
                engine: ContainerEngine {
                    value: value.to_string(),
                },
                ..Settings::default()
            };
            store.save(&settings).unwrap();
            assert_eq!(store.load().engine.value, value);
            let text = std::fs::read_to_string(store.path()).unwrap();
            assert!(
                !text.contains("api_key"),
                "设置文件不应包含密钥字段：{text}"
            );
        }
        // 只有 theme 的旧设置仍能读，其余用默认值。
        std::fs::write(store.path(), r#"{"theme":"dark"}"#).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.engine.value, "");
        assert_eq!(loaded.theme, ThemeChoice::Dark);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
