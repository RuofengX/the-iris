//! 配置：TOML 文件加环境变量覆盖。
//!
//! 环境变量用 `BOXES_` 前缀，层级用双下划线，例如：
//! - `BOXES_PODMAN_SOCKET=unix:///tmp/podman.sock`
//! - `BOXES_IMAGE=docker.io/library/debian:12-slim`
//! - `BOXES_NETWORK_MODE=none`
//! - `BOXES_LIMITS__MEMORY_MB=1024`
//!
//! 优先级：环境变量高于文件。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use figment::Figment;
use figment::providers::{Env, Format, Toml};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 配置加载或校验失败。
#[derive(Debug, Error)]
pub enum ConfigError {
    /// 读配置文件失败。
    #[error("读配置失败: {0}")]
    Read(#[from] std::io::Error),

    /// 配置文件格式或类型不合法。
    #[error("配置不合法: {0}")]
    Figment(String),

    /// 写默认配置失败。
    #[error("生成配置失败: {0}")]
    Write(#[from] toml::ser::Error),

    /// 配置值不满足安全约束。
    #[error("配置无效: {0}")]
    Invalid(String),
}

/// boxes 全部配置。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// rootless Podman API 的 Unix 域套接字。
    pub podman_socket: String,
    /// 租户容器使用的镜像。
    pub image: String,
    /// 是否允许本地缺少镜像时自动拉取。默认关闭。
    pub allow_image_pull: bool,
    /// 对外监听的 Unix 域套接字路径（`boxes serve` 与 `boxes mcp`）。
    pub socket_path: String,
    /// 套接字权限（八进制，默认 `0660`）。
    ///
    /// 为了让系统服务 infer（不同 UID）能连接，推荐配到共享组可访问的
    /// 目录（如 `/run/iris/boxes/`）并设 `0660` + `socket_group`。
    #[serde(deserialize_with = "deserialize_mode")]
    pub socket_mode: String,
    /// 可选的套接字目录；非空时套接字文件放在该目录下，文件名仍取
    /// `socket_path` 的文件名。
    pub socket_dir: String,
    /// 可选的套接字所属组（组名或数字 gid）；留空表示不改组。
    pub socket_group: String,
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
    /// 容器内 `/tmp`、`/run` 的 tmpfs 大小，MB。
    pub tmpfs_size_mb: u64,
    /// 容器资源限制。
    pub limits: Limits,
    /// shell 工具限制。
    pub shell: ShellConfig,
    /// fs 工具限制。
    pub fs: FsConfig,
    /// 租户授权：`[tenants.<id>]`，键是租户 id，值是允许访问它的 uid 列表。
    ///
    /// 没写在这里的租户只能由守护进程自身的 uid（即运行 `boxes serve` 的用户）
    /// 访问；要跨 UID 接入（例如系统服务 infer 连某用户的 boxes），把对端 uid
    /// 写进对应租户的 `uids`。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub tenants: HashMap<String, TenantConfig>,
}

/// 一个租户的授权配置。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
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
            image: "docker.io/library/debian:12-slim".to_string(),
            allow_image_pull: false,
            socket_path: "~/.agents/boxes.sock".to_string(),
            socket_mode: "0660".to_string(),
            socket_dir: String::new(),
            socket_group: String::new(),
            workspace_root: "~/.agents/boxes/workspaces".to_string(),
            idle_ttl_secs: 1800,
            reaper_interval_secs: 60,
            read_only_root: true,
            network_mode: "none".to_string(),
            selinux_relabel: true,
            tmpfs_size_mb: 64,
            limits: Limits::default(),
            shell: ShellConfig::default(),
            fs: FsConfig::default(),
            tenants: HashMap::new(),
        }
    }
}

/// 容器资源限制。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Limits {
    /// 内存上限，MB。
    pub memory_mb: u64,
    /// CPU 核数上限，可写小数。
    pub cpus: f64,
    /// 最大进程数。
    pub pids_limit: u64,
    /// 单进程打开文件数上限。
    pub nofile: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_mb: 512,
            cpus: 1.0,
            pids_limit: 128,
            nofile: 1024,
        }
    }
}

/// shell 工具限制。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ShellConfig {
    /// 前台默认超时，秒。
    pub default_timeout_secs: u64,
    /// 前台最大超时，秒。
    pub max_timeout_secs: u64,
    /// 一次返回或保留的单路输出字节上限。
    pub max_output_bytes: usize,
    /// 后台会话环形缓冲字节上限。
    pub max_session_buffer_bytes: usize,
    /// 每租户同时保留的后台会话数上限。
    pub max_sessions: usize,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            default_timeout_secs: 120,
            max_timeout_secs: 600,
            max_output_bytes: 32 * 1024,
            max_session_buffer_bytes: 64 * 1024,
            max_sessions: 16,
        }
    }
}

