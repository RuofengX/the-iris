//! khala 的配置：只从 `IRIS_KHALA__*` 环境变量读。
//!
//! 标量与子表（`SOCKET`、`DB_DIR`、`RETRIES`、`A2A__SOCKET` 等）交给
//! `core::config::from_env` 按 `__` 分层解析；没设的键用本文件里的默认值，
//! 不认识的变量忽略。没有配置文件、没有 `--config`，也不生成默认配置。
//! 变量表见 `docs/design/config.md`。

use std::fmt;
use std::path::{Path, PathBuf};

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
    /// 写端点凭据文件路径；留空表示不启用写凭据（向前兼容，写端点会打警告）。
    /// 文件必须是仅属主可读的普通文件（0600 或 0400），token 本身不进环境变量
    /// 或日志。
    pub write_token_file: String,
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
            write_token_file: String::new(),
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

    /// 写凭据文件路径；没配置返回 `None`，路径展开 `~`。
    pub fn write_token_path(&self) -> Option<PathBuf> {
        let raw = self.write_token_file.trim();
        if raw.is_empty() {
            None
        } else {
            Some(expand_home(raw))
        }
    }

    /// 读出生效的写端点凭据；没配置返回 `None`。
    ///
    /// 配置了但文件不存在、不是普通文件、权限过宽、为空或含空白/控制字符时
    /// 直接报错：写端点的鉴权不能“看起来配了但没有生效”。
    pub fn write_token(&self) -> Result<Option<WriteToken>, ConfigError> {
        match self.write_token_path() {
            Some(path) => WriteToken::load(&path).map(Some),
            None => Ok(None),
        }
    }
}

/// 写端点凭据：从 0600/0400 的普通文件读取，比较用常量时间。
///
/// `Debug` 不打印 token 内容，避免被日志带出去。
#[derive(Clone)]
pub struct WriteToken {
    token: Vec<u8>,
}

impl fmt::Debug for WriteToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WriteToken(***)")
    }
}

impl WriteToken {
    /// 从文件读取写凭据并校验权限与内容。
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        use std::os::unix::fs::PermissionsExt;

        let meta = std::fs::symlink_metadata(path).map_err(|error| {
            ConfigError(format!("读写凭据文件 {} 失败：{error}", path.display()))
        })?;
        if !meta.file_type().is_file() {
            return Err(ConfigError(format!(
                "写凭据文件 {} 必须是普通文件（不能是符号链接、目录或套接字）",
                path.display()
            )));
        }
        let mode = meta.permissions().mode() & 0o777;
        // 只接受 0600/0400：不能有组/其他权限，也不能有执行位。
        if mode & !0o600 != 0 || mode & 0o400 == 0 {
            return Err(ConfigError(format!(
                "写凭据文件 {} 权限 {mode:04o} 不安全：要求仅属主可读（0600 或 0400）",
                path.display()
            )));
        }
        let text = std::fs::read_to_string(path).map_err(|error| {
            ConfigError(format!("读写凭据文件 {} 失败：{error}", path.display()))
        })?;
        let token = text.trim();
        if token.is_empty() {
            return Err(ConfigError(format!("写凭据文件 {} 是空的", path.display())));
        }
        if token
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(ConfigError(format!(
                "写凭据文件 {} 含空白或控制字符，不能作为 Authorization Bearer token",
                path.display()
            )));
        }
        Ok(Self {
            token: token.as_bytes().to_vec(),
        })
    }

    /// 候选 token 是否与配置的写凭据一致（逐字节比较，不提前退出）。
    pub fn matches(&self, candidate: &str) -> bool {
        constant_time_eq(candidate.as_bytes(), &self.token)
    }
}

/// 不提前退出的字节比较，避免用响应时间试探 token。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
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
        "IRIS_KHALA__WRITE_TOKEN_FILE",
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
        assert!(config.write_token_path().is_none());
        assert!(config.write_token().unwrap().is_none());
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
            std::env::set_var("IRIS_KHALA__WRITE_TOKEN_FILE", "/tmp/khala-write-token");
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
        assert_eq!(
            config.write_token_path(),
            Some(PathBuf::from("/tmp/khala-write-token"))
        );
    }

    #[test]
    fn 写凭据文件权限与内容校验() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "khala-config-token-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token");

        // 0600 + 非空 token：可用。
        std::fs::write(&path, "secret-token\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let token = WriteToken::load(&path).unwrap();
        assert!(token.matches("secret-token"));
        assert!(!token.matches("wrong"));
        assert_eq!(format!("{token:?}"), "WriteToken(***)");

        // 0400 也接受。
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(WriteToken::load(&path).is_ok());

        // 0644 过宽：拒绝。
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(WriteToken::load(&path).is_err());

        // 空文件：拒绝。
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&path, "  \n").unwrap();
        assert!(WriteToken::load(&path).is_err());

        // 含空白 token：拒绝。
        std::fs::write(&path, "two words\n").unwrap();
        assert!(WriteToken::load(&path).is_err());

        // 缺失文件：拒绝。
        assert!(WriteToken::load(&dir.join("missing")).is_err());

        // 符号链接：拒绝。
        std::fs::write(&path, "secret-token\n").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(WriteToken::load(&link).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
