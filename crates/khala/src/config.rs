//! khala 自己的配置段：`[khala]`。
//!
//! `iris-core` 的 [`iris_core::config::Config`] 负责原有字段（守护进程套接字、
//! 并发配置等）；本模块读取同一份配置文件里的 `[khala]` 段，不修改 `iris-core`。
//! 优先级与 `iris-core` 一致：代码默认值 < `/usr/share/iris/config.toml` <
//! `/etc/iris/config.toml` < 给定用户配置 < `IRIS_*` 环境变量（双下划线分层）。
//! `IRIS_KHALA__DB_DIR`、`IRIS_KHALA__A2A__CARD_URL` 等覆盖对应字段。
//!
//! 内核命令行 `irisos.*` 不承载 khala 的 A2A 凭据；密钥类字段只从配置文件或
//! 环境变量读取。

use std::path::{Path, PathBuf};

use figment::Figment;
use figment::providers::{Env, Format, Toml};
use iris_core::config::{ConfigSources, expand_home};
use serde::{Deserialize, Serialize};
use thiserror::Error;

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
    /// A2A（infer）连接配置。
    pub a2a: A2aConfig,
}

impl Default for KhalaConfig {
    fn default() -> Self {
        Self {
            db_dir: "~/.agents/khala".to_string(),
            node_socket_dir: String::new(),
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
    /// 按标准来源链读配置；文件不存在时给默认值。
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        Self::load_sources(&ConfigSources::standard(path))
    }

    /// 按给定来源读配置，测试可注入临时文件与环境开关。
    pub fn load_sources(sources: &ConfigSources) -> Result<Self, ConfigError> {
        let mut figment = Figment::new();
        for path in [&sources.share, &sources.system]
            .into_iter()
            .chain(sources.user.iter())
        {
            figment = figment.merge(Toml::file(path));
        }
        if sources.env {
            figment = figment.merge(Env::prefixed("IRIS_").split("__"));
        }
        figment
            .extract::<KhalaRoot>()
            .map(|root| root.khala)
            .map_err(|error| ConfigError(error.to_string()))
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
}