/// fs 工具限制。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct FsConfig {
    /// 单次读取字节上限。
    pub max_read_bytes: usize,
    /// 单次写入或编辑字节上限。
    pub max_write_bytes: usize,
    /// 单次列举条目上限。
    pub max_list_entries: usize,
    /// 文本读取一次最多返回的行数。
    pub max_read_lines: usize,
}

impl Default for FsConfig {
    fn default() -> Self {
        Self {
            max_read_bytes: 256 * 1024,
            max_write_bytes: 1024 * 1024,
            max_list_entries: 1000,
            max_read_lines: 2000,
        }
    }
}

impl Config {
    /// 缺省配置路径：遵循 XDG，缺省 `~/.config/iris/boxes.toml`。
    pub fn default_path() -> PathBuf {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME")
            && !dir.is_empty()
        {
            return PathBuf::from(dir).join("iris").join("boxes.toml");
        }
        expand_home("~/.config/iris/boxes.toml")
    }

    /// 读一个配置文件，环境变量覆盖文件值，并校验配置。
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let figment = Figment::new()
            .merge(Toml::file(path))
            .merge(Env::prefixed("BOXES_").split("__"));
        let config: Config = figment
            .extract()
            .map_err(|error| ConfigError::Figment(error.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// 读配置文件；文件不存在就按默认值生成一份。
    ///
    /// 返回值第二项表示这次是否新建了文件。环境变量只覆盖返回的生效配置，
    /// 不写进文件。
    pub fn load_or_create(path: impl AsRef<Path>) -> Result<(Self, bool), ConfigError> {
        let path = path.as_ref();
        if path.exists() {
            return Ok((Self::load(path)?, false));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = format!(
            "# the-iris boxes 配置文件\n# 环境变量可用 BOXES_ 前缀覆盖，嵌套用双下划线。\n\n{}",
            Config::default().to_toml()?
        );
        std::fs::write(path, text)?;
        Ok((Self::load(path)?, true))
    }

    /// 转成 TOML 文本。
    pub fn to_toml(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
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

        if self.socket_path.trim().is_empty() {
            return invalid("socket_path 不能为空".to_string());
        }
        if parse_octal_mode(&self.socket_mode).is_none() {
            return invalid(format!(
                "socket_mode 不是合法的八进制权限（如 0660）: {:?}",
                self.socket_mode
            ));
        }
        if self.socket_dir.contains('\0') {
            return invalid("socket_dir 不能包含 NUL 字符".to_string());
        }
        let group = self.socket_group.trim();
        if group.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return invalid("socket_group 不能包含空白或控制字符".to_string());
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
        if mode.is_empty() || mode.len() > 64 {
            return invalid("network_mode 不能为空且不超过 64 个字符".to_string());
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

        if self.tmpfs_size_mb == 0 {
            return invalid("tmpfs_size_mb 必须大于 0".to_string());
        }

        if self.limits.memory_mb < 16 {
            return invalid("limits.memory_mb 不能小于 16".to_string());
        }
        if !self.limits.cpus.is_finite() || self.limits.cpus <= 0.0 {
            return invalid("limits.cpus 必须是大于 0 的有限数".to_string());
        }
        if self.limits.pids_limit < 16 {
            return invalid("limits.pids_limit 不能小于 16".to_string());
        }
        if self.limits.nofile < 32 {
            return invalid("limits.nofile 不能小于 32".to_string());
        }

        if self.shell.default_timeout_secs == 0 {
            return invalid("shell.default_timeout_secs 必须大于 0".to_string());
        }
        if self.shell.max_timeout_secs < self.shell.default_timeout_secs {
            return invalid("shell.max_timeout_secs 不能小于 default_timeout_secs".to_string());
        }
        if self.shell.max_output_bytes < 1024 {
            return invalid("shell.max_output_bytes 不能小于 1024".to_string());
        }
        if self.shell.max_session_buffer_bytes < 4096 {
            return invalid("shell.max_session_buffer_bytes 不能小于 4096".to_string());
        }
        if self.shell.max_sessions == 0 {
            return invalid("shell.max_sessions 必须大于 0".to_string());
        }

        if self.fs.max_read_bytes == 0 {
            return invalid("fs.max_read_bytes 必须大于 0".to_string());
        }
        if self.fs.max_write_bytes == 0 {
            return invalid("fs.max_write_bytes 必须大于 0".to_string());
        }
        if self.fs.max_list_entries == 0 {
            return invalid("fs.max_list_entries 必须大于 0".to_string());
        }
        if self.fs.max_read_lines == 0 {
            return invalid("fs.max_read_lines 必须大于 0".to_string());
        }

        for tenant in self.tenants.keys() {
            if let Err(error) = crate::tenant::validate_tenant(tenant) {
                return invalid(format!("tenants 里的租户 id 不合法：{error}"));
            }
        }

        Ok(())
    }

    /// 生效的 Podman 套接字字符串。
    pub fn podman_socket(&self) -> &str {
        self.podman_socket.trim()
    }

    /// 生效的套接字路径：`socket_dir` 非空时替换目录，保留 `socket_path` 的文件名；展开 `~`。
    pub fn socket_path(&self) -> PathBuf {
        let base = expand_home(self.socket_path.trim());
        let dir = self.socket_dir.trim();
        if dir.is_empty() {
            return base;
        }
        let file_name = base
            .file_name()
            .map(|name| name.to_os_string())
            .unwrap_or_else(|| std::ffi::OsString::from("boxes.sock"));
        expand_home(dir).join(file_name)
    }

    /// 解析后的套接字权限位。
    pub fn socket_mode_bits(&self) -> u32 {
        parse_octal_mode(&self.socket_mode).unwrap_or(0o660)
    }

    /// 工作目录根目录，展开 `~`。
    pub fn workspace_root(&self) -> PathBuf {
        expand_home(&self.workspace_root)
    }

    /// 空闲回收时间。
    pub fn idle_ttl(&self) -> Duration {
        Duration::from_secs(self.idle_ttl_secs)
    }

    /// 清理任务间隔。
    pub fn reaper_interval(&self) -> Duration {
        Duration::from_secs(self.reaper_interval_secs)
    }
}

fn deserialize_mode<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Text(String),
        Number(u64),
    }
    match Value::deserialize(deserializer)? {
        Value::Text(text) => Ok(text),
        // TOML 的 0o660 会按整数到达；转成八进制字符串统一处理。
        Value::Number(number) => Ok(format!("{number:o}")),
    }
}

/// 解析八进制权限字符串（`"0660"`、`"0o660"`、`"660"`）；非法返回 `None`。
pub fn parse_octal_mode(raw: &str) -> Option<u32> {
    let text = raw.trim();
    let digits = text
        .strip_prefix("0o")
        .or_else(|| text.strip_prefix("0O"))
        .unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| (b'0'..=b'7').contains(&byte)) {
        return None;
    }
    u32::from_str_radix(digits, 8)
        .ok()
        .filter(|mode| *mode <= 0o7777)
}

/// 解析组名或数字 gid，返回 gid。
pub fn resolve_group(name: &str) -> Result<u32, ConfigError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ConfigError::Invalid("socket_group 不能为空".to_string()));
    }
    if let Ok(gid) = name.parse::<u32>() {
        return Ok(gid);
    }
    let c_name = std::ffi::CString::new(name)
        .map_err(|_| ConfigError::Invalid("socket_group 含 NUL 字符".to_string()))?;
    let mut buffer_size: usize = 16 * 1024;
    loop {
        let mut group: libc::group = unsafe { std::mem::zeroed() };
        let mut buffer = vec![0u8; buffer_size];
        let mut result: *mut libc::group = std::ptr::null_mut();
        // SAFETY: 传入的缓冲区与 group 结构有效；getgrnam_r 写入它们。
        let code = unsafe {
            libc::getgrnam_r(
                c_name.as_ptr(),
                &mut group,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if code == libc::ERANGE && buffer_size < 1024 * 1024 {
            buffer_size *= 2;
            continue;
        }
        if code != 0 {
            return Err(ConfigError::Invalid(format!(
                "解析 socket_group `{name}` 失败: {}",
                std::io::Error::from_raw_os_error(code)
            )));
        }
        if result.is_null() {
            return Err(ConfigError::Invalid(format!("socket_group 不存在: {name}")));
        }
        return Ok(group.gr_gid);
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
    #[cfg(unix)]
    {
        // SAFETY: getuid/getgid 无副作用，始终成功。
        unsafe { (libc::getuid(), libc::getgid()) }
    }
    #[cfg(not(unix))]
    {
        (1000, 1000)
    }
}

/// 把开头的 `~` 换成家目录。
pub fn expand_home(path: &str) -> PathBuf {
    let Some(rest) = path.strip_prefix('~') else {
        return PathBuf::from(path);
    };
    if !rest.is_empty() && !rest.starts_with('/') && !rest.starts_with('\\') {
        return PathBuf::from(path);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    match home {
        Some(home) => {
            let rest = rest.trim_start_matches(['/', '\\']);
            home.join(rest)
        }
        None => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{ENV_LOCK, TempDir};

    #[test]
    fn 默认配置通过校验且安全默认正确() {
        let config = Config::default();
        config.validate().unwrap();
        assert_eq!(config.image, "docker.io/library/debian:12-slim");
        assert!(!config.allow_image_pull);
        assert!(config.read_only_root);
        assert_eq!(config.network_mode, "none");
        assert!(config.selinux_relabel);
        assert_eq!(config.idle_ttl_secs, 1800);
        assert_eq!(config.limits.memory_mb, 512);
        assert!(config.podman_socket.starts_with("unix://"));
    }

    #[test]
    fn 部分_toml_用默认值补齐并可被环境变量覆盖() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new("config-partial");
        let path = dir.0.join("boxes.toml");
        std::fs::write(
            &path,
            "image = \"docker.io/library/almalinux:10-minimal\"\n[limits]\nmemory_mb = 1024\n",
        )
        .unwrap();

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("BOXES_NETWORK_MODE", "boxes-net");
            std::env::set_var("BOXES_IDLE_TTL_SECS", "42");
        }
        let config = Config::load(&path).unwrap();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("BOXES_NETWORK_MODE");
            std::env::remove_var("BOXES_IDLE_TTL_SECS");
        }

        assert_eq!(config.image, "docker.io/library/almalinux:10-minimal");
        assert_eq!(config.limits.memory_mb, 1024);
        assert_eq!(config.limits.cpus, 1.0);
        assert_eq!(config.network_mode, "boxes-net");
        assert_eq!(config.idle_ttl_secs, 42);
        assert!(config.read_only_root);
    }

    #[test]
    fn 首次加载会生成默认配置() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new("config-create");
        let path = dir.0.join("nested").join("boxes.toml");
        assert!(!path.exists());
        let (config, created) = Config::load_or_create(&path).unwrap();
        assert!(created);
        assert!(path.exists());
        assert_eq!(config.network_mode, "none");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("podman_socket"), "实际: {text}");

        let (_, created_again) = Config::load_or_create(&path).unwrap();
        assert!(!created_again);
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
            limits: Limits {
                cpus: 0.0,
                ..Limits::default()
            },
            ..Config::default()
        });
        bad(Config {
            idle_ttl_secs: 0,
            ..Config::default()
        });
        bad(Config {
            shell: ShellConfig {
                max_timeout_secs: 10,
                ..ShellConfig::default()
            },
            ..Config::default()
        });
        bad(Config {
            fs: FsConfig {
                max_write_bytes: 0,
                ..FsConfig::default()
            },
            ..Config::default()
        });
    }

    #[test]
    fn 缺省配置路径遵循_xdg() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var_os("XDG_CONFIG_HOME");
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", "/tmp/boxes-xdg");
        }
        assert_eq!(
            Config::default_path(),
            PathBuf::from("/tmp/boxes-xdg/iris/boxes.toml")
        );
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            match saved {
                Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
        }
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
    fn 租户授权配置解析与校验() {
        let dir = TempDir::new("tenants-config");
        let path = dir.0.join("boxes.toml");
        std::fs::write(
            &path,
            "[tenants.iris]\nuids = [1000, 1001]\n\n[tenants.extra]\n",
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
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
    }

    #[test]
    fn 套接字默认权限与目录配置() {
        let config = Config::default();
        assert_eq!(config.socket_mode, "0660");
        assert_eq!(config.socket_mode_bits(), 0o660);
        assert_eq!(config.socket_path(), expand_home("~/.agents/boxes.sock"));

        let text = "socket_path = \"~/.agents/boxes.sock\"\nsocket_mode = 0o660\nsocket_dir = \"/run/iris/boxes\"\nsocket_group = \"1234\"\n";
        let dir = TempDir::new("socket-config");
        let path = dir.0.join("boxes.toml");
        std::fs::write(&path, text).unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.socket_mode_bits(), 0o660);
        assert_eq!(
            config.socket_path(),
            PathBuf::from("/run/iris/boxes/boxes.sock")
        );
        assert_eq!(resolve_group("1234").unwrap(), 1234);

        let bad = Config {
            socket_mode: "999".to_string(),
            ..Config::default()
        };
        assert!(bad.validate().is_err());
    }
}
