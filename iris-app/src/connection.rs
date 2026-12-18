//! 后端连接信息：infer、khala 读/写、boxes 的 HTTP 地址与 Bearer 凭据。
//!
//! 本地 WSL2 模式下，凭据由发行版内的 stack 脚本生成并以 JSON 输出到 stdout，
//! 只保存在进程内存；远端模式下只从用户给出的 token 文件读。`Debug` 不打印
//! token，避免把凭据带进日志或错误文本。

use serde::Deserialize;

use crate::settings::{BoxesBackend, RemoteProfile};

/// 一个带可选 Bearer token 的 HTTP MCP 端点。
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// 端点 URL（以 `http://` 或 `https://` 开头）。
    pub url: String,
    /// Bearer token；`None` 表示端点不鉴权（如未配凭据的旧部署）。
    pub token: Option<String>,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Endpoint")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .finish()
    }
}

impl Endpoint {
    /// 构造端点并校验 URL。
    pub fn new(url: &str, token: Option<String>) -> Result<Self, String> {
        Ok(Self {
            url: normalize_url(url)?,
            token: token
                .map(|token| token.trim().to_string())
                .filter(|token| !token.is_empty()),
        })
    }

    /// `Authorization` 头的值。
    pub fn authorization(&self) -> Option<String> {
        self.token.as_ref().map(|token| format!("Bearer {token}"))
    }
}

/// 当前连接的全部入口。
#[derive(Clone)]
pub struct Connection {
    /// infer 对外 HTTP 入口。
    pub infer_url: String,
    /// infer Bearer token。
    pub infer_token: Option<String>,
    /// khala 读端点；`None` 表示未接 khala。
    pub khala_read: Option<Endpoint>,
    /// khala 写端点；`None` 表示只读或无 khala。
    pub khala_write: Option<Endpoint>,
    /// boxes 对外 HTTP 端点；`None` 表示未接沙盒面板。
    pub boxes: Option<Endpoint>,
    /// boxes 租户 id。
    pub boxes_tenant: String,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Connection")
            .field("infer_url", &self.infer_url)
            .field("infer_token", &self.infer_token.as_ref().map(|_| "***"))
            .field("khala_read", &self.khala_read)
            .field("khala_write", &self.khala_write)
            .field("boxes", &self.boxes)
            .field("boxes_tenant", &self.boxes_tenant)
            .finish()
    }
}

