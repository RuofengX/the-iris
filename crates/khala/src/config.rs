//! khala 的配置：只从 `IRIS_KHALA__*` 环境变量读。
//!
//! 标量与子表（`SOCKET`、`DB_DIR`、`RETRIES`、`A2A__SOCKET` 等）交给
//! `core::config::from_env` 按 `__` 分层解析；没设的键用本文件里的默认值，
//! 不认识的变量忽略。没有配置文件、没有 `--config`，也不生成默认配置。
//! 变量表见 `docs/design/config.md`。

use std::path::PathBuf;

use core::config::expand_home;
use serde::Deserialize;
use thiserror::Error;

/// 环境变量前缀。
const PREFIX: &str = "IRIS_KHALA__";
/// 默认 infer UDS 路径。
pub const DEFAULT_INFER_SOCKET: &str = "/run/iris/sockets/infer.sock";

/// 读 khala 配置失败。
#[derive(Debug, Error)]
#[error("khala 配置不合法：{0}")]
pub struct ConfigError(pub String);

/// khala 的配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct KhalaConfig {
    /// 控制端点（读）套接字路径；写端点是它加 `.write`。`~` 展开成家目录。
    pub socket: String,
    /// SQLite 数据库目录。`graphs.db`、`experiences.db`、`methods.db` 分别存放
    /// 图谱、经验与方法三个模块的独立库。
    pub db_dir: String,
    /// 节点作用域 MCP 套接字目录；留空时用 `<db_dir>/node-sockets`。
    pub node_socket_dir: String,
    /// 可选的控制端点套接字目录；留空沿用 `socket` 的目录，非空时替换目录并
    /// 保留 `socket` 的文件名。
    pub socket_dir: String,
    /// A2A（infer）连接配置：只走本机 UDS。
    pub a2a: A2aConfig,
    /// 节点失败重试次数（总尝试次数 `retries + 1`）；默认 0，不自动重试。
    pub retries: usize,
}

impl Default for KhalaConfig {
    fn default() -> Self {
        Self {
            socket: "~/.agents/khala.sock".to_string(),
            db_dir: "~/.agents/khala".to_string(),
            node_socket_dir: String::new(),
            socket_dir: String::new(),
            a2a: A2aConfig::default(),
            retries: 0,
        }
    }
}

/// 连接 infer 的 A2A 配置：infer 只在本机 UDS 上服务，不做鉴权。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct A2aConfig {
    /// infer 的 Unix 域套接字路径。
    pub socket: String,
}

impl Default for A2aConfig {
    fn default() -> Self {
        Self {
            socket: DEFAULT_INFER_SOCKET.to_string(),
        }
    }
}

impl A2aConfig {
    /// 生效的 Unix 套接字路径（展开 `~`）。
    pub fn socket_path(&self) -> PathBuf {
        let raw = self.socket.trim();
        let raw = if raw.is_empty() {
            DEFAULT_INFER_SOCKET
        } else {
            raw
        };
        expand_home(raw)
    }
}

impl KhalaConfig {
    /// 从 `IRIS_KHALA__*` 环境变量读配置。没设的键用默认值。
    pub fn load() -> Result<Self, ConfigError> {
        core::config::from_env(PREFIX, &[]).map_err(|error| ConfigError(error.to_string()))
    }

    /// 数据库目录，展开 `~`。
    pub fn db_dir(&self) -> PathBuf {
        expand_home(&self.db_dir)
    }

    /// 节点作用域 MCP 套接字目录，展开 `~`。
    pub fn node_socket_dir(&self) -> PathBuf {
        let raw = self.node_socket_dir.trim();
        if raw.is_empty() {
            return self.db_dir().join("node-sockets");
        }
        expand_home(raw)
    }

    /// 生效的控制端点套接字路径：`socket_dir` 非空时替换目录，保留 `socket`
    /// 的文件名；否则沿用 `socket`；都展开 `~`。
    pub fn control_socket_path(&self) -> PathBuf {
        let base = if self.socket.trim().is_empty() {
            "~/.agents/khala.sock"
        } else {
            self.socket.as_str()
        };
        core::config::socket_path(base, &self.socket_dir, "khala.sock")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const KEYS: &[&str] = &[
        "IRIS_KHALA__SOCKET",
        "IRIS_KHALA__DB_DIR",
        "IRIS_KHALA__SOCKET_DIR",
        "IRIS_KHALA__NODE_SOCKET_DIR",
        "IRIS_KHALA__A2A__SOCKET",
        "IRIS_KHALA__RETRIES",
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
        let config = KhalaConfig::load().unwrap();
        assert_eq!(config.socket, "~/.agents/khala.sock");
        assert_eq!(config.db_dir(), expand_home("~/.agents/khala"));
        assert_eq!(
            config.node_socket_dir(),
            config.db_dir().join("node-sockets")
        );
        assert_eq!(
            config.a2a.socket_path(),
            PathBuf::from(DEFAULT_INFER_SOCKET)
        );
        assert_eq!(config.retries, 0);
        clear();
    }

    #[test]
    fn 环境变量覆盖() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_KHALA__SOCKET", "/tmp/khala.sock");
            std::env::set_var("IRIS_KHALA__SOCKET_DIR", "/run/iris/sockets");
            std::env::set_var("IRIS_KHALA__DB_DIR", "/tmp/khala-db");
            std::env::set_var("IRIS_KHALA__NODE_SOCKET_DIR", "/tmp/nodes");
            std::env::set_var("IRIS_KHALA__A2A__SOCKET", "/tmp/infer.sock");
            std::env::set_var("IRIS_KHALA__RETRIES", "2");
        }
        let config = KhalaConfig::load().unwrap();
        clear();
        assert_eq!(
            config.control_socket_path(),
            PathBuf::from("/run/iris/sockets/khala.sock")
        );
        assert_eq!(config.db_dir(), PathBuf::from("/tmp/khala-db"));
        assert_eq!(config.node_socket_dir(), PathBuf::from("/tmp/nodes"));
        assert_eq!(config.a2a.socket_path(), PathBuf::from("/tmp/infer.sock"));
        assert_eq!(config.retries, 2);
    }
}
