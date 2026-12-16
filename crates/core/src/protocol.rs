//! 本机 A2A 协议约定：请求 metadata 的键与 artifact id。
//!
//! infer、irish、khala 等进程用这些字符串互通；定义只在这里一份，各 crate 引用
//! 常量，不各自再写字面量。键名与语义是既有约定，不改。

/// 请求 metadata 里的父任务 id 键。
///
/// 推理侧按这个键读出父任务 id，据此算调用深度、接上任务链。
pub const META_PARENT_TASK_ID: &str = "iris.parent_task_id";

/// 请求 metadata 里的按任务 MCP 服务器列表键（`McpConfig` 的 JSON 数组）。
pub const META_MCP: &str = "iris.mcp";

/// 终态 metadata 里的累计用量键（rig `Usage` 的 JSON）。
pub const META_USAGE: &str = "iris.usage";

/// 答案正文的 artifact id。
pub const ARTIFACT_RESPONSE: &str = "response";

/// 思考过程的 artifact id。不算答案正文。
pub const ARTIFACT_REASONING: &str = "reasoning";