impl Connection {
    /// 从 stack 脚本输出的 JSON 构造（WSL 后端）。
    pub fn from_wire(json: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(default)]
        struct Wire {
            infer_url: String,
            infer_token: Option<String>,
            khala_read_url: String,
            khala_read_token: Option<String>,
            khala_write_url: String,
            khala_write_token: Option<String>,
            boxes_url: String,
            boxes_token: Option<String>,
            boxes_tenant: String,
        }
        impl Default for Wire {
            fn default() -> Self {
                Self {
                    infer_url: String::new(),
                    infer_token: None,
                    khala_read_url: String::new(),
                    khala_read_token: None,
                    khala_write_url: String::new(),
                    khala_write_token: None,
                    boxes_url: String::new(),
                    boxes_token: None,
                    boxes_tenant: String::new(),
                }
            }
        }
        let wire: Wire = serde_json::from_str(json.trim())
            .map_err(|error| format!("解析后端连接信息失败：{error}"))?;
        let khala_read = if wire.khala_read_url.trim().is_empty() {
            None
        } else {
            Some(Endpoint::new(&wire.khala_read_url, wire.khala_read_token)?)
        };
        let khala_write = if wire.khala_write_url.trim().is_empty() {
            None
        } else {
            Some(Endpoint::new(
                &wire.khala_write_url,
                wire.khala_write_token,
            )?)
        };
        let boxes = if wire.boxes_url.trim().is_empty() {
            None
        } else {
            Some(Endpoint::new(&wire.boxes_url, wire.boxes_token)?)
        };
        Ok(Self {
            infer_url: normalize_url(&wire.infer_url)?,
            infer_token: clean_token(wire.infer_token),
            khala_read,
            khala_write,
            boxes,
            boxes_tenant: tenant_or_default(&wire.boxes_tenant),
        })
    }

    /// 接管一个已经握手完成的连接。
    pub fn set_boxes(&mut self, boxes: Option<Endpoint>, tenant: &str) {
        self.boxes = boxes;
        self.boxes_tenant = tenant_or_default(tenant);
    }

    /// 按 `boxes` 后端设置解析 boxes 端点。
    ///
    /// 只处理能在这里定下来的形式：`mcp_http` 直接改端点；`podman` / `docker` /
    /// `ssh` 用主后端给的 endpoints（引擎选项由 stack 决定）；`wsl2` 在 worker 里
    /// 需要时单独启动发行版后再覆写。
    pub fn apply_boxes(&mut self, boxes: &BoxesBackend) -> Result<(), String> {
        match boxes {
            BoxesBackend::McpHttp {
                url,
                token_file,
                tenant,
            } => {
                let url = normalize_url(url)?;
                let token = read_token_file(token_file)?.ok_or_else(|| {
                    "boxes 后端（另一个 boxes MCP 服务）需要配置 token 文件".to_string()
                })?;
                let endpoint = Endpoint::new(&url, Some(token))?;
                self.set_boxes(Some(endpoint), tenant);
                Ok(())
            }
            BoxesBackend::Podman
            | BoxesBackend::Docker { .. }
            | BoxesBackend::Wsl2 { .. }
            | BoxesBackend::Ssh { .. } => Ok(()),
        }
    }

    /// 从远端配置与本地 token 文件构造。
    ///
    /// 没填 URL 的能力（khala/boxes）为 `None`；填了 URL 就必须给出可读的
    /// token 文件，不静默降级成“没配”或匿名访问。
    pub fn from_remote(remote: &RemoteProfile) -> Result<Self, String> {
        let infer_url = normalize_url(&remote.infer_url)?;
        let infer_token = read_token_file(&remote.infer_token_file)?.ok_or_else(|| {
            "远端模式需要配置 infer token 文件（外部 HTTP 入口要 Bearer 鉴权）".to_string()
        })?;
        let khala_read = remote_endpoint(
            &remote.khala_read_url,
            &remote.khala_read_token_file,
            " khala 读端点",
        )?;
        let khala_write = remote_endpoint(
            &remote.khala_write_url,
            &remote.khala_write_token_file,
            " khala 写端点",
        )?;
        let boxes = remote_endpoint(&remote.boxes_url, &remote.boxes_token_file, " boxes 端点")?;
        Ok(Self {
            infer_url,
            infer_token: Some(infer_token),
            khala_read,
            khala_write,
            boxes,
            boxes_tenant: tenant_or_default(&remote.boxes_tenant),
        })
    }
}

fn remote_endpoint(url: &str, token_file: &str, label: &str) -> Result<Option<Endpoint>, String> {
    let url = url.trim();
    if url.is_empty() {
        return Ok(None);
    }
    let token = read_token_file(token_file)?
        .ok_or_else(|| format!("配置了{label} URL 但没有配置 token 文件"))?;
    Ok(Some(Endpoint::new(url, Some(token))?))
}

fn clean_token(token: Option<String>) -> Option<String> {
    token
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

fn tenant_or_default(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "iris".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 校验并规范化 URL：去尾部 `/`，必须是 http/https。
fn normalize_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("后端 URL 不能为空".to_string());
    }
    let parsed =
        url::Url::parse(trimmed).map_err(|error| format!("URL 不合法 {raw:?}：{error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("URL 必须是 http:// 或 https:// 开头：{raw}"));
    }
    Ok(trimmed.to_string())
}

/// 展开 `~/`；其余原样。
fn expand_path(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default();
        if !home.is_empty() {
            return std::path::Path::new(&home)
                .join(rest)
                .to_string_lossy()
                .into_owned();
        }
    }
    raw.to_string()
}

