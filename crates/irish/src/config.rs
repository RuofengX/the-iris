//! irish 自己读的配置：`irish.toml` 里的 `[a2a]` 一段。
//!
//! `core` 的 [`core::config::Config`] 没有 A2A 接线的字段，所以 irish 读自己的
//! 文件、只取自己需要的那一段；来源顺序与 `core` 一致（`/etc/iris/irish.toml`
//! 加用户配置加 `IRIS_*` 环境变量，如 `IRIS_A2A__SANDBOX__URL`）。irish 不读
//! infer 与 khala 的配置文件。
//!
//! 启动普通 shell 时不读这里；只有交互壳需要默认模式、或者真要走 AI 时才
//! 读配置，读不到就按默认值走，不影响登录与命令执行。

use core::config::{ConfigSources, user_config_path};
use figment::Figment;
use figment::providers::{Env, Format, Toml};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::route::Mode;

/// 配置文件名里的模块名（`irish.toml`）。
const MODULE: &str = "irish";

/// 读配置失败。
#[derive(Debug, Error)]
#[error("读配置失败：{0}")]
pub struct ConfigError(String);

/// irish 的配置。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// AI 聊天接的 A2A 对端。
    pub a2a: A2a,
}

/// A2A 接线。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct A2a {
    /// 交互壳启动时的默认模式：`command` 或 `chat`。
    pub default_mode: Mode,
    /// `!` 引导符用的沙盒智能体。
    pub sandbox: Endpoint,
    /// `^` 引导符用的本机智能体。
    pub local: Endpoint,
}

impl A2a {
    /// 按引导符取对应的一端。
    pub fn endpoint(&self, guide: crate::route::Guide) -> &Endpoint {
        match guide {
            crate::route::Guide::Sandbox => &self.sandbox,
            crate::route::Guide::Local => &self.local,
        }
    }
}

/// 一张 AgentCard 所在服务的地址与鉴权。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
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
    /// 按标准来源链读 `irish.toml`：缺省 `~/.config/iris/irish.toml`，
    /// 低优先级叠加 `/etc/iris/irish.toml`。
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_sources(&ConfigSources::standard(MODULE, user_config_path(MODULE)))
    }

    /// 按给定来源读配置：系统与用户配置文件，再加 `IRIS_*` 环境变量。
    ///
    /// 内核命令行里的 `irisos.*` 不读：那一条路径要复用 `core` 的私有
    /// provider，目前先只走文件与环境变量。
    pub fn load_sources(sources: &ConfigSources) -> Result<Self, ConfigError> {
        let mut figment = Figment::new();
        for path in std::iter::once(&sources.system).chain(sources.user.iter()) {
            figment = figment.merge(Toml::file(path));
        }
        if sources.env {
            figment = figment.merge(Env::prefixed("IRIS_").split("__"));
        }
        figment
            .extract()
            .map_err(|error| ConfigError(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::Guide;

    /// 把一段 TOML 写到临时文件，返回只含这个用户配置的来源。
    fn sources_with(toml: &str, name: &str) -> ConfigSources {
        let path =
            std::env::temp_dir().join(format!("irish-config-{name}-{}.toml", std::process::id()));
        std::fs::write(&path, toml).unwrap();
        ConfigSources {
            system: std::env::temp_dir().join("irish-nonexistent-system.toml"),
            user: Some(path),
            cmdline: String::new(),
            env: false,
        }
    }

    #[test]
    fn 读_a2a_两端与默认模式() {
        let sources = sources_with(
            r#"
            [a2a]
            default_mode = "chat"

            [a2a.sandbox]
            url = "http://127.0.0.1:8787"
            token_env = "IRIS_A2A_SANDBOX_TOKEN"

            [a2a.local]
            url = "http://127.0.0.1:8788"
            "#,
            "basic",
        );
        let config = Config::load_sources(&sources).unwrap();
        assert_eq!(config.a2a.default_mode, Mode::Chat);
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
    fn 没写_a2a_时用默认值() {
        let sources = sources_with("[agent]\nretries = 1\n", "other-sections");
        let config = Config::load_sources(&sources).unwrap();
        assert_eq!(config.a2a.default_mode, Mode::Command);
        assert_eq!(config.a2a.sandbox.url(), None);
        assert_eq!(config.a2a.local.url(), None);
    }

    #[test]
    fn 示例配置能加载() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples/irish.toml");
        let sources = ConfigSources {
            system: std::env::temp_dir().join("irish-nonexistent-system.toml"),
            user: Some(path),
            cmdline: String::new(),
            env: false,
        };
        let config = Config::load_sources(&sources).expect("示例配置应当能加载");
        assert_eq!(config.a2a.default_mode, Mode::Command);
        assert_eq!(config.a2a.sandbox.url(), Some("http://127.0.0.1:8787"));
        assert_eq!(
            config.a2a.local.url(),
            Some("http://127.0.0.1:8787/agents/host")
        );
    }

    #[test]
    fn 空地址当成没配置() {
        let sources = sources_with("[a2a.local]\nurl = \"  \"\n", "blank");
        let config = Config::load_sources(&sources).unwrap();
        assert_eq!(config.a2a.local.url(), None);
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
