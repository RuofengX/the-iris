//! infer 的配置：只从 `IRIS_INFER__*` 环境变量读。
//!
//! - 标量与子表（`IRIS_INFER__LISTEN`、`IRIS_INFER__PROVIDER__MODEL`、
//!   `IRIS_INFER__PROVIDERS__<NAME>__MODEL` 等）由 `core::config::from_env`
//!   交给 figment 按 `__` 分层解析；
//! - 列表类（`CLIENTS`、`AGENTS`、`TASK_MCP_COMMANDS`、`MCP_COMMANDS`、
//!   `MCP_URLS`）是一个装 JSON 文本的环境变量，自己解析。
//!
//! 没设的键用本文件里的默认值，不认识的变量忽略；没有配置文件，也没有默认
//! 配置文件生成。变量表见 `docs/design/config.md`。

use std::collections::BTreeMap;
use std::path::PathBuf;

use core::config::{ModelError, Provider, ResolvedModel};
use rig_core::DynModel;
use rig_core::operation::Completion;
use serde::Deserialize;

/// 环境变量前缀。
const PREFIX: &str = "IRIS_INFER__";
/// 装 JSON 文本的键（前缀后的名字），不交给 figment。
const JSON_KEYS: &[&str] = &[
    "CLIENTS",
    "AGENTS",
    "TASK_MCP_COMMANDS",
    "MCP_COMMANDS",
    "MCP_URLS",
];

/// infer 的配置。
///
/// infer 独占模型密钥（走 [`Provider::api_key_file`]），其余进程只持有访问
/// infer 的 bearer token。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 默认模型提供方。
    pub provider: Provider,
    /// 命名的模型提供方。模型引用写 `名称/模型` 时查这里。
    pub providers: BTreeMap<String, Provider>,
    /// 监听地址。
    pub listen: String,
    /// 监听的 Unix 域套接字路径。留空表示不监听套接字。
    pub socket: String,
    /// Unix 套接字文件权限（八进制，默认 `0660`）。
    #[serde(deserialize_with = "core::config::deserialize_mode")]
    pub socket_mode: String,
    /// Unix 套接字属组（组名或数字 gid）；留空不改组。
    #[serde(deserialize_with = "core::config::deserialize_text")]
    pub socket_group: String,
    /// 对外可见的 base URL。留空时按 `listen` 推导。
    pub public_url: Option<String>,
    /// 会话存储的 SQLite 库。`~` 展开成家目录。
    pub db: String,
    /// 能访问 infer 的客户端凭据。
    pub clients: Vec<InferClient>,
    /// 智能体列表。
    pub agents: Vec<InferAgent>,
    /// 允许调用者从请求 metadata 的 `iris.mcp` 启动的 MCP 程序（程序名或
    /// 绝对路径）。
    ///
    /// 只支持固定入口形状：`boxes` 只接受 `mcp --tenant <租户>`（环境变量只允许
    /// `IRIS_BOXES__SOCKET_PATH` 指向 [`Config::host_socket_dir`] 下的
    /// `boxes.sock`），`irish` 只接受 `<host_socket_dir>` 下 `irish-*` 子目录里的
    /// `mcp --socket <*.sock>` 且不收 env；不收 `cwd`、超时与其它参数。空列表
    /// 表示不允许调用者 stdio MCP。
    pub mcp_commands: Vec<String>,
    /// 允许调用者从请求 metadata 的 `iris.mcp` 连接的 HTTP MCP 地址白名单
    /// （按解析规范化后的 scheme/host/port 与路径段前缀匹配，如
    /// `http://127.0.0.1:9000/mcp`）；空列表表示不允许 HTTP MCP。
    pub mcp_urls: Vec<String>,
    /// 允许一般调用者 stdio MCP 使用的本机套接字目录（boxes 的 `boxes.sock`
    /// 与 irish 在 `irish-*` 子目录里的本机 MCP `*.sock`）；`~` 展开。留空表示
    /// 不接受一般调用者 stdio MCP。默认适配 irisOS 的 `/run/iris/sockets`。
    pub host_socket_dir: String,
    /// 每个（主体, 智能体）任务存储保留多少条终态任务；`0` 表示不回收（默认
    /// `256`）。只是任务记录保留策略，不是推理步数/上下文上限。
    pub terminal_task_limit: usize,
    /// 允许以 khala 节点代理形状启动的程序（程序名或绝对路径）。
    ///
    /// 只允许它以 `node-mcp --socket <节点套接字目录>/<名字>.sock` 的形状
    /// 启动，不收额外参数与 `env`；空列表表示不允许节点作用域 MCP。
    pub task_mcp_commands: Vec<String>,
    /// khala 节点代理允许连接的套接字目录（khala 的 `node_socket_dir`，
    /// `~` 展开成家目录）。留空时不接受任何节点作用域 MCP。
    pub node_socket_dir: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: Provider::default(),
            providers: BTreeMap::new(),
            listen: "127.0.0.1:8787".to_string(),
            socket: String::new(),
            socket_mode: "0660".to_string(),
            socket_group: String::new(),
            public_url: None,
            db: "~/.local/share/iris/infer.db".to_string(),
            clients: Vec::new(),
            agents: Vec::new(),
            mcp_commands: vec![
                "boxes".to_string(),
                "/usr/bin/boxes".to_string(),
                "irish".to_string(),
                "/usr/bin/irish".to_string(),
            ],
            mcp_urls: Vec::new(),
            host_socket_dir: "/run/iris/sockets".to_string(),
            terminal_task_limit: 256,
            task_mcp_commands: vec!["khala".to_string(), "/usr/bin/khala".to_string()],
            node_socket_dir: String::new(),
        }
    }
}

