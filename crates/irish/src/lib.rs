//! irish：聚焦人机对话的编码助手。
//!
//! 复用 `iris-core` 的上下文、推理、存储、工具与配置，提供终端界面与基础 agent
//! loop；后续兼容 skill、AGENTS.md 等生态。irish 不启动 khala，也不依赖 khala
//! crate；需要图推理能力时，用户在配置文件里用 `[[mcp.servers]]` 以 stdio 形式
//! 接入 khala MCP 服务。

pub mod prompt;
pub mod tui;
