//! 配置：TOML 文件加环境变量覆盖。
//!
//! 本模块不携带默认配置文件，只提供按路径读取的接口。要不要生成文件、
//! 生成到哪里，由调用方决定。
//!
//! 环境变量用 `IRIS_` 前缀，层级用双下划线，例如：
//! - `IRIS_PROVIDER__MODEL`
//! - `IRIS_PROVIDERS__FAST__MODEL`
//! - `IRIS_AGENT__MAX_STEPS`
//! - `IRIS_DAEMON__SOCKET_PATH`
//! - `IRIS_STORAGE__CHATS_DIR`
//!
//! 优先级：环境变量高于文件。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use figment::Figment;
use figment::providers::{Env, Format, Toml};
use rig_core::DynModel;
use rig_core::operation::Completion;
use rig_core::providers::openai::OpenAIConfig;
use serde::{Deserialize, Serialize};
use thiserror::Error;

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
    /// 单次请求上限，秒。
    pub timeout_secs: u64,
    /// 模型的上下文窗口，单位 token。
    ///
    /// 只在 rig 的目录里查不到这个模型时才用。查得到就以目录为准。
    pub context_window: u64,
}

impl Default for Provider {
    fn default() -> Self {
        Self {
            model: String::new(),
            base_url: None,
            api_key_env: "OPENAI_API_KEY".to_string(),
            timeout_secs: 120,
            context_window: 128_000,
        }
    }
}

impl Provider {
    /// 生效的密钥。从 `api_key_env` 指名的环境变量读。
    pub fn api_key(&self) -> Option<String> {
        std::env::var(&self.api_key_env)
            .ok()
            .filter(|key| !key.trim().is_empty())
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
    pub retries: usize,
    /// 首次重试的等待秒数，之后每次翻倍，封顶一分钟。
    pub backoff_secs: u64,
}

impl Default for Agent {
    fn default() -> Self {
        Self {
            system_prompt: String::new(),
            temperature: None,
            retries: 3,
            backoff_secs: 5,
        }
    }
}

/// 外部 MCP 服务器。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Mcp {
    /// 要连的服务器。连不上只警告，不影响启动。
    pub servers: Vec<crate::tool::McpConfig>,
}

/// 存储位置。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Storage {
    /// 对话文件目录。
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

    /// 密钥环境变量没设。
    #[error("缺少密钥。请设置环境变量 {env}（{provider} 的 api_key_env）。")]
    MissingKey {
        /// 选中的 provider 在配置里的位置。
        provider: String,
        /// 密钥环境变量名。
        env: String,
    },
}

