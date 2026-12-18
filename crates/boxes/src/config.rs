//! 配置：只从 `IRIS_BOXES__*` 环境变量读。
//!
//! 环境变量前缀 `IRIS_BOXES__`，层级用双下划线，例如：
//! - `IRIS_BOXES__PODMAN_SOCKET=unix:///tmp/podman.sock`
//! - `IRIS_BOXES__IMAGE=docker.io/library/debian:12-slim`
//! - `IRIS_BOXES__IMAGE_ARCHIVE=~/.agents/boxes-image.tar`（docker-archive tar，空 = 不用归档）
//! - `IRIS_BOXES__NETWORK_MODE=none`
//! - `IRIS_BOXES__SHELL__DEFAULT_TIMEOUT_SECS=0`（默认 0，表示前台不限；可设正数秒数）
//!
//! 租户授权 `TENANTS` 是一个装 JSON 的环境变量：
//! `IRIS_BOXES__TENANTS='{"iris":{"uids":[1000,999]}}'`。
//! 没设的变量用本文件里的默认值，不认识的变量忽略；没有配置文件、没有
//! `--config`，也不生成默认配置。变量表见 `docs/design/config.md`。

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use thiserror::Error;

pub use core::config::expand_home;

/// 环境变量前缀。
const PREFIX: &str = "IRIS_BOXES__";
/// 装 JSON 文本的键（前缀后的名字），不交给 figment。
const JSON_KEYS: &[&str] = &["TENANTS"];

/// 配置加载或校验失败。
#[derive(Debug, Error)]
pub enum ConfigError {
    /// 环境变量读不出来：类型不符等。
    #[error("配置不合法: {0}")]
    Env(String),

    /// 配置值不满足安全约束。
    #[error("配置无效: {0}")]
    Invalid(String),
}

impl From<core::ConfigError> for ConfigError {
    fn from(error: core::ConfigError) -> Self {
        match error {
            // figment 的错误文案已经带「配置不合法: 」前缀，只取内层避免重复。
            core::ConfigError::Figment(message) => Self::Env(message),
            other => Self::Env(other.to_string()),
        }
    }
}

/// boxes 全部配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// rootless Podman API 的 Unix 域套接字。
    pub podman_socket: String,
    /// bollard 请求（含连接）超时，秒；0 表示不限。
    pub podman_timeout_secs: u64,
    /// 租户容器使用的镜像。
    pub image: String,
    /// 是否允许本地缺少镜像时自动拉取。默认关闭。
    pub allow_image_pull: bool,
    /// 自带沙箱镜像归档（docker-archive tar，例如 `podman save` 产出）的路径。
    /// 空表示不用归档；本机缺镜像时先从这个归档导入，不访问网络。
    pub image_archive: String,
    /// 对外监听的 Unix 域套接字路径（`boxes serve`）。
    pub socket_path: String,
    /// 可选的套接字目录；非空时套接字文件放在该目录下，文件名仍取
    /// `socket_path` 的文件名。
    pub socket_dir: String,
    /// 每租户持久工作目录的根目录（挂到容器 `/workspace`）。
    pub workspace_root: String,
    /// 空闲多久后回收容器，秒。
    pub idle_ttl_secs: u64,
    /// 清理任务运行间隔，秒。
    pub reaper_interval_secs: u64,
    /// 容器根文件系统是否只读。默认只读。
    pub read_only_root: bool,
    /// 容器网络模式。默认 `none`；可配置为受控网络名，禁止 `host`。
    pub network_mode: String,
    /// 挂载工作目录时是否加 SELinux `:Z` 重标记。
    pub selinux_relabel: bool,
    /// shell 工具配置。
    pub shell: ShellConfig,
    /// 租户授权：`IRIS_BOXES__TENANTS` 的 JSON，键是租户 id，值是允许访问它
    /// 的 uid 列表。
    ///
    /// 没写在这里的租户只能由守护进程自身的 uid（即运行 `boxes serve` 的用户）
    /// 访问；要跨 UID 接入（例如系统服务 infer 连某用户的 boxes），把对端 uid
    /// 写进对应租户的 `uids`。
    #[serde(default)]
    pub tenants: HashMap<String, TenantConfig>,
    /// 对外 HTTP（loopback TCP）监听：给 Windows 桌面端经 WSL2 本机端口转发直连沙盒
    /// 面板。留空时只开 Unix 域套接字（irisOS 默认）。
    pub http: HttpConfig,
}

