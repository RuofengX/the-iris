//! Iris Windows 智能体（`iris-app`）：GPUI Kit 桌面前端，集成 infer、boxes 与 khala。
//!
//! 与 `irisos/` 的 Linux appliance 平行：Windows 10 及以上运行本应用，后端服务
//! （infer/boxes/khala）运行在同机的 WSL2 发行版里，或连接远端 irisOS 的对外 HTTP
//! 入口。库模块承载设置/连接/客户端/会话/后台 worker，二进制只做 GPUI 启动。

pub mod app;
pub mod backend;
pub mod client;
pub mod connection;
pub mod format;
pub mod local_shell;
pub mod model;
pub mod session;
pub mod settings;
pub mod theme;
pub mod ui;
pub mod worker;
pub mod wsl_deploy;

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
