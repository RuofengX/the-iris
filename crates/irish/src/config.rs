//! irish 的配置：只从 `IRIS_IRISH__*` 环境变量读。
//!
//! 键是 `A2A__SOCKET`、`A2A__SANDBOX__URL`、`A2A__SANDBOX__TOKEN_ENV`、
//! `A2A__LOCAL__URL`、`A2A__LOCAL__TOKEN_ENV`，以及 `BOXES__COMMAND`、
//! `BOXES__SOCKET`、`BOXES__TENANT`、`HOST__SOCKET_DIR`、`HOST__COMMAND`、
//! `HOST__SOCKET_GROUP`，层级用 `__` 连接（变量表见 `docs/design/config.md`）。
//! 没设的键用本文件里的默认值，不认识的变量忽略；没有配置文件、没有 `--config`，
//! 也不生成默认配置。
//!
//! 启动普通 shell 时不读这里；只有真要走 AI 时才读配置，读不到就按默认值走，
//! 不影响登录与命令执行。

use std::path::PathBuf;

use core::config::from_env;
use serde::Deserialize;

/// 默认的 infer Unix 套接字路径。文件存在就直接走 UDS，不需要 URL 与 token。
pub const DEFAULT_SOCKET: &str = "/run/iris/sockets/infer.sock";
/// 默认的 boxes 程序路径。
pub const DEFAULT_BOXES_COMMAND: &str = "/usr/bin/boxes";
/// 默认的 boxes 套接字路径。
pub const DEFAULT_BOXES_SOCKET: &str = "/run/iris/sockets/boxes.sock";
/// 默认的 boxes 租户 id。
pub const DEFAULT_BOXES_TENANT: &str = "iris";
/// 默认的本机 MCP 套接字目录。
pub const DEFAULT_HOST_SOCKET_DIR: &str = "/run/iris/sockets";

/// 环境变量前缀。
const PREFIX: &str = "IRIS_IRISH__";

/// irish 的配置。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    /// AI 聊天接的 A2A 对端。
    pub a2a: A2a,
    /// 单冒号沙盒走的 boxes 公共工具 MCP。
    pub boxes: Boxes,
    /// 双冒号把当前交互 shell 包装成的本机 MCP。
    pub host: Host,
}

/// boxes 公共工具 MCP 的启动配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Boxes {
    /// `boxes` 程序路径。
    pub command: String,
    /// boxes 守护进程的 Unix 套接字路径。
    pub socket: String,
    /// `boxes mcp --tenant` 绑定的租户。
    pub tenant: String,
}

impl Default for Boxes {
    fn default() -> Self {
        Self {
            command: DEFAULT_BOXES_COMMAND.to_string(),
            socket: DEFAULT_BOXES_SOCKET.to_string(),
            tenant: DEFAULT_BOXES_TENANT.to_string(),
        }
    }
}

impl Boxes {
    /// 生效的 boxes 套接字路径（展开 `~`）。
    pub fn socket_path(&self) -> PathBuf {
        core::config::expand_home(self.socket.trim())
    }
}

/// 本机 shell MCP 服务的配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Host {
    /// 本机 MCP 套接字所在目录；默认 `/run/iris/sockets`。
    pub socket_dir: String,
    /// `irish mcp --socket` 用的程序路径；留空时用当前可执行文件。
    pub command: String,
    /// 套接字所属组（组名或数字 gid）；留空不改组。
    #[serde(deserialize_with = "core::config::deserialize_text")]
    pub socket_group: String,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            socket_dir: DEFAULT_HOST_SOCKET_DIR.to_string(),
            command: String::new(),
            socket_group: String::new(),
        }
    }
}

impl Host {
    /// 生效的套接字目录；留空表示没有默认目录。
    pub fn socket_dir_path(&self) -> Option<PathBuf> {
        let raw = self.socket_dir.trim();
        (!raw.is_empty()).then(|| core::config::expand_home(raw))
    }

    /// 本机 MCP 子进程的可执行文件：配置了就用配置，否则用当前进程的可执行文件。
    pub fn command(&self) -> std::io::Result<String> {
        let raw = self.command.trim();
        if !raw.is_empty() {
            return Ok(core::config::expand_home(raw)
                .to_string_lossy()
                .into_owned());
        }
        std::env::current_exe().map(|path| path.to_string_lossy().into_owned())
    }

    /// 解析套接字属组；没配置返回 `None`，配置了但找不到组返回错误。
    pub fn socket_group_gid(&self) -> Result<Option<u32>, String> {
        let name = self.socket_group.trim();
        if name.is_empty() {
            return Ok(None);
        }
        core::config::resolve_group(name)
            .map(Some)
            .ok_or_else(|| format!("找不到套接字属组：{name}"))
    }
}

/// A2A 接线。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct A2a {
    /// infer 的 Unix 套接字路径；文件存在就直接走 UDS，不需要 URL 与 token。
    pub socket: String,
    /// `:` 引导符用的沙盒智能体。
    pub sandbox: Endpoint,
    /// `::` 引导符用的本机智能体。
    pub local: Endpoint,
}

