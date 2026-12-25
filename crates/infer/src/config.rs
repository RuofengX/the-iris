//! infer 的配置：只从 `IRIS_INFER__*` 环境变量读。
//!
//! infer 是本机 UDS 推理进程：默认只监听 Unix 域套接字、不做鉴权；调用者在 A2A
//! 请求 metadata 的 `iris.mcp` 里按请求提供任意 HTTP MCP。智能体共享的默认 MCP
//! 用 `IRIS_INFER__DEFAULT_MCP`（JSON 数组）配置；单张卡片还可以在 [`InferAgent::mcp`]
//! 里带自己的 MCP 列表，建卡时连接并追加在全局默认工具之后（连接或列工具失败
//! 会让建卡失败）。配置里给了 `IRIS_INFER__HTTP__LISTEN`
//! 时，另开一个对外的 TCP HTTP 入口：Bearer 鉴权、卡片增删改查、按需注入 boxes
//! 沙箱工具，详见 [`HttpConfig`]。
//!
//! - 标量与子表（`IRIS_INFER__SOCKET`、`IRIS_INFER__HTTP__LISTEN`、
//!   `IRIS_INFER__PROVIDER__MODEL`、`IRIS_INFER__PROVIDERS__<NAME>__MODEL` 等）由
//!   `core::config::from_env` 交给 figment 按 `__` 分层解析；
//! - 列表类（`AGENTS`、`DEFAULT_MCP`）是装 JSON 文本的环境变量，自己解析。
//!
//! 没设的键用本文件里的默认值，不认识的变量忽略；没有配置文件，也不生成默认
//! 配置文件。变量表见 `docs/design/config.md`。
//!
//! 安全边界：infer 不限制调用方按请求提供的 MCP 服务的 host（不设白名单），
//! 所以能连上任一入口的调用方就等同于 `iris-infer` 进程，包括以它的身份出网与
//! 带任意请求头。入口的套接字权限与（对外 HTTP 的）Bearer token 是唯一的边界，
//! 详见 [`crate::server`] 模块文档。
//!
//! 嵌入模式（infer 跑在宿主进程的 tokio 运行时里，见 [`Config::into_embedded`]）：
//! 对外 HTTP 的 token 与默认注入的 boxes 都由宿主在内存里给，不读 token 文件、
//! 也不用 `http.boxes` 的套接字拼装；监听地址由宿主自己绑好交给
//! [`crate::server::InferServer::serve_tcp`]。这两个值只由代码注入，不从环境变量读
//! （`#[serde(skip)]`），因此 token 不会因为多设一个环境变量而落到环境里。

use std::collections::BTreeMap;
use std::path::PathBuf;

use core::McpConfig;
use core::config::{ModelError, Provider, ResolvedModel};
use rig_core::DynModel;
use rig_core::operation::Completion;
use serde::{Deserialize, Serialize};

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
    ///
    /// 空串（或只有空白）回退到 [`DEFAULT_SOCKET`]：本机入口没有关掉的写法。
    pub socket: String,
    /// 会话存储的 SQLite 库。`~` 展开成家目录。
    pub db: String,
    /// 卡片库（智能体定义的运行时增删改查）的 SQLite 文件。`~` 展开成家目录。
    pub cards_db: String,
    /// 任务记录库的 SQLite 文件。`~` 展开成家目录；空串时用 `cards_db` 同目录的
    /// `tasks.db`（默认 `~/.local/share/iris/tasks.db`）。
    pub tasks_db: String,
    /// 智能体列表。启动时只在卡片库里缺该 id 时作为初始种子写入。
    pub agents: Vec<InferAgent>,
    /// 所有智能体默认加载的 MCP 服务器（JSON 数组的 `McpConfig`）。
    pub default_mcp: Vec<McpConfig>,
    /// 对外的 TCP HTTP 入口；`listen` 与嵌入模式的内存 `token` 都空时不开启。
    pub http: HttpConfig,
}

/// 对外的 TCP HTTP 入口。
///
/// 入口的开启条件：`listen` 非空，或嵌模式下 `token` 非空（内存 token，监听器由
/// 宿主自己绑好交给 [`crate::server::InferServer::serve_tcp`]）；两者都空时不开启。
/// 开启后它和 UDS 入口共用同一套 A2A 路由，另外多出 Bearer 鉴权、卡片增删改查
/// （`/cards`）与 boxes 沙箱工具注入。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HttpConfig {
    /// 监听地址（如 `127.0.0.1:8080`）；空串表示不在本进程绑对外端口。
    pub listen: String,
    /// Bearer token 文件路径（`~` 展开）；`listen` 非空时必须可读且非空。
    pub token_file: String,
    /// 嵌入模式的内存 token（明文）；`token_file` 为空时用它。
    ///
    /// 不从环境变量读：只由 [`Config::into_embedded`] 注入，避免多一个把 token
    /// 放进环境的入口。
    #[serde(skip)]
    pub token: String,
    /// 写进卡片 `supportedInterfaces` 的外部地址；空串用 `http://<listen>`。
    pub public_url: String,
    /// 对外请求默认注入的 boxes 沙箱 MCP。
    pub boxes: BoxesConfig,
    /// 嵌入模式的内存 boxes 沙箱 MCP；设了就优先于 `boxes` 的套接字拼装。
    ///
    /// 不从环境变量读：只由 [`Config::into_embedded`] 注入。
    #[serde(skip)]
    pub boxes_mcp: Option<McpConfig>,
}

