//! Iris 桌面智能体（`iris-app`）：GPUI Kit 桌面前端，集成 infer、boxes 与 khala。
//!
//! 与 `irisos/` 的 Linux appliance 平行：Windows 10 及以上运行本应用，infer / boxes /
//! khala 同样走本机原生编译，由应用自己拉起并连接（不在 WSL 里跑）；跨发行版
//! 或跨平台的差别只落在 boxes 的引擎接线上（容器引擎套接字或命令行）。库模块
//! 承载设置/连接/客户端/会话/后台 worker，二进制只做 GPUI 启动。

pub mod app;
pub mod backend;
pub mod client;
pub mod command;
pub mod connection;
pub mod format;
pub mod local_shell;
pub mod model;
pub mod session;
pub mod settings;
pub mod theme;
pub mod ui;
pub mod worker;
pub mod wsl;
pub mod wsl_deploy;

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
