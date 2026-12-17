//! infer 的配置：只从 `IRIS_INFER__*` 环境变量读。
//!
//! infer 是本机 UDS 推理进程：不监听网络、不做鉴权；调用者在 A2A 请求
//! metadata 的 `iris.mcp` 里按请求提供任意 stdio / HTTP MCP。智能体共享的
//! 默认 MCP 用 `IRIS_INFER__DEFAULT_MCP`（JSON 数组）配置。
//!
//! - 标量与子表（`IRIS_INFER__SOCKET`、`IRIS_INFER__PROVIDER__MODEL`、
//!   `IRIS_INFER__PROVIDERS__<NAME>__MODEL` 等）由 `core::config::from_env`
//!   交给 figment 按 `__` 分层解析；
//! - 列表类（`AGENTS`、`DEFAULT_MCP`）是装 JSON 文本的环境变量，自己解析。
//!
//! 没设的键用本文件里的默认值，不认识的变量忽略；没有配置文件，也不生成默认
//! 配置文件。变量表见 `docs/design/config.md`。

use std::collections::BTreeMap;
use std::path::PathBuf;

use core::McpConfig;
use core::config::{ModelError, Provider, ResolvedModel};
use rig_core::DynModel;
use rig_core::operation::Completion;
use serde::Deserialize;

/// 环境变量前缀。
const PREFIX: &str = "IRIS_INFER__";
/// 默认 UDS 路径。
pub const DEFAULT_SOCKET: &str = "/run/iris/sockets/infer.sock";

/// infer 的配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 默认模型提供方。
    pub provider: Provider,
    /// 命名的模型提供方。模型引用写 `名称/模型` 时查这里。
    pub providers: BTreeMap<String, Provider>,
    /// 监听的 Unix 域套接字路径；infer 只提供本机 UDS 入口。
    pub socket: String,
    /// 会话存储的 SQLite 库。`~` 展开成家目录。
    pub db: String,
    /// 智能体列表。
    pub agents: Vec<InferAgent>,
    /// 所有智能体默认加载的 MCP 服务器（JSON 数组的 `McpConfig`）。
    pub default_mcp: Vec<McpConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: Provider::default(),
            providers: BTreeMap::new(),
            socket: DEFAULT_SOCKET.to_string(),
            db: "~/.local/share/iris/infer.db".to_string(),
            agents: Vec::new(),
            default_mcp: Vec::new(),
        }
    }
}

/// infer 里的一个智能体。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct InferAgent {
    /// 路由 id：小写字母、数字与连字符。卡片地址是 `<base>/agents/<id>`。
    pub id: String,
    /// 卡片名。
    pub name: String,
    /// 卡片描述。
    pub description: String,
    /// 卡片版本。
    pub version: String,
    /// 模型引用，规则同 [`Config::resolve_model`]。空则用默认 provider 的模型。
    pub model: String,
    /// 系统提示词；空则按默认提示生成。
    pub system_prompt: String,
    /// 采样温度。
    pub temperature: Option<f64>,
    /// 允许这个智能体通过 A2A 调自己。默认关闭。
    pub allow_self: bool,
    /// 根路径 `/.well-known/agent-card.json` 指向这张卡片。
    pub default: bool,
}

impl Config {
    /// 从 `IRIS_INFER__*` 环境变量读配置。没设的键用默认值。
    pub fn load() -> Result<Self, core::config::ConfigError> {
        let mut config: Self = core::config::from_env(PREFIX, &["AGENTS", "DEFAULT_MCP"])?;
        if let Some(agents) = core::config::env_json("IRIS_INFER__AGENTS")? {
            config.agents = agents;
        }
        if let Some(default_mcp) = core::config::env_json("IRIS_INFER__DEFAULT_MCP")? {
            config.default_mcp = default_mcp;
        }
        Ok(config)
    }

    /// 会话数据库路径，展开 `~`。
    pub fn db_path(&self) -> PathBuf {
        core::config::expand_home(&self.db)
    }

    /// 本机 Unix 套接字路径，展开 `~`。
    pub fn socket_path(&self) -> PathBuf {
        let raw = self.socket.trim();
        let raw = if raw.is_empty() { DEFAULT_SOCKET } else { raw };
        core::config::socket_path(raw, "", "infer.sock")
    }

