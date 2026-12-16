//! khala 的配置：只从 `IRIS_KHALA__*` 环境变量读。
//!
//! 标量与子表（`SOCKET`、`DB_DIR`、`MAX_GRAPHS`、`A2A__CARD_URL` 等）交给
//! `core::config::from_env` 按 `__` 分层解析；没设的键用本文件里的默认值，
//! 不认识的变量忽略。没有配置文件、没有 `--config`，也不生成默认配置。
//! 变量表见 `docs/design/config.md`。

use std::path::PathBuf;

use core::config::expand_home;
use serde::Deserialize;
use thiserror::Error;

/// 环境变量前缀。
const PREFIX: &str = "IRIS_KHALA__";

/// 读 khala 配置失败。
#[derive(Debug, Error)]
#[error("khala 配置不合法：{0}")]
pub struct ConfigError(pub String);

/// khala 的配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct KhalaConfig {
    /// 控制端点（读）套接字路径；写端点是它加 `.write`。`~` 展开成家目录。
    pub socket: String,
    /// SQLite 数据库目录。`graphs.db`、`experiences.db`、`methods.db` 分别存放
    /// 图谱、经验与方法三个模块的独立库。
    pub db_dir: String,
    /// 节点作用域 MCP 套接字目录；留空时用 `<db_dir>/node-sockets`。
    pub node_socket_dir: String,
    /// 控制端点套接字权限（八进制，默认 `0660`）。
    #[serde(deserialize_with = "deserialize_mode")]
    pub socket_mode: String,
    /// 可选的控制端点套接字目录；留空沿用 `socket` 的目录，非空时替换目录并
    /// 保留 `socket` 的文件名。
    pub socket_dir: String,
    /// 可选的控制端点套接字所属组（组名或数字 gid）。
    #[serde(deserialize_with = "deserialize_text")]
    pub socket_group: String,
    /// 节点作用域套接字权限（八进制，默认 `0660`）。
    #[serde(deserialize_with = "deserialize_mode")]
    pub node_socket_mode: String,
    /// 可选的节点作用域套接字所属组。
    #[serde(deserialize_with = "deserialize_text")]
    pub node_socket_group: String,
    /// 节点作用域套接字目录权限（八进制，默认 `0700`；跨 UID 时可设 `0750`）。
    #[serde(deserialize_with = "deserialize_mode")]
    pub node_socket_dir_mode: String,
    /// A2A（infer）连接配置。
    pub a2a: A2aConfig,
    /// 同时保留的图数量上限。
    pub max_graphs: usize,
    /// 每张图同时运行的节点数上限。
    pub max_parallel_nodes: usize,
    /// 全局同时进行的模型调用数上限。
    pub model_concurrency: usize,
    /// 节点失败重试次数（总尝试次数 `retries + 1`）。
    pub retries: usize,
}

impl Default for KhalaConfig {
    fn default() -> Self {
        Self {
            socket: "~/.agents/khala.sock".to_string(),
            db_dir: "~/.agents/khala".to_string(),
            node_socket_dir: String::new(),
            socket_mode: "0660".to_string(),
            socket_dir: String::new(),
            socket_group: String::new(),
            node_socket_mode: "0660".to_string(),
            node_socket_group: String::new(),
            node_socket_dir_mode: "0700".to_string(),
            a2a: A2aConfig::default(),
            max_graphs: 16,
            max_parallel_nodes: 4,
            model_concurrency: 8,
            retries: 3,
        }
    }
}

/// 连接 infer 的 A2A 配置。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct A2aConfig {
    /// infer 的 AgentCard 地址。可以写 base URL（如 `http://127.0.0.1:8080`），
    /// 也可以写完整的 `.../.well-known/agent-card.json`。
    pub card_url: String,
    /// 直接写在配置里的 Bearer 凭据（不推荐；优先用环境变量或文件）。
    #[serde(deserialize_with = "deserialize_text")]
    pub bearer_token: String,
    /// Bearer 凭据所在的环境变量名；留空或变量名为空表示不读环境变量。
    pub bearer_token_env: String,
    /// Bearer 凭据文件路径（支持 `~`）；留空表示不读文件。
    pub bearer_token_file: String,
}