impl Default for A2a {
    fn default() -> Self {
        Self {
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

    /// 生效的 A2A base URL：显式配了 URL 就用 URL；走套接字且 URL 留空时
    /// 用 infer 的两张基础卡默认路由（`/agents/sandbox` 与 `/agents/host`）。
    pub fn effective_url(&self, guide: crate::route::Guide) -> Option<String> {
        if let Some(url) = self.endpoint(guide).url() {
            return Some(url.to_string());
        }
        self.active_socket()
            .map(|_| guide.default_url().to_string())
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
        core::config::env_non_empty(&self.token_env)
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
        "IRIS_IRISH__A2A__SOCKET",
        "IRIS_IRISH__A2A__SANDBOX__URL",
        "IRIS_IRISH__A2A__SANDBOX__TOKEN_ENV",
        "IRIS_IRISH__A2A__LOCAL__URL",
        "IRIS_IRISH__A2A__LOCAL__TOKEN_ENV",
        "IRIS_IRISH__BOXES__COMMAND",
        "IRIS_IRISH__BOXES__SOCKET",
        "IRIS_IRISH__BOXES__TENANT",
        "IRIS_IRISH__HOST__SOCKET_DIR",
        "IRIS_IRISH__HOST__COMMAND",
        "IRIS_IRISH__HOST__SOCKET_GROUP",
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
    fn 读_a2a_两端与套接字() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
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
    fn 默认值适配_irisos() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        let config = Config::load().unwrap();
        assert_eq!(config.boxes.command, "/usr/bin/boxes");
        assert_eq!(config.boxes.socket, "/run/iris/sockets/boxes.sock");
        assert_eq!(config.boxes.tenant, "iris");
        assert_eq!(
            config.boxes.socket_path(),
            PathBuf::from(DEFAULT_BOXES_SOCKET)
        );
        assert_eq!(config.host.socket_dir, "/run/iris/sockets");
        assert_eq!(config.host.command, "");
        assert_eq!(config.host.socket_group, "");
        assert_eq!(
            config.host.socket_dir_path(),
            Some(PathBuf::from(DEFAULT_HOST_SOCKET_DIR))
        );
        assert_eq!(config.host.socket_group_gid().unwrap(), None);
        // command 留空表示用当前可执行文件。
        let expected = std::env::current_exe().unwrap();
        assert_eq!(config.host.command().unwrap(), expected.to_string_lossy());
    }

    #[test]
    fn 环境变量覆盖_boxes_与_host() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_IRISH__BOXES__COMMAND", "/opt/boxes");
            std::env::set_var("IRIS_IRISH__BOXES__SOCKET", "/tmp/b.sock");
            std::env::set_var("IRIS_IRISH__BOXES__TENANT", "alice");
            std::env::set_var("IRIS_IRISH__HOST__SOCKET_DIR", "/tmp/socks");
            std::env::set_var("IRIS_IRISH__HOST__COMMAND", "/opt/irish");
            std::env::set_var("IRIS_IRISH__HOST__SOCKET_GROUP", "1000");
        }
        let config = Config::load().unwrap();
        clear();
        assert_eq!(config.boxes.command, "/opt/boxes");
        assert_eq!(config.boxes.socket_path(), PathBuf::from("/tmp/b.sock"));
        assert_eq!(config.boxes.tenant, "alice");
        assert_eq!(
            config.host.socket_dir_path(),
            Some(PathBuf::from("/tmp/socks"))
        );
        assert_eq!(config.host.command().unwrap(), "/opt/irish");
        assert_eq!(config.host.socket_group, "1000");
        assert_eq!(config.host.socket_group_gid().unwrap(), Some(1000));
    }

    #[test]
    fn 走套接字且_url_留空时默认两张基础卡地址() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        let dir = std::env::temp_dir().join(format!(
            "irish-config-sock-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("infer.sock");
        std::fs::write(&socket, b"").unwrap();
        let a2a = A2a {
            socket: socket.to_string_lossy().into_owned(),
            sandbox: Endpoint::default(),
            local: Endpoint::default(),
        };
        assert_eq!(
            a2a.effective_url(crate::route::Guide::Sandbox).as_deref(),
            Some("http://localhost/agents/sandbox")
        );
        assert_eq!(
            a2a.effective_url(crate::route::Guide::Local).as_deref(),
            Some("http://localhost/agents/host")
        );
        // 显式 URL 优先于默认卡地址。
        let explicit = A2a {
            socket: socket.to_string_lossy().into_owned(),
            sandbox: Endpoint {
                url: "http://example.test/agents/sandbox".to_string(),
                token_env: String::new(),
            },
            local: Endpoint::default(),
        };
        assert_eq!(
            explicit
                .effective_url(crate::route::Guide::Sandbox)
                .as_deref(),
            Some("http://example.test/agents/sandbox")
        );
        // 套接字不存在时不自动给默认地址。
        std::fs::remove_file(&socket).unwrap();
        assert_eq!(a2a.effective_url(crate::route::Guide::Sandbox), None);
        let _ = std::fs::remove_dir_all(&dir);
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