/// 一个能访问 infer 的客户端凭据。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct InferClient {
    /// 客户端名，作为会话隔离的主体标识。
    pub name: String,
    /// token 的文件规格：带路径分隔符当路径（支持 `~`），裸名字在
    /// `$CREDENTIALS_DIRECTORY` 下查找。规则同 [`Provider::api_key_file`]。
    pub token_file: Option<String>,
    /// 从哪个环境变量读 token。
    pub token_env: Option<String>,
    /// 允许用 UDS 连接的 peer uid 列表（`SO_PEERCRED` 的 uid）。命中其中一个
    /// 就等于以这个客户端的主体访问。可以只有 `uids`，不配 token。
    pub uids: Vec<u32>,
}

impl InferClient {
    /// 这个客户端生效的 token。文件规格优先，其次环境变量。
    pub fn token(&self) -> Option<String> {
        core::config::resolve_credential(self.token_file.as_deref(), self.token_env.as_deref())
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
    /// 系统提示词；空则按自调用工具自动生成。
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
        let mut config: Self = core::config::from_env(PREFIX, JSON_KEYS)?;
        if let Some(clients) = core::config::env_json("IRIS_INFER__CLIENTS")? {
            config.clients = clients;
        }
        if let Some(agents) = core::config::env_json("IRIS_INFER__AGENTS")? {
            config.agents = agents;
        }
        if let Some(commands) = core::config::env_json("IRIS_INFER__MCP_COMMANDS")? {
            config.mcp_commands = commands;
        }
        if let Some(urls) = core::config::env_json("IRIS_INFER__MCP_URLS")? {
            config.mcp_urls = urls;
        }
        if let Some(commands) = core::config::env_json("IRIS_INFER__TASK_MCP_COMMANDS")? {
            config.task_mcp_commands = commands;
        }
        Ok(config)
    }

    /// 会话数据库路径，展开 `~`。
    pub fn db_path(&self) -> PathBuf {
        core::config::expand_home(&self.db)
    }

