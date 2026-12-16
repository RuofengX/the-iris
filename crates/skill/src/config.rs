//! `skill` 的配置文件。
//!
//! 配置路径遵循 XDG：`--config` 优先，其次
//! `XDG_CONFIG_HOME/iris/skill.toml`，缺省 `~/.config/iris/skill.toml`。
//! 文件不存在时生成默认配置。

use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

/// 配置错误。
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("读写配置 {path} 失败: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("解析配置 {path} 失败: {source}")]
    Toml {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },

    #[error("配置无效: {0}")]
    Invalid(String),

    #[error("无法确定家目录（HOME 未设置）")]
    NoHome,
}

/// 一个扫描根。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    /// 根别名，同时是 URI 的命名空间：`skill://<alias>/<name>/SKILL.md`。
    pub alias: String,
    /// 根目录路径（已展开 `~` 与相对路径）。
    pub path: PathBuf,
    /// 是否允许写工具写入该根。
    pub writable: bool,
    /// 是否扫描根下的隐藏目录（例如 `.codex/skills/.system`）。
    pub include_hidden: bool,
}

/// 运行期配置。
#[derive(Debug, Clone)]
pub struct Config {
    /// 守护进程监听的 Unix 域套接字。
    pub socket: PathBuf,
    /// 套接字权限（八进制，默认 `0660`）。
    pub socket_mode: String,
    /// 可选的套接字目录；非空时套接字放在该目录下，文件名取 `socket` 的文件名。
    pub socket_dir: String,
    /// 可选的套接字所属组（组名或数字 gid）；留空表示不改组。
    pub socket_group: String,
    /// SQLite 索引库路径。
    pub db: PathBuf,
    /// 默认是否把嵌套技能列入列表。
    pub include_nested: bool,
    /// 列表/读取结果的缓存提示（毫秒）。
    pub cache_ttl_ms: u64,
    /// 列表分页的每页条数。
    pub page_size: usize,
    /// 单文件读取与写入上限（字节）。
    pub max_read_bytes: u64,
    /// 单次列表响应的大致字节上限，超过时用游标分页。
    pub max_response_bytes: usize,
    /// 根扫描最大递归深度。
    pub max_scan_depth: usize,
    /// 只读模式：只注册读工具（`skills_list`/`skill_load`/`skill_read`/
    /// `skill_validate`），守护进程只绑定读端点。
    pub read_only: bool,
    /// 是否开放 dangerous 端点：只有打开它才注册 `skill_delete`。
    pub dangerous: bool,
    /// 扫描根，按配置顺序排列。
    pub roots: Vec<Root>,
}

const DEFAULT_SOCKET: &str = "~/.agents/skill.sock";
const DEFAULT_DB: &str = "~/.agents/skill.db";
const DEFAULT_MAX_READ_BYTES: u64 = 1024 * 1024;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_PAGE_SIZE: usize = 50;
const DEFAULT_CACHE_TTL_MS: u64 = 5_000;
const DEFAULT_MAX_SCAN_DEPTH: usize = 8;

impl Default for Config {
    fn default() -> Self {
        let base = PathBuf::new();
        Self {
            socket: resolve_path(DEFAULT_SOCKET, &base),
            socket_mode: "0660".to_string(),
            socket_dir: String::new(),
            socket_group: String::new(),
            db: resolve_path(DEFAULT_DB, &base),
            include_nested: false,
            cache_ttl_ms: DEFAULT_CACHE_TTL_MS,
            page_size: DEFAULT_PAGE_SIZE,
            max_read_bytes: DEFAULT_MAX_READ_BYTES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_scan_depth: DEFAULT_MAX_SCAN_DEPTH,
            read_only: false,
            dangerous: false,
            roots: default_roots(&base),
        }
    }
}

