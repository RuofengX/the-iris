//! 后端客户端：infer（A2A + `/cards`）、khala（读/写 MCP）、boxes（沙箱 MCP）。
//!
//! 协议与传输全部复用上游：A2A 用 `a2a-client-lf` + `core::a2a`，MCP 用 `rmcp` 经
//! `core::McpServer` 的客户端。这里只把工具结果折成桌面端的数据模型。

pub mod boxes;
pub mod chat;
pub mod infer;
pub mod khala;
pub mod mcp;
