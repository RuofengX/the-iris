//! 容器后端抽象：只负责容器与 exec。
//!
//! 生产实现是 [`podman::PodmanBackend`]（bollard 连接 rootless Podman 的
//! Docker 兼容 API）；单测用内存 mock。
//!
//! 文件操作不走后端：它直接作用于宿主上每租户的持久工作目录（该目录以 bind
//! 方式挂到容器 `/workspace`），容器与宿主看到同一份文件；路径安全由
//! `core::safe_fs` 的目录 FD + `openat2` 保证（见 `crate::fs`）。这样避免了
//! Podman archive API 的 tar 历史问题与整目录传输开销，也与
//! `docs/research/toolbox.md` 的方案对比里「宿主直接操作租户工作目录」这条
//! v1 主路径结论一致。
//!
//! exec 相关的数据形状直接用 bollard 的上游类型（`CreateExecOptions`、
//! `LogOutput`、`ExecInspectResponse`），不在本地另造同名概念；mock 后端也按
//! 同一套上游类型构造，保证单测覆盖的是生产同款接口。

use std::collections::HashMap;
use std::path::PathBuf;

use async_trait::async_trait;
use bollard::exec::{CreateExecOptions, StartExecResults};
use bollard::models::ExecInspectResponse;
use thiserror::Error;

pub mod podman;

#[cfg(test)]
pub mod mock;

/// 容器内工作目录挂载点。
pub const WORKSPACE_MOUNT: &str = "/workspace";

/// 容器后端错误。
#[derive(Debug, Error)]
pub enum BackendError {
    /// 连接 Podman API 失败。
    #[error(
        "连不上 Podman 套接字 {socket}: {message}。请确认 rootless Podman 的 podman.socket 已启用（systemctl --user enable --now podman.socket）。"
    )]
    Connect {
        /// 配置的套接字。
        socket: String,
        /// 具体原因。
        message: String,
    },

    /// 本地缺少镜像且未允许拉取。
    #[error(
        "镜像 `{image}` 本地不存在。请先在宿主执行 `podman pull {image}`，或在配置里设置 allow_image_pull = true 允许按需拉取。"
    )]
    ImageMissing {
        /// 镜像名。
        image: String,
    },

    /// 容器不存在。
    #[error("容器不存在: {0}")]
    ContainerNotFound(String),

    /// 其他运行时错误。
    #[error("容器后端错误: {0}")]
    Runtime(String),
}

impl BackendError {
    /// 带上下文构造运行时错误。
    pub fn runtime(context: &str, error: impl std::fmt::Display) -> Self {
        Self::Runtime(format!("{context}: {error}"))
    }
}

/// 创建容器所需的全部参数。
///
/// 所有字段由服务端按配置构造，模型无法传入或修改；镜像、挂载、特权参数均
/// 不来自工具调用。
#[derive(Debug, Clone)]
pub struct ContainerSpec {
    /// 租户 id。
    pub tenant: String,
    /// 容器名 `boxes-<tenant>`。
    pub name: String,
    /// 镜像。
    pub image: String,
    /// 宿主工作目录（bind 到 `/workspace`）。
    pub workspace_host: PathBuf,
    /// 本地缺少镜像时是否允许拉取。
    pub allow_pull: bool,
    /// 根文件系统只读。
    pub read_only_root: bool,
    /// 网络模式。
    pub network_mode: String,
    /// 工作目录挂载是否加 SELinux `:Z`。
    pub selinux_relabel: bool,
    /// 容器运行用户（宿主 uid:gid，配合 `userns=keep-id`）。
    pub user: String,
    /// 容器保活命令。
    pub keepalive_cmd: Vec<String>,
    /// 规格指纹（写入标签，用于配置变更后重建）。
    pub fingerprint: String,
    /// 容器标签。
    pub labels: HashMap<String, String>,
}

/// 容器信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerInfo {
    /// 容器名。
    pub name: String,
    /// 容器 id。
    pub id: String,
    /// 是否运行中。
    pub running: bool,
    /// 标签。
    pub labels: HashMap<String, String>,
}

/// 已启动的 exec 句柄。
///
/// 为什么要保留这一层而不是直接返回 bollard 的 [`StartExecResults`]：
/// `StartExecResults` 本身只带输出流与输入流，不带 exec id，而之后查退出码
/// 必须用 exec id 调 `inspect_exec`；这里只给它配一个 id，流与输入仍直接用
/// bollard 上游类型，不自造 chunk/状态枚举。
pub struct ExecHandle {
    /// exec id。
    pub exec_id: String,
    /// bollard 的 attach 结果（合并的 `LogOutput` 流与标准输入）。
    pub results: StartExecResults,
}

impl std::fmt::Debug for ExecHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExecHandle")
            .field("exec_id", &self.exec_id)
            .field("results", &self.results)
            .finish()
    }
}

/// 容器后端。
///
/// 只暴露白名单操作；不提供任意镜像、挂载、特权参数入口。
///
/// 为什么保留这层 trait 而不是让调用方直接持有 bollard `Docker`：单测要用
/// 内存 mock 跑容器生命周期与 exec，不连真 Podman；trait 的参数与返回值都用
/// bollard 的上游类型（[`CreateExecOptions`]、[`StartExecResults`] 里的
/// `LogOutput`、[`ExecInspectResponse`]），mock 只是同一接口的内存实现，
/// 不重新定义 exec 请求/输出/状态语义。
#[async_trait]
pub trait ContainerBackend: Send + Sync + 'static {
    /// 确保租户容器存在且运行；配置指纹相同则复用，不同则重建。
    async fn ensure_container(&self, spec: &ContainerSpec) -> Result<ContainerInfo, BackendError>;
    /// 按名字查看容器；不存在返回 `None`。
    async fn inspect_container(&self, name: &str) -> Result<Option<ContainerInfo>, BackendError>;
    /// 列出带管理标签的全部容器（含已停止），用于启动对账。
    async fn list_managed_containers(&self) -> Result<Vec<ContainerInfo>, BackendError>;
    /// 停止容器；不存在视为成功。
    async fn stop_container(&self, name: &str) -> Result<(), BackendError>;
    /// 强制删除容器；不存在视为成功。
    async fn remove_container(&self, name: &str) -> Result<(), BackendError>;
    /// 在容器内启动 exec 并 attach。
    async fn start_exec(
        &self,
        container: &str,
        options: CreateExecOptions<String>,
    ) -> Result<ExecHandle, BackendError>;
    /// 查询 exec 状态。
    async fn inspect_exec(&self, exec_id: &str) -> Result<ExecInspectResponse, BackendError>;
    /// 根据容器内 pid 文件尽力杀掉进程组（wrapper 记录的 pid/pgid）。
    async fn kill_process_group(&self, container: &str, pid_file: &str)
    -> Result<(), BackendError>;
}
