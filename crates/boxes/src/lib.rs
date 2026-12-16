//! boxes：the-iris 的 rootless Podman 沙盒 MCP 服务。
//!
//! 守护进程 `boxes serve` 通过 rootless Podman（bollard 连接用户
//! `podman.socket`）按租户管理容器，一个租户一个容器、每租户持久工作目录
//! 挂到容器 `/workspace`；对外在 Unix 域套接字（默认 `0660`）上提供 MCP 工具
//! `shell` 与 `fs_*`。`boxes mcp --tenant <id>` 把 stdio MCP 连接绑定到
//! 指定租户后代理到守护进程。
//!
//! 租户既是命名空间也是授权边界：守护进程按连接方的 Unix peer credentials
//! （`SO_PEERCRED` 的 uid）判定能不能访问前言的租户。默认只允许守护进程自身
//! 的 uid；跨 UID 接入要把对端 uid 写进 `[tenants.<id>] uids = [...]`。

pub mod backend;
pub mod config;
pub mod daemon;
pub mod fs;
mod fs_safe;
pub mod mcp;
pub mod service;
pub mod shell;
pub mod tenant;

#[cfg(test)]
mod test_util;
