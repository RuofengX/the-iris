//! 应用设置（不含任何密钥）：保存到用户配置目录的 `settings.json`。
//!
//! 设置分四部分：boxes 沙盒引擎的接线方式（容器引擎套接字，或命令行——
//! 例如 `podman`、`docker`、`wsl -d iris -u iris podman`）、沙盒默认租户、模型
//! 提供方的非敏感字段（模型名/地址；密钥只以 write-only 形式送给后端，不写盘），
//! 以及界面偏好与 WSL2 工具（部署 AlmaLinux + podman）的选项。
//!
//! infer / boxes / khala 都是本机原生进程（见 `backend` 模块），由应用自己拉起，
//! 配置里没有「连接方式」这一项；跨发行版或跨平台的差别只体现在 boxes 的引擎
//! 接线上。

use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

/// 模型提供方（infer）的非敏感配置。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    /// 模型名（infer 默认 provider 的模型）。
    pub model: String,
    /// OpenAI 兼容接口地址（填到 `/v1`）；空用官方地址。
    pub base_url: String,
}

/// boxes 沙盒引擎的接线方式：套接字端点，或命令行。
///
/// 两者二选一：引擎套接字直接说容器引擎的 API（`unix://`、`npipe://`）；命令行
/// 则调 `podman` / `docker` 或带前缀的命令（`wsl -d iris -u iris podman`），
/// 由 boxes 自己解析每个子命令的输出，因此不需要预先配任何 WSL 细节。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BoxesEngine {
    /// 容器引擎套接字：`unix:///var/run/docker.sock`、
    /// `npipe:////./pipe/docker_engine` 等。
    Socket {
        /// 引擎端点。
        endpoint: String,
    },
    /// 容器引擎命令行：`podman`、`docker`、`wsl -d iris -u iris podman`。
    Cli {
        /// 命令（按空白切成程序与固定参数）。
        command: String,
    },
}

impl Default for BoxesEngine {
    fn default() -> Self {
        // Windows 上最常见的是 Docker Desktop；Linux/macOS 上 podman 与 docker
        // 都行，设置里改一次即可。
        Self::Cli {
            command: "docker".to_string(),
        }
    }
}

/// WSL2 工具选项（不含密钥）。
///
/// 这是与 boxes 无关的独立小工具：在新系统里联网部署 WSL2 + AlmaLinux 10 +
/// podman，装好后可以把 boxes 引擎命令行填成 `wsl -d <发行版> -u iris podman`。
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
    /// boxes 沙盒引擎接线方式。
    pub boxes: BoxesEngine,
    /// 默认沙盒租户 id（初始沙箱；其余沙箱在沙盒面板里新建、切换、删除）。
    pub tenant: String,
    /// infer 的模型提供方（非敏感部分）。
    pub provider: ProviderConfig,
    /// 主题。
    pub theme: ThemeChoice,
    /// 上次使用的智能体 id。
    pub last_agent: Option<String>,
    /// 是否向 infer 暴露本机 shell MCP 工具（默认关闭；高风险）。
    pub local_shell: bool,
    /// WSL2 工具选项（部署 WSL2 + AlmaLinux + podman，与 boxes 无关）。
    pub wsl_deploy: WslDeployConfig,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            boxes: BoxesEngine::default(),
            tenant: "iris".to_string(),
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
        assert!(matches!(settings.boxes, BoxesEngine::Cli { .. }));
        assert_eq!(settings.tenant, "iris");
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
        settings.boxes = BoxesEngine::Socket {
            endpoint: "npipe:////./pipe/docker_engine".to_string(),
        };
        settings.tenant = "team".to_string();
        store.save(&settings).unwrap();
        assert_eq!(store.load(), settings);

        std::fs::write(store.path(), r#"{"theme":"light","unknown_field":123}"#).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.theme, ThemeChoice::Light);
        assert_eq!(loaded.tenant, "iris");
        assert!(matches!(loaded.boxes, BoxesEngine::Cli { .. }));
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
    fn 两种_boxes_引擎接线都能往返且不含密钥值() {
        let dir = temp_dir("boxes-engine");
        let store = SettingsStore::new(dir.join("settings.json"));
        let engines = [
            BoxesEngine::Socket {
                endpoint: "unix:///var/run/docker.sock".to_string(),
            },
            BoxesEngine::Cli {
                command: "wsl -d iris-app -u iris podman".to_string(),
            },
        ];
        for engine in engines {
            let settings = Settings {
                boxes: engine.clone(),
                ..Settings::default()
            };
            store.save(&settings).unwrap();
            let loaded = store.load();
            assert_eq!(loaded.boxes, engine);
            let text = std::fs::read_to_string(store.path()).unwrap();
            assert!(
                !text.contains("api_key"),
                "设置文件不应包含密钥字段：{text}"
            );
        }
        // 没有 boxes/tenant 字段的旧设置仍能读，用默认值。
        std::fs::write(store.path(), r#"{"theme":"dark"}"#).unwrap();
        let loaded = store.load();
        assert!(matches!(loaded.boxes, BoxesEngine::Cli { .. }));
        assert_eq!(loaded.tenant, "iris");
        assert_eq!(loaded.theme, ThemeChoice::Dark);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