/// 对外 HTTP 访问配置（环境变量 `IRIS_BOXES__HTTP__*`）。
///
/// 这是另一种传输方式，不是新的租户授权模型：TCP 端点只服务一个固定租户，
/// 每个请求都要求 `Authorization: Bearer <凭据>`（凭据从 0600/0400 普通文件读）。
/// Unix 域套接字端点仍按 `SO_PEERCRED` 的 uid 校验租户。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HttpConfig {
    /// TCP 监听地址（例如 `127.0.0.1:4723`）；空表示不开。
    pub listen: String,
    /// 对外 HTTP 端点服务的租户 id；开了 `listen` 时必须填写。
    pub tenant: String,
    /// 对外 HTTP 端点的 Bearer 凭据文件；开了 `listen` 时必须配置。
    pub token_file: String,
}

/// 一个租户的授权配置。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct TenantConfig {
    /// 允许访问该租户的连接方 uid 列表（Unix peer credentials 里的 uid）。
    ///
    /// 非空时完全按列表校验，不隐含守护进程自身 uid；留空则用默认规则。
    pub uids: Vec<u32>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            podman_socket: default_podman_socket(),
            podman_timeout_secs: 0,
            image: "docker.io/library/debian:12-slim".to_string(),
            allow_image_pull: false,
            image_archive: String::new(),
            socket_path: "~/.agents/boxes.sock".to_string(),
            socket_dir: String::new(),
            workspace_root: "~/.agents/boxes/workspaces".to_string(),
            idle_ttl_secs: 1800,
            reaper_interval_secs: 60,
            read_only_root: true,
            network_mode: "none".to_string(),
            selinux_relabel: true,
            shell: ShellConfig::default(),
            tenants: HashMap::new(),
            http: HttpConfig::default(),
        }
    }
}

/// shell 工具配置。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ShellConfig {
    /// 前台默认超时，秒；0 表示不限（调用方可用 `timeout_secs` 覆盖）。
    pub default_timeout_secs: u64,
}

impl Config {
    /// 从 `IRIS_BOXES__*` 环境变量读配置并校验；没设的键用默认值。
    pub fn load() -> Result<Self, ConfigError> {
        let mut config: Self = core::config::from_env(PREFIX, JSON_KEYS)?;
        if let Some(tenants) =
            core::config::env_json::<HashMap<String, TenantConfig>>(&format!("{PREFIX}TENANTS"))?
        {
            config.tenants = tenants;
        }
        config.validate()?;
        Ok(config)
    }

    /// 校验配置安全约束。
    pub fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |message: String| Err(ConfigError::Invalid(message));

        if self.image.trim().is_empty() {
            return invalid("image 不能为空".to_string());
        }
        if self
            .image
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        {
            return invalid(format!("image 含非法字符: {:?}", self.image));
        }

