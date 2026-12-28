//! infer：A2A 推理服务器。
//!
//! 单进程多智能体：一个进程里跑多个智能体，每个智能体有自己的卡片、
//! 模型、工具与会话集合，对外都是一个标准的 A2A 端点。
//!
//! - 模型调用、工具、上下文都用 `core`（rig）；上下文是唯一状态，
//!   持久化到 infer 自己的 SQLite 库（rig-memory + rig-sqlite）。
//! - 协议、任务生命周期与流式都由官方 `a2a-server-lf` / `a2a-lf`
//!   实现，本 crate 只做桥接（[`executor`]）、卡片注册表（[`cards`]）与路由
//!   （[`server`]）。
//! - 运行环境交给调用者：工具由调用者在 A2A 请求 metadata 的 `iris.mcp` 里按
//!   请求提供（irish 的 boxes / 本机 shell、khala 的节点代理）；卡片可以带自己的
//!   `mcp` 与所有卡片共享的 `default_mcp`。每张卡片对外同时提供 JSON-RPC
//!   （`/agents/<id>/jsonrpc`）与官方 HTTP+JSON / REST（`/agents/<id>/rest`）两个
//!   绑定，卡片的 `supportedInterfaces` 都列出。infer 自己不实现沙箱。
//! - 两套入口：本机入口免鉴权（Unix 是 Unix 域套接字，Windows 是宿主在
//!   `127.0.0.1` 上的回环 TCP，见 [`Registry::set_local_tcp_url`]）；配置了
//!   `http.listen` 时另开一个对外 HTTP 入口，带 Bearer 鉴权、卡片增删改查，并
//!   给没自带 `iris.mcp` 的推理请求注入 boxes 沙箱工具。
//! - 嵌入模式（宿主进程在自己的 tokio 运行时里跑 infer，例如 `iris-app`）：
//!   用 [`config::Config::into_embedded`] 注入内存里的 token 与 boxes MCP 配置
//!   （不落盘 token 文件、不用 boxes 套接字拼装），[`build`] 照常建服务，然后
//!   [`InferServer::serve_tcp`]（只提供对外 HTTP，监听器由宿主自己绑）或
//!   [`InferServer::run_with_shutdown`]（本机 UDS 与可选对外 HTTP 都绑，shutdown
//!   由宿主给，不装信号处理）。
//! - 会话与任务都落到 infer 自己的 SQLite：会话上下文在 `IRIS_INFER__DB`，任务
//!   记录在 `IRIS_INFER__TASKS_DB`（默认与 `cards_db` 同目录的 `tasks.db`），重启
//!   后同主体仍能查到自己的任务记录。
//! - 会话按「主体 + 智能体 + 上下文」隔离：本机入口的主体是连接方 uid，对外入口的
//!   主体是 Bearer token 的摘要；不同主体不能接别人的会话，也拿不到别人的任务记录。
//!   - 单个任务（`GetTask` / `CancelTask` / `SubscribeToTask` 等）按任务归属表拦：
//!     跨主体的访问一律按「任务不存在」返回，不会把别人的任务标成已取消；
//!     `ListTasks` 只返回本主体能访问的任务。归属表跟任务记录同寿命，记录被
//!     回收时一起清；持久化存储的归属在启动时从任务库恢复到共享表。
//!   - 普通调用把父任务限制在同一主体；`allow_self` 的自调用走本机 UDS，连接方是
//!     infer 自己的 uid，执行器把这类内部调用单独放行：可以引用任何存在的父任务，
//!     子任务主体继承父任务主体（不继承 infer 的 uid 主体）。只有 infer 进程自己
//!     （单进程）能在这个 uid 上出现。
//! - 安全边界（设计如此，不做白名单）：能连上任一入口的调用方就等同于
//!   `iris-infer` 进程，包括让这个进程以自身身份向任意可达的 HTTP 服务发请求并带
//!   任意请求头。套接字权限与入口鉴权是唯一的边界。
//! - 不设步数、回合数、深度、上下文窗口或单任务超时之类的硬上限；
//!   只通过 `CancelTask` 显式取消。

pub mod cards;
pub mod config;
pub mod context_view;
pub mod delegate;
pub mod executor;
pub mod server;
mod tasks;

pub use cards::{CardError, Registry, build_card, redact_card_spec};
pub use config::{DEFAULT_CARD_ID, EmbeddedConfig};
pub use delegate::{
    DenyAllMcpInheritance, McpInheritance, NoRemoteDirectory, RemoteAgentConnection,
    RemoteAgentDirectory, RemoteAgentEntry, ToolPolicyFilter,
};
pub use executor::{AgentRuntime, InferExecutor, Shared, session_key};
pub use server::{
    AgentAccessGate, ExternalAuth, GateDecision, InferError, InferServer, McpInjection, Principal,
    agents_router, build, external_router, gated_agents_router, local_principal_for_token,
    uds_router,
};

/// 任务状态名（`TASK_STATE_*`），转发给上游序列化实现。
pub(crate) fn a2a_state_name(state: &a2a::TaskState) -> String {
    core::a2a::state_name(state)
}
