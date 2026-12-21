//! iris-app 宿主：把 infer / khala / boxes / skill 四个 crate 挂在同一个回环
//! 端口的不同路径前缀下，再提供 `/api/*` 给单会话前端。

pub mod agent_mcp;
pub mod api;
pub mod config;
pub mod host;
pub mod landlock;
pub mod local_tools;
pub mod memory;
pub mod policy;
pub mod session;
pub mod state;
pub mod tools;
pub mod turn;