impl A2aConfig {
    /// 生效的 Bearer 凭据。优先级：文件 > 环境变量 > 配置里的明文字段。
    /// 空内容自动跳过；都为空时返回 `None`（不发 Authorization 头）。
    pub fn bearer(&self) -> Option<String> {
        let file = self.bearer_token_file.trim();
        if !file.is_empty() {
            let path = expand_home(file);
            if let Ok(text) = std::fs::read_to_string(path)
                && !text.trim().is_empty()
            {
                return Some(text.trim().to_string());
            }
        }
        let env = self.bearer_token_env.trim();
        if !env.is_empty()
            && let Ok(value) = std::env::var(env)
            && !value.trim().is_empty()
        {
            return Some(value.trim().to_string());
        }
        let direct = self.bearer_token.trim();
        if direct.is_empty() {
            None
        } else {
            Some(direct.to_string())
        }
    }
}

impl KhalaConfig {
    /// 从 `IRIS_KHALA__*` 环境变量读配置，并校验。没设的键用默认值。
    pub fn load() -> Result<Self, ConfigError> {
        let config: Self =
            core::config::from_env(PREFIX, &[]).map_err(|error| ConfigError(error.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        for (name, value) in [
            ("socket_mode", &self.socket_mode),
            ("node_socket_mode", &self.node_socket_mode),
            ("node_socket_dir_mode", &self.node_socket_dir_mode),
        ] {
            if parse_octal_mode(value).is_none() {
                return Err(ConfigError(format!(
                    "{name} 不是合法的八进制权限（如 0660）: {value:?}"
                )));
            }
        }
        for (name, value) in [
            ("socket_dir", &self.socket_dir),
            ("node_socket_dir", &self.node_socket_dir),
        ] {
            if value.contains('\0') {
                return Err(ConfigError(format!("{name} 不能包含 NUL 字符")));
            }
        }
        for (name, value) in [
            ("socket_group", &self.socket_group),
            ("node_socket_group", &self.node_socket_group),
        ] {
            if value
                .trim()
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(ConfigError(format!("{name} 不能包含空白或控制字符")));
            }
        }
        Ok(())
    }

    /// 数据库目录，展开 `~`。
    pub fn db_dir(&self) -> PathBuf {
        expand_home(&self.db_dir)
    }

    /// 节点作用域 MCP 套接字目录，展开 `~`。
    pub fn node_socket_dir(&self) -> PathBuf {
        let raw = self.node_socket_dir.trim();
        if raw.is_empty() {
            return self.db_dir().join("node-sockets");
        }
        expand_home(raw)
    }

    /// 生效的控制端点套接字路径：`socket_dir` 非空时替换目录，保留 `socket`
    /// 的文件名；否则沿用 `socket`；都展开 `~`。
    pub fn control_socket_path(&self) -> PathBuf {
        let base = expand_home(self.socket.trim());
        let dir = self.socket_dir.trim();
        if dir.is_empty() {
            return base;
        }
        let file_name = base
            .file_name()
            .map(|name| name.to_os_string())
            .unwrap_or_else(|| std::ffi::OsString::from("khala.sock"));
        expand_home(dir).join(file_name)
    }

    /// 控制端点套接字权限位。
    pub fn socket_mode_bits(&self) -> u32 {
        parse_octal_mode(&self.socket_mode).unwrap_or(0o660)
    }

    /// 节点作用域套接字权限位。
    pub fn node_socket_mode_bits(&self) -> u32 {
        parse_octal_mode(&self.node_socket_mode).unwrap_or(0o660)
    }

    /// 节点作用域套接字目录权限位。
    pub fn node_socket_dir_mode_bits(&self) -> u32 {
        parse_octal_mode(&self.node_socket_dir_mode).unwrap_or(0o700)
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
        // 环境变量里的 `0660` 会被 figment 解析成整数 660；按十进制文本还原，
        // 后面 `parse_octal_mode` 再把它当八进制数字解析。
        Value::Number(number) => Ok(number.to_string()),
    }
}

/// 纯数字（例如数字 gid）与 `true`/`false` 会被 figment 解析成对应类型；
/// 这里按原文本还原成字符串，避免这些合法字符串值解析失败。
fn deserialize_text<'de, D>(deserializer: D) -> Result<String, D::Error>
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
    Ok(match Value::deserialize(deserializer)? {
        Value::Text(text) => text,
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
    })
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
        return Err(ConfigError("socket_group 不能为空".to_string()));
    }
    if let Ok(gid) = name.parse::<u32>() {
        return Ok(gid);
    }
    let c_name = std::ffi::CString::new(name)
        .map_err(|_| ConfigError("socket_group 含 NUL 字符".to_string()))?;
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
            return Err(ConfigError(format!(
                "解析 socket_group `{name}` 失败: {}",
                std::io::Error::from_raw_os_error(code)
            )));
        }
        if result.is_null() {
            return Err(ConfigError(format!("socket_group 不存在: {name}")));
        }
        return Ok(group.gr_gid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 环境变量是进程级状态，测试之间必须串行。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 每个测试可能设置的变量；测试开始与结束都清掉。
    const KEYS: &[&str] = &[
        "IRIS_KHALA__SOCKET",
        "IRIS_KHALA__DB_DIR",
        "IRIS_KHALA__SOCKET_DIR",
        "IRIS_KHALA__SOCKET_MODE",
        "IRIS_KHALA__SOCKET_GROUP",
        "IRIS_KHALA__NODE_SOCKET_DIR",
        "IRIS_KHALA__NODE_SOCKET_MODE",
        "IRIS_KHALA__NODE_SOCKET_DIR_MODE",
        "IRIS_KHALA__A2A__CARD_URL",
        "IRIS_KHALA__A2A__BEARER_TOKEN_ENV",
        "IRIS_KHALA__MAX_GRAPHS",
        "IRIS_KHALA__MAX_PARALLEL_NODES",
        "IRIS_KHALA__MODEL_CONCURRENCY",
        "IRIS_KHALA__RETRIES",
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
    fn 套接字配置默认值与路径推导() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        let config = KhalaConfig::load().unwrap();
        assert_eq!(config.socket, "~/.agents/khala.sock");
        assert_eq!(config.socket_mode, "0660");
        assert_eq!(config.node_socket_mode, "0660");
        assert_eq!(config.node_socket_dir_mode, "0700");
        assert_eq!(config.socket_mode_bits(), 0o660);
        assert_eq!(config.node_socket_mode_bits(), 0o660);
        assert_eq!(config.max_graphs, 16);
        assert_eq!(config.max_parallel_nodes, 4);
        assert_eq!(config.model_concurrency, 8);
        assert_eq!(config.retries, 3);
        assert_eq!(
            config.control_socket_path(),
            expand_home("~/.agents/khala.sock")
        );
        let mut custom = config.clone();
        custom.socket_dir = "/run/iris/khala".to_string();
        assert_eq!(
            custom.control_socket_path(),
            PathBuf::from("/run/iris/khala/khala.sock")
        );
        assert_eq!(parse_octal_mode("0750"), Some(0o750));
        assert_eq!(parse_octal_mode("0o660"), Some(0o660));
        assert_eq!(parse_octal_mode("999"), None);
    }

    #[test]
    fn 环境变量覆盖标量与子表() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_KHALA__SOCKET", "/tmp/khala-test.sock");
            std::env::set_var("IRIS_KHALA__DB_DIR", "/tmp/khala-db");
            std::env::set_var("IRIS_KHALA__SOCKET_MODE", "0640");
            std::env::set_var("IRIS_KHALA__NODE_SOCKET_DIR_MODE", "0750");
            std::env::set_var("IRIS_KHALA__A2A__CARD_URL", "http://127.0.0.1:9000");
            std::env::set_var("IRIS_KHALA__A2A__BEARER_TOKEN_ENV", "IRIS_TEST_KHALA_TOKEN");
            std::env::set_var("IRIS_KHALA__MAX_GRAPHS", "4");
            std::env::set_var("IRIS_KHALA__MAX_PARALLEL_NODES", "2");
            std::env::set_var("IRIS_KHALA__MODEL_CONCURRENCY", "3");
            std::env::set_var("IRIS_KHALA__RETRIES", "1");
            std::env::set_var("IRIS_KHALA__NOPE", "1");
        }
        let config = KhalaConfig::load().unwrap();
        clear();

        assert_eq!(config.socket, "/tmp/khala-test.sock");
        assert_eq!(config.db_dir, "/tmp/khala-db");
        assert_eq!(config.socket_mode_bits(), 0o640);
        assert_eq!(config.node_socket_dir_mode_bits(), 0o750);
        assert_eq!(config.a2a.card_url, "http://127.0.0.1:9000");
        assert_eq!(config.a2a.bearer_token_env, "IRIS_TEST_KHALA_TOKEN");
        assert_eq!(config.max_graphs, 4);
        assert_eq!(config.max_parallel_nodes, 2);
        assert_eq!(config.model_concurrency, 3);
        assert_eq!(config.retries, 1);
        assert_eq!(
            config.control_socket_path(),
            PathBuf::from("/tmp/khala-test.sock")
        );
        assert_eq!(config.db_dir(), PathBuf::from("/tmp/khala-db"));
        assert_eq!(
            config.node_socket_dir(),
            PathBuf::from("/tmp/khala-db/node-sockets")
        );
    }

    #[test]
    fn 非法权限被拒绝() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_KHALA__SOCKET_MODE", "999");
        }
        let result = KhalaConfig::load();
        clear();
        assert!(result.is_err(), "非法权限应当报配置错");
    }
}
