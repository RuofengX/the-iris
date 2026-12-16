//! `skill` 的配置：只从 `IRIS_SKILL__*` 环境变量读。
//!
//! 标量（`SOCKET`、`DB`、`PAGE_SIZE`、`READ_ONLY` 等）由 figment 按 `__`
//! 分层解析；`ROOTS` 是一个装 JSON 文本的环境变量：
//! `[{"alias":"agents","path":"~/.agents/skills","writable":true}]`。
//! 没设的键用本文件里的默认值，不认识的变量忽略。没有配置文件、没有
//! `--config`，也不生成默认配置。变量表见 `docs/design/config.md`。

use std::path::PathBuf;

use figment::Figment;
use figment::providers::Env;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

/// 环境变量前缀。
const PREFIX: &str = "IRIS_SKILL__";
/// 装 JSON 文本的键（前缀后的名字），不交给 figment。
const JSON_KEYS: &[&str] = &["ROOTS"];

/// 配置错误。
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("配置不合法: {0}")]
    Env(String),

    #[error("配置无效: {0}")]
    Invalid(String),
}

/// 一个扫描根。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    /// 根别名，同时是 URI 的命名空间：`skill://<alias>/<name>/SKILL.md`。
    pub alias: String,
    /// 根目录路径（已展开 `~`）。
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
        Self {
            socket: expand_home(DEFAULT_SOCKET),
            socket_mode: "0660".to_string(),
            socket_dir: String::new(),
            socket_group: String::new(),
            db: expand_home(DEFAULT_DB),
            include_nested: false,
            cache_ttl_ms: DEFAULT_CACHE_TTL_MS,
            page_size: DEFAULT_PAGE_SIZE,
            max_read_bytes: DEFAULT_MAX_READ_BYTES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_scan_depth: DEFAULT_MAX_SCAN_DEPTH,
            read_only: false,
            dangerous: false,
            roots: default_roots(),
        }
    }
}

fn default_roots() -> Vec<Root> {
    vec![
        Root {
            alias: "agents".into(),
            path: expand_home("~/.agents/skills"),
            writable: true,
            include_hidden: false,
        },
        Root {
            alias: "claude".into(),
            path: expand_home("~/.claude/skills"),
            writable: false,
            include_hidden: false,
        },
        Root {
            alias: "pi".into(),
            path: expand_home("~/.pi/agent/skills"),
            writable: false,
            include_hidden: false,
        },
        Root {
            alias: "codex".into(),
            path: expand_home("~/.codex/skills"),
            writable: false,
            include_hidden: true,
        },
    ]
}