    /// Unix 套接字路径（展开 `~`）；留空表示不监听。
    pub fn socket_path(&self) -> Option<PathBuf> {
        let raw = self.socket.trim();
        (!raw.is_empty()).then(|| core::config::socket_path(raw, "", "infer.sock"))
    }

    /// Unix 套接字权限位。
    pub fn socket_mode_bits(&self) -> u32 {
        core::config::parse_octal_mode(&self.socket_mode).unwrap_or(0o660)
    }

    /// 服务对外可见的 base URL，不带结尾斜杠。
    pub fn base_url(&self) -> String {
        let url = match self.public_url.as_deref().map(str::trim) {
            Some(url) if !url.is_empty() => url.to_string(),
            _ => format!("http://{}", self.listen.trim()),
        };
        url.trim_end_matches('/').to_string()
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
        "IRIS_INFER__LISTEN",
        "IRIS_INFER__SOCKET",
        "IRIS_INFER__SOCKET_MODE",
        "IRIS_INFER__SOCKET_GROUP",
        "IRIS_INFER__PUBLIC_URL",
        "IRIS_INFER__DB",
        "IRIS_INFER__CLIENTS",
        "IRIS_INFER__AGENTS",
        "IRIS_INFER__MCP_COMMANDS",
        "IRIS_INFER__MCP_URLS",
        "IRIS_INFER__HOST_SOCKET_DIR",
        "IRIS_INFER__TERMINAL_TASK_LIMIT",
        "IRIS_INFER__TASK_MCP_COMMANDS",
        "IRIS_INFER__NODE_SOCKET_DIR",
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
        assert_eq!(config.listen, "127.0.0.1:8787");
        assert_eq!(config.socket, "");
        assert_eq!(config.socket_mode, "0660");
        assert_eq!(config.socket_group, "");
        assert_eq!(config.socket_path(), None);
        assert_eq!(config.public_url, None);
        assert_eq!(config.db, "~/.local/share/iris/infer.db");
        assert_eq!(config.base_url(), "http://127.0.0.1:8787");
        assert!(config.clients.is_empty());
        assert!(config.agents.is_empty());
        assert_eq!(
            config.mcp_commands,
            [
                "boxes".to_string(),
                "/usr/bin/boxes".to_string(),
                "irish".to_string(),
                "/usr/bin/irish".to_string(),
            ]
        );
        assert!(config.mcp_urls.is_empty(), "默认不接受的 HTTP MCP");
        assert_eq!(config.host_socket_dir, "/run/iris/sockets");
        assert_eq!(config.terminal_task_limit, 256);
        assert_eq!(
            config.task_mcp_commands,
            ["khala".to_string(), "/usr/bin/khala".to_string()]
        );
        assert!(
            config.node_socket_dir.is_empty(),
            "默认不接受节点作用域 MCP"
        );
        assert_eq!(config.provider.timeout_secs, 0);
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
            std::env::set_var("IRIS_INFER__LISTEN", "127.0.0.1:9000");
            std::env::set_var("IRIS_INFER__DB", "/tmp/infer-test.db");
            std::env::set_var(
                "IRIS_INFER__CLIENTS",
                r#"[{"name":"iris","token_env":"IRIS_TEST_INFER_TOKEN"}]"#,
            );
            std::env::set_var(
                "IRIS_INFER__AGENTS",
                r#"[{"id":"sandbox","name":"沙盒","model":"fast/chat","default":true,"allow_self":true}]"#,
            );
            std::env::set_var("IRIS_INFER__MCP_COMMANDS", r#"["boxes","/usr/bin/irish"]"#);
            std::env::set_var("IRIS_INFER__MCP_URLS", r#"["http://127.0.0.1:9000"]"#);
            std::env::set_var("IRIS_INFER__HOST_SOCKET_DIR", "/tmp/sockets");
            std::env::set_var("IRIS_INFER__TERMINAL_TASK_LIMIT", "7");
            std::env::set_var("IRIS_INFER__TASK_MCP_COMMANDS", r#"["khala"]"#);
            std::env::set_var("IRIS_INFER__NODE_SOCKET_DIR", "/run/iris/node-sockets");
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
        assert_eq!(config.listen, "127.0.0.1:9000");
        assert_eq!(config.db, "/tmp/infer-test.db");
        assert_eq!(config.base_url(), "http://127.0.0.1:9000");
        assert_eq!(config.clients.len(), 1);
        assert_eq!(config.clients[0].name, "iris");
        assert_eq!(
            config.clients[0].token_env.as_deref(),
            Some("IRIS_TEST_INFER_TOKEN")
        );
        assert_eq!(config.agents.len(), 1);
        assert_eq!(config.agents[0].id, "sandbox");
        assert_eq!(config.agents[0].model, "fast/chat");
        assert!(config.agents[0].default);
        assert!(config.agents[0].allow_self);
        assert_eq!(
            config.mcp_commands,
            ["boxes".to_string(), "/usr/bin/irish".to_string()]
        );
        assert_eq!(config.mcp_urls, ["http://127.0.0.1:9000".to_string()]);
        assert_eq!(config.host_socket_dir, "/tmp/sockets");
        assert_eq!(config.terminal_task_limit, 7);
        assert_eq!(config.task_mcp_commands, ["khala".to_string()]);
        assert_eq!(config.node_socket_dir, "/run/iris/node-sockets");
    }

    #[test]
    fn mcp_commands_可配成空数组禁用() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_INFER__MCP_COMMANDS", "[]");
        }
        let config = Config::load().unwrap();
        clear();
        assert!(
            config.mcp_commands.is_empty(),
            "空数组表示禁用一般调用者 MCP"
        );
    }

    #[test]
    fn 非法_json_报配置错() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_INFER__AGENTS", "{不是 JSON");
        }
        let error = Config::load().expect_err("非法 JSON 应报错");
        clear();
        assert!(
            error.to_string().contains("IRIS_INFER__AGENTS"),
            "实际: {error}"
        );
    }

