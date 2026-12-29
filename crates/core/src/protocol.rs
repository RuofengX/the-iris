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

/// 本轮临时附加系统指令键：只在模型请求的临时消息列表里插入，不写持久化上下文。
pub const META_SYSTEM_INSTRUCTIONS: &str = "iris.system_instructions";

/// 终态 metadata 里的累计用量键（rig `Usage` 的 JSON）。
pub const META_USAGE: &str = "iris.usage";

/// 跨机/跨代理调用链追踪 id 键（1–64 位 ASCII 字母数字或 `-`）。
///
/// 只做日志与界面链路关联，不参与鉴权、任务归属或父任务校验。
pub const META_TRACE_ID: &str = "iris.trace_id";

/// 原生工具生命周期事件键，只写在 A2A `StatusUpdate` 事件的顶层 metadata 里。
pub const META_TOOL_EVENT: &str = "iris.tool_event";

/// 答案正文的 artifact id。
pub const ARTIFACT_RESPONSE: &str = "response";

/// 思考过程的 artifact id。不算答案正文。
pub const ARTIFACT_REASONING: &str = "reasoning";