impl Config {
    /// 读一个配置文件。文件值在前，环境变量覆盖在后。
    ///
    /// 环境变量用 `IRIS_` 前缀，层级用双下划线，例如
    /// `IRIS_PROVIDER__MODEL=deepseek-chat`。
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let figment = Figment::new()
            .merge(Toml::file(path))
            .merge(Env::prefixed("IRIS_").split("__"));
        figment
            .extract()
            .map_err(|error| ConfigError::Figment(error.to_string()))
    }

    /// 读配置文件；文件不存在就按默认值生成一份。
    ///
    /// 新建的文件里只写默认值；环境变量只覆盖返回的生效配置，不写进文件，
    /// 这样 `serve` 与 `mcp` 先后启动看到的配置一致。
    /// 返回值第二项表示这次是否新建了文件。
    pub fn load_or_create(path: impl AsRef<Path>) -> Result<(Self, bool), ConfigError> {
        let path = path.as_ref();
        if path.exists() {
            return Ok((Self::load(path)?, false));
        }

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, Config::default().to_toml()?)?;
        // 文件按默认值落盘后，再按文件加环境变量合成生效配置。
        Ok((Self::load(path)?, true))
    }

    /// 转成 TOML 文本。
    pub fn to_toml(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// 生效的密钥。从默认 provider 的 `api_key_env` 指名的环境变量读。
    pub fn api_key(&self) -> Option<String> {
        self.provider.api_key()
    }

    /// 缺省配置路径。遵循 XDG，缺省 `~/.config/iris/config.toml`。
    pub fn default_path() -> PathBuf {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(dir).join("iris").join("config.toml");
        }
        expand_home("~/.config/iris/config.toml")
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
    /// 所有 provider 都按 OpenAI 兼容协议连接，与 `irish` 的建法一致。
    /// 只构造客户端，不发网络请求；密钥从所选 provider 的 `api_key_env` 读。
    pub fn build_model(&self, model: &str) -> Result<DynModel<Completion>, ModelError> {
        let resolved = self.resolve_model(model)?;
        let key = resolved
            .config
            .api_key()
            .ok_or_else(|| ModelError::MissingKey {
                provider: resolved.provider_label(),
                env: resolved.config.api_key_env.clone(),
            })?;

        let mut openai = OpenAIConfig::new(key);
        if let Some(base_url) = resolved.config.base_url.as_deref() {
            let base_url = base_url.trim();
            if !base_url.is_empty() {
                openai = openai.with_base_url(base_url.to_string());
            }
        }
        let model: DynModel<Completion> = openai.client().completion(resolved.model).erase();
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

/// 把开头的 `~` 换成家目录。
pub fn expand_home(path: &str) -> std::path::PathBuf {
    // 只为几行代码引依赖不划算，这里自己处理 `~` 与 `~/`。
    // shortcut: 不支持 `~用户` 写法，需要时换 shellexpand。
    let Some(rest) = path.strip_prefix('~') else {
        return std::path::PathBuf::from(path);
    };
    if !rest.is_empty() && !rest.starts_with('/') && !rest.starts_with('\\') {
        return std::path::PathBuf::from(path);
    }

    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from);
    match home {
        Some(home) => {
            let rest = rest.trim_start_matches(['/', '\\']);
            home.join(rest)
        }
        None => std::path::PathBuf::from(path),
    }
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
    }

    #[test]
    fn 读写往返() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let path = temp_config_path("roundtrip");
        let _ = std::fs::remove_file(&path);

        let (created, fresh) = Config::load_or_create(&path).unwrap();
        assert!(fresh);
        assert_eq!(created.agent.temperature, None);

        let again = Config::load(&path).unwrap();
        assert_eq!(again.storage.chats_dir, created.storage.chats_dir);
        assert!(path.exists());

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

        let config = Config::load(&path).unwrap();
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
        let config = Config::load(&path).unwrap();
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
        let config = Config::load(&path).unwrap();
        unsafe {
            std::env::remove_var("IRIS_AGENT__NOPE");
        }

        assert_eq!(config.provider.model, "a");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn 首次创建也合并环境变量() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let path = temp_config_path("create-env");
        let _ = std::fs::remove_file(&path);

        // SAFETY: 测试持有 ENV_LOCK，只影响本进程。
        unsafe {
            std::env::set_var("IRIS_DAEMON__MAX_GRAPHS", "7");
        }
        let (config, created) = Config::load_or_create(&path).unwrap();
        unsafe {
            std::env::remove_var("IRIS_DAEMON__MAX_GRAPHS");
        }

        assert!(created);
        assert_eq!(config.daemon.max_graphs, 7);
        // 新文件里仍是默认值，不把环境变量写死进文件。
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

        let config = Config::load(&path).unwrap();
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
        unsafe {
            std::env::remove_var(env);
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
        }
        if let Err(error) = built {
            panic!("构造失败: {error}");
        }
    }

    #[test]
    fn 缺省配置路径遵循_xdg() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let saved = std::env::var_os("XDG_CONFIG_HOME");

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", "/tmp/iris-xdg");
        }
        assert_eq!(
            Config::default_path(),
            std::path::PathBuf::from("/tmp/iris-xdg/iris/config.toml")
        );

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        assert_eq!(
            Config::default_path(),
            expand_home("~/.config/iris/config.toml")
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
    fn 环境变量可以覆盖嵌套表() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let path = temp_config_path("nested-env");
        std::fs::write(&path, "[providers.fast]\nmodel = \"a\"\n").unwrap();

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_PROVIDERS__FAST__MODEL", "b");
            std::env::set_var("IRIS_DAEMON__MAX_GRAPHS", "7");
        }
        let config = Config::load(&path).unwrap();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("IRIS_PROVIDERS__FAST__MODEL");
            std::env::remove_var("IRIS_DAEMON__MAX_GRAPHS");
        }

        assert_eq!(config.providers["fast"].model, "b");
        assert_eq!(config.daemon.max_graphs, 7);
        std::fs::remove_file(&path).unwrap();
    }
}
