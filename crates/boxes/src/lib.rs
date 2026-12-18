//! boxes：the-iris 的 rootless Podman 沙盒 MCP 服务。
//!
//! 守护进程 `boxes serve` 通过 rootless Podman（bollard 连接用户
//! `podman.socket`）按租户管理容器，一个租户一个容器、每租户持久工作目录
//! 挂到容器 `/workspace`；对外在 Unix 域套接字（权限固定 `0660`）上按租户路径
//! `/tenants/{tenant}/mcp` 提供 Streamable HTTP MCP 工具 `shell` 与 `fs_*`。
//!
//! 租户既是命名空间也是授权边界：守护进程每个请求都按连接方的 Unix peer
//! credentials（`SO_PEERCRED` 的 uid）校验能不能访问路径里的租户。默认只允许
//! 守护进程自身的 uid；跨 UID 接入要把对端 uid 写进 `[tenants.<id>] uids = [...]`。
//!
//! 本地缺镜像时可先用 `IRIS_BOXES__IMAGE_ARCHIVE` 指向的 docker-archive tar
//! 导入（不访问网络），归档不可用且允许时才拉取，默认行为保持不自动拉取。

pub mod backend;
pub mod config;
pub mod daemon;
pub mod embed;
pub mod fs;
pub mod mcp;
pub mod service;
pub mod shell;
pub mod tenant;
pub mod upstream;

#[cfg(test)]
mod test_util;
