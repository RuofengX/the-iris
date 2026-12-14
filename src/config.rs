//! 配置：TOML 文件加环境变量覆盖。
//!
//! 本模块不携带默认配置文件，只提供按路径读取的接口。要不要生成文件、
//! 生成到哪里，由调用方决定。
//!
//! 环境变量用 `IRIS_` 前缀，层级用双下划线，例如：
//! - `IRIS_PROVIDER__MODEL`
//! - `IRIS_AGENT__MAX_STEPS`
//! - `IRIS_STORAGE__CHATS_DIR`
//!
//! 优先级：环境变量高于文件。

use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 配置加载失败。
#[derive(Debug, Error)]
pub enum ConfigError {
    /// 读文件失败。
    #[error("读配置失败: {0}")]
    Read(#[from] std::io::Error),

    /// TOML 写得不对。
    #[error("配置文件不是合法 TOML: {0}")]
    Parse(#[from] toml::de::Error),

    /// 序列化失败。
    #[error("生成配置失败: {0}")]
    Write(#[from] toml::ser::Error),

    /// 环境变量不合法。
    #[error("环境变量 {name} 不合法: {message}")]
    Env {
        /// 变量名。
        name: String,
        /// 原因。
        message: String,
    },
}

/// 全部配置。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// 模型提供方。
    pub provider: Provider,
    /// 智能体行为。
    pub agent: Agent,
    /// 对话文件位置。
    pub storage: Storage,
    /// 外部 MCP 服务器。
    pub mcp: Mcp,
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

impl Config {
    /// 读一个配置文件。
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path)?;
        let mut value: toml::Value = toml::from_str(&text)?;
        apply_env(&mut value)?;
        let config: Config = value.try_into()?;
        Ok(config)
    }

    /// 读配置文件；文件不存在就按默认值生成一份。
    ///
    /// 返回值第二项表示这次是否新建了文件。
    pub fn load_or_create(path: impl AsRef<Path>) -> Result<(Self, bool), ConfigError> {
        let path = path.as_ref();
        if path.exists() {
            return Ok((Self::load(path)?, false));
        }

        let config = Config::default();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, config.to_toml()?)?;
        Ok((config, true))
    }

    /// 转成 TOML 文本。
    pub fn to_toml(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// 生效的密钥。从 `api_key_env` 指名的环境变量读。
    pub fn api_key(&self) -> Option<String> {
        std::env::var(&self.provider.api_key_env)
            .ok()
            .filter(|key| !key.trim().is_empty())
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
}

/// 把 `IRIS_A__B=值` 写进 TOML 值的对应位置。
fn apply_env(value: &mut toml::Value) -> Result<(), ConfigError> {
    const PREFIX: &str = "IRIS_";
    let mut overrides: Vec<(String, String)> = std::env::vars()
        .filter(|(name, _)| name.starts_with(PREFIX))
        .collect();
    overrides.sort();

    for (name, raw) in overrides {
        let path: Vec<String> = name[PREFIX.len()..]
            .split("__")
            .map(|part| part.to_ascii_lowercase())
            .collect();
        if path.is_empty() {
            continue;
        }
        let replaced = set_path(value, &path, &raw).map_err(|message| ConfigError::Env {
            name: name.clone(),
            message,
        })?;
        if !replaced {
            return Err(ConfigError::Env {
                name,
                message: "配置里没有这个键".to_string(),
            });
        }
    }
    Ok(())
}

/// 按路径写值。目标必须已经存在，避免拼错变量名悄悄生效。
fn set_path(value: &mut toml::Value, path: &[String], raw: &str) -> Result<bool, String> {
    let Some((last, parents)) = path.split_last() else {
        return Ok(false);
    };
    let mut current = value;
    for part in parents {
        let Some(table) = current.as_table_mut() else {
            return Ok(false);
        };
        let Some(next) = table.get_mut(part) else {
            return Ok(false);
        };
        current = next;
    }

    let Some(table) = current.as_table_mut() else {
        return Ok(false);
    };
    let Some(slot) = table.get_mut(last) else {
        return Ok(false);
    };

    // 类型跟着原值走，避免把数字写成字符串。
    *slot = match slot {
        toml::Value::String(_) => toml::Value::String(raw.to_string()),
        toml::Value::Integer(_) => raw
            .parse::<i64>()
            .map(toml::Value::Integer)
            .map_err(|error| error.to_string())?,
        toml::Value::Float(_) => raw
            .parse::<f64>()
            .map(toml::Value::Float)
            .map_err(|error| error.to_string())?,
        toml::Value::Boolean(_) => raw
            .parse::<bool>()
            .map(toml::Value::Boolean)
            .map_err(|error| error.to_string())?,
        toml::Value::Datetime(_) | toml::Value::Array(_) | toml::Value::Table(_) => {
            return Err("这个键不支持用环境变量覆盖".to_string());
        }
    };
    Ok(true)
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
        let path = std::env::temp_dir().join("the-iris-config-roundtrip.toml");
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
        let path = std::env::temp_dir().join("the-iris-config-mcp.toml");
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
        let path = std::env::temp_dir().join("the-iris-config-env.toml");
        std::fs::write(&path, "provider = { model = \"a\" }\n").unwrap();

        // SAFETY: 测试单线程改环境变量，只影响本进程。
        unsafe {
            std::env::set_var("IRIS_PROVIDER__MODEL", "b");
        }
        let config = Config::load(&path).unwrap();
        unsafe {
            std::env::remove_var("IRIS_PROVIDER__MODEL");
        }

        assert!(config.agent.system_prompt.is_empty());
        assert_eq!(config.provider.model, "b");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn 未知变量会报错() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let path = std::env::temp_dir().join("the-iris-config-bad-env.toml");
        std::fs::write(&path, "provider = { model = \"a\" }\n").unwrap();

        unsafe {
            std::env::set_var("IRIS_AGENT__NOPE", "1");
        }
        let error = Config::load(&path).unwrap_err();
        unsafe {
            std::env::remove_var("IRIS_AGENT__NOPE");
        }

        assert!(matches!(error, ConfigError::Env { .. }));
        std::fs::remove_file(&path).unwrap();
    }
}
