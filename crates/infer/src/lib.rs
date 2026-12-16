//! infer：A2A 推理服务器。
//!
//! 单进程多智能体：一个进程里跑多个智能体，每个智能体有自己的卡片、
//! 模型、工具与会话集合，对外都是一个标准的 A2A 端点。
//!
//! - 模型调用、工具、上下文都用 `core`（rig）；上下文是唯一状态，
//!   持久化到 infer 自己的 SQLite 库（rig-memory + rig-sqlite）。
//! - 协议、任务生命周期与流式都由官方 `a2a-server-lf` / `a2a-lf`
//!   实现，本 crate 只做桥接（[`executor`]）与路由（[`server`]）。
//! - 运行环境交给调用者：工具由调用者在 A2A 请求 metadata 的 `iris.mcp` 里按
//!   请求提供（irish 的 boxes / 本机 shell、khala 的节点代理），智能体配置里
//!   不挂固定 MCP，infer 自己不实现沙盒。
//! - 不设步数、回合数、深度、上下文窗口或单任务超时之类的硬上限；
//!   只通过 `CancelTask` 显式取消。

pub mod config;
pub mod executor;
pub mod server;

pub use executor::{AgentRuntime, InferExecutor, Shared, TaskMcpPolicy};
pub use server::{InferError, InferServer, assemble, build, build_card};
