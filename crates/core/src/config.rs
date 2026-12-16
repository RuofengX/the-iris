//! 配置：按模块读取 TOML 文件加环境变量覆盖。
//!
//! 每个项目读自己的配置文件，不共用一份 `config.toml`；集成（把各模块的
//! 配置分发到下面这些路径）由 irisOS 负责：
//! - infer：`infer.toml`（`[provider]`、`[providers.<name>]`、`[infer]`）；
//! - khala：`khala.toml`（`[daemon]`、`[agent]`、`[khala]`）；
//! - irish：`irish.toml`（irish 自己读，见 `crates/irish/src/config.rs`）。
//!
//! 本模块不携带默认配置文件，只提供按路径读取的接口。要不要生成文件、
//! 生成到哪里，由调用方决定。
//!
//! 优先级从低到高：
//! 1. 代码默认值；
//! 2. `/etc/iris/<module>.toml`（irisOS 分发的系统配置）；
//! 3. 用户配置（`--config`，缺省 `~/.config/iris/<module>.toml`）；
//! 4. `/proc/cmdline` 里的 `irisos.*` 启动参数；
//! 5. `IRIS_*` 环境变量。
//!
//! 环境变量名就是配置路径的大写、层级用双下划线，所以模块自己的段名就是前缀：
//! - `IRIS_INFER__LISTEN`（`[infer].listen`）
//! - `IRIS_KHALA__A2A__CARD_URL`（`[khala.a2a].card_url`）
//! - `IRIS_A2A__SANDBOX__URL`（irish 的 `[a2a.sandbox].url`）
//! - `IRIS_PROVIDER__MODEL`、`IRIS_PROVIDERS__FAST__MODEL`
//! - `IRIS_AGENT__TEMPERATURE`、`IRIS_DAEMON__SOCKET_PATH`
//!
//! 内核启动参数用 `irisos.` 前缀，`.` 分隔配置路径，例如
//! `irisos.provider.model=deepseek-chat` 映射到 `provider.model`；
//! `irisos.providers.fast.model=...` 映射到 `providers.fast.model`。
//! 只接受允许列表里的非敏感键（模型名、base_url、timeout_secs 等）；
//! 密钥不得写进全员可读的启动参数。
//!
//! 模型密钥不写入配置或日志：支持 `api_key_file`、`IRIS_API_KEY_FILE`、
//! `$CREDENTIALS_DIRECTORY/iris-infer-api-key` 与 `api_key_env` 指名的环境变量。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use figment::providers::{Env, Format, Toml};
use figment::value::{Dict, Value as FigmentValue};
use figment::{Figment, Metadata, Profile, Provider as FigmentProvider};
use rig_core::DynModel;
use rig_core::operation::Completion;
use rig_core::providers::openai::OpenAIConfig;
use rig_core::providers::openai::wire::Route;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 系统配置目录：irisOS 把各模块的配置分发到这里（`<module>.toml`）。
pub const SYSTEM_CONFIG_DIR: &str = "/etc/iris";
/// 用户配置目录名：`$XDG_CONFIG_HOME/iris/` 或 `~/.config/iris/`。
pub const USER_CONFIG_DIR: &str = "iris";
/// 内核命令行文件路径。
pub const KERNEL_CMDLINE: &str = "/proc/cmdline";
/// systemd 凭证目录里的默认密钥文件名。
pub const DEFAULT_CREDENTIAL_NAME: &str = "iris-infer-api-key";

/// 配置加载失败。
#[derive(Debug, Error)]
pub enum ConfigError {
    /// 读文件失败。
    #[error("读配置失败: {0}")]
    Read(#[from] std::io::Error),

    /// 配置读不出来：文件格式错、类型不符等。
    ///
    /// 装成字符串，避免把 figment 的大结构体塞进每个返回值。
    #[error("配置不合法: {0}")]
    Figment(String),

    /// 序列化失败。
    #[error("生成配置失败: {0}")]
    Write(#[from] toml::ser::Error),
}

/// 全部配置。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// 默认模型提供方。
    pub provider: Provider,
    /// 命名的模型提供方。模型引用写 `名称/模型` 时查这里。
    pub providers: BTreeMap<String, Provider>,
    /// 智能体行为。
    pub agent: Agent,
    /// 对话文件位置。
    pub storage: Storage,
    /// 外部 MCP 服务器。
    pub mcp: Mcp,
    /// 守护进程 khala。
    pub daemon: Daemon,
    /// A2A 推理服务 infer。
    pub infer: Infer,
}

/// 模型提供方。按 OpenAI 兼容协议连接。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Provider {
    /// 模型名。
    pub model: String,
    /// 接口地址。留空用官方地址。
    pub base_url: Option<String>,
    /// 从哪个环境变量读密钥。
    pub api_key_env: String,
    /// 密钥文件路径或凭证名。留空时按 [`Provider::api_key`] 的顺序查找。
    ///
    /// 带路径分隔符时作为文件路径（支持 `~`）；裸名字在
    /// `$CREDENTIALS_DIRECTORY` 下查找。
    pub api_key_file: Option<String>,
    /// 单次请求的连接与无响应等待上限，秒。0 表示不限。
    ///
    /// 接在模型请求的 HTTP 客户端上（见 [`Config::build_model`]）：连接不超过这么久，
    /// 两次收到数据之间也不超过这么久。不用总时长上限，否则还在持续输出的
    /// 流式回复会被从中截断。宿主加载不了系统 CA 证书时退回 rig 的共享客户端，
    /// 此时超时不生效。
    pub timeout_secs: u64,
}

impl Default for Provider {
    fn default() -> Self {
        Self {
            model: String::new(),
            base_url: None,
            api_key_env: "OPENAI_API_KEY".to_string(),
            api_key_file: None,
            timeout_secs: 120,
        }
    }
}

impl Provider {
    /// 生效的密钥。
    ///
    /// 优先级从高到低，空内容或读不到的文件自动跳过：
    /// 1. 本配置的 `api_key_file`（带路径分隔符按路径读并展开 `~`，裸名字在
    ///    `$CREDENTIALS_DIRECTORY` 下找）；
    /// 2. 环境变量 `IRIS_API_KEY_FILE` 指名的文件（同样规则）；
    /// 3. `$CREDENTIALS_DIRECTORY/iris-infer-api-key`（systemd 凭证约定名）；
    /// 4. `api_key_env` 指名的环境变量。
    ///
    /// 文件优先于环境变量：systemd 凭证只对服务进程可读，适合长期部署；环境变量
    /// 保留给开发与旧调用方。密钥不进日志，也不允许从内核命令行设置。
    pub fn api_key(&self) -> Option<String> {
        self.api_key_file
            .as_deref()
            .and_then(read_key_spec)
            .or_else(|| {
                std::env::var("IRIS_API_KEY_FILE")
                    .ok()
                    .as_deref()
                    .and_then(read_key_spec)
            })
            .or_else(read_default_credential)
            .or_else(|| {
                let name = self.api_key_env.trim();
                if name.is_empty() {
                    return None;
                }
                std::env::var(name).ok().and_then(non_empty)
            })
    }
}