/// 对外 HTTP 入口默认挂的 boxes 沙箱 MCP。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BoxesConfig {
    /// boxes 的 Unix 套接字路径。
    pub socket: String,
    /// boxes 租户 id；空串（或空套接字）表示不注入 boxes 工具。
    pub tenant: String,
}

impl Default for BoxesConfig {
    fn default() -> Self {
        Self {
            socket: "/run/iris/sockets/boxes.sock".to_string(),
            tenant: "iris".to_string(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: Provider::default(),
            providers: BTreeMap::new(),
            socket: DEFAULT_SOCKET.to_string(),
            db: "~/.local/share/iris/infer.db".to_string(),
            cards_db: "~/.local/share/iris/cards.db".to_string(),
            tasks_db: String::new(),
            agents: Vec::new(),
            default_mcp: Vec::new(),
            http: HttpConfig::default(),
        }
    }
}

/// 嵌入模式的对外入口参数：token 与 boxes 都由宿主在内存里给。
///
/// 嵌入模式指 infer 跑在宿主进程自己的 tokio 运行时里（宿主自己绑回环端口），
/// 既不需要 `IRIS_INFER__HTTP__TOKEN_FILE`，也不需要 boxes 的 Unix 套接字。
#[derive(Debug, Clone, Default)]
pub struct EmbeddedConfig {
    /// 对外 HTTP 的 Bearer token（明文；宿主自己生成，不落盘）。
    pub token: String,
    /// 对外请求默认注入的 boxes 沙箱 MCP；`None` 表示不注入。
    pub boxes_mcp: Option<McpConfig>,
}

/// 默认卡硬编码 id：永远存在、不可删、`default` 恒为 true。
pub const DEFAULT_CARD_ID: &str = "iris";

/// infer 里的一个智能体（也就是它的卡片定义）。
///
/// 字段与 `IRIS_INFER__AGENTS` 的元素、以及对外 HTTP 的 `/cards` 载荷是同一套。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct InferAgent {
    /// 路由 id：小写字母、数字与连字符。卡片地址是 `<base>/agents/<id>`。
    pub id: String,
    /// 卡片名。
    pub name: String,
    /// 头像图标：emoji 或短符号（如 `🦊`、`✨`），留空由界面用默认机器人图标。
    pub icon: String,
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
    /// 是否给本卡注入原生编排工具 `agent_list` / `delegate`；默认 `true`。
    pub allow_delegate: bool,
    /// 根路径 `/.well-known/agent-card.json` 指向这张卡片。
    pub default: bool,
    /// 是否允许已配对对端通过 A2A 发现并调用本卡；默认 `false`（`iris` 种子为 true）。
    pub shared: bool,
    /// 这张卡片自带的 MCP 服务器列表（`McpConfig` 数组，默认空）。
    ///
    /// 建卡时逐个连接并列出工具，追加在所有卡片共享的 `default_mcp` 工具之后；
    /// 连接或列工具失败会让建卡失败（对外 HTTP 返回 400）。工具名与其它工具
    /// 重复时不在这里取舍，交给推理时的重名规则处理。
    #[serde(default)]
    pub mcp: Vec<McpConfig>,
}

