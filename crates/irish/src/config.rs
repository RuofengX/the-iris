//! irish 的配置：只从 `IRIS_IRISH__*` 环境变量读。
//!
//! 键是 `A2A__DEFAULT_MODE`、`A2A__SOCKET`、`A2A__SANDBOX__URL`、
//! `A2A__SANDBOX__TOKEN_ENV`、`A2A__LOCAL__URL`、`A2A__LOCAL__TOKEN_ENV`，层级用
//! `__` 连接（变量表见 `docs/design/config.md`）。没设的键用本文件里的默认值，
//! 不认识的变量忽略；没有配置文件、没有 `--config`，也不生成默认配置。
//!
//! 启动普通 shell 时不读这里；只有交互壳需要默认模式、或者真要走 AI 时才
//! 读配置，读不到就按默认值走，不影响登录与命令执行。

use std::path::PathBuf;

use core::config::from_env;
use serde::Deserialize;

use crate::route::Mode;

/// 默认的 infer Unix 套接字路径。文件存在就直接走 UDS，不需要 URL 与 token。
pub const DEFAULT_SOCKET: &str = "/run/iris/sockets/infer.sock";

/// 环境变量前缀。
const PREFIX: &str = "IRIS_IRISH__";

/// irish 的配置。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    /// AI 聊天接的 A2A 对端。
    pub a2a: A2a,
}

/// A2A 接线。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct A2a {
    /// 交互壳启动时的默认模式：`command` 或 `chat`。
    pub default_mode: Mode,
    /// infer 的 Unix 套接字路径；文件存在就直接走 UDS，不需要 URL 与 token。
    pub socket: String,
    /// `!` 引导符用的沙盒智能体。
    pub sandbox: Endpoint,
    /// `^` 引导符用的本机智能体。
    pub local: Endpoint,
}

impl Default for A2a {
    fn default() -> Self {
        Self {
            default_mode: Mode::Command,
            socket: DEFAULT_SOCKET.to_string(),
            sandbox: Endpoint::default(),
            local: Endpoint::default(),
        }
    }
}

impl A2a {
    /// 按引导符取对应的一端。
    pub fn endpoint(&self, guide: crate::route::Guide) -> &Endpoint {
        match guide {
            crate::route::Guide::Sandbox => &self.sandbox,
            crate::route::Guide::Local => &self.local,
        }
    }

    /// 配置的 Unix 套接字路径（展开 `~`）；留空表示不用套接字。
    pub fn socket_path(&self) -> Option<PathBuf> {
        let raw = self.socket.trim();
        (!raw.is_empty()).then(|| core::config::expand_home(raw))
    }

    /// 套接字文件存在时返回路径，决定 A2A 调用走 UDS。
    pub fn active_socket(&self) -> Option<PathBuf> {
        self.socket_path().filter(|path| path.exists())
    }
}

/// 一张 AgentCard 所在服务的地址与鉴权。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Endpoint {
    /// A2A 服务基地址（如 `http://127.0.0.1:8787`）。
    ///
    /// 卡片按 A2A 规范从 `{url}/.well-known/agent-card.json` 取；留空表示没配置，
    /// 用到这个引导符时直接报错。
    pub url: String,
    /// 读 bearer token 的环境变量名。留空表示不带鉴权；只存名字，不落密钥。
    pub token_env: String,
}

impl Endpoint {
    /// 生效的地址，去空白；空串当成没配置。
    pub fn url(&self) -> Option<&str> {
        let url = self.url.trim();
        (!url.is_empty()).then_some(url)
    }