/// 按文件规格读密钥：带路径分隔符的当路径，裸名字在凭证目录下找。
fn read_key_spec(spec: &str) -> Option<String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    let path = if spec.contains('/') || spec.contains('\\') {
        expand_home(spec)
    } else {
        let dir = std::env::var_os("CREDENTIALS_DIRECTORY")?;
        if dir.is_empty() {
            return None;
        }
        PathBuf::from(dir).join(spec)
    };
    read_key_file(&path)
}

/// 读 systemd credentials 目录里的默认密钥文件。
fn read_default_credential() -> Option<String> {
    let dir = std::env::var_os("CREDENTIALS_DIRECTORY")?;
    if dir.is_empty() {
        return None;
    }
    read_key_file(&PathBuf::from(dir).join(DEFAULT_CREDENTIAL_NAME))
}

fn read_key_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    non_empty(text)
}

fn non_empty(text: String) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// 智能体行为。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Agent {
    /// 系统提示词。留空就按实际工具自动生成。
    pub system_prompt: String,
    /// 采样温度。
    pub temperature: Option<f64>,
    /// 模型调用失败后的重试次数。0 表示不重试。
    ///
    /// 当前由 khala 的图节点重试读取（总尝试次数 `retries + 1`）；其余调用路径不重试。
    pub retries: usize,
    /// 首次重试的等待秒数，之后每次翻倍，封顶一分钟。
    ///
    /// 当前没有消费者：唯一的重试循环（khala 图节点）不等就重试，irish 与 infer 不重试。
    /// 字段与默认值保留给后续接上重试等待，现在改它不改变行为。
    pub backoff_secs: u64,
}

impl Default for Agent {
    fn default() -> Self {
        Self {
            system_prompt: String::new(),
            temperature: None,
            retries: 3,
            // 目前没有消费者，取值只为保留默认配置的形状。
            backoff_secs: 5,
        }
    }
}

/// 外部 MCP 服务器。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Mcp {
    /// 预留给顶层的 MCP 服务器列表。
    ///
    /// 当前没有消费者：infer 的智能体用 [`InferAgent::mcp`]，其余进程不连 MCP；
    /// 字段与默认值保留给后续接回。
    pub servers: Vec<crate::tool::McpConfig>,
}

/// 存储位置。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Storage {
    /// 对话文件目录。
    ///
    /// 当前没有消费者：会话存在 infer 的 SQLite 库（见 [`Infer::db`]）；字段与
    /// 默认值保留给后续接回文件存储。
    pub chats_dir: String,
}

impl Default for Storage {
    fn default() -> Self {
        Self {
            chats_dir: "~/.agents/chats".to_string(),
        }
    }
}

/// 守护进程 khala 的配置。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Daemon {
    /// Unix 域套接字路径。`~` 展开成家目录。
    pub socket_path: String,
    /// 图文档目录。`~` 展开成家目录。
    pub graphs_dir: String,
    /// 同时保留的图数量上限。
    pub max_graphs: usize,
    /// 每张图同时运行的节点数上限。
    pub max_parallel_nodes: usize,
    /// 全局同时进行的模型调用数上限。
    pub model_concurrency: usize,
}

impl Default for Daemon {
    fn default() -> Self {
        Self {
            socket_path: "~/.agents/khala.sock".to_string(),
            graphs_dir: "~/.agents/graphs".to_string(),
            max_graphs: 16,
            max_parallel_nodes: 4,
            model_concurrency: 8,
        }
    }
}

/// A2A 推理服务 infer 的配置。
///
/// infer 独占模型密钥（走 [`Provider::api_key_file`]），其余进程只持有访问
/// infer 的 bearer token。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Infer {
    /// 监听地址。
    pub listen: String,
    /// 对外可见的 base URL。留空时按 `listen` 推导。
    pub public_url: Option<String>,
    /// 会话存储的 SQLite 库。`~` 展开成家目录。
    pub db: String,
    /// 能访问 infer 的客户端凭据。
    pub clients: Vec<InferClient>,
    /// 智能体列表。
    pub agents: Vec<InferAgent>,
    /// 允许从请求 metadata 的 `iris.mcp` 启动的 stdio 命令（程序名或绝对
    /// 路径）。空列表表示不允许按任务 MCP。
    pub task_mcp_commands: Vec<String>,
}

impl Default for Infer {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8787".to_string(),
            public_url: None,
            db: "~/.local/share/iris/infer.db".to_string(),
            clients: Vec::new(),
            agents: Vec::new(),
            task_mcp_commands: vec!["khala".to_string(), "/usr/bin/khala".to_string()],
        }
    }
}

impl Infer {
    /// 会话数据库路径，展开 `~`。
    pub fn db_path(&self) -> std::path::PathBuf {
        expand_home(&self.db)
    }

    /// 服务对外可见的 base URL，不带结尾斜杠。
    pub fn base_url(&self) -> String {
        let url = match self.public_url.as_deref().map(str::trim) {
            Some(url) if !url.is_empty() => url.to_string(),
            _ => format!("http://{}", self.listen.trim()),
        };
        url.trim_end_matches('/').to_string()
    }
}

/// 一个能访问 infer 的客户端凭据。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct InferClient {
    /// 客户端名，作为会话隔离的主体标识。
    pub name: String,
    /// token 的文件规格：带路径分隔符当路径（支持 `~`），裸名字在
    /// `$CREDENTIALS_DIRECTORY` 下查找。规则同 [`Provider::api_key_file`]。
    pub token_file: Option<String>,
    /// 从哪个环境变量读 token。
    pub token_env: Option<String>,
}

impl InferClient {
    /// 这个客户端生效的 token。文件规格优先，其次环境变量。
    pub fn token(&self) -> Option<String> {
        self.token_file
            .as_deref()
            .and_then(read_key_spec)
            .or_else(|| {
                let name = self.token_env.as_deref()?.trim();
                if name.is_empty() {
                    return None;
                }
                std::env::var(name).ok().and_then(non_empty)
            })
    }
}

