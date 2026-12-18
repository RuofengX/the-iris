//! boxes 沙盒客户端：多沙箱管理（REST）、工作目录文件浏览/读写与 shell 命令。
//!
//! 桌面端经 boxes 的对外 HTTP（回环 TCP + Bearer）连接：管理接口 `/sandboxes`
//! 与每个沙箱的 `/tenants/<tenant>/mcp` 共用同一份 Bearer 凭据；工具参数
//! 与 `crates/boxes/src/mcp.rs` 的 schema 一致。

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::client::mcp;
use crate::connection::{Connection, Endpoint};
use crate::model::{BoxEntry, BoxFile, SandboxInfo};

/// 连接好的 boxes 租户端点。
#[derive(Clone)]
pub struct BoxesClient {
    server: Arc<core::McpServer>,
    tenant: String,
}

impl BoxesClient {
    /// 按端点配置连 boxes。
    pub async fn connect(endpoint: &Endpoint, tenant: &str) -> Result<Self, String> {
        let server = mcp::connect_named("boxes", endpoint).await?;
        Ok(Self {
            server: Arc::new(server),
            tenant: tenant.to_string(),
        })
    }

    /// 租户 id。
    pub fn tenant(&self) -> &str {
        &self.tenant
    }

    /// 列工作目录（不递归）。
    pub async fn list(&self, path: &str) -> Result<Vec<BoxEntry>, String> {
        let path = if path.trim().is_empty() {
            "."
        } else {
            path.trim()
        };
        let value = mcp::call_json(&self.server, "fs_list", json!({"path": path})).await?;
        let entries = value.get("entries").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(entries).map_err(|error| format!("解析 fs_list 失败：{error}"))
    }

    /// 读文件（文本按行分页，二进制 base64）。
    pub async fn read(&self, path: &str) -> Result<BoxFile, String> {
        let value = mcp::call_json(&self.server, "fs_read", json!({"path": path})).await?;
        serde_json::from_value(value).map_err(|error| format!("解析 fs_read 失败：{error}"))
    }

    /// 写文件（自动建父目录）。
    pub async fn write(&self, path: &str, content: &str) -> Result<(), String> {
        mcp::call_raw(
            &self.server,
            "fs_write",
            json!({"path": path, "content": content}),
        )
        .await
        .map(|_| ())
    }

    /// 建目录。
    pub async fn mkdir(&self, path: &str) -> Result<(), String> {
        mcp::call_raw(&self.server, "fs_mkdir", json!({"path": path}))
            .await
            .map(|_| ())
    }

    /// 删除文件或目录。
    pub async fn remove(&self, path: &str, recursive: bool) -> Result<(), String> {
        mcp::call_raw(
            &self.server,
            "fs_remove",
            json!({"path": path, "recursive": recursive}),
        )
        .await
        .map(|_| ())
    }

    /// 在前台运行一条命令，等结束并返回工具文本（含输出与退出码）。
    pub async fn shell(&self, command: &str) -> Result<String, String> {
        mcp::call_raw(
            &self.server,
            "shell",
            json!({"action": "run", "command": command, "mode": "foreground"}),
        )
        .await
    }
}

/// boxes 多沙箱管理客户端：列表/新建/删除沙箱，并按租户派生 MCP 客户端端点。
///
/// 管理接口与 MCP 端点共用连接里的 Bearer 凭据；基础地址由 connection 里的
/// boxes 端点去掉 `/tenants/<tenant>/mcp` 后缀得到。
#[derive(Clone)]
pub struct BoxesApi {
    base_url: String,
    token: Option<String>,
    default_tenant: String,
    http: reqwest::Client,
}

impl BoxesApi {
    /// 从当前连接构造；未配置 boxes 端点时报错。
    pub fn new(connection: &Connection) -> Result<Self, String> {
        let base_url = connection
            .boxes_base()
            .ok_or_else(|| "尚未配置 boxes 端点".to_string())?;
        let token = connection.boxes.as_ref().and_then(|e| e.token.clone());
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|error| format!("创建 boxes 管理客户端失败：{error}"))?;
        Ok(Self {
            base_url,
            token,
            default_tenant: connection.boxes_tenant.clone(),
            http,
        })
    }

    /// 连接里的初始/默认沙箱租户。
    pub fn default_tenant(&self) -> &str {
        &self.default_tenant
    }

    /// 某个租户的 MCP 端点。
    pub fn endpoint_for(&self, tenant: &str) -> Endpoint {
        Endpoint {
            url: format!("{}/tenants/{tenant}/mcp", self.base_url),
            token: self.token.clone(),
        }
    }

    /// 连接某个租户的 MCP 客户端。
    pub async fn client_for(&self, tenant: &str) -> Result<BoxesClient, String> {
        BoxesClient::connect(&self.endpoint_for(tenant), tenant).await
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut builder = self
            .http
            .request(method, format!("{}{}", self.base_url, path));
        if let Some(token) = &self.token {
            builder = builder.bearer_auth(token);
        }
        builder
    }

    async fn send_json<T: serde::de::DeserializeOwned>(
        response: reqwest::Response,
    ) -> Result<T, String> {
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| format!("读取 boxes 响应失败：{error}"))?;
        if !status.is_success() {
            return Err(format!("boxes 返回 {status}：{}", text.trim()));
        }
        serde_json::from_str(&text).map_err(|error| format!("解析 boxes 响应失败：{error}"))
    }

    /// 列出当前 boxes 服务的沙箱。
    pub async fn list_sandboxes(&self) -> Result<Vec<SandboxInfo>, String> {
        let response = self
            .request(reqwest::Method::GET, "/sandboxes")
            .send()
            .await
            .map_err(|error| format!("请求 boxes 沙箱列表失败：{error}"))?;
        Self::send_json(response).await
    }

    /// 新建沙箱（同时建工作目录与容器）。
    pub async fn create_sandbox(&self, tenant: &str) -> Result<SandboxInfo, String> {
        let response = self
            .request(reqwest::Method::POST, "/sandboxes")
            .json(&json!({"tenant": tenant}))
            .send()
            .await
            .map_err(|error| format!("请求新建沙箱失败：{error}"))?;
        Self::send_json(response).await
    }

    /// 删除沙箱（容器与工作目录都删掉）。
    pub async fn delete_sandbox(&self, tenant: &str) -> Result<(), String> {
        let response = self
            .request(reqwest::Method::DELETE, &format!("/sandboxes/{tenant}"))
            .send()
            .await
            .map_err(|error| format!("请求删除沙箱失败：{error}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| format!("读取 boxes 响应失败：{error}"))?;
        if !status.is_success() {
            return Err(format!("boxes 返回 {status}：{}", text.trim()));
        }
        Ok(())
    }
}
