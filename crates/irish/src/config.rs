//! irish 的配置：只从 `IRIS_IRISH__*` 环境变量读。
//!
//! 键是 `A2A__SOCKET`、`BOXES__COMMAND`、`BOXES__SOCKET`、`BOXES__TENANT`、
//! `HOST__SOCKET_DIR`，层级用 `__` 连接（变量表见 `docs/design/config.md`）。
//! infer 只提供本机 UDS、不做鉴权，因此 irish 只有一份 A2A 套接字路径。
//! 没设的键用本文件里的默认值，不认识的变量忽略；没有配置文件、没有 `--config`，
//! 也不生成默认配置。
//!
//! 启动普通 shell 时不读这里；只有真要走 AI 时才读配置，读不到就按默认值走，
//! 不影响登录与命令执行。

use std::path::PathBuf;

use core::config::from_env;
use serde::Deserialize;

/// 默认的 infer Unix 套接字路径。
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
}

impl Default for Host {
    fn default() -> Self {
        Self {
            socket_dir: DEFAULT_HOST_SOCKET_DIR.to_string(),
        }
    }
}

impl Host {
    /// 生效的套接字目录；留空表示没有默认目录。
    pub fn socket_dir_path(&self) -> Option<PathBuf> {
        let raw = self.socket_dir.trim();
        (!raw.is_empty()).then(|| core::config::expand_home(raw))
    }
}

/// A2A 接线：infer 只在本机 UDS 上服务。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct A2a {
    /// infer 的 Unix 套接字路径。
    pub socket: String,
}

impl Default for A2a {
    fn default() -> Self {
        Self {
            socket: DEFAULT_SOCKET.to_string(),
        }
    }
}

impl A2a {
    /// 生效的套接字路径（展开 `~`）；空串回退默认 UDS。
    pub fn socket_path(&self) -> PathBuf {
        let raw = self.socket.trim();
        let raw = if raw.is_empty() { DEFAULT_SOCKET } else { raw };
        core::config::expand_home(raw)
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

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const KEYS: &[&str] = &[
        "IRIS_IRISH__A2A__SOCKET",
        "IRIS_IRISH__BOXES__COMMAND",
        "IRIS_IRISH__BOXES__SOCKET",
        "IRIS_IRISH__BOXES__TENANT",
        "IRIS_IRISH__HOST__SOCKET_DIR",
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
    fn 默认值适配_irisos() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        let config = Config::load().unwrap();
        assert_eq!(config.a2a.socket, DEFAULT_SOCKET);
        assert_eq!(config.a2a.socket_path(), PathBuf::from(DEFAULT_SOCKET));
        assert_eq!(config.boxes.command, "/usr/bin/boxes");
        assert_eq!(config.boxes.socket, "/run/iris/sockets/boxes.sock");
        assert_eq!(config.boxes.tenant, "iris");
        assert_eq!(config.host.socket_dir, "/run/iris/sockets");
        assert_eq!(
            config.host.socket_dir_path(),
            Some(PathBuf::from(DEFAULT_HOST_SOCKET_DIR))
        );
        clear();
    }

    #[test]
    fn 环境变量覆盖() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_IRISH__A2A__SOCKET", "/tmp/irish-a2a-test.sock");
            std::env::set_var("IRIS_IRISH__BOXES__COMMAND", "/opt/boxes");
            std::env::set_var("IRIS_IRISH__BOXES__SOCKET", "/tmp/b.sock");
            std::env::set_var("IRIS_IRISH__BOXES__TENANT", "alice");
            std::env::set_var("IRIS_IRISH__HOST__SOCKET_DIR", "/tmp/socks");
        }
        let config = Config::load().unwrap();
        clear();
        assert_eq!(
            config.a2a.socket_path(),
            PathBuf::from("/tmp/irish-a2a-test.sock")
        );
        assert_eq!(config.boxes.command, "/opt/boxes");
        assert_eq!(config.boxes.socket_path(), PathBuf::from("/tmp/b.sock"));
        assert_eq!(config.boxes.tenant, "alice");
        assert_eq!(
            config.host.socket_dir_path(),
            Some(PathBuf::from("/tmp/socks"))
        );
    }
}