/// infer 里的一个智能体。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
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
    /// 系统提示词；空则按工具自动生成。
    pub system_prompt: String,
    /// 采样温度。
    pub temperature: Option<f64>,
    /// 允许这个智能体通过 A2A 调自己。默认关闭。
    pub allow_self: bool,
    /// 这个智能体的工具：要连的 MCP 服务器。
    pub mcp: Vec<crate::tool::McpConfig>,
    /// 根路径 `/.well-known/agent-card.json` 指向这张卡片。
    pub default: bool,
}

/// 解析后的模型引用：选中的 provider 配置加模型名。
#[derive(Debug, Clone)]
pub struct ResolvedModel {
    /// 命名的 provider；用默认 `[provider]` 时为 None。
    pub provider: Option<String>,
    /// 选中的 provider 配置。
    pub config: Provider,
    /// 模型名。
    pub model: String,
}

impl ResolvedModel {
    /// provider 在配置里的位置，用于报错与日志。
    pub fn provider_label(&self) -> String {
        match &self.provider {
            Some(name) => format!("providers.{name}"),
            None => "provider".to_string(),
        }
    }
}

/// 模型引用解析或构造失败。
#[derive(Debug, Error)]
pub enum ModelError {
    /// 引用的命名 provider 不存在。
    #[error("未知的模型提供方 `{name}`。可用的 provider: {available}")]
    UnknownProvider {
        /// 引用里的 provider 名。
        name: String,
        /// 已配置的命名 provider。
        available: String,
    },

    /// 模型名为空。
    #[error("模型引用缺少模型名。请写 `模型名` 或 `provider/模型名`，或在配置里设置 model。")]
    MissingModel,

    /// 密钥环境变量、文件与 systemd 凭证都没找到。
    #[error(
        "缺少密钥。请配置 {provider} 的 api_key_file、IRIS_API_KEY_FILE 或 $CREDENTIALS_DIRECTORY/{credential} 凭证，或设置环境变量 {env}。"
    )]
    MissingKey {
        /// 选中的 provider 在配置里的位置。
        provider: String,
        /// 密钥环境变量名。
        env: String,
        /// 默认 systemd 凭证名。
        credential: String,
    },
}

impl Config {
    /// 读某个模块的配置。优先级从低到高：默认值 < `/etc/iris/<module>.toml`
    /// < 给定用户配置 < `/proc/cmdline` 的 `irisos.*` < `IRIS_*` 环境变量。
    /// 缺失的文件跳过。
    pub fn load(module: &str, path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        Self::load_sources(&ConfigSources::standard(module, path))
    }

    /// 按给定的全部来源加载配置。测试可以注入临时文件路径与命令行字符串，
    /// 不依赖真实 `/proc/cmdline`。
    pub fn load_sources(sources: &ConfigSources) -> Result<Self, ConfigError> {
        let mut figment = Figment::new();
        for path in std::iter::once(&sources.system).chain(sources.user.iter()) {
            // figment 的 Toml::file 对不存在的文件给空字典，不报错。
            figment = figment.merge(Toml::file(path));
        }
        let cmdline = parse_kernel_cmdline(&sources.cmdline);
        if !cmdline.is_empty() {
            figment = figment.merge(CmdlineProvider(cmdline));
        }
        if sources.env {
            figment = figment.merge(Env::prefixed("IRIS_").split("__"));
        }
        figment
            .extract()
            .map_err(|error| ConfigError::Figment(error.to_string()))
    }