        let socket = self.podman_socket.trim();
        if socket.is_empty() {
            return invalid("podman_socket 不能为空".to_string());
        }
        if !(socket.starts_with("unix://") || socket.starts_with('/')) {
            return invalid(
                "podman_socket 只支持 rootless Podman 的 Unix 域套接字（unix://... 或绝对路径）"
                    .to_string(),
            );
        }
        if socket.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return invalid("podman_socket 不能包含空白或控制字符".to_string());
        }

        if let Some(archive) = self.image_archive_path() {
            if archive.to_string_lossy().contains('\0') {
                return invalid("image_archive 不能包含 NUL 字符".to_string());
            }
            if !archive.is_absolute() {
                return invalid("image_archive 必须是绝对路径（可用 ~ 开头）".to_string());
            }
        }

        if self.socket_path.trim().is_empty() {
            return invalid("socket_path 不能为空".to_string());
        }
        if self.socket_dir.contains('\0') {
            return invalid("socket_dir 不能包含 NUL 字符".to_string());
        }
        if self.workspace_root.trim().is_empty() {
            return invalid("workspace_root 不能为空".to_string());
        }
        // bind 挂载串用冒号分隔，宿主路径含冒号会被解析成别的选项。
        if self.workspace_root.contains(':') || self.workspace_root.contains('\0') {
            return invalid("workspace_root 不能包含冒号或 NUL 字符".to_string());
        }
        if !self.workspace_root().is_absolute() {
            return invalid("workspace_root 必须是绝对路径（可用 ~ 开头）".to_string());
        }

        if self.idle_ttl_secs == 0 {
            return invalid("idle_ttl_secs 必须大于 0".to_string());
        }
        if self.reaper_interval_secs == 0 {
            return invalid("reaper_interval_secs 必须大于 0".to_string());
        }

        let mode = self.network_mode.trim();
        if mode.is_empty() {
            return invalid("network_mode 不能为空".to_string());
        }
        if mode == "host" {
            return invalid("network_mode 不允许 host（默认 none，或使用受控网络名）".to_string());
        }
        if mode
            .chars()
            .any(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'))
        {
            return invalid(format!(
                "network_mode 含非法字符 `{mode}`：只允许字母、数字、下划线、连字符和点（不允许 container: 等共享用法）"
            ));
        }

        for tenant in self.tenants.keys() {
            if let Err(error) = crate::tenant::validate_tenant(tenant) {
                return invalid(format!("tenants 里的租户 id 不合法：{error}"));
            }
        }

        if let Some(listen) = self.http_listen() {
            if listen.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return invalid("http.listen 不能包含空白或控制字符".to_string());
            }
            let Some(tenant) = self.http_tenant() else {
                return invalid(
                    "配置了 IRIS_BOXES__HTTP__LISTEN 但没有配置 IRIS_BOXES__HTTP__TENANT"
                        .to_string(),
                );
            };
            if let Err(error) = crate::tenant::validate_tenant(&tenant) {
                return invalid(format!("IRIS_BOXES__HTTP__TENANT 不合法：{error}"));
            }
            if self.http_token_path().is_none() {
                return invalid(
                    "配置了 IRIS_BOXES__HTTP__LISTEN 但缺少 IRIS_BOXES__HTTP__TOKEN_FILE：对外 HTTP 端点必须有 Bearer 凭据"
                        .to_string(),
                );
            }
        } else if self.http_tenant().is_some() || self.http_token_path().is_some() {
            return invalid(
                "配置了 IRIS_BOXES__HTTP__TENANT 或 IRIS_BOXES__HTTP__TOKEN_FILE 但没有配置 IRIS_BOXES__HTTP__LISTEN"
                    .to_string(),
            );
        }

        Ok(())
    }

    /// 生效的 Podman 套接字字符串。
    pub fn podman_socket(&self) -> &str {
        self.podman_socket.trim()
    }

    /// 生效的套接字路径：`socket_dir` 非空时替换目录，保留 `socket_path` 的文件名；展开 `~`。
    pub fn socket_path(&self) -> PathBuf {
        core::config::socket_path(&self.socket_path, &self.socket_dir, "boxes.sock")
    }

    /// 工作目录根目录，展开 `~`。
    pub fn workspace_root(&self) -> PathBuf {
        expand_home(&self.workspace_root)
    }

    /// 镜像归档路径，展开 `~`；配置为空返回 `None`（不用归档）。
    pub fn image_archive_path(&self) -> Option<PathBuf> {
        let raw = self.image_archive.trim();
        if raw.is_empty() {
            None
        } else {
            Some(expand_home(raw))
        }
    }

    /// 空闲回收时间。
    pub fn idle_ttl(&self) -> Duration {
        Duration::from_secs(self.idle_ttl_secs)
    }

    /// 清理任务间隔。
    pub fn reaper_interval(&self) -> Duration {
        Duration::from_secs(self.reaper_interval_secs)
    }

    /// 对外 HTTP 监听地址；没配置或空白返回 `None`。
    pub fn http_listen(&self) -> Option<String> {
        let value = self.http.listen.trim();
        (!value.is_empty()).then(|| value.to_string())
    }

    /// 对外 HTTP 端点服务的固定租户；没配置或空白返回 `None`。
    pub fn http_tenant(&self) -> Option<String> {
        let value = self.http.tenant.trim();
        (!value.is_empty()).then(|| value.to_string())
    }

    /// 对外 HTTP 端点凭据文件路径；没配置返回 `None`。
    pub fn http_token_path(&self) -> Option<PathBuf> {
        let raw = self.http.token_file.trim();
        (!raw.is_empty()).then(|| expand_home(raw))
    }

    /// 读出生效的对外 HTTP 端点凭据；没配置返回 `None`。
    pub fn http_token(&self) -> Result<Option<core::config::EndpointToken>, ConfigError> {
        match self.http_token_path() {
            Some(path) => core::config::EndpointToken::load(&path)
                .map(Some)
                .map_err(|error| ConfigError::Invalid(error.to_string())),
            None => Ok(None),
        }
    }
}

///
/// 优先 `$XDG_RUNTIME_DIR/podman/podman.sock`，否则
/// `unix:///run/user/<uid>/podman/podman.sock`。
pub fn default_podman_socket() -> String {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return format!("unix://{}/podman/podman.sock", PathBuf::from(dir).display());
    }
    let (uid, _) = current_uid_gid();
    format!("unix:///run/user/{uid}/podman/podman.sock")
}

