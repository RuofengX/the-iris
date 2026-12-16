//! `skill` 的配置：只从 `IRIS_SKILL__*` 环境变量读。
//!
//! 标量（`SOCKET`、`DB`、`PAGE_SIZE`、`READ_ONLY` 等）由 `core::config`
//! 按 `__` 分层解析；`ROOTS` 是一个装 JSON 文本的环境变量：
//! `[{"alias":"agents","path":"~/.agents/skills","writable":true}]`。
//! 没设的键用本文件里的默认值，不认识的变量忽略。没有配置文件、没有
//! `--config`，也不生成默认配置。变量表见 `docs/design/config.md`。

use std::path::PathBuf;

use serde::Deserialize;
use thiserror::Error;

pub use core::config::{expand_home, parse_octal_mode};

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

impl From<core::ConfigError> for ConfigError {
    fn from(error: core::ConfigError) -> Self {
        match error {
            // figment 的错误文案已经带「配置不合法: 」前缀，只取内层避免重复。
            core::ConfigError::Figment(message) => Self::Env(message),
            other => Self::Env(other.to_string()),
        }
    }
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
const DEFAULT_PAGE_SIZE: usize = 50;
const DEFAULT_CACHE_TTL_MS: u64 = 5_000;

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
        let raw: RawConfig = core::config::from_env(PREFIX, JSON_KEYS)?;
        let socket = expand_home(raw.socket.as_deref().unwrap_or(DEFAULT_SOCKET));
        let db = expand_home(raw.db.as_deref().unwrap_or(DEFAULT_DB));
        let roots = match core::config::env_json::<Vec<RawRoot>>(&format!("{PREFIX}ROOTS"))? {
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
        core::config::socket_path(
            &self.socket.to_string_lossy(),
            &self.socket_dir,
            "skill.sock",
        )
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
    #[serde(default, deserialize_with = "core::config::deserialize_opt_mode")]
    socket_mode: Option<String>,
    socket_dir: Option<String>,
    #[serde(default, deserialize_with = "core::config::deserialize_opt_text")]
    socket_group: Option<String>,
    db: Option<String>,
    include_nested: Option<bool>,
    cache_ttl_ms: Option<u64>,
    page_size: Option<usize>,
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

/// 解析组名或数字 gid，返回 gid。
pub fn resolve_group(name: &str) -> Result<u32, ConfigError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ConfigError::Invalid("socket_group 不能为空".into()));
    }
    if name.contains('\0') {
        return Err(ConfigError::Invalid("socket_group 含 NUL 字符".into()));
    }
    core::config::resolve_group(name)
        .ok_or_else(|| ConfigError::Invalid(format!("socket_group 不存在: {name}")))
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