    /// 转成 TOML 文本。
    pub fn to_toml(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// 生效的密钥。按默认 provider 的 [`Provider::api_key`] 规则查找。
    pub fn api_key(&self) -> Option<String> {
        self.provider.api_key()
    }

    /// 解析模型引用。
    ///
    /// - `provider/model`：用 `[providers.<name>]` 的配置。按第一个 `/` 切开，
    ///   模型名自身可以再带 `/`。
    /// - `model`：用默认 `[provider]`，模型名取引用本身。
    /// - 空串：用默认 `[provider]` 的 `model`。
    /// - `provider/`：用该 provider 自己的 `model`。
    /// - `/model`：provider 名为空，按默认 `[provider]` 处理。
    pub fn resolve_model(&self, model: &str) -> Result<ResolvedModel, ModelError> {
        let spec = model.trim();
        let (provider_name, model_name) = match spec.split_once('/') {
            Some((name, rest)) if !name.trim().is_empty() => (Some(name.trim()), rest.trim()),
            Some((_, rest)) => (None, rest.trim()),
            None => (None, spec),
        };

        let (provider, config) = match provider_name {
            Some(name) => match self.providers.get(name) {
                Some(provider) => (Some(name.to_string()), provider.clone()),
                None => return Err(self.unknown_provider(name)),
            },
            None => (None, self.provider.clone()),
        };

        let name = if model_name.is_empty() {
            config.model.trim().to_string()
        } else {
            model_name.to_string()
        };
        if name.is_empty() {
            return Err(ModelError::MissingModel);
        }

        Ok(ResolvedModel {
            provider,
            config,
            model: name,
        })
    }

    /// 按模型引用构造 rig 的模型客户端。
    ///
    /// 所有 provider 都按 OpenAI 兼容协议连接（只开 `/chat/completions` 的网关
    /// 才能用）。只构造客户端，不发网络请求；密钥按所选 provider 的
    /// [`Provider::api_key`] 读。
    /// `provider.timeout_secs` 接在 HTTP 客户端上：连接与无响应等待都不超过它。
    /// 0 表示不限；建不出带超时的客户端时也沿用 rig 的共享客户端。
    pub fn build_model(&self, model: &str) -> Result<DynModel<Completion>, ModelError> {
        let resolved = self.resolve_model(model)?;
        let key = resolved
            .config
            .api_key()
            .ok_or_else(|| ModelError::MissingKey {
                provider: resolved.provider_label(),
                env: resolved.config.api_key_env.clone(),
                credential: DEFAULT_CREDENTIAL_NAME.to_string(),
            })?;

        // 本项目连的都是 OpenAI 兼容网关（DeepSeek、自建网关等），走
        // `/chat/completions`。rig 的 OpenAI 方言默认走 `/responses`，
        // 那些网关没有那个端点，会 404。
        let mut openai = OpenAIConfig::new(key).with_route(Route::Chat);
        if let Some(base_url) = resolved.config.base_url.as_deref() {
            let base_url = base_url.trim();
            if !base_url.is_empty() {
                openai = openai.with_base_url(base_url.to_string());
            }
        }
        // 超时只卡连接与两次数据之间的间隔，不设总时长：推理走流式，
        // 还在持续出块的回答不该被截断。
        let timeout = Duration::from_secs(resolved.config.timeout_secs);
        let client = match timed_http(timeout) {
            Some(http) => openai.connect(http),
            // 0 表示不限；系统 CA 证书加载不了时也退回 rig 的共享客户端：
            // 共享客户端会退回内置根证书，宁可没有超时，也不要连不上模型。
            None => openai.client(),
        };
        let model: DynModel<Completion> = client.completion(resolved.model).erase();
        Ok(model)
    }

    fn unknown_provider(&self, name: &str) -> ModelError {
        let available = if self.providers.is_empty() {
            "无（只有默认 provider）".to_string()
        } else {
            self.providers
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join("、")
        };
        ModelError::UnknownProvider {
            name: name.to_string(),
            available,
        }
    }

    /// 手写的系统提示词。留空表示按工具自动生成。
    pub fn system_prompt(&self) -> Option<&str> {
        let prompt = self.agent.system_prompt.trim();
        if prompt.is_empty() {
            None
        } else {
            Some(&self.agent.system_prompt)
        }
    }

    /// 对话目录，展开 `~`。
    pub fn chats_dir(&self) -> std::path::PathBuf {
        expand_home(&self.storage.chats_dir)
    }

    /// khala 套接字路径，展开 `~`。
    pub fn daemon_socket(&self) -> PathBuf {
        expand_home(&self.daemon.socket_path)
    }

    /// 图文档目录，展开 `~`。
    pub fn graphs_dir(&self) -> PathBuf {
        expand_home(&self.daemon.graphs_dir)
    }
}

/// 带超时的 HTTP 客户端：连接与两次收到数据之间的等待都不超过 `timeout`。
///
/// `timeout` 为 0 表示不限，返回 `None`；也返回 `None` 表示客户端建不出来
/// （例如宿主没有可用的系统 CA 证书），调用方该退回 rig 的共享客户端。
fn timed_http(timeout: Duration) -> Option<rig_reqwest::ReqwestClient> {
    if timeout.is_zero() {
        return None;
    }
    let client = rig_reqwest::reqwest::Client::builder()
        .connect_timeout(timeout)
        .read_timeout(timeout)
        .build()
        .ok()?;
    Some(rig_reqwest::ReqwestClient::from(client))
}

/// 配置来源。优先级从低到高：`system` < `user` < `cmdline` < 环境变量。
#[derive(Debug, Clone)]
pub struct ConfigSources {
    /// 系统配置，默认 [`system_config_path`]。
    pub system: PathBuf,
    /// 用户配置；`None` 表示没有。
    pub user: Option<PathBuf>,
    /// 内核命令行原始文本。
    pub cmdline: String,
    /// 是否读取 `IRIS_*` 环境变量。
    pub env: bool,
}

impl ConfigSources {
    /// 某个模块的标准来源链：`/etc/iris/<module>.toml` + 给定用户配置 +
    /// `/proc/cmdline` + `IRIS_*` 环境变量。
    pub fn standard(module: &str, user: impl AsRef<Path>) -> Self {
        Self {
            system: system_config_path(module),
            user: Some(user.as_ref().to_path_buf()),
            cmdline: read_kernel_cmdline(),
            env: true,
        }
    }
}

/// 某个模块的系统配置路径：`/etc/iris/<module>.toml`。
pub fn system_config_path(module: &str) -> PathBuf {
    PathBuf::from(SYSTEM_CONFIG_DIR).join(format!("{module}.toml"))
}

/// 某个模块的缺省用户配置路径：`$XDG_CONFIG_HOME/iris/<module>.toml`，
/// 没有 `XDG_CONFIG_HOME` 时用 `~/.config/iris/<module>.toml`。
pub fn user_config_path(module: &str) -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(dir)
            .join(USER_CONFIG_DIR)
            .join(format!("{module}.toml"));
    }
    expand_home(&format!("~/.config/{USER_CONFIG_DIR}/{module}.toml"))
}

/// 读 `/proc/cmdline` 文本。文件不存在或读不到时返回空串（非 Linux 环境）。
pub fn read_kernel_cmdline() -> String {
    std::fs::read_to_string(KERNEL_CMDLINE).unwrap_or_default()
}

/// 解析内核命令行原始文本里的 `irisos.*` 配置项，返回配置路径到值的映射。
///
/// - 只接受 `irisos.<路径>=<值>`；路径用 `.` 分段，每段限 ASCII 字母、数字、
///   `_`、`-`，统一转小写；
/// - 只允许 `cmdline_allowed` 列出的非敏感键；其余一律丢弃；
/// - `base_url`/`public_url` 额外拒绝 userinfo、query 与 fragment（`@`、`?`、`#`），
///   避免把密钥藏在 URL 里带进全员可读的 cmdline；
/// - 值只允许 `[A-Za-z0-9._:/@?&=+%-~,]`，拒绝空白、引号、反斜杠、换行等；
/// - 参数之间用空格分隔；非法参数静默跳过；同名参数后者覆盖前者。
///
/// 这个函数只吃字符串，不读真实 `/proc/cmdline`，方便单测。
pub fn parse_kernel_cmdline(raw: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    let trimmed = raw.trim_end_matches(['\n', '\r']);
    for token in trimmed.split(' ') {
        let Some(rest) = token.strip_prefix("irisos.") else {
            continue;
        };
        let Some((path, value)) = rest.split_once('=') else {
            continue;
        };
        if path.is_empty() || value.is_empty() || !valid_cmdline_value(value) {
            continue;
        }
        let mut segments = Vec::new();
        let mut valid = true;
        for segment in path.split('.') {
            if !valid_config_segment(segment) {
                valid = false;
                break;
            }
            segments.push(segment.to_ascii_lowercase());
        }
        if !valid {
            continue;
        }
        let path = segments.join(".");
        if !cmdline_allowed(&path) || !cmdline_url_shape_ok(&path, value) {
            continue;
        }
        values.insert(path, value.to_string());
    }
    values
}

/// 配置路径转成对应的环境变量名，例如 `provider.model` -> `IRIS_PROVIDER__MODEL`。
pub fn config_path_to_env(path: &str) -> String {
    let upper = path
        .split('.')
        .map(str::to_ascii_uppercase)
        .collect::<Vec<_>>()
        .join("__");
    format!("IRIS_{upper}")
}

fn valid_config_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