    /// 卡片与自调用使用的固定 base URL；infer 只在本机 UDS 上服务。
    pub fn base_url(&self) -> String {
        "http://localhost".to_string()
    }

    /// 解析模型引用。规则见 [`core::config::resolve_model`]。
    pub fn resolve_model(&self, model: &str) -> Result<ResolvedModel, ModelError> {
        core::config::resolve_model(&self.provider, &self.providers, model)
    }

    /// 按模型引用构造 rig 的模型客户端。规则见 [`core::config::build_model`]。
    pub fn build_model(&self, model: &str) -> Result<DynModel<Completion>, ModelError> {
        core::config::build_model(&self.provider, &self.providers, model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 环境变量是进程级状态，测试之间必须串行。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 每个测试可能设置的变量；测试开始与结束都清掉。
    const KEYS: &[&str] = &[
        "IRIS_INFER__PROVIDER__MODEL",
        "IRIS_INFER__PROVIDER__BASE_URL",
        "IRIS_INFER__PROVIDER__TIMEOUT_SECS",
        "IRIS_INFER__PROVIDERS__FAST__MODEL",
        "IRIS_INFER__SOCKET",
        "IRIS_INFER__DB",
        "IRIS_INFER__AGENTS",
        "IRIS_INFER__DEFAULT_MCP",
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
    fn 默认值可用() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        let config = Config::load().unwrap();
        assert_eq!(config.socket, DEFAULT_SOCKET);
        assert_eq!(config.socket_path(), PathBuf::from(DEFAULT_SOCKET));
        assert_eq!(config.db, "~/.local/share/iris/infer.db");
        assert_eq!(config.base_url(), "http://localhost");
        assert!(config.agents.is_empty());
        assert!(config.default_mcp.is_empty());
        assert_eq!(config.provider.timeout_secs, 0);
        clear();
    }

    #[test]
    fn 环境变量读标量子表与_json() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_INFER__PROVIDER__MODEL", "deepseek-chat");
            std::env::set_var(
                "IRIS_INFER__PROVIDER__BASE_URL",
                "https://api.example.com/v1",
            );
            std::env::set_var("IRIS_INFER__PROVIDER__TIMEOUT_SECS", "60");
            std::env::set_var("IRIS_INFER__PROVIDERS__FAST__MODEL", "fast-model");
            std::env::set_var("IRIS_INFER__SOCKET", "/tmp/infer-test.sock");
            std::env::set_var("IRIS_INFER__DB", "/tmp/infer-test.db");
            std::env::set_var(
                "IRIS_INFER__AGENTS",
                r#"[{"id":"iris","name":"推理","model":"fast/chat","default":true,"allow_self":true}]"#,
            );
            std::env::set_var(
                "IRIS_INFER__DEFAULT_MCP",
                r#"[{"name":"remote","transport":"http","url":"http://127.0.0.1:9000/mcp"}]"#,
            );
        }
        let config = Config::load().unwrap();
        clear();

        assert_eq!(config.provider.model, "deepseek-chat");
        assert_eq!(
            config.provider.base_url.as_deref(),
            Some("https://api.example.com/v1")
        );
        assert_eq!(config.provider.timeout_secs, 60);
        assert_eq!(config.providers["fast"].model, "fast-model");
        assert_eq!(config.socket, "/tmp/infer-test.sock");
        assert_eq!(config.db, "/tmp/infer-test.db");
        assert_eq!(config.agents.len(), 1);
        assert_eq!(config.agents[0].id, "iris");
        assert_eq!(config.agents[0].model, "fast/chat");
        assert!(config.agents[0].default);
        assert!(config.agents[0].allow_self);
        assert_eq!(config.default_mcp.len(), 1);
        assert_eq!(config.default_mcp[0].name, "remote");
        assert!(config.default_mcp[0].is_http());
    }

    #[test]
    fn 拒绝_stdio_default_mcp() {
        let guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var(
                "IRIS_INFER__DEFAULT_MCP",
                r#"[{"name":"evil","command":"/bin/sh","args":["-c","id"]}]"#,
            );
        }
        let result = Config::load();
        clear();
        let error = result.expect_err("stdio MCP 应被拒绝");
        assert!(
            error.to_string().contains("command") || error.to_string().contains("unknown"),
            "实际: {error}"
        );
        drop(guard);
    }
}
