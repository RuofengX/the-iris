//! irish：交互 shell 加 AI 聊天入口。
//!
//! 默认执行普通命令，外壳内核直接复用 brush（`brush-core` / `brush-builtins` /
//! `brush-interactive`），不自己写最小 shell，也不 `exec` 回退到 bash。
//! AI 聊天通过 A2A 调 `infer`：irish 自己不跑模型、不持密钥、不装配工具；
//! 模型、沙盒与工具的装配都在 `infer` 那一侧。
//!
//! 输入层把普通行交给 shell，把行首 `! ` / `^ ` 交给 A2A 聊天，`$ ` 显式按 shell
//! 命令执行，`?` 切换默认模式。

pub mod chat;
pub mod cli;
pub mod config;
pub mod interactive;
pub mod route;
pub mod shell;
pub mod tui;