/// 内核命令行允许设置的配置路径。
///
/// 用允许列表而不是字段名黑名单：密钥、密钥位置、环境变量名与任意数组
/// 都不在内，宁可少接一个字段，也不让密钥或可疑配置进全员可读的 cmdline。
///
/// irish 自己的配置不从内核命令行读（它只走配置文件与环境变量），所以这里
/// 没有 `a2a` 段。
fn cmdline_allowed(path: &str) -> bool {
    let parts: Vec<&str> = path.split('.').collect();
    match parts.as_slice() {
        ["provider", key] => matches!(*key, "model" | "base_url" | "timeout_secs"),
        ["providers", _, key] => matches!(*key, "model" | "base_url" | "timeout_secs"),
        ["agent", key] => matches!(*key, "temperature"),
        ["daemon", key] => matches!(
            *key,
            "socket_path"
                | "graphs_dir"
                | "max_graphs"
                | "max_parallel_nodes"
                | "model_concurrency"
        ),
        ["infer", key] => matches!(*key, "listen" | "public_url" | "db"),
        ["storage", key] => matches!(*key, "chats_dir"),
        _ => false,
    }
}

/// URL 类配置不允许带 userinfo、query 或 fragment：密钥藏不住。
fn cmdline_url_shape_ok(path: &str, value: &str) -> bool {
    let is_url = path.ends_with("base_url") || path.ends_with("public_url");
    if !is_url {
        return true;
    }
    !value.contains('@') && !value.contains('?') && !value.contains('#')
}

fn valid_cmdline_value(value: &str) -> bool {
    value.chars().all(|ch| {
        ch.is_ascii_alphanumeric()
            || matches!(
                ch,
                '.' | '_' | '-' | ':' | '/' | '@' | '?' | '&' | '=' | '+' | '%' | ',' | '~'
            )
    })
}

/// Figment 提供方：把解析好的 `irisos.*` 覆盖项按配置路径嵌套成字典。
struct CmdlineProvider(BTreeMap<String, String>);

impl FigmentProvider for CmdlineProvider {
    fn metadata(&self) -> Metadata {
        Metadata::named("kernel cmdline irisos.*")
    }

    fn data(&self) -> Result<figment::value::Map<Profile, Dict>, figment::Error> {
        let mut dict = Dict::new();
        for (path, value) in &self.0 {
            let parsed: FigmentValue = match value.parse() {
                Ok(value) => value,
                Err(never) => match never {},
            };
            let nested = figment::util::nest(path, parsed)
                .into_dict()
                .expect("配置路径非空，必能嵌套成字典");
            merge_dict(&mut dict, nested);
        }
        Ok(Profile::Default.collect(dict))
    }
}

fn merge_dict(target: &mut Dict, source: Dict) {
    for (key, value) in source {
        match (target.get_mut(&key), value) {
            (Some(FigmentValue::Dict(_, existing)), FigmentValue::Dict(_, incoming)) => {
                merge_dict(existing, incoming);
            }
            (_, value) => {
                target.insert(key, value);
            }
        }
    }
}

