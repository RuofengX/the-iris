//! 嵌入模式：khala 作为库跑在宿主进程（`iris-app` 单进程）自己的 Tokio 运行时里。
//!
//! 与 `khala serve` 子进程的区别：
//!
//! - 读/写端点的回环 TCP 监听由宿主申请后经 [`EmbeddedServe`] 传入，khala 不绑
//!   `control_socket_path()` / `write_socket_path()` 这两个 UDS 读/写套接字；
//! - Bearer 凭据由宿主生成后以内存字符串传入，经 `EndpointToken::from_token`
//!   校验后直接交给 `serve_mcp_tcp`，不读 `read_token_file` / `write_token_file`，
//!   也不落盘；
//! - `http.listen` / `http.write_listen` 在嵌入模式下不生效，也不走
//!   `KhalaConfig::load` 的 `validate_http` 校验（listener 来自宿主，凭据来自内存）。
//!
//! 不变的部分：[`App::from_config`] 照旧按 `node_socket_dir()` 起节点作用域端点
//! （infer 经它回调提交节点结果，是进程内部通路；Unix 走 UDS，非 Unix 走回环 TCP
//! + 一次尝试专用的 Bearer 凭据），A2A 派发器照旧按 `a2a.socket_path()`（Unix）或
//!   `a2a.base_url()`（非 Unix）连 infer。不装信号处理：退出时机由宿主的 `shutdown`
//!   future 决定。

use std::fmt;
use std::sync::Arc;

use core::config::TokenError;
use thiserror::Error;
use tokio::net::TcpListener;

use crate::config::{EndpointToken, KhalaConfig};

use super::error::AppError;
use super::mcp::{Handler, Surface};
use super::registry::App;
use super::serve_mcp_tcp;

/// 嵌入模式：宿主自己申请回环端口与 token，khala 在宿主进程内提供读/写 MCP。
pub struct EmbeddedServe {
    /// 只读端点的回环 TCP 监听（宿主已 bind）。
    pub read: TcpListener,
    /// 写端点的回环 TCP 监听。
    pub write: TcpListener,
    /// 只读端点的 Bearer 凭据（内存，不落盘）。
    pub read_token: String,
    /// 写端点的 Bearer 凭据（内存）。
    pub write_token: String,
}

impl fmt::Debug for EmbeddedServe {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 凭据不打印，避免被日志带出去。
        formatter
            .debug_struct("EmbeddedServe")
            .field("read", &self.read.local_addr())
            .field("write", &self.write.local_addr())
            .field("read_token", &"***")
            .field("write_token", &"***")
            .finish()
    }
}

/// 嵌入模式的启动与服务错误。
#[derive(Debug, Error)]
pub enum EmbedError {
    /// 宿主给的 Bearer 凭据不合法（空、含空白或控制字符）。
    #[error("嵌入模式的端点凭据不合法：{0}")]
    Token(#[from] TokenError),
    /// 打开存储或扫描已有图失败。
    #[error(transparent)]
    App(#[from] AppError),
    /// 读/写 MCP 端点监听出错。
    #[error("嵌入模式的 MCP 端点监听出错：{0}")]
    Serve(#[source] std::io::Error),
}

/// 在宿主 Tokio 运行时里起 khala：`App::from_config` → 读/写 MCP 端点挂到传入的
/// TCP 监听上 → 等 `shutdown`；退出时 `app.shutdown_all()`。
///
/// 不装信号处理、不绑 UDS 读/写套接字（节点作用域端点仍按 `node_socket_dir` 走
/// UDS，非 Unix 下走回环 TCP，那是进程内部通路）。`shutdown` 完成后返回 `Ok(())`；
/// 任一端点监听出错返回 [`EmbedError::Serve`]，同样先 `shutdown_all` 再返回。
pub async fn serve_embedded(
    config: KhalaConfig,
    serve: EmbeddedServe,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), EmbedError> {
    let EmbeddedServe {
        read,
        write,
        read_token,
        write_token,
    } = serve;
    // 凭据先校验：token 不合法时不要等存储打开了才发现。
    let read_auth = Arc::new(EndpointToken::from_token(&read_token)?);
    let write_auth = Arc::new(EndpointToken::from_token(&write_token)?);
    let app = Arc::new(App::from_config(config).await?);
    let read_serve = serve_mcp_tcp(
        read,
        Handler::new(app.clone(), Surface::Read),
        Some(read_auth),
    );
    let write_serve = serve_mcp_tcp(
        write,
        Handler::new(app.clone(), Surface::Write),
        Some(write_auth),
    );
    tokio::pin!(read_serve);
    tokio::pin!(write_serve);
    tokio::pin!(shutdown);
    let result = tokio::select! {
        served = &mut read_serve => served.map_err(EmbedError::Serve),
        served = &mut write_serve => served.map_err(EmbedError::Serve),
        _ = &mut shutdown => Ok(()),
    };
    app.shutdown_all().await;
    result
}
