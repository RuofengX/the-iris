//! the-iris：以上下文为中心的推理骨架。
//!
//! 对话状态只有一个来源：`Context`。推理只读它，把新消息写回它。

pub mod config;
pub mod context;
pub mod infer;
pub mod prompt;
pub mod store;
pub mod tui;
pub mod tool;

pub use config::{Config, ConfigError};
pub use context::{Context, ContextError};
pub use infer::{End, InferError, Inference, Run, Step};
pub use prompt::build_prompt;
pub use rig_core::streaming::{Item, PartKind, StreamEvent};
pub use store::{FILE_FLUSH_INTERVAL, FileStore, MemoryStore, TextStore};
pub use tool::{McpConfig, McpError, McpServer, Shell, ShellTool, Toolbox};