/// 展开开头的 `~`：`~` 与 `~/` 换成家目录，`~用户` 写法与拿不到家目录时原样返回。
///
/// 展开交给 `shellexpand::tilde`，不自己拆字符串。
pub fn expand_home(path: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(shellexpand::tilde(path).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 环境变量是进程级状态，测试之间必须串行。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 每个测试独立的临时配置文件路径，含 pid 与递增序号，避免并发冲突。
    fn temp_config_path(label: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "the-iris-config-{label}-{}-{id}.toml",
            std::process::id()
        ))
    }

    #[test]
    fn 默认值可用() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let config = Config::default();
        assert_eq!(config.storage.chats_dir, "~/.agents/chats");
        assert_eq!(config.agent.retries, 3);
        assert_eq!(config.agent.backoff_secs, 5);
        assert!(config.system_prompt().is_none());
        assert!(config.mcp.servers.is_empty());
        assert!(config.provider.api_key_file.is_none());
    }

    #[test]
    fn 读写往返() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let path = temp_config_path("roundtrip");
        let _ = std::fs::remove_file(&path);

        let created = Config::default();
        std::fs::write(&path, created.to_toml().unwrap()).unwrap();
        assert_eq!(created.agent.temperature, None);

        let again = Config::load("infer", &path).unwrap();
        assert_eq!(again.storage.chats_dir, created.storage.chats_dir);

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn 能读_mcp_服务器表() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let path = temp_config_path("mcp");
        std::fs::write(
            &path,
            r#"
[[mcp.servers]]
name = "fs"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
prefix_tools = true

[[mcp.servers]]
name = "remote"
transport = "http"
url = "https://example.com/mcp"
"#,
        )
        .unwrap();

        let config = Config::load("infer", &path).unwrap();
        assert_eq!(config.mcp.servers.len(), 2);
        assert_eq!(config.mcp.servers[0].name, "fs");
        assert_eq!(config.mcp.servers[0].args.len(), 3);
        assert!(config.mcp.servers[0].prefix_tools);
        assert!(config.mcp.servers[1].is_http());
        assert_eq!(
            config.mcp.servers[1].url.as_deref(),
            Some("https://example.com/mcp")
        );

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn 环境变量可以覆盖标量() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let path = temp_config_path("env");
        std::fs::write(&path, "provider = { model = \"a\" }\n").unwrap();

        // SAFETY: 测试单线程改环境变量，只影响本进程。
        unsafe {
            std::env::set_var("IRIS_PROVIDER__MODEL", "b");
            std::env::set_var("IRIS_PROVIDER__TIMEOUT_SECS", "60");
        }
        let config = Config::load("infer", &path).unwrap();
        unsafe {
            std::env::remove_var("IRIS_PROVIDER__MODEL");
            std::env::remove_var("IRIS_PROVIDER__TIMEOUT_SECS");
        }

        assert!(config.agent.system_prompt.is_empty());
        assert_eq!(config.provider.model, "b");
        // 环境变量是字符串，figment 按目标类型解析成数字。
        assert_eq!(config.provider.timeout_secs, 60);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn 未知变量被忽略() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let path = temp_config_path("bad-env");
        std::fs::write(&path, "provider = { model = \"a\" }\n").unwrap();

        unsafe {
            std::env::set_var("IRIS_AGENT__NOPE", "1");
        }
        let config = Config::load("infer", &path).unwrap();
        unsafe {
            std::env::remove_var("IRIS_AGENT__NOPE");
        }

        assert_eq!(config.provider.model, "a");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn 环境变量覆盖标量但不写进文件() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let path = temp_config_path("default-env");
        std::fs::write(&path, Config::default().to_toml().unwrap()).unwrap();

        // SAFETY: 测试持有 ENV_LOCK，只影响本进程。
        unsafe {
            std::env::set_var("IRIS_DAEMON__MAX_GRAPHS", "7");
        }
        let config = Config::load("khala", &path).unwrap();
        unsafe {
            std::env::remove_var("IRIS_DAEMON__MAX_GRAPHS");
        }

        assert_eq!(config.daemon.max_graphs, 7);
        // 文件里仍是默认值，不把环境变量写死进文件。
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("max_graphs = 7"));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn 斜杠开头的模型引用用默认_provider() {
        let mut config = Config::default();
        config.provider.model = "default-model".to_string();
        let resolved = config.resolve_model("/only-model").unwrap();
        assert!(resolved.provider.is_none());
        assert_eq!(resolved.model, "only-model");
    }

    #[test]
    fn 守护进程默认值() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let config = Config::default();
        assert!(config.providers.is_empty());
        assert_eq!(config.daemon.socket_path, "~/.agents/khala.sock");
        assert_eq!(config.daemon.graphs_dir, "~/.agents/graphs");
        assert!(config.daemon.max_graphs > 0);
        assert!(config.daemon.max_parallel_nodes > 0);
        assert!(config.daemon.model_concurrency > 0);
        assert_eq!(config.daemon_socket(), expand_home("~/.agents/khala.sock"));
        assert_eq!(config.graphs_dir(), expand_home("~/.agents/graphs"));
    }

    #[test]
    fn 能读_providers_与_daemon_表() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let path = temp_config_path("providers");
        std::fs::write(
            &path,
            r#"
[provider]
model = "default-model"

[providers.fast]
model = "fast-model"
base_url = "https://fast.example.com/v1"
api_key_env = "FAST_API_KEY"

[daemon]
socket_path = "/tmp/khala-test.sock"
graphs_dir = "/tmp/graphs"
max_graphs = 4
max_parallel_nodes = 2
model_concurrency = 3
"#,
        )
        .unwrap();

        let config = Config::load("infer", &path).unwrap();
        assert_eq!(config.provider.model, "default-model");
        assert_eq!(config.providers["fast"].model, "fast-model");
        assert_eq!(config.providers["fast"].api_key_env, "FAST_API_KEY");
        assert_eq!(
            config.providers["fast"].base_url.as_deref(),
            Some("https://fast.example.com/v1")
        );
        assert_eq!(config.daemon.socket_path, "/tmp/khala-test.sock");
        assert_eq!(config.daemon.max_graphs, 4);
        assert_eq!(config.daemon.max_parallel_nodes, 2);
        assert_eq!(config.daemon.model_concurrency, 3);
        assert_eq!(
            config.daemon_socket(),
            std::path::PathBuf::from("/tmp/khala-test.sock")
        );
        assert_eq!(config.graphs_dir(), std::path::PathBuf::from("/tmp/graphs"));

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn 模型引用按前缀解析() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut config = Config::default();
        config.provider.model = "base-model".to_string();
        config.providers.insert(
            "fast".to_string(),
            Provider {
                model: "fast-default".to_string(),
                base_url: Some("https://fast.example.com/v1".to_string()),
                api_key_env: "FAST_KEY".to_string(),
                ..Provider::default()
            },
        );

        // 空引用用默认 provider 的 model。
        let empty = config.resolve_model("").unwrap();
        assert_eq!(empty.provider, None);
        assert_eq!(empty.model, "base-model");
        assert_eq!(empty.provider_label(), "provider");

        // 不带前缀用默认 provider。
        let plain = config.resolve_model("other-model").unwrap();
        assert_eq!(plain.provider, None);
        assert_eq!(plain.model, "other-model");
        assert_eq!(plain.config.model, "base-model");

        // provider/model 查命名字典。
        let named = config.resolve_model("fast/fast-chat").unwrap();
        assert_eq!(named.provider.as_deref(), Some("fast"));
        assert_eq!(named.model, "fast-chat");
        assert_eq!(named.provider_label(), "providers.fast");
        assert_eq!(
            named.config.base_url.as_deref(),
            Some("https://fast.example.com/v1")
        );
        assert_eq!(named.config.api_key_env, "FAST_KEY");

        // 模型名自身可以带斜线。
        let nested = config.resolve_model("fast/org/model").unwrap();
        assert_eq!(nested.provider.as_deref(), Some("fast"));
        assert_eq!(nested.model, "org/model");

        // provider/ 用该 provider 自己的 model。
        let fallback = config.resolve_model("fast/").unwrap();
        assert_eq!(fallback.provider.as_deref(), Some("fast"));
        assert_eq!(fallback.model, "fast-default");

        // 未知 provider 报错并列出可用的。
        let error = config.resolve_model("nope/x").unwrap_err();
        assert!(matches!(
            &error,
            ModelError::UnknownProvider { name, .. } if name == "nope"
        ));
        let message = error.to_string();
        assert!(message.contains("nope"), "实际: {message}");
        assert!(message.contains("fast"), "实际: {message}");
    }

    #[test]
    fn 缺模型名与缺密钥报明确错误() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut config = Config::default();
        assert!(matches!(
            config.resolve_model(""),
            Err(ModelError::MissingModel)
        ));

        let env = "IRIS_TEST_MISSING_PROVIDER_KEY";
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        let saved_credentials = std::env::var_os("CREDENTIALS_DIRECTORY");
        let saved_key_file = std::env::var_os("IRIS_API_KEY_FILE");
        unsafe {
            std::env::remove_var(env);
            std::env::remove_var("CREDENTIALS_DIRECTORY");
            std::env::remove_var("IRIS_API_KEY_FILE");
        }
        config.providers.insert(
            "fast".to_string(),
            Provider {
                model: "fast-default".to_string(),
                api_key_env: env.to_string(),
                ..Provider::default()
            },
        );

        let error = config.build_model("fast/fast-chat").unwrap_err();
        match &error {
            ModelError::MissingKey {
                provider,
                env: name,
                ..
            } => {
                assert_eq!(provider, "providers.fast");
                assert_eq!(name, env);
            }
            other => panic!("应该是缺密钥: {other:?}"),
        }
        let message = error.to_string();
        assert!(message.contains(env), "实际: {message}");

        let error = config.build_model("nope/x").unwrap_err();
        assert!(matches!(error, ModelError::UnknownProvider { .. }));

        // 密钥到位时只构造客户端，不发请求。
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var(env, "test-key");
        }
        let built = config.build_model("fast/fast-chat");
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var(env);
            match saved_credentials {
                Some(value) => std::env::set_var("CREDENTIALS_DIRECTORY", value),
                None => std::env::remove_var("CREDENTIALS_DIRECTORY"),
            }
            match saved_key_file {
                Some(value) => std::env::set_var("IRIS_API_KEY_FILE", value),
                None => std::env::remove_var("IRIS_API_KEY_FILE"),
            }
        }
        if let Err(error) = built {
            panic!("构造失败: {error}");
        }
    }

    #[test]
    fn 缺省配置路径按模块分开() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let saved = std::env::var_os("XDG_CONFIG_HOME");

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", "/tmp/iris-xdg");
        }
        assert_eq!(
            user_config_path("infer"),
            std::path::PathBuf::from("/tmp/iris-xdg/iris/infer.toml")
        );
        assert_eq!(
            user_config_path("khala"),
            std::path::PathBuf::from("/tmp/iris-xdg/iris/khala.toml")
        );

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        assert_eq!(
            user_config_path("irish"),
            expand_home("~/.config/iris/irish.toml")
        );
        assert_eq!(
            system_config_path("irish"),
            std::path::PathBuf::from("/etc/iris/irish.toml")
        );

        // 标准来源链里的系统配置也是模块自己的文件，不是共享 config.toml。
        let sources = ConfigSources::standard("khala", expand_home("~/.config/iris/khala.toml"));
        assert_eq!(
            sources.system,
            std::path::PathBuf::from("/etc/iris/khala.toml")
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
    fn 家目录展开只处理当前用户与普通路径() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(expand_home("/tmp/a"), PathBuf::from("/tmp/a"));
        assert_eq!(expand_home("~other/a"), PathBuf::from("~other/a"));
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            assert_eq!(expand_home("~"), home);
            assert_eq!(expand_home("~/a"), home.join("a"));
        }
    }

    #[test]
    fn 环境变量可以覆盖嵌套表() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let path = temp_config_path("nested-env");
        std::fs::write(&path, "[providers.fast]\nmodel = \"a\"\n").unwrap();

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_PROVIDERS__FAST__MODEL", "b");
            std::env::set_var("IRIS_DAEMON__MAX_GRAPHS", "7");
        }
        let config = Config::load("infer", &path).unwrap();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("IRIS_PROVIDERS__FAST__MODEL");
            std::env::remove_var("IRIS_DAEMON__MAX_GRAPHS");
        }

        assert_eq!(config.providers["fast"].model, "b");
        assert_eq!(config.daemon.max_graphs, 7);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn 内核启动参数解析与映射() {
        let raw = "quiet irisos.provider.model=deepseek-chat \
            irisos.providers.fast.model=fast-chat \
            irisos.provider.base_url=https://api.example.com/v1 \
            irisos.provider.timeout_secs=60 loglevel=7\n";
        let parsed = parse_kernel_cmdline(raw);
        assert_eq!(
            parsed.get("provider.model").map(String::as_str),
            Some("deepseek-chat")
        );
        assert_eq!(
            parsed.get("providers.fast.model").map(String::as_str),
            Some("fast-chat")
        );
        assert_eq!(
            parsed.get("provider.base_url").map(String::as_str),
            Some("https://api.example.com/v1")
        );
        assert_eq!(
            parsed.get("provider.timeout_secs").map(String::as_str),
            Some("60")
        );
        assert_eq!(config_path_to_env("provider.model"), "IRIS_PROVIDER__MODEL");
        assert_eq!(
            config_path_to_env("providers.fast.model"),
            "IRIS_PROVIDERS__FAST__MODEL"
        );
    }

    #[test]
    fn 危险值与密钥段被拒绝() {
        for raw in [
            "irisos.provider.model=\"deepseek chat\"",
            "irisos.provider.model=deep\\seek",
            "irisos.provider.model=a'b",
            "irisos.provider.model=sk-abc\nirisos.provider.base_url=x",
            "irisos.provider.model=a\tb",
            "irisos.provider.api_key=sk-1",
            "irisos.provider.api_key_env=OPENAI_API_KEY",
            "irisos.auth.token=abc",
            "irisos.provider.secret=x",
            "irisos.provider.password=x",
            "irisos.provider.credential=x",
            "irisos.provider.model=",
            "irisos..model=x",
            "irisos.provider/model=x",
        ] {
            let parsed = parse_kernel_cmdline(raw);
            assert!(parsed.is_empty(), "{raw:?} 应被拒绝，实得 {parsed:?}");
        }
    }

    #[test]
    fn cmdline_只收允许列表里的键与安全的_url() {
        // 允许列表里的键能进。
        let allowed = parse_kernel_cmdline(
            "irisos.provider.model=m \
             irisos.providers.fast.base_url=https://example.com/v1 \
             irisos.infer.listen=127.0.0.1:8787 \
             irisos.infer.public_url=http://127.0.0.1:8787",
        );
        assert_eq!(allowed.get("provider.model").map(String::as_str), Some("m"));
        assert_eq!(
            allowed.get("providers.fast.base_url").map(String::as_str),
            Some("https://example.com/v1")
        );
        assert_eq!(
            allowed.get("infer.listen").map(String::as_str),
            Some("127.0.0.1:8787")
        );

        // 不在允许列表里的（包括数组项与任意键）全部丢弃。
        for raw in [
            "irisos.infer.agents.model=x",
            "irisos.infer.clients.0.name=irish",
            "irisos.mcp.servers.url=https://x",
            "irisos.anything.here=x",
            "irisos.provider.base_url=https://user:pass@x/v1",
            "irisos.provider.base_url=https://x/v1?key=abc",
            "irisos.provider.base_url=https://x/v1#frag",
            "irisos.infer.public_url=http://x/?token=t",
        ] {
            let parsed = parse_kernel_cmdline(raw);
            assert!(parsed.is_empty(), "{raw:?} 应被拒绝，实得 {parsed:?}");
        }
    }

    #[test]
    fn 配置优先级链() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let system = temp_config_path("priority-system");
        let user = temp_config_path("priority-user");
        std::fs::write(
            &system,
            "[provider]\nmodel = \"system-model\"\nbase_url = \"https://system.example.com\"\ntimeout_secs = 30\n[daemon]\nmax_graphs = 4\n",
        )
        .unwrap();
        std::fs::write(
            &user,
            "[provider]\nmodel = \"user-model\"\n[daemon]\nmax_graphs = 6\n",
        )
        .unwrap();

        let sources = ConfigSources {
            system: system.clone(),
            user: Some(user.clone()),
            cmdline: "quiet irisos.provider.model=cmdline-model \
                irisos.daemon.max_graphs=7 irisos.provider.api_key=leak"
                .to_string(),
            env: false,
        };
        let config = Config::load_sources(&sources).unwrap();
        assert_eq!(
            config.provider.model, "cmdline-model",
            "cmdline 高于用户配置"
        );
        assert_eq!(
            config.provider.base_url.as_deref(),
            Some("https://system.example.com")
        );
        assert_eq!(config.provider.timeout_secs, 30);
        assert_eq!(config.daemon.max_graphs, 7);
        assert!(
            config.provider.api_key_file.is_none(),
            "密钥类 cmdline 被拒绝"
        );

        // 没有命令行时：用户配置覆盖 /etc/iris/<module>.toml。
        let without_cmdline = ConfigSources {
            cmdline: String::new(),
            ..sources.clone()
        };
        let config = Config::load_sources(&without_cmdline).unwrap();
        assert_eq!(config.provider.model, "user-model");
        assert_eq!(config.daemon.max_graphs, 6);

        let only_system = ConfigSources {
            user: None,
            ..without_cmdline.clone()
        };
        let config = Config::load_sources(&only_system).unwrap();
        assert_eq!(config.provider.model, "system-model");
        assert_eq!(config.daemon.max_graphs, 4);

        // 环境变量最高：覆盖 cmdline。
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_PROVIDER__MODEL", "env-model");
            std::env::set_var("IRIS_DAEMON__MAX_GRAPHS", "9");
        }
        let with_env = ConfigSources {
            env: true,
            ..sources.clone()
        };
        let config = Config::load_sources(&with_env).unwrap();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("IRIS_PROVIDER__MODEL");
            std::env::remove_var("IRIS_DAEMON__MAX_GRAPHS");
        }
        assert_eq!(config.provider.model, "env-model");
        assert_eq!(config.daemon.max_graphs, 9);
        assert_eq!(config.provider.timeout_secs, 30);

        let _ = std::fs::remove_file(&system);
        let _ = std::fs::remove_file(&user);
    }

    #[test]
    fn 密钥文件与凭证优先级() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let key_env = "IRIS_TEST_KEY_FILE_CHAIN";
        let saved_dir = std::env::var_os("CREDENTIALS_DIRECTORY");
        let saved_file = std::env::var_os("IRIS_API_KEY_FILE");
        let saved_key = std::env::var_os(key_env);

        let explicit = temp_config_path("key-explicit");
        let env_file = temp_config_path("key-env-file");
        std::fs::write(&explicit, "file-key\n").unwrap();
        std::fs::write(&env_file, "envfile-key\n").unwrap();
        let cred_dir = temp_config_path("cred-dir");
        std::fs::create_dir_all(&cred_dir).unwrap();
        std::fs::write(cred_dir.join(DEFAULT_CREDENTIAL_NAME), "cred-key\n").unwrap();

        let provider = Provider {
            api_key_env: key_env.to_string(),
            api_key_file: Some(explicit.display().to_string()),
            ..Provider::default()
        };
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var(key_env, "env-key");
            std::env::set_var("IRIS_API_KEY_FILE", &env_file);
            std::env::set_var("CREDENTIALS_DIRECTORY", &cred_dir);
        }
        assert_eq!(provider.api_key().as_deref(), Some("file-key"));

        let no_file = Provider {
            api_key_file: None,
            ..provider.clone()
        };
        assert_eq!(no_file.api_key().as_deref(), Some("envfile-key"));
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("IRIS_API_KEY_FILE");
        }
        assert_eq!(no_file.api_key().as_deref(), Some("cred-key"));

        let bare = Provider {
            api_key_file: Some(DEFAULT_CREDENTIAL_NAME.to_string()),
            ..provider.clone()
        };
        assert_eq!(bare.api_key().as_deref(), Some("cred-key"));

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("CREDENTIALS_DIRECTORY");
        }
        assert_eq!(no_file.api_key().as_deref(), Some("env-key"));
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var(key_env);
        }
        assert_eq!(no_file.api_key(), None);

        // build_model 同样能用 file 凭据。
        let mut config = Config::default();
        config.provider.model = "file-model".to_string();
        config.provider.api_key_file = Some(explicit.display().to_string());
        config.provider.api_key_env = "IRIS_TEST_KEY_ABSENT".to_string();
        assert!(config.build_model("file-model").is_ok());

        // 恢复环境。
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            match saved_dir {
                Some(value) => std::env::set_var("CREDENTIALS_DIRECTORY", value),
                None => std::env::remove_var("CREDENTIALS_DIRECTORY"),
            }
            match saved_file {
                Some(value) => std::env::set_var("IRIS_API_KEY_FILE", value),
                None => std::env::remove_var("IRIS_API_KEY_FILE"),
            }
            match saved_key {
                Some(value) => std::env::set_var(key_env, value),
                None => std::env::remove_var(key_env),
            }
        }
        let _ = std::fs::remove_file(&explicit);
        let _ = std::fs::remove_file(&env_file);
        let _ = std::fs::remove_dir_all(&cred_dir);
    }

    /// `provider.timeout_secs` 接在模型请求的 HTTP 客户端上：
    /// 端点接了连接却不回话时，推理应在 timeout_secs 内失败，而不是一直等。
    #[tokio::test]
    async fn timeout_secs_约束模型请求() {
        use rig_core::completion::Message;

        use crate::context::Context;
        use crate::infer::Inference;

        // 只接连接、从不回话的假端点。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let key_file = temp_config_path("timeout-key");
        std::fs::write(&key_file, "test-key\n").unwrap();
        let mut config = Config::default();
        config.provider.model = "silent".to_string();
        config.provider.base_url = Some(format!("http://{addr}/v1"));
        config.provider.api_key_file = Some(key_file.display().to_string());
        config.provider.api_key_env = "IRIS_TEST_KEY_ABSENT".to_string();
        config.provider.timeout_secs = 1;

        let model = config.build_model("").unwrap();
        let mut inference =
            Inference::new(model, Context::from_messages([Message::user("你好")]).await);
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(10), inference.run()).await;
        assert!(result.is_ok(), "应在 timeout_secs 内失败，而不是一直等");
        assert!(result.unwrap().is_err(), "静默端点应报请求失败");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "应该很快失败，实际 {:?}",
            started.elapsed()
        );

        silent.abort();
        let _ = std::fs::remove_file(&key_file);
    }
}
