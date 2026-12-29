//! iris-app 宿主库：装配四个组件、聚合工具、策略审批与会话接口。

pub mod agent_mcp;
pub mod api;
pub mod browser;
pub mod browser_bridge;
pub mod card_tools;
pub mod config;
pub mod context_api;
pub mod context_channels;
pub mod conversations;
pub mod host;
#[cfg(target_os = "linux")]
pub mod landlock;
pub mod local_tools;
pub mod memory;
pub mod peer;
pub mod peer_a2a;
pub mod policy;
pub mod scope;
pub mod session;
pub mod state;
pub mod title;
pub mod tools;
pub mod turn;
pub mod ui_api;
pub mod ui_workspace;
pub mod windows;

/// 契约别名：`a2ui::prompt_metadata` 与 `ui_tools::call_ui` 复用同一实现，不另建模块。
pub use ui_workspace as a2ui;
pub use ui_workspace as ui_tools;
