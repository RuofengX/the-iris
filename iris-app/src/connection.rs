//! 后端连接信息：infer、khala 读/写、boxes 的 HTTP 地址与 Bearer 凭据。
//!
//! 连接指向本机回环端口上的 infer / boxes / khala（由 `backend` 模块以本机
//! 原生进程拉起）；凭据由 `backend` 生成并保存在状态目录，只在进程内存里。
//! `Debug` 不打印 token，避免把凭据带进日志或错误文本。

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
    /// 接管一个已经握手完成的连接。
    pub fn set_boxes(&mut self, boxes: Option<Endpoint>, tenant: &str) {
        self.boxes = boxes;
        self.boxes_tenant = tenant_or_default(tenant);
    }

    /// boxes 管理 API 的基础地址：从 boxes MCP 端点去掉 `/tenants/<tenant>/mcp`。
    ///
    /// 例如 `http://127.0.0.1:4723/tenants/iris/mcp` → `http://127.0.0.1:4723`；
    /// 若路径不是租户 MCP 形态，则退回源地址（scheme://host[:port]）。
    pub fn boxes_base(&self) -> Option<String> {
        let endpoint = self.boxes.as_ref()?;
        let parsed = url::Url::parse(&endpoint.url).ok()?;
        let host = parsed.host_str()?;
        let mut base = format!("{}://{host}", parsed.scheme());
        if let Some(port) = parsed.port() {
            base.push(':');
            base.push_str(&port.to_string());
        }
        let suffix = format!("/tenants/{}/mcp", self.boxes_tenant);
        let path = parsed.path().trim_end_matches('/');
        if let Some(prefix) = path.strip_suffix(&suffix)
            && !prefix.is_empty()
        {
            base.push_str(prefix);
        }
        Some(base)
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(url: &str, token: &str) -> Endpoint {
        Endpoint::new(url, Some(token.to_string())).unwrap()
    }

    fn sample() -> Connection {
        Connection {
            infer_url: "http://127.0.0.1:4720".to_string(),
            infer_token: Some("infer-secret".to_string()),
            khala_read: Some(endpoint("http://127.0.0.1:4721/mcp", "read-secret")),
            khala_write: Some(endpoint("http://127.0.0.1:4722/mcp", "write-secret")),
            boxes: Some(endpoint(
                "http://127.0.0.1:4723/tenants/iris/mcp",
                "box-secret",
            )),
            boxes_tenant: "iris".to_string(),
        }
    }

    #[test]
    fn 连接解析与_dbg_脱敏() {
        let connection = sample();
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
    fn 可选能力允许为空且租户有默认值() {
        let connection = Connection {
            infer_url: "http://127.0.0.1:4720".to_string(),
            infer_token: None,
            khala_read: None,
            khala_write: None,
            boxes: None,
            boxes_tenant: String::new(),
        };
        assert!(connection.khala_read.is_none());
        assert!(connection.khala_write.is_none());
        assert!(connection.boxes.is_none());
        assert_eq!(tenant_or_default(&connection.boxes_tenant), "iris");
        assert!(Endpoint::new("ftp://x", None).is_err());
    }

    #[test]
    fn boxes_基础地址从_mcp_端点推导() {
        let connection = sample();
        assert_eq!(
            connection.boxes_base().as_deref(),
            Some("http://127.0.0.1:4723")
        );
        // 带路径前缀的部署也能正确去掉租户后缀。
        let mut prefixed = sample();
        prefixed.boxes_tenant = "team".to_string();
        prefixed.boxes = Some(endpoint("https://iris.local/backend/tenants/team/mcp", "t"));
        assert_eq!(
            prefixed.boxes_base().as_deref(),
            Some("https://iris.local/backend")
        );
        // 无 boxes 端点时没有基础地址。
        let mut none = sample();
        none.boxes = None;
        assert_eq!(none.boxes_base(), None);
    }
}