fn default_roots(base: &Path) -> Vec<Root> {
    vec![
        Root {
            alias: "agents".into(),
            path: resolve_path("~/.agents/skills", base),
            writable: true,
            include_hidden: false,
        },
        Root {
            alias: "claude".into(),
            path: resolve_path("~/.claude/skills", base),
            writable: false,
            include_hidden: false,
        },
        Root {
            alias: "pi".into(),
            path: resolve_path("~/.pi/agent/skills", base),
            writable: false,
            include_hidden: false,
        },
        Root {
            alias: "codex".into(),
            path: resolve_path("~/.codex/skills", base),
            writable: false,
            include_hidden: true,
        },
    ]
}

impl Config {
    /// 缺省配置路径：`XDG_CONFIG_HOME/iris/skill.toml` 或 `~/.config/iris/skill.toml`。
    pub fn default_path() -> Result<PathBuf, ConfigError> {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(dir).join("iris").join("skill.toml"));
        }
        let home = home_dir().ok_or(ConfigError::NoHome)?;
        Ok(home.join(".config").join("iris").join("skill.toml"))
    }

    /// 读取配置；文件不存在时生成默认配置并返回 `created = true`。
    pub async fn load_or_create(path: &Path) -> Result<(Self, bool), ConfigError> {
        match tokio::fs::read_to_string(path).await {
            Ok(text) => {
                let config = Self::from_toml(&text, path)?;
                Ok((config, false))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let text = default_toml();
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .map_err(|source| ConfigError::Io {
                            path: parent.to_path_buf(),
                            source,
                        })?;
                }
                tokio::fs::write(path, &text)
                    .await
                    .map_err(|source| ConfigError::Io {
                        path: path.to_path_buf(),
                        source,
                    })?;
                let config = Self::from_toml(&text, path)?;
                Ok((config, true))
            }
            Err(source) => Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// 从 TOML 文本解析；相对路径相对配置文件所在目录。
    pub fn from_toml(text: &str, path: &Path) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(text).map_err(|source| ConfigError::Toml {
            path: path.to_path_buf(),
            source,
        })?;
        let base = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let socket = resolve_path(raw.socket.as_deref().unwrap_or(DEFAULT_SOCKET), &base);
        let db = resolve_path(raw.db.as_deref().unwrap_or(DEFAULT_DB), &base);
        let roots = match raw.roots {
            Some(roots) => roots
                .into_iter()
                .map(|root| Root {
                    path: resolve_path(&root.path, &base),
                    alias: root.alias,
                    writable: root.writable,
                    include_hidden: root.include_hidden,
                })
                .collect(),
            None => default_roots(&base),
        };
        let config = Self {
            socket,
            socket_mode: raw.socket_mode.unwrap_or_else(|| "0660".to_string()),
            socket_dir: raw.socket_dir.unwrap_or_default(),
            socket_group: raw.socket_group.unwrap_or_default(),
            db,
            include_nested: raw.include_nested.unwrap_or(false),
            cache_ttl_ms: raw.cache_ttl_ms.unwrap_or(DEFAULT_CACHE_TTL_MS),
            page_size: raw.page_size.unwrap_or(DEFAULT_PAGE_SIZE),
            max_read_bytes: raw.max_read_bytes.unwrap_or(DEFAULT_MAX_READ_BYTES),
            max_response_bytes: raw.max_response_bytes.unwrap_or(DEFAULT_MAX_RESPONSE_BYTES),
            max_scan_depth: raw.max_scan_depth.unwrap_or(DEFAULT_MAX_SCAN_DEPTH),
            read_only: raw.read_only.unwrap_or(false),
            dangerous: raw.dangerous.unwrap_or(false),
            roots,
        };
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.page_size == 0 {
            return Err(ConfigError::Invalid("page_size 不能为 0".into()));
        }
        if self.max_read_bytes == 0 {
            return Err(ConfigError::Invalid("max_read_bytes 不能为 0".into()));
        }
        if self.max_response_bytes == 0 {
            return Err(ConfigError::Invalid("max_response_bytes 不能为 0".into()));
        }
        if self.max_scan_depth == 0 {
            return Err(ConfigError::Invalid("max_scan_depth 不能为 0".into()));
        }
        if self.read_only && self.dangerous {
            return Err(ConfigError::Invalid(
                "read_only 与 dangerous 不能同时为 true".into(),
            ));
        }
        if parse_octal_mode(&self.socket_mode).is_none() {
            return Err(ConfigError::Invalid(format!(
                "socket_mode 不是合法的八进制权限（如 0660）: {:?}",
                self.socket_mode
            )));
        }
        if self.socket_dir.contains('\0') {
            return Err(ConfigError::Invalid("socket_dir 不能包含 NUL 字符".into()));
        }
        let group = self.socket_group.trim();
        if group.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(ConfigError::Invalid(
                "socket_group 不能包含空白或控制字符".into(),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for root in &self.roots {
            if root.alias.is_empty() {
                return Err(ConfigError::Invalid("根 alias 不能为空".into()));
            }
            if !root
                .alias
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                || root.alias.starts_with('-')
            {
                return Err(ConfigError::Invalid(format!(
                    "根 alias {:?} 只能包含 ASCII 字母数字和 `-_.`，且不能以 `-` 开头",
                    root.alias
                )));
            }
            if !seen.insert(root.alias.clone()) {
                return Err(ConfigError::Invalid(format!(
                    "根 alias {:?} 重复",
                    root.alias
                )));
            }
            if root.path.as_os_str().is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "根 {:?} 的 path 不能为空",
                    root.alias
                )));
            }
        }
        Ok(())
    }

    /// 按别名找根。
    pub fn root(&self, alias: &str) -> Option<(usize, &Root)> {
        self.roots
            .iter()
            .enumerate()
            .find(|(_, root)| root.alias == alias)
    }

    /// 生效的套接字路径：`socket_dir` 非空时替换目录，保留 `socket` 的文件名。
    pub fn socket_path(&self) -> PathBuf {
        let dir = self.socket_dir.trim();
        if dir.is_empty() {
            return self.socket.clone();
        }
        let file_name = self
            .socket
            .file_name()
            .map(|name| name.to_os_string())
            .unwrap_or_else(|| std::ffi::OsString::from("skill.sock"));
        resolve_path(dir, Path::new(".")).join(file_name)
    }

    /// 解析后的套接字权限位。
    pub fn socket_mode_bits(&self) -> u32 {
        parse_octal_mode(&self.socket_mode).unwrap_or(0o660)
    }

    /// 第一个可写根（按配置顺序）。
    pub fn first_writable_root(&self) -> Option<(usize, &Root)> {
        self.roots
            .iter()
            .enumerate()
            .find(|(_, root)| root.writable)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawConfig {
    socket: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_mode")]
    socket_mode: Option<String>,
    socket_dir: Option<String>,
    socket_group: Option<String>,
    db: Option<String>,
    include_nested: Option<bool>,
    cache_ttl_ms: Option<u64>,
    page_size: Option<usize>,
    max_read_bytes: Option<u64>,
    max_response_bytes: Option<usize>,
    max_scan_depth: Option<usize>,
    read_only: Option<bool>,
    dangerous: Option<bool>,
    roots: Option<Vec<RawRoot>>,
}

#[derive(Debug, Deserialize)]
struct RawRoot {
    alias: String,
    path: String,
    #[serde(default)]
    writable: bool,
    #[serde(default)]
    include_hidden: bool,
}

/// 首次运行时写出的默认配置文本。
pub fn default_toml() -> String {
    r#"# the-iris skill 配置（首次运行自动生成）。
# socket 是 `skill serve` 监听的 Unix 域套接字；db 是 SQLite 索引库。
# 路径支持开头的 `~`；相对路径相对本配置文件所在目录解析。

socket = "~/.agents/skill.sock"
# 套接字权限（八进制）；默认 0660 便于同组服务（如系统服务 infer）连接。
# 跨 UID 接入时建议把 socket_dir 设到 /run/iris/skill/，并配 0660 + socket_group。
socket_mode = "0660"
# 可选：替换套接字目录（文件名沿用 socket 的文件名）。
socket_dir = ""
# 可选：套接字所属组（组名或 gid）；留空不改组。
socket_group = ""
db = "~/.agents/skill.db"

# 默认是否列出嵌套技能（也影响 SEP-2640 skills/list）。
include_nested = false
# 列表/读取结果的缓存提示（毫秒）。
cache_ttl_ms = 5000
# 列表分页每页条数。
page_size = 50
# 单个文件读取与写入的上限（字节）。
max_read_bytes = 1048576
# 单次列表响应的大致字节上限，超过时用游标分页。
max_response_bytes = 8388608
# 根扫描最大递归深度。
max_scan_depth = 8

# 只读模式：true 时只注册读工具（skills_list / skill_load / skill_read /
# skill_validate），守护进程只绑定读端点，不绑定写端点。
# 默认 false；默认的 `skill mcp` 本身就接读端点，所以智能体不改配置也是只读。
read_only = false
# 是否绑定 dangerous 端点（`<socket>.dangerous`）：只有打开它才注册 skill_delete。
# 普通写端点（`skill mcp --endpoint write`）仍然不含 skill_delete。默认 false。
dangerous = false

# 可写根优先，其余按配置顺序决定去重与重名优先级。
[[roots]]
alias = "agents"
path = "~/.agents/skills"
writable = true

[[roots]]
alias = "claude"
path = "~/.claude/skills"

[[roots]]
alias = "pi"
path = "~/.pi/agent/skills"

[[roots]]
alias = "codex"
path = "~/.codex/skills"
# 含 ~/.codex/skills/.system 下的内置技能。
include_hidden = true
"#
    .to_string()
}

fn deserialize_opt_mode<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Text(String),
        Number(u64),
    }
    Ok(
        Option::<Value>::deserialize(deserializer)?.map(|value| match value {
            Value::Text(text) => text,
            Value::Number(number) => format!("{number:o}"),
        }),
    )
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
        return Err(ConfigError::Invalid("socket_group 不能为空".into()));
    }
    if let Ok(gid) = name.parse::<u32>() {
        return Ok(gid);
    }
    let c_name = std::ffi::CString::new(name)
        .map_err(|_| ConfigError::Invalid("socket_group 含 NUL 字符".into()))?;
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

