//! 应用设置（不含任何密钥）：保存到用户配置目录的 `settings.json`。
//!
//! 设置分四部分：主后端配置（本地 WSL2 或远端 irisOS 对外 HTTP）、boxes 沙盒
//! 后端（podman / docker / wsl2（AlmaLinux 镜像里的 podman）/ SSH，四种分别配置）、
//! 模型提供方的非敏感字段（模型名/地址；密钥只以 write-only 形式送入后端，不写盘），
//! 以及界面偏好与 WSL2 一键部署选项。token 文件路径只是路径，不是秘密；密钥与
//! token 的值不进本文件。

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

/// 远端 irisOS 的对外 HTTP 入口与 token 文件路径。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteProfile {
    /// infer 对外 HTTP 入口（如 `http://iris.local:8080`）。
    pub infer_url: String,
    /// infer Bearer token 文件（本地路径）。
    pub infer_token_file: String,
    /// khala 对外 HTTP 读端点（`.../mcp`）；空表示不接 khala。
    pub khala_read_url: String,
    /// khala 读端点 token 文件。
    pub khala_read_token_file: String,
    /// khala 对外 HTTP 写端点；空表示只读（不能改图）。
    pub khala_write_url: String,
    /// khala 写端点 token 文件。
    pub khala_write_token_file: String,
    /// boxes 对外 HTTP 端点（`.../tenants/<tenant>/mcp`）；空表示不接沙盒面板。
    pub boxes_url: String,
    /// boxes 端点 token 文件。
    pub boxes_token_file: String,
    /// boxes 租户 id。
    pub boxes_tenant: String,
}

/// 后端连接方式。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Profile {
    /// 本机 WSL2 发行版（自包含后端：infer + boxes + khala）。
    LocalWsl {
        /// WSL 发行版名（`wsl -d <name>`）。
        distro: String,
        /// boxes 租户 id。
        tenant: String,
    },
    /// 远端 irisOS / 已部署的 HTTP 入口。
    Remote {
        /// 远端入口配置。
        #[serde(flatten)]
        remote: RemoteProfile,
    },
}

impl Default for Profile {
    fn default() -> Self {
        Self::local_default()
    }
}

impl Profile {
    /// 默认本地 WSL 配置。
    pub fn local_default() -> Self {
        Self::LocalWsl {
            distro: "iris-app".to_string(),
            tenant: "iris".to_string(),
        }
    }
}

/// boxes 沙盒后端：四种任选一，各自独立配置。
///
/// 四种都把选项交给主后端的 stack（本地 WSL2 发行版里的 `boxes` 进程）：
/// `podman` / `docker` / `ssh` 决定引擎种类与端点，`wsl2` 决定在哪条 AlmaLinux
/// 发行版里跑 podman。多沙箱（新建/切换/删除）在沙箱面板里完成，不再单独配置。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BoxesBackend {
    /// podman（irisOS 原生）：跟主后端（WSL2 发行版里的 rootless podman 或远端
    /// irisOS 的原生 boxes）。
    #[default]
    Podman,
    /// docker：把 Docker 引擎地址交给本地 WSL2 stack 的 boxes 进程。
    Docker {
        /// 引擎端点：`unix:///var/run/docker.sock`、`npipe:////./pipe/docker_engine` 等。
        endpoint: String,
    },
    /// wsl2（最新 AlmaLinux + podman）：在 WSL2 发行版里跑 boxes。
    Wsl2 {
        /// 跑 boxes 的 WSL2 发行版名（与主后端同发行版时直接复用）。
        distro: String,
    },
    /// SSH：把 `ssh://user@host[:port]` 引擎端点交给本地 WSL2 stack 的 boxes 进程。
    Ssh {
        /// 引擎端点（`ssh://user@host[:port]`）。
        endpoint: String,
    },
}

/// WSL2 一键部署向导选项（不含密钥）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WslDeployConfig {
    /// 部署到哪条 WSL 发行版（默认 `iris-app`）。
    pub distro: String,
    /// 后端套件地址：URL（联网下载 `iris-wsl-backend.tar.gz`）或本地文件路径；
    /// 空时先用随应用分发的 `iris-wsl-backend.tar.gz`。
    pub backend_bundle_url: String,
}

impl Default for WslDeployConfig {
    fn default() -> Self {
        Self {
            distro: "iris-app".to_string(),
            backend_bundle_url:
                "https://github.com/RuofengX/the-iris/releases/latest/download/iris-wsl-backend.tar.gz"
                    .to_string(),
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
    /// 后端配置。
    pub profile: Profile,
    /// boxes 沙盒后端配置。
    pub boxes: BoxesBackend,
    /// infer 的模型提供方（非敏感部分）。
    pub provider: ProviderConfig,
    /// 主题。
    pub theme: ThemeChoice,
    /// 上次使用的智能体 id。
    pub last_agent: Option<String>,
    /// 是否向 infer 暴露本机 shell MCP 工具（默认关闭；高风险）。
    pub local_shell: bool,
    /// WSL2 一键部署向导选项。
    pub wsl_deploy: WslDeployConfig,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            profile: Profile::local_default(),
            boxes: BoxesBackend::default(),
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
        assert_eq!(settings.boxes, BoxesBackend::Podman);
        assert!(matches!(
            settings.profile,
            Profile::LocalWsl { ref distro, ref tenant } if distro == "iris-app" && tenant == "iris"
        ));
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
        settings.profile = Profile::Remote {
            remote: RemoteProfile {
                infer_url: "http://iris.local:8080".to_string(),
                infer_token_file: "/home/me/iris.token".to_string(),
                boxes_tenant: "iris".to_string(),
                ..RemoteProfile::default()
            },
        };
        store.save(&settings).unwrap();
        assert_eq!(store.load(), settings);

        std::fs::write(store.path(), r#"{"theme":"light","unknown_field":123}"#).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.theme, ThemeChoice::Light);
        assert!(matches!(loaded.profile, Profile::LocalWsl { .. }));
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
    fn 四种_boxes_后端都能往返且不含密钥值() {
        let dir = temp_dir("boxes-backend");
        let store = SettingsStore::new(dir.join("settings.json"));
        let backends = [
            BoxesBackend::Podman,
            BoxesBackend::Docker {
                endpoint: "unix:///var/run/docker.sock".to_string(),
            },
            BoxesBackend::Wsl2 {
                distro: "iris-boxes".to_string(),
            },
            BoxesBackend::Ssh {
                endpoint: "ssh://ops@build-1:2222".to_string(),
            },
        ];
        for boxes in backends {
            let settings = Settings {
                boxes: boxes.clone(),
                ..Settings::default()
            };
            store.save(&settings).unwrap();
            let loaded = store.load();
            assert_eq!(loaded.boxes, boxes);
            let text = std::fs::read_to_string(store.path()).unwrap();
            assert!(
                !text.contains("api_key"),
                "设置文件不应包含密钥字段：{text}"
            );
        }
        // 旧设置（没有 boxes 字段）仍能读，boxes 用默认的 podman。
        std::fs::write(store.path(), r#"{"theme":"dark"}"#).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.boxes, BoxesBackend::Podman);
        assert_eq!(loaded.theme, ThemeChoice::Dark);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
