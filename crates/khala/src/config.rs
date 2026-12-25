//! khala 的配置：只从 `IRIS_KHALA__*` 环境变量读。
//!
//! 标量与子表（`SOCKET`、`DB_DIR`、`RETRIES`、`A2A__SOCKET` 等）交给
//! `core::config::from_env` 按 `__` 分层解析；没设的键用本文件里的默认值，
//! 不认识的变量忽略。没有配置文件、没有 `--config`，也不生成默认配置。
//! 变量表见 `docs/design/config.md`。

use std::path::PathBuf;

pub use core::config::EndpointToken;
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
    /// 对外 HTTP（loopback TCP）监听：给 Windows 桌面端经 WSL2 本机端口转发直连
    /// 读/写 MCP 端点。留空时只开 Unix 域套接字（irisOS 默认）。
    pub http: HttpConfig,
    /// 节点失败重试次数（总尝试次数 `retries + 1`）；默认 0，不自动重试。
    pub retries: usize,
}

/// khala 的对外 HTTP 监听配置（环境变量 `IRIS_KHALA__HTTP__*`）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HttpConfig {
    /// 只读端点的 TCP 监听地址（例如 `127.0.0.1:4721`）；空表示不开。
    pub listen: String,
    /// 写端点的 TCP 监听地址（例如 `127.0.0.1:4722`）；空表示不开。
    pub write_listen: String,
    /// 只读端点的 Bearer 凭据文件；开了 `listen` 时必须配置。
    pub read_token_file: String,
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
            http: HttpConfig::default(),
            retries: 0,
        }
    }
}

/// 连接 infer 的 A2A 配置。
///
/// Unix 走本机 UDS（`socket`，不做鉴权）；非 Unix（Windows）没有 UDS，改走 infer
/// 的回环 HTTP 入口：`base_url` 是它的基址（例如 `http://127.0.0.1:<port>/infer`），
/// `token` 是那个入口要求的 Bearer 凭据（infer 对外 HTTP 只有一个 token，由宿主
/// 在内存里给，不落盘）。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct A2aConfig {
    /// infer 的 Unix 域套接字路径。
    pub socket: String,
    /// 非 Unix 下 infer 的回环 HTTP 基址，例如 `http://127.0.0.1:4720/infer`。
    pub base_url: String,
    /// 非 Unix 下访问 infer 回环 HTTP 入口的 Bearer 凭据。
    pub token: String,
}