/// 当前进程的 uid 与 gid。
pub fn current_uid_gid() -> (u32, u32) {
    (
        rustix::process::getuid().as_raw(),
        rustix::process::getgid().as_raw(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::ENV_LOCK;

    /// 每个测试可能设置的变量；测试开始与结束都清掉。
    const KEYS: &[&str] = &[
        "IRIS_BOXES__PODMAN_SOCKET",
        "IRIS_BOXES__PODMAN_TIMEOUT_SECS",
        "IRIS_BOXES__IMAGE",
        "IRIS_BOXES__ALLOW_IMAGE_PULL",
        "IRIS_BOXES__IMAGE_ARCHIVE",
        "IRIS_BOXES__SOCKET_PATH",
        "IRIS_BOXES__SOCKET_DIR",
        "IRIS_BOXES__WORKSPACE_ROOT",
        "IRIS_BOXES__IDLE_TTL_SECS",
        "IRIS_BOXES__REAPER_INTERVAL_SECS",
        "IRIS_BOXES__READ_ONLY_ROOT",
        "IRIS_BOXES__NETWORK_MODE",
        "IRIS_BOXES__SELINUX_RELABEL",
        "IRIS_BOXES__SHELL__DEFAULT_TIMEOUT_SECS",
        "IRIS_BOXES__TENANTS",
        "IRIS_BOXES__HTTP__LISTEN",
        "IRIS_BOXES__HTTP__TENANT",
        "IRIS_BOXES__HTTP__TOKEN_FILE",
    ];

    fn clear() {
        for key in KEYS {
            // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
            unsafe {
                std::env::remove_var(key);
            }
        }
    }

    #[test]
    fn 默认配置通过校验且安全默认正确() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        let config = Config::load().unwrap();
        assert_eq!(config.image, "docker.io/library/debian:12-slim");
        assert!(!config.allow_image_pull);
        assert!(config.image_archive.is_empty());
        assert_eq!(config.image_archive_path(), None);
        assert!(config.read_only_root);
        assert_eq!(config.network_mode, "none");
        assert!(config.selinux_relabel);
        assert_eq!(config.idle_ttl_secs, 1800);
        assert_eq!(config.shell.default_timeout_secs, 0);
        assert_eq!(config.podman_timeout_secs, 0);
        assert!(config.podman_socket.starts_with("unix://"));
    }

    #[test]
    fn 环境变量覆盖标量子表并保留其他默认值() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var(
                "IRIS_BOXES__IMAGE",
                "docker.io/library/almalinux:10-minimal",
            );
            std::env::set_var("IRIS_BOXES__SHELL__DEFAULT_TIMEOUT_SECS", "300");
            std::env::set_var("IRIS_BOXES__PODMAN_TIMEOUT_SECS", "45");
            std::env::set_var("IRIS_BOXES__IMAGE_ARCHIVE", "~/.agents/image.tar");
            std::env::set_var("IRIS_BOXES__NETWORK_MODE", "boxes-net");
            std::env::set_var("IRIS_BOXES__IDLE_TTL_SECS", "42");
            std::env::set_var("IRIS_BOXES__NOPE", "1");
        }
        let config = Config::load().unwrap();
        clear();

        assert_eq!(config.image, "docker.io/library/almalinux:10-minimal");
        assert_eq!(config.shell.default_timeout_secs, 300);
        assert_eq!(config.podman_timeout_secs, 45);
        assert_eq!(config.network_mode, "boxes-net");
        assert_eq!(config.idle_ttl_secs, 42);
        assert!(config.read_only_root);
        let archive = config.image_archive_path().expect("应读到归档路径");
        if let Some(home) = std::env::var_os("HOME") {
            assert_eq!(archive, PathBuf::from(home).join(".agents/image.tar"));
        }
    }

    #[test]
    fn 危险配置被拒绝() {
        let bad = |config: Config| {
            assert!(
                matches!(config.validate(), Err(ConfigError::Invalid(_))),
                "应拒绝非法配置: {config:?}"
            );
        };
        bad(Config {
            network_mode: "host".to_string(),
            ..Config::default()
        });
        bad(Config {
            network_mode: "container:other".to_string(),
            ..Config::default()
        });
        bad(Config {
            podman_socket: "tcp://127.0.0.1:2375".to_string(),
            ..Config::default()
        });
        bad(Config {
            image: "bad image".to_string(),
            ..Config::default()
        });
        bad(Config {
            workspace_root: "/tmp/a:b".to_string(),
            ..Config::default()
        });
        bad(Config {
            workspace_root: "relative/path".to_string(),
            ..Config::default()
        });
        bad(Config {
            idle_ttl_secs: 0,
            ..Config::default()
        });
        bad(Config {
            image_archive: "relative/image.tar".to_string(),
            ..Config::default()
        });
        bad(Config {
            image_archive: "/tmp/a\0b.tar".to_string(),
            ..Config::default()
        });
    }

    #[test]
    fn 网络名长度交给_podman_校验() {
        let long = "net".repeat(64);
        let config = Config {
            network_mode: long,
            ..Config::default()
        };
        assert!(config.validate().is_ok(), "长度不应在 boxes 里限制");
    }

    #[test]
    fn 默认_podman_socket_优先_xdg_runtime_dir() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var_os("XDG_RUNTIME_DIR");
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1234");
        }
        assert_eq!(
            default_podman_socket(),
            "unix:///run/user/1234/podman/podman.sock"
        );
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            match saved {
                Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
                None => std::env::remove_var("XDG_RUNTIME_DIR"),
            }
        }
    }

    #[test]
    fn 展开家目录() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let expanded = expand_home("~/.agents/boxes.sock");
        if let Some(home) = home {
            assert_eq!(expanded, home.join(".agents/boxes.sock"));
        }
        assert_eq!(expand_home("/tmp/a"), PathBuf::from("/tmp/a"));
    }

    #[test]
    fn 租户授权从_json_环境变量读并校验() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var(
                "IRIS_BOXES__TENANTS",
                r#"{"iris":{"uids":[1000,1001]},"extra":{}}"#,
            );
        }
        let config = Config::load().unwrap();
        clear();
        assert_eq!(config.tenants["iris"].uids, vec![1000, 1001]);
        assert!(config.tenants["extra"].uids.is_empty());

        let bad = Config {
            tenants: HashMap::from([("../bad".to_string(), TenantConfig::default())]),
            ..Config::default()
        };
        assert!(
            matches!(bad.validate(), Err(ConfigError::Invalid(_))),
            "非法租户 id 要报配置错"
        );

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_BOXES__TENANTS", "{不是 JSON");
        }
        let result = Config::load();
        clear();
        let error = result.expect_err("非法 JSON 应报配置错");
        assert!(
            error.to_string().contains("IRIS_BOXES__TENANTS"),
            "实际: {error}"
        );
    }

    #[test]
    fn 套接字目录配置() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        let config = Config::default();
        assert!(config.socket_path().ends_with("boxes.sock"));

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_BOXES__SOCKET_PATH", "~/.agents/boxes.sock");
            std::env::set_var("IRIS_BOXES__SOCKET_DIR", "/run/iris/sockets");
        }
        let config = Config::load().unwrap();
        clear();
        assert!(
            config
                .socket_path()
                .ends_with("/run/iris/sockets/boxes.sock")
        );
    }

    #[test]
    fn 对外_http_配置解析与校验() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_BOXES__HTTP__LISTEN", "127.0.0.1:4723");
            std::env::set_var("IRIS_BOXES__HTTP__TENANT", "iris");
            std::env::set_var("IRIS_BOXES__HTTP__TOKEN_FILE", "~/boxes.token");
        }
        let config = Config::load().unwrap();
        clear();
        assert_eq!(config.http_listen().as_deref(), Some("127.0.0.1:4723"));
        assert_eq!(config.http_tenant().as_deref(), Some("iris"));
        assert!(config.http_token_path().unwrap().ends_with("boxes.token"));

        // 开了监听却缺 token 文件：报错。
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_BOXES__HTTP__LISTEN", "127.0.0.1:4723");
            std::env::set_var("IRIS_BOXES__HTTP__TENANT", "iris");
        }
        let error = Config::load().expect_err("缺 token 文件应报错");
        clear();
        assert!(error.to_string().contains("TOKEN_FILE"), "实际: {error}");

        // 没有监听地址却配了租户/token：报错。
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_BOXES__HTTP__TENANT", "iris");
        }
        let error = Config::load().expect_err("缺监听地址应报错");
        clear();
        assert!(error.to_string().contains("LISTEN"), "实际: {error}");

        // 非法租户：报错。
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_BOXES__HTTP__LISTEN", "127.0.0.1:4723");
            std::env::set_var("IRIS_BOXES__HTTP__TENANT", "bad tenant");
            std::env::set_var("IRIS_BOXES__HTTP__TOKEN_FILE", "~/boxes.token");
        }
        let error = Config::load().expect_err("非法租户应报错");
        clear();
        assert!(error.to_string().contains("TENANT"), "实际: {error}");
    }
}