    #[test]
    fn 套接字配置与只有_uids_的客户端() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_INFER__SOCKET", "/run/iris/sockets/infer.sock");
            std::env::set_var("IRIS_INFER__SOCKET_MODE", "0640");
            std::env::set_var("IRIS_INFER__SOCKET_GROUP", "1234");
            std::env::set_var(
                "IRIS_INFER__CLIENTS",
                r#"[{"name":"local","uids":[1000,1001]}]"#,
            );
        }
        let config = Config::load().unwrap();
        clear();
        assert_eq!(
            config.socket_path(),
            Some(PathBuf::from("/run/iris/sockets/infer.sock"))
        );
        assert_eq!(config.socket_mode_bits(), 0o640);
        assert_eq!(config.socket_group, "1234");
        assert_eq!(config.clients.len(), 1);
        assert_eq!(config.clients[0].name, "local");
        assert_eq!(config.clients[0].uids, vec![1000, 1001]);
        assert!(
            config.clients[0].token().is_none(),
            "uids 客户端不需要 token"
        );
    }

    #[test]
    fn 权限与组解析() {
        use core::config::{parse_octal_mode, resolve_group};

        assert_eq!(parse_octal_mode("0750"), Some(0o750));
        assert_eq!(parse_octal_mode("0o660"), Some(0o660));
        assert_eq!(parse_octal_mode("999"), None);
        assert_eq!(resolve_group("1234"), Some(1234));
        assert_eq!(resolve_group("  "), None);
        assert_eq!(resolve_group("不存在的组"), None);
    }

    #[test]
    fn 库路径展开家目录() {
        let config = Config {
            db: "~/.agents/infer.db".to_string(),
            ..Config::default()
        };
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            assert_eq!(config.db_path(), home.join(".agents/infer.db"));
        }
    }
}