impl Config {
    /// 从 `IRIS_SKILL__*` 环境变量读配置；没设的键用默认值，读到的值要过校验。
    pub fn load() -> Result<Self, ConfigError> {
        let raw: RawConfig = from_env(JSON_KEYS)?;
        let socket = expand_home(raw.socket.as_deref().unwrap_or(DEFAULT_SOCKET));
        let db = expand_home(raw.db.as_deref().unwrap_or(DEFAULT_DB));
        let roots = match env_json::<Vec<RawRoot>>("ROOTS")? {
            Some(roots) => roots
                .into_iter()
                .map(|root| Root {
                    path: expand_home(&root.path),
                    alias: root.alias,
                    writable: root.writable,
                    include_hidden: root.include_hidden,
                })
                .collect(),
            None => default_roots(),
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
        expand_home(dir).join(file_name)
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

/// 按 `IRIS_SKILL__` 前缀读环境变量并解析成 `T`。
///
/// 标量与子表交给 figment 按 `__` 分层解析；`json_keys` 里的键不交给它，
/// 由 [`env_json`] 自己读。
fn from_env<T: DeserializeOwned>(json_keys: &[&str]) -> Result<T, ConfigError> {
    Figment::new()
        .merge(Env::prefixed(PREFIX).ignore(json_keys).split("__"))
        .extract()
        .map_err(|error| ConfigError::Env(error.to_string()))
}

/// 读一个装 JSON 文本的环境变量（`IRIS_SKILL__<key>`）；没设或空白返回 `None`。
fn env_json<T: DeserializeOwned>(key: &str) -> Result<Option<T>, ConfigError> {
    let name = format!("{PREFIX}{key}");
    let raw = match std::env::var(&name) {
        Ok(raw) if !raw.trim().is_empty() => raw,
        _ => return Ok(None),
    };
    serde_json::from_str(raw.trim())
        .map(Some)
        .map_err(|error| ConfigError::Env(format!("环境变量 {name} 不是合法 JSON: {error}")))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawConfig {
    socket: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_mode")]
    socket_mode: Option<String>,
    socket_dir: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_text")]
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
            // 环境变量里的 `0660` 会被 figment 解析成整数 660；按十进制文本
            // 还原，后面 `parse_octal_mode` 再把它当八进制数字解析。
            Value::Number(number) => number.to_string(),
        }),
    )
}

/// 纯数字（例如数字 gid）与 `true`/`false` 会被 figment 解析成对应类型；
/// 这里按原文本还原成字符串，避免这些合法字符串值解析失败。
fn deserialize_opt_text<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Text(String),
        Number(u64),
        Bool(bool),
    }
    Ok(
        Option::<Value>::deserialize(deserializer)?.map(|value| match value {
            Value::Text(text) => text,
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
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

    /// 环境变量是进程级状态，测试之间必须串行。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 每个测试可能设置的变量；测试开始与结束都清掉。
    const KEYS: &[&str] = &[
        "IRIS_SKILL__SOCKET",
        "IRIS_SKILL__SOCKET_MODE",
        "IRIS_SKILL__SOCKET_DIR",
        "IRIS_SKILL__SOCKET_GROUP",
        "IRIS_SKILL__DB",
        "IRIS_SKILL__ROOTS",
        "IRIS_SKILL__INCLUDE_NESTED",
        "IRIS_SKILL__CACHE_TTL_MS",
        "IRIS_SKILL__PAGE_SIZE",
        "IRIS_SKILL__MAX_READ_BYTES",
        "IRIS_SKILL__MAX_RESPONSE_BYTES",
        "IRIS_SKILL__MAX_SCAN_DEPTH",
        "IRIS_SKILL__READ_ONLY",
        "IRIS_SKILL__DANGEROUS",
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
    fn 默认配置包含四个根且只有_agents_可写() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        let config = Config::load().unwrap();
        let aliases: Vec<&str> = config.roots.iter().map(|r| r.alias.as_str()).collect();
        assert_eq!(aliases, ["agents", "claude", "pi", "codex"]);
        assert!(config.roots[0].writable);
        assert!(!config.roots[1].writable);
        assert!(!config.roots[2].writable);
        assert!(!config.roots[3].writable);
        assert!(config.roots[3].include_hidden);
        assert!(!config.include_nested);
        assert_eq!(config.cache_ttl_ms, 5000);
        assert_eq!(config.page_size, 50);
        assert_eq!(config.max_read_bytes, 1024 * 1024);
        assert_eq!(config.max_scan_depth, 8);
    }

    #[test]
    fn 环境变量覆盖标量与_roots() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_SKILL__SOCKET", "/tmp/skill-test.sock");
            std::env::set_var("IRIS_SKILL__DB", "/tmp/skill-test.db");
            std::env::set_var("IRIS_SKILL__PAGE_SIZE", "25");
            std::env::set_var("IRIS_SKILL__MAX_READ_BYTES", "4096");
            std::env::set_var("IRIS_SKILL__INCLUDE_NESTED", "true");
            std::env::set_var("IRIS_SKILL__DANGEROUS", "true");
            std::env::set_var(
                "IRIS_SKILL__ROOTS",
                r#"[{"alias":"proj","path":"~/.agents/proj","writable":true,"include_hidden":true}]"#,
            );
            std::env::set_var("IRIS_SKILL__NOPE", "ignored");
        }
        let config = Config::load().unwrap();
        clear();

        assert_eq!(config.socket, PathBuf::from("/tmp/skill-test.sock"));
        assert_eq!(config.db, PathBuf::from("/tmp/skill-test.db"));
        assert_eq!(config.page_size, 25);
        assert_eq!(config.max_read_bytes, 4096);
        assert!(config.include_nested);
        assert!(config.dangerous);
        assert!(!config.read_only);
        assert_eq!(config.roots.len(), 1);
        assert_eq!(config.roots[0].alias, "proj");
        assert_eq!(config.roots[0].path, expand_home("~/.agents/proj"));
        assert!(config.roots[0].writable);
        assert!(config.roots[0].include_hidden);
    }

    #[test]
    fn 非法_roots_json_报配置错() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_SKILL__ROOTS", "[{\"alias\":");
        }
        let result = Config::load();
        clear();
        let error = result.expect_err("非法 JSON 应报错");
        assert!(
            error.to_string().contains("IRIS_SKILL__ROOTS"),
            "实际: {error}"
        );
    }

    #[test]
    fn alias_重复或含非法字符会被拒绝() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        let dup = Config {
            roots: vec![
                Root {
                    alias: "a".into(),
                    path: PathBuf::from("/x"),
                    writable: false,
                    include_hidden: false,
                },
                Root {
                    alias: "a".into(),
                    path: PathBuf::from("/y"),
                    writable: false,
                    include_hidden: false,
                },
            ],
            ..Config::default()
        };
        assert!(dup.validate().is_err());
        let bad = Config {
            roots: vec![Root {
                alias: "a/b".into(),
                path: PathBuf::from("/x"),
                writable: false,
                include_hidden: false,
            }],
            ..Config::default()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn 只读模式与_dangerous_开关默认关闭且互斥() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        let config = Config::default();
        assert!(!config.read_only);
        assert!(!config.dangerous);

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_SKILL__READ_ONLY", "true");
            std::env::set_var("IRIS_SKILL__DANGEROUS", "true");
        }
        let both = Config::load();
        clear();
        assert!(both.is_err(), "read_only 与 dangerous 同时为 true 应报错");

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_SKILL__READ_ONLY", "true");
        }
        let readonly = Config::load().unwrap();
        clear();
        assert!(readonly.read_only);
        assert!(!readonly.dangerous);

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_SKILL__DANGEROUS", "true");
        }
        let dangerous = Config::load().unwrap();
        clear();
        assert!(!dangerous.read_only);
        assert!(dangerous.dangerous);
    }

    #[test]
    fn 套接字默认权限与目录配置() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        let config = Config::default();
        assert_eq!(config.socket_mode, "0660");
        assert_eq!(config.socket_mode_bits(), 0o660);

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_SKILL__SOCKET", "/tmp/skill.sock");
            std::env::set_var("IRIS_SKILL__SOCKET_MODE", "0660");
            std::env::set_var("IRIS_SKILL__SOCKET_DIR", "/run/iris/skill");
            std::env::set_var("IRIS_SKILL__SOCKET_GROUP", "1234");
        }
        let config = Config::load().unwrap();
        clear();
        assert_eq!(config.socket_mode_bits(), 0o660);
        assert_eq!(
            config.socket_path(),
            PathBuf::from("/run/iris/skill/skill.sock")
        );
        assert_eq!(resolve_group("1234").unwrap(), 1234);

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_SKILL__SOCKET_MODE", "999");
        }
        let bad = Config::load();
        clear();
        assert!(bad.is_err());
    }
}