    /// 生效的 bearer token：只从环境变量读。
    pub fn token(&self) -> Option<String> {
        let name = self.token_env.trim();
        if name.is_empty() {
            return None;
        }
        let value = std::env::var(name).ok()?;
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
}

impl Config {
    /// 从 `IRIS_IRISH__*` 环境变量读配置。没设的键用默认值。
    pub fn load() -> Result<Self, core::config::ConfigError> {
        from_env(PREFIX, &[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::Guide;

    /// 环境变量是进程级状态，测试之间必须串行。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 每个测试可能设置的变量；测试开始与结束都清掉。
    const KEYS: &[&str] = &[
        "IRIS_IRISH__A2A__DEFAULT_MODE",
        "IRIS_IRISH__A2A__SOCKET",
        "IRIS_IRISH__A2A__SANDBOX__URL",
        "IRIS_IRISH__A2A__SANDBOX__TOKEN_ENV",
        "IRIS_IRISH__A2A__LOCAL__URL",
        "IRIS_IRISH__A2A__LOCAL__TOKEN_ENV",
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
    fn 读_a2a_两端与默认模式() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_IRISH__A2A__DEFAULT_MODE", "chat");
            std::env::set_var("IRIS_IRISH__A2A__SOCKET", "/tmp/irish-a2a-test.sock");
            std::env::set_var("IRIS_IRISH__A2A__SANDBOX__URL", "http://127.0.0.1:8787");
            std::env::set_var(
                "IRIS_IRISH__A2A__SANDBOX__TOKEN_ENV",
                "IRIS_A2A_SANDBOX_TOKEN",
            );
            std::env::set_var("IRIS_IRISH__A2A__LOCAL__URL", "http://127.0.0.1:8788");
        }
        let config = Config::load().unwrap();
        clear();

        assert_eq!(config.a2a.default_mode, Mode::Chat);
        assert_eq!(config.a2a.socket, "/tmp/irish-a2a-test.sock");
        assert_eq!(config.a2a.sandbox.url(), Some("http://127.0.0.1:8787"));
        assert_eq!(config.a2a.sandbox.token_env, "IRIS_A2A_SANDBOX_TOKEN");
        assert_eq!(config.a2a.local.url(), Some("http://127.0.0.1:8788"));
        assert_eq!(
            config.a2a.endpoint(Guide::Sandbox).url(),
            Some("http://127.0.0.1:8787")
        );
        assert_eq!(
            config.a2a.endpoint(Guide::Local).url(),
            Some("http://127.0.0.1:8788")
        );
    }

    #[test]
    fn 没设_a2a_时用默认值() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        let config = Config::load().unwrap();
        assert_eq!(config.a2a.default_mode, Mode::Command);
        assert_eq!(config.a2a.socket, DEFAULT_SOCKET);
        assert_eq!(config.a2a.sandbox.url(), None);
        assert_eq!(config.a2a.local.url(), None);
        // 默认路径在测试机器上通常不存在，不能误判成可用的套接字。
        assert_eq!(
            config.a2a.active_socket(),
            PathBuf::from(DEFAULT_SOCKET)
                .exists()
                .then(|| PathBuf::from(DEFAULT_SOCKET))
        );
    }

    #[test]
    fn 空白套接字当成没配置() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_IRISH__A2A__SOCKET", "  ");
        }
        let config = Config::load().unwrap();
        clear();
        assert_eq!(config.a2a.socket_path(), None);
        assert_eq!(config.a2a.active_socket(), None);
    }

    #[test]
    fn 空地址当成没配置() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_IRISH__A2A__LOCAL__URL", "  ");
        }
        let config = Config::load().unwrap();
        clear();
        assert_eq!(config.a2a.local.url(), None);
    }

    #[test]
    fn 非法的默认模式报配置错() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_IRISH__A2A__DEFAULT_MODE", "nope");
        }
        let result = Config::load();
        clear();
        assert!(result.is_err(), "未知模式应报配置错");
    }

    #[test]
    fn 没配_token_环境变量就没有_token() {
        let endpoint = Endpoint {
            url: "http://127.0.0.1:1".into(),
            token_env: String::new(),
        };
        assert_eq!(endpoint.token(), None);

        let missing = Endpoint {
            token_env: "IRISH_SURELY_MISSING_TOKEN_ENV".into(),
            ..Endpoint::default()
        };
        assert_eq!(missing.token(), None);
    }
}
