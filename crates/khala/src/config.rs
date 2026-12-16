//! khala 自己的配置：`khala.toml` 里的 `[khala]` 段。
//!
//! `core` 的 [`core::config::Config`] 负责它要用的字段（`[daemon]` 与 `[agent]`）；
//! 本模块读取同一份 `khala.toml` 里的 `[khala]` 段，不修改 `core`。
//! 优先级与 `core` 一致：代码默认值 < `/etc/iris/khala.toml`（irisOS 分发）<
//! 给定用户配置（缺省 `~/.config/iris/khala.toml`）< `IRIS_*` 环境变量
//! （双下划线分层）。`IRIS_KHALA__DB_DIR`、`IRIS_KHALA__A2A__CARD_URL` 等
//! 覆盖对应字段。
//!
//! 内核命令行 `irisos.*` 不承载 khala 的 A2A 凭据；密钥类字段只从配置文件或
//! 环境变量读取。

use std::path::{Path, PathBuf};

use core::config::{ConfigSources, expand_home};
use figment::Figment;
use figment::providers::{Env, Format, Toml};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 配置文件名里的模块名（`khala.toml`）。
pub const MODULE: &str = "khala";

/// 读 khala 配置失败。
#[derive(Debug, Error)]
#[error("khala 配置不合法：{0}")]
pub struct ConfigError(pub String);

/// 配置文件里的 `[khala]` 段。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct KhalaConfig {
    /// SQLite 数据库目录。`graphs.db`、`experiences.db`、`methods.db` 分别存放
    /// 图谱、经验与方法三个模块的独立库。
    pub db_dir: String,
    /// 节点作用域 MCP 套接字目录；留空时用 `<db_dir>/node-sockets`。
    pub node_socket_dir: String,
    /// 控制端点套接字权限（八进制，默认 `0660`）。
    #[serde(deserialize_with = "deserialize_mode")]
    pub socket_mode: String,
    /// 可选的控制端点套接字目录；留空沿用 core `daemon.socket_path` 的目录，
    /// 非空时替换目录并保留 `daemon.socket_path` 的文件名。
    pub socket_dir: String,
    /// 可选的控制端点套接字所属组（组名或数字 gid）。
    pub socket_group: String,
    /// 节点作用域套接字权限（八进制，默认 `0660`）。
    #[serde(deserialize_with = "deserialize_mode")]
    pub node_socket_mode: String,
    /// 可选的节点作用域套接字所属组。
    pub node_socket_group: String,
    /// 节点作用域套接字目录权限（八进制，默认 `0700`；跨 UID 时可设 `0750`）。
    #[serde(deserialize_with = "deserialize_mode")]
    pub node_socket_dir_mode: String,
    /// A2A（infer）连接配置。
    pub a2a: A2aConfig,
}

impl Default for KhalaConfig {
    fn default() -> Self {
        Self {
            db_dir: "~/.agents/khala".to_string(),
            node_socket_dir: String::new(),
            socket_mode: "0660".to_string(),
            socket_dir: String::new(),
            socket_group: String::new(),
            node_socket_mode: "0660".to_string(),
            node_socket_group: String::new(),
            node_socket_dir_mode: "0700".to_string(),
            a2a: A2aConfig::default(),
        }
    }
}

/// 连接 infer 的 A2A 配置。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct A2aConfig {
    /// infer 的 AgentCard 地址。可以写 base URL（如 `http://127.0.0.1:8080`），
    /// 也可以写完整的 `.../.well-known/agent-card.json`。
    pub card_url: String,
    /// 直接写在配置里的 Bearer 凭据（不推荐；优先用环境变量或文件）。
    pub bearer_token: String,
    /// Bearer 凭据所在的环境变量名；留空或变量名为空表示不读环境变量。
    pub bearer_token_env: String,
    /// Bearer 凭据文件路径（支持 `~`）；留空表示不读文件。
    pub bearer_token_file: String,
}

impl Default for A2aConfig {
    fn default() -> Self {
        Self {
            card_url: "http://127.0.0.1:8080".to_string(),
            bearer_token: String::new(),
            bearer_token_env: "IRIS_KHALA_A2A_TOKEN".to_string(),
            bearer_token_file: String::new(),
        }
    }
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

/// 整份配置文件的读取外壳：只取 `[khala]`。
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct KhalaRoot {
    khala: KhalaConfig,
}

impl KhalaConfig {
    /// 按标准来源链读 `khala.toml`；文件不存在时给默认值。
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        Self::load_sources(&ConfigSources::standard(MODULE, path))
    }

    /// 按给定来源读配置，测试可注入临时文件与环境开关。
    pub fn load_sources(sources: &ConfigSources) -> Result<Self, ConfigError> {
        let mut figment = Figment::new();
        for path in std::iter::once(&sources.system).chain(sources.user.iter()) {
            figment = figment.merge(Toml::file(path));
        }
        if sources.env {
            figment = figment.merge(Env::prefixed("IRIS_").split("__"));
        }
        let config = figment
            .extract::<KhalaRoot>()
            .map(|root| root.khala)
            .map_err(|error| ConfigError(error.to_string()))?;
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

    /// 生效的控制端点套接字路径：`socket_dir` 非空时替换目录，保留
    /// `daemon.socket_path` 的文件名；否则沿用 core 的路径。
    pub fn control_socket_path(&self, base: &Path) -> PathBuf {
        let dir = self.socket_dir.trim();
        if dir.is_empty() {
            return base.to_path_buf();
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

    #[test]
    fn 套接字配置默认值与路径推导() {
        let config = KhalaConfig::default();
        assert_eq!(config.socket_mode, "0660");
        assert_eq!(config.node_socket_mode, "0660");
        assert_eq!(config.node_socket_dir_mode, "0700");
        assert_eq!(config.socket_mode_bits(), 0o660);
        assert_eq!(config.node_socket_mode_bits(), 0o660);
        assert_eq!(
            config.control_socket_path(Path::new("/tmp/khala.sock")),
            PathBuf::from("/tmp/khala.sock")
        );
        let mut custom = config.clone();
        custom.socket_dir = "/run/iris/khala".to_string();
        assert_eq!(
            custom.control_socket_path(Path::new("/home/iris/.agents/khala.sock")),
            PathBuf::from("/run/iris/khala/khala.sock")
        );
        assert_eq!(parse_octal_mode("0750"), Some(0o750));
        assert_eq!(parse_octal_mode("0o660"), Some(0o660));
        assert_eq!(parse_octal_mode("999"), None);
    }
}