impl Default for InferAgent {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            icon: String::new(),
            description: String::new(),
            version: String::new(),
            model: String::new(),
            system_prompt: String::new(),
            temperature: None,
            allow_self: false,
            // 所有卡（含 `iris` 与新卡）默认具备子代理/跨卡对话能力。
            allow_delegate: true,
            default: false,
            shared: false,
            mcp: Vec::new(),
        }
    }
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

    /// 卡片库路径，展开 `~`。
    pub fn cards_db_path(&self) -> PathBuf {
        let raw = self.cards_db.trim();
        core::config::expand_home(if raw.is_empty() {
            "~/.local/share/iris/cards.db"
        } else {
            raw
        })
    }

    /// 任务库路径，展开 `~`。
    ///
    /// `IRIS_INFER__TASKS_DB` 为空时取 `cards_db` 同目录的 `tasks.db`，这样只改
    /// `cards_db` 的部署不需要额外配置任务库路径。
    pub fn tasks_db_path(&self) -> PathBuf {
        let raw = self.tasks_db.trim();
        if !raw.is_empty() {
            return core::config::expand_home(raw);
        }
        let cards = self.cards_db_path();
        cards
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(|parent| parent.join("tasks.db"))
            .unwrap_or_else(|| PathBuf::from("tasks.db"))
    }

    /// 本机 Unix 套接字路径，展开 `~`。
    ///
    /// `IRIS_INFER__SOCKET` 为空串时用 [`DEFAULT_SOCKET`]：空串不等于关掉本机
    /// 入口，只是回到默认路径。
    pub fn socket_path(&self) -> PathBuf {
        let raw = self.socket.trim();
        let raw = if raw.is_empty() { DEFAULT_SOCKET } else { raw };
        core::config::socket_path(raw, "", "infer.sock")
    }

    /// 对外 HTTP 的 Bearer token 文件路径，展开 `~`。
    pub fn token_file_path(&self) -> PathBuf {
        core::config::expand_home(self.http.token_file.trim())
    }

    /// 按嵌入模式补齐对外 HTTP 入口：token 与 boxes MCP 都从内存给，不读 token
    /// 文件，也不用 `http.boxes` 的套接字拼装。
    ///
    /// - `http.token_file` 清空、`http.token` 设为 `embedded.token`；只要 `http.token`
    ///   或 `http.listen` 非空，[`crate::server::build`] 就开启对外入口；
    /// - `http.boxes_mcp` 设为 `embedded.boxes_mcp`，`http.boxes` 的套接字与租户
    ///   一并清空，否则 `None` 会回落到默认的 boxes 套接字；
    /// - `http.listen` 不动：`serve_tcp` 用不到它（监听器由宿主绑），而要同时提供
    ///   本机 UDS 时用 `InferServer::run_with_shutdown`，`listen` 就得是宿主自己的
    ///   回环地址；
    /// - `socket` 也不动：`serve_tcp` 不碰本机 UDS；khala 的 A2A 节点派发器要连它时
    ///   （`IRIS_KHALA__A2A__SOCKET`）就用 `run_with_shutdown`；
    /// - `http.public_url` 由宿主自己设成实际监听的地址（卡片里的
    ///   `supportedInterfaces` 在 `build` 时就写死了，那时监听器还不存在）。
    pub fn into_embedded(mut self, embedded: EmbeddedConfig) -> Self {
        self.http.token_file = String::new();
        self.http.token = embedded.token;
        self.http.boxes = BoxesConfig {
            socket: String::new(),
            tenant: String::new(),
        };
        self.http.boxes_mcp = embedded.boxes_mcp;
        self
    }

    /// 卡片与自调用使用的固定 base URL。
    ///
    /// 配了 `http.public_url` 就用它；否则配了 `http.listen` 就用 `http://<listen>`；
    /// 都没配（只有本机 UDS）时用 `http://localhost`（UDS 客户端忽略 host）。
    pub fn base_url(&self) -> String {
        let public = self.http.public_url.trim();
        if !public.is_empty() {
            return public.trim_end_matches('/').to_string();
        }
        let listen = self.http.listen.trim();
        if !listen.is_empty() {
            return format!("http://{listen}");
        }
        "http://localhost".to_string()
    }

    /// 对外请求默认注入的 boxes MCP 配置。
    ///
    /// `http.boxes_mcp`（嵌入模式的内存配置）优先；没设时按 `http.boxes` 的套接字
    /// 与租户拼装，租户或套接字为空时返回 `None`。
    pub fn boxes_mcp(&self) -> Option<McpConfig> {
        if let Some(mcp) = &self.http.boxes_mcp {
            return Some(mcp.clone());
        }
        let socket = self.http.boxes.socket.trim();
        let tenant = self.http.boxes.tenant.trim();
        if socket.is_empty() || tenant.is_empty() {
            return None;
        }
        Some(McpConfig {
            name: "boxes".to_string(),
            url: Some(format!("http://localhost/tenants/{tenant}/mcp")),
            socket: Some(core::config::expand_home(socket).display().to_string()),
            ..McpConfig::default()
        })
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
        "IRIS_INFER__CARDS_DB",
        "IRIS_INFER__TASKS_DB",
        "IRIS_INFER__AGENTS",
        "IRIS_INFER__DEFAULT_MCP",
        "IRIS_INFER__HTTP__LISTEN",
        "IRIS_INFER__HTTP__TOKEN_FILE",
        "IRIS_INFER__HTTP__TOKEN",
        "IRIS_INFER__HTTP__PUBLIC_URL",
        "IRIS_INFER__HTTP__BOXES__SOCKET",
        "IRIS_INFER__HTTP__BOXES__TENANT",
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
        assert_eq!(
            config.tasks_db_path(),
            config.cards_db_path().with_file_name("tasks.db"),
            "未设 TASKS_DB 时与 cards_db 同目录"
        );
        assert_eq!(config.base_url(), "http://localhost");
        assert!(config.agents.is_empty());
        assert!(config.default_mcp.is_empty());
        assert!(InferAgent::default().mcp.is_empty());
        assert_eq!(config.provider.timeout_secs, 0);
        // 对外 HTTP 默认不开；boxes 默认指向本机共享目录里的 boxes 租户 iris。
        assert!(config.http.listen.is_empty());
        let boxes = config.boxes_mcp().expect("默认配置给 boxes MCP");
        assert_eq!(boxes.name, "boxes");
        assert_eq!(
            boxes.url.as_deref(),
            Some("http://localhost/tenants/iris/mcp")
        );
        assert_eq!(
            boxes.socket.as_deref(),
            Some("/run/iris/sockets/boxes.sock")
        );
        clear();
    }

    #[test]
    fn 对外_http_与_boxes_配置从环境变量读() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_INFER__CARDS_DB", "/tmp/infer-cards.db");
            std::env::set_var("IRIS_INFER__TASKS_DB", "/tmp/infer-tasks.db");
            std::env::set_var("IRIS_INFER__HTTP__LISTEN", "127.0.0.1:18080");
            std::env::set_var("IRIS_INFER__HTTP__TOKEN_FILE", "/tmp/infer-token");
            std::env::set_var("IRIS_INFER__HTTP__BOXES__TENANT", "");
        }
        let config = Config::load().unwrap();
        clear();

        assert_eq!(config.cards_db_path(), PathBuf::from("/tmp/infer-cards.db"));
        assert_eq!(config.tasks_db_path(), PathBuf::from("/tmp/infer-tasks.db"));
        assert_eq!(config.http.listen, "127.0.0.1:18080");
        assert_eq!(config.token_file_path(), PathBuf::from("/tmp/infer-token"));
        assert_eq!(config.base_url(), "http://127.0.0.1:18080");
        assert!(config.boxes_mcp().is_none(), "租户为空时不注入 boxes");
    }

    #[test]
    fn public_url_优先于_listen() {
        let mut config = Config::default();
        config.http.listen = "0.0.0.0:8080".to_string();
        assert_eq!(config.base_url(), "http://0.0.0.0:8080");
        config.http.public_url = "https://iris.example.com/".to_string();
        assert_eq!(config.base_url(), "https://iris.example.com");
    }

    #[test]
    fn 嵌入模式用内存_token_与内存_boxes() {
        let boxes = McpConfig {
            name: "boxes".to_string(),
            url: Some("http://127.0.0.1:4723/mcp".to_string()),
            ..McpConfig::default()
        };
        let config = Config::default().into_embedded(EmbeddedConfig {
            token: "memory-token".to_string(),
            boxes_mcp: Some(boxes.clone()),
        });
        // token 与 boxes 都在内存里，没有 token 文件、没有 boxes 套接字。
        assert_eq!(config.http.token, "memory-token");
        assert!(config.http.token_file.is_empty());
        assert!(config.http.boxes.socket.is_empty());
        assert!(config.http.boxes.tenant.is_empty());
        let got = config.boxes_mcp().expect("内存里的 boxes MCP");
        assert_eq!(got.name, "boxes");
        assert_eq!(got.url.as_deref(), Some("http://127.0.0.1:4723/mcp"));
        assert!(got.socket.is_none());
    }

    #[test]
    fn 嵌入模式不注入_boxes_时不回落到默认套接字() {
        // 否则 `None` 会被读成「用默认的 /run/iris/sockets/boxes.sock」。
        let config = Config::default().into_embedded(EmbeddedConfig {
            token: "memory-token".to_string(),
            boxes_mcp: None,
        });
        assert!(config.boxes_mcp().is_none());
    }

    #[test]
    fn 内存_token_与_boxes_不从环境变量读() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_INFER__HTTP__TOKEN", "from-env");
        }
        let config = Config::load().unwrap();
        clear();
        // 这两个字段只能由 into_embedded 注入：环境变量里写了也不生效。
        assert!(config.http.token.is_empty(), "实际: {}", config.http.token);
        assert!(config.http.token_file.is_empty());
        assert!(
            config.http.boxes_mcp.is_none(),
            "boxes_mcp 不能从环境变量读"
        );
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
                r#"[{"id":"iris","name":"推理","model":"fast/chat","default":true,"allow_self":true,"mcp":[{"name":"card","url":"http://127.0.0.1:9100/mcp"}]}]"#,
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
        assert_eq!(config.agents[0].mcp.len(), 1, "卡片可自带 MCP 列表");
        assert_eq!(config.agents[0].mcp[0].name, "card");
        assert_eq!(
            config.agents[0].mcp[0].url.as_deref(),
            Some("http://127.0.0.1:9100/mcp")
        );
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
