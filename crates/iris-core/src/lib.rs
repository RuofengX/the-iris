//! iris-core：the-iris 项目的公用抽象。
//!
//! 上下文 `Context`、推理 `Inference`、文本存储 `TextStore`、工具与 MCP 客户端、
//! 共享配置与模型构造。`irish`（人机对话）与 `khala`（图推理框架）都建立在这层
//! 之上，两者互不依赖；操作系统/裸金属层面的集成留给 the-iris OS 项目。

pub mod config;
pub mod context;
pub mod infer;
pub mod store;
pub mod tool;

pub use config::{Config, ConfigError};
pub use context::{Context, ContextError};
pub use infer::{End, InferError, Inference, Run, Step};
pub use rig_core::streaming::{Item, PartKind, StreamEvent};
pub use store::{FILE_FLUSH_INTERVAL, FileStore, MemoryStore, TextStore};
pub use tool::{McpConfig, McpError, McpServer, Shell, ShellTool, Toolbox};
