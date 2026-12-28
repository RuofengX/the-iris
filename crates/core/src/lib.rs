//! core：the-iris 项目的公用抽象。
//!
//! 上下文 `Context`、推理 `Inference`、会话存储 `SessionStore`、工具与 MCP 客户端、
//! A2A 卡片工具与调用助手（[`a2a`]）、模型提供方与模型构造。`infer`（A2A 推理
//! 服务）、`irish`（交互 shell）、`khala`（图推理框架）、`skill`（技能库 MCP
//! 服务）与 `boxes`（沙箱执行 MCP 服务）都建立在这层之上，`irish` 与 `khala`
//! 互不依赖；操作系统/裸金属层面的集成留给 the-iris OS 项目。
//!
//! # 为什么这里要转出 sysroot 的 `core`
//!
//! 依赖本 crate 的包名叫 `core`，它在依赖方的 extern prelude 里会遮蔽
//! rustc 自带的 sysroot `core`。各种宏（`thiserror` 的派生、clap 的
//! `Parser`、`tokio::main` 等）生成的 `::core::...` 路径就会指到本 crate，
//! 导致依赖方编译失败。这里把 sysroot 的 `core` 整体转出一次，让这些路径
//! 继续指向真正的 core。
pub use ::core::*;

pub mod a2a;
pub mod compact;
pub mod config;
pub mod context;
/// Unix 域套接字守护进程脚手架与安全文件操作只在 Unix 上提供。
/// 其余模块（A2A、MCP、会话存储、配置）在 Windows 客户端里同样可用。
#[cfg(unix)]
pub mod daemon;
pub mod dir_ops;
pub mod infer;
pub mod process;
pub mod protocol;
pub mod save_space;
#[cfg(any(feature = "store", feature = "store-dir"))]
pub mod store;
pub mod tool;

pub use config::ConfigError;
pub use context::{Context, ContextError};
#[cfg(unix)]
pub use daemon::{DaemonError, SocketOptions};
pub use dir_ops::DirError;
pub use infer::{Cancel, End, InferError, Inference, Run, SteerQueue, Step, TaskScope};
pub use rig_core::streaming::{Item, PartKind, StreamEvent};
#[cfg(any(feature = "store", feature = "store-dir"))]
pub use store::{SessionStore, StoreError};
pub use tool::{
    A2aCardBuilder, A2aToolError, McpConfig, McpError, McpServer, Toolbox, ToolboxError,
};
