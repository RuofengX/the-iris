//! irish：交互 shell 加 AI 聊天入口。
//!
//! 默认执行普通命令，外壳内核直接复用 brush（`brush-core` / `brush-builtins` /
//! `brush-interactive`），不自己写最小 shell，也不 `exec` 回退到 bash。
//! AI 聊天通过 A2A 调 `infer`：irish 自己不跑模型、不持密钥；模型与工具的装配
//! 在 `infer` 那一侧，但本轮工具由 irish 按引导符以 MCP 配置提供：
//! `:` 走 boxes 公共工具 MCP，`::` 把当前交互 shell 包装成本机 MCP。
//!
//! 输入层把普通行交给 shell，把行首 `:` / `::` 交给 A2A 聊天。

pub mod chat;
pub mod cli;
pub mod config;
pub mod host_mcp;
pub mod interactive;
pub mod route;
pub mod shell;
pub mod stream;
pub mod tui;