impl Default for A2aConfig {
    fn default() -> Self {
        Self {
            socket: DEFAULT_INFER_SOCKET.to_string(),
            base_url: String::new(),
            token: String::new(),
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

    /// 非 Unix 下 infer 的回环 HTTP 基址；没配置或空白返回 `None`。
    pub fn base_url(&self) -> Option<String> {
        let value = self.base_url.trim();
        (!value.is_empty()).then(|| value.to_string())
    }

    /// 非 Unix 下访问 infer 回环 HTTP 入口的 Bearer 凭据；没配置或空白返回 `None`。
    pub fn bearer(&self) -> Option<String> {
        let value = self.token.trim();
        (!value.is_empty()).then(|| value.to_string())
    }
}

impl KhalaConfig {
    /// 从 `IRIS_KHALA__*` 环境变量读配置。没设的键用默认值。
    ///
    /// 开了对外 HTTP 监听却没配对应凭据文件时直接报错：对外端点的鉴权不能
    /// “看起来配了但没有生效”。
    pub fn load() -> Result<Self, ConfigError> {
        let config: Self =
            core::config::from_env(PREFIX, &[]).map_err(|error| ConfigError(error.to_string()))?;
        config.validate_http()?;
        Ok(config)
    }

    /// 校验对外 HTTP 监听与凭据的搭配。
    fn validate_http(&self) -> Result<(), ConfigError> {
        if self.http_read_listen().is_some() && self.read_token_path().is_none() {
            return Err(ConfigError(
                "配置了 IRIS_KHALA__HTTP__LISTEN 但缺少 IRIS_KHALA__HTTP__READ_TOKEN_FILE：对外 HTTP 读端点必须有 Bearer 凭据".to_string(),
            ));
        }
        if self.http_write_listen().is_some() && self.write_token_path().is_none() {
            return Err(ConfigError(
                "配置了 IRIS_KHALA__HTTP__WRITE_LISTEN 但缺少 IRIS_KHALA__WRITE_TOKEN_FILE：对外 HTTP 写端点必须有 Bearer 凭据".to_string(),
            ));
        }
        Ok(())
    }

    /// 对外 HTTP 只读端点监听地址；没配置或空白返回 `None`。
    pub fn http_read_listen(&self) -> Option<String> {
        let value = self.http.listen.trim();
        (!value.is_empty()).then(|| value.to_string())
    }

    /// 对外 HTTP 写端点监听地址；没配置或空白返回 `None`。
    pub fn http_write_listen(&self) -> Option<String> {
        let value = self.http.write_listen.trim();
        (!value.is_empty()).then(|| value.to_string())
    }

    /// 读端点凭据文件路径；没配置返回 `None`。
    pub fn read_token_path(&self) -> Option<PathBuf> {
        let raw = self.http.read_token_file.trim();
        (!raw.is_empty()).then(|| expand_home(raw))
    }

    /// 读出生效的读端点凭据；没配置返回 `None`。
    pub fn read_token(&self) -> Result<Option<EndpointToken>, ConfigError> {
        match self.read_token_path() {
            Some(path) => EndpointToken::load(&path)
                .map(Some)
                .map_err(|error| ConfigError(error.to_string())),
            None => Ok(None),
        }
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
    pub fn write_token(&self) -> Result<Option<EndpointToken>, ConfigError> {
        match self.write_token_path() {
            Some(path) => EndpointToken::load(&path)
                .map(Some)
                .map_err(|error| ConfigError(error.to_string())),
            None => Ok(None),
        }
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
        "IRIS_KHALA__WRITE_TOKEN_FILE",
        "IRIS_KHALA__A2A__SOCKET",
        "IRIS_KHALA__A2A__BASE_URL",
        "IRIS_KHALA__A2A__TOKEN",
        "IRIS_KHALA__RETRIES",
        "IRIS_KHALA__HTTP__LISTEN",
        "IRIS_KHALA__HTTP__WRITE_LISTEN",
        "IRIS_KHALA__HTTP__READ_TOKEN_FILE",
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
    fn 非_unix_的_a2a_回环基址与凭据从环境变量读() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        let config = KhalaConfig::load().unwrap();
        assert_eq!(config.a2a.base_url(), None, "默认无回环 HTTP 基址");
        assert_eq!(config.a2a.bearer(), None);
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_KHALA__A2A__BASE_URL", "http://127.0.0.1:4720/infer");
            std::env::set_var("IRIS_KHALA__A2A__TOKEN", "infer-secret");
        }
        let config = KhalaConfig::load().unwrap();
        clear();
        assert_eq!(
            config.a2a.base_url().as_deref(),
            Some("http://127.0.0.1:4720/infer")
        );
        assert_eq!(config.a2a.bearer().as_deref(), Some("infer-secret"));
    }

    #[test]
    #[cfg(unix)]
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
        let token = EndpointToken::load(&path).unwrap();
        assert!(token.matches("secret-token"));
        assert!(!token.matches("wrong"));
        assert_eq!(format!("{token:?}"), "EndpointToken(***)");

        // 0400 也接受。
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(EndpointToken::load(&path).is_ok());

        // 0644 过宽：拒绝。
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(EndpointToken::load(&path).is_err());

        // 空文件：拒绝。
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&path, "  \n").unwrap();
        assert!(EndpointToken::load(&path).is_err());

        // 含空白 token：拒绝。
        std::fs::write(&path, "two words\n").unwrap();
        assert!(EndpointToken::load(&path).is_err());

        // 缺失文件：拒绝。
        assert!(EndpointToken::load(&dir.join("missing")).is_err());

        // 符号链接：拒绝。
        std::fs::write(&path, "secret-token\n").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(EndpointToken::load(&link).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 对外_http_监听需要对应凭据且环境变量能解析() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_KHALA__HTTP__LISTEN", "127.0.0.1:4721");
            std::env::set_var("IRIS_KHALA__HTTP__WRITE_LISTEN", "127.0.0.1:4722");
            std::env::set_var("IRIS_KHALA__HTTP__READ_TOKEN_FILE", "~/khala-read.token");
            std::env::set_var("IRIS_KHALA__WRITE_TOKEN_FILE", "~/khala-write.token");
        }
        let config = KhalaConfig::load().unwrap();
        clear();
        assert_eq!(config.http_read_listen().as_deref(), Some("127.0.0.1:4721"));
        assert_eq!(
            config.http_write_listen().as_deref(),
            Some("127.0.0.1:4722")
        );
        assert!(
            config
                .read_token_path()
                .unwrap()
                .ends_with("khala-read.token")
        );
        assert!(
            config
                .write_token_path()
                .unwrap()
                .ends_with("khala-write.token")
        );

        // 开了读监听却没有读凭据文件：启动前就报错。
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_KHALA__HTTP__LISTEN", "127.0.0.1:4721");
        }
        let error = KhalaConfig::load().expect_err("缺读凭据文件应报错");
        clear();
        assert!(
            error.to_string().contains("READ_TOKEN_FILE"),
            "实际: {error}"
        );

        // 只开写监听却没有写凭据文件：同样报错。
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_KHALA__HTTP__WRITE_LISTEN", "127.0.0.1:4722");
        }
        let error = KhalaConfig::load().expect_err("缺写凭据文件应报错");
        clear();
        assert!(
            error.to_string().contains("WRITE_TOKEN_FILE"),
            "实际: {error}"
        );
    }
}