/// 家目录。
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// 展开路径开头的 `~`；相对路径基于 `base`。
pub fn resolve_path(raw: &str, base: &Path) -> PathBuf {
    let path = expand_home(raw);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

/// 展开开头的 `~` 与 `~/`。不处理 `~user`。
pub fn expand_home(raw: &str) -> PathBuf {
    let Some(rest) = raw.strip_prefix('~') else {
        return PathBuf::from(raw);
    };
    if !rest.is_empty() && !rest.starts_with('/') && !rest.starts_with('\\') {
        return PathBuf::from(raw);
    }
    match home_dir() {
        Some(home) => {
            let rest = rest.trim_start_matches(['/', '\\']);
            home.join(rest)
        }
        None => PathBuf::from(raw),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 默认配置包含四个根且只有_agents_可写() {
        let config = Config::default();
        let aliases: Vec<&str> = config.roots.iter().map(|r| r.alias.as_str()).collect();
        assert_eq!(aliases, ["agents", "claude", "pi", "codex"]);
        assert!(config.roots[0].writable);
        assert!(!config.roots[1].writable);
        assert!(!config.roots[2].writable);
        assert!(!config.roots[3].writable);
        assert!(config.roots[3].include_hidden);
        assert!(!config.include_nested);
    }

    #[tokio::test]
    async fn 配置不存在时生成默认配置并再次读取() {
        let dir = std::env::temp_dir().join(format!(
            "the-iris-skill-config-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("skill.toml");
        let (config, created) = Config::load_or_create(&path).await.unwrap();
        assert!(created);
        assert!(path.exists());
        assert_eq!(config.roots.len(), 4);
        assert_eq!(config.cache_ttl_ms, 5000);

        let (again, created) = Config::load_or_create(&path).await.unwrap();
        assert!(!created);
        assert_eq!(again.socket, config.socket);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 相对根路径相对配置文件目录解析() {
        let base = Path::new("/tmp/iris");
        let text = r#"
[[roots]]
alias = "proj"
path = "skills"
writable = true
"#;
        let config = Config::from_toml(text, &base.join("skill.toml")).unwrap();
        assert_eq!(config.roots.len(), 1);
        assert_eq!(config.roots[0].path, PathBuf::from("/tmp/iris/skills"));
        assert!(config.roots[0].writable);
    }

    #[test]
    fn alias_重复或含非法字符会被拒绝() {
        let dup = r#"
[[roots]]
alias = "a"
path = "/x"
[[roots]]
alias = "a"
path = "/y"
"#;
        assert!(Config::from_toml(dup, Path::new("/tmp/skill.toml")).is_err());
        let bad = r#"
[[roots]]
alias = "a/b"
path = "/x"
"#;
        assert!(Config::from_toml(bad, Path::new("/tmp/skill.toml")).is_err());
    }

    #[test]
    fn 默认配置路径遵循_xdg() {
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        // SAFETY: 只有本测试读写该环境变量，且测试结束会恢复。
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", "/tmp/iris-skill-xdg-test");
        }
        assert_eq!(
            Config::default_path().unwrap(),
            PathBuf::from("/tmp/iris-skill-xdg-test/iris/skill.toml")
        );
        unsafe {
            match previous {
                Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
        }
    }

    #[test]
    fn 只读模式与_dangerous_开关默认关闭且互斥() {
        let config = Config::default();
        assert!(!config.read_only);
        assert!(!config.dangerous);
        let text = r#"
read_only = true
dangerous = true
"#;
        assert!(Config::from_toml(text, Path::new("/tmp/skill.toml")).is_err());
        let text = r#"
read_only = true
"#;
        let config = Config::from_toml(text, Path::new("/tmp/skill.toml")).unwrap();
        assert!(config.read_only);
        assert!(!config.dangerous);
        let text = r#"
dangerous = true
"#;
        let config = Config::from_toml(text, Path::new("/tmp/skill.toml")).unwrap();
        assert!(!config.read_only);
        assert!(config.dangerous);
    }

    #[test]
    fn 默认配置文本能解析并保留可写根() {
        let config = Config::from_toml(&default_toml(), Path::new("/tmp/skill.toml")).unwrap();
        assert_eq!(config.roots.len(), 4);
        assert!(config.roots[0].writable);
        assert!(config.roots[3].include_hidden);
    }

    #[test]
    fn 套接字默认权限与目录配置() {
        let config = Config::default();
        assert_eq!(config.socket_mode, "0660");
        assert_eq!(config.socket_mode_bits(), 0o660);
        let text = r#"
socket = "/tmp/skill.sock"
socket_mode = "0660"
socket_dir = "/run/iris/skill"
socket_group = "1234"
"#;
        let config = Config::from_toml(text, Path::new("/tmp/skill.toml")).unwrap();
        assert_eq!(config.socket_mode_bits(), 0o660);
        assert_eq!(
            config.socket_path(),
            PathBuf::from("/run/iris/skill/skill.sock")
        );
        assert_eq!(resolve_group("1234").unwrap(), 1234);
        let bad = Config::from_toml("socket_mode = \"999\"", Path::new("/tmp/skill.toml"));
        assert!(bad.is_err());
    }
}
