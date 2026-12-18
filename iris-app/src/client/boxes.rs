//! boxes 沙盒客户端：工作目录文件浏览/读写与 shell 命令。
//!
//! 桌面端经 boxes 的对外 HTTP（回环 TCP + Bearer + 固定租户）连接；工具参数
//! 与 `crates/boxes/src/mcp.rs` 的 schema 一致。

use std::sync::Arc;

use serde_json::json;

use crate::client::mcp;
use crate::connection::Endpoint;
use crate::model::{BoxEntry, BoxFile};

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