/// 读 token 文件：路径为空返回 `None`；读不到或为空报错。
fn read_token_file(path: &str) -> Result<Option<String>, String> {
    let raw = path.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let path = expand_path(raw);
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("读 token 文件 {path} 失败：{error}"))?;
    let token = text.trim();
    if token.is_empty() {
        return Err(format!("token 文件 {path} 是空的"));
    }
    Ok(Some(token.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("iris-app-conn-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn wire_解析与_dbg_脱敏() {
        let json = r#"{
            "infer_url": "http://127.0.0.1:4720/",
            "infer_token": "infer-secret",
            "khala_read_url": "http://127.0.0.1:4721/mcp",
            "khala_read_token": "read-secret",
            "khala_write_url": "http://127.0.0.1:4722/mcp",
            "khala_write_token": "write-secret",
            "boxes_url": "http://127.0.0.1:4723/tenants/iris/mcp",
            "boxes_token": "box-secret",
            "boxes_tenant": "iris"
        }"#;
        let connection = Connection::from_wire(json).unwrap();
        assert_eq!(connection.infer_url, "http://127.0.0.1:4720");
        assert_eq!(connection.infer_token.as_deref(), Some("infer-secret"));
        assert_eq!(
            connection
                .khala_read
                .as_ref()
                .unwrap()
                .authorization()
                .as_deref(),
            Some("Bearer read-secret")
        );
        assert!(connection.boxes.is_some());
        let debug = format!("{connection:?}");
        assert!(!debug.contains("secret"), "Debug 不应带出 token：{debug}");
    }

    #[test]
    fn 缺少_url_报错而可选能力可为空() {
        assert!(Connection::from_wire(r#"{"infer_url":""}"#).is_err());
        let connection = Connection::from_wire(r#"{"infer_url":"http://127.0.0.1:4720"}"#).unwrap();
        assert!(connection.khala_read.is_none());
        assert!(connection.khala_write.is_none());
        assert!(connection.boxes.is_none());
        assert_eq!(connection.boxes_tenant, "iris");
    }

    #[test]
    fn remote_从_token_文件读凭据() {
        let dir = temp_dir("remote");
        let infer_file = dir.join("infer.token");
        std::fs::write(&infer_file, "remote-infer\n").unwrap();
        let remote = RemoteProfile {
            infer_url: "http://iris.local:8080".to_string(),
            infer_token_file: infer_file.display().to_string(),
            ..RemoteProfile::default()
        };
        let connection = Connection::from_remote(&remote).unwrap();
        assert_eq!(connection.infer_token.as_deref(), Some("remote-infer"));
        assert!(connection.khala_read.is_none());

        let missing = RemoteProfile {
            infer_url: "http://iris.local:8080".to_string(),
            infer_token_file: dir.join("missing.token").display().to_string(),
            ..RemoteProfile::default()
        };
        assert!(Connection::from_remote(&missing).is_err());
        // 填了 boxes URL 却没给 token 文件：报错，不静默降级。
        let no_token = RemoteProfile {
            infer_url: "http://iris.local:8080".to_string(),
            boxes_url: "http://iris.local:4723/tenants/iris/mcp".to_string(),
            ..RemoteProfile::default()
        };
        assert!(Connection::from_remote(&no_token).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn boxes_后端_mcp_http_覆盖端点并校验_token_文件() {
        use crate::settings::BoxesBackend;

        let dir = temp_dir("boxes-mcp");
        let token_file = dir.join("boxes.token");
        std::fs::write(&token_file, "boxes-secret\n").unwrap();
        let mut connection = Connection::from_wire(
            r#"{"infer_url":"http://127.0.0.1:4720","boxes_url":"http://127.0.0.1:4723/tenants/iris/mcp","boxes_token":"local","boxes_tenant":"iris"}"#,
        )
        .unwrap();
        let backend = BoxesBackend::McpHttp {
            url: "http://other:4723/tenants/team/mcp".to_string(),
            token_file: token_file.display().to_string(),
            tenant: "team".to_string(),
        };
        connection.apply_boxes(&backend).unwrap();
        let debug = format!("{connection:?}");
        assert!(
            !debug.contains("boxes-secret"),
            "Debug 不应带出 token：{debug}"
        );
        let boxes = connection.boxes.clone().expect("应换成远端 boxes 端点");
        assert_eq!(boxes.url, "http://other:4723/tenants/team/mcp");
        assert_eq!(
            boxes.authorization().as_deref(),
            Some("Bearer boxes-secret")
        );
        assert_eq!(connection.boxes_tenant, "team");

        // 缺少 token 文件时明确报错。
        let missing = BoxesBackend::McpHttp {
            url: "http://other:4723/tenants/team/mcp".to_string(),
            token_file: dir.join("missing.token").display().to_string(),
            tenant: "team".to_string(),
        };
        assert!(connection.apply_boxes(&missing).is_err());

        // 其余四种后端不改端点（由 stack / worker 决定）。
        for backend in [
            BoxesBackend::Podman,
            BoxesBackend::Docker {
                endpoint: "unix:///var/run/docker.sock".to_string(),
            },
            BoxesBackend::Wsl2 {
                distro: "iris-app".to_string(),
            },
            BoxesBackend::Ssh {
                endpoint: "ssh://user@host".to_string(),
            },
        ] {
            let mut untouched = Connection::from_wire(
                r#"{"infer_url":"http://127.0.0.1:4720","boxes_tenant":"iris"}"#,
            )
            .unwrap();
            untouched.apply_boxes(&backend).unwrap();
            assert!(untouched.boxes.is_none());
            assert_eq!(untouched.boxes_tenant, "iris");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
