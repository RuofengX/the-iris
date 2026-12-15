//! 容器后端抽象与共享的宿主工作目录文件操作。
//!
//! 生产实现是 [`podman::PodmanBackend`]（bollard 连接 rootless Podman 的
//! Docker 兼容 API）；单测用内存 mock。
//!
//! 文件操作直接作用于宿主上每租户的持久工作目录（该目录以 bind 方式挂到
//! 容器 `/workspace`），容器与宿主看到同一份文件；路径安全校验在
//! `crate::fs` 层完成，后端只接受已经解析到工作目录内的宿主路径。这样避免了
//! Podman archive API 的 tar 历史问题与整目录传输开销，也与
//! `docs/research/toolbox.md` 推荐的 v1 主路径一致。

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use thiserror::Error;
use tokio::io::AsyncWrite;

use crate::config::Limits;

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

    /// 宿主文件错误。
    #[error("文件操作失败: {0}")]
    Io(#[from] io::Error),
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
    /// 容器名 `agentbox-<tenant>`。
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
    /// tmpfs 大小，MB。
    pub tmpfs_size_mb: u64,
    /// 资源限制。
    pub limits: Limits,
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

/// 一次 exec 请求。
#[derive(Debug, Clone)]
pub struct ExecRequest {
    /// argv，直接传给 exec，不经宿主 shell 拼接。
    pub cmd: Vec<String>,
    /// 环境变量 `KEY=VALUE`。
    pub env: Vec<String>,
    /// 工作目录。
    pub working_dir: Option<String>,
    /// 是否接入标准输入。
    pub stdin: bool,
    /// 是否分配 TTY。
    pub tty: bool,
}

impl ExecRequest {
    /// 用给定 argv 构造默认 exec 请求。
    pub fn new(cmd: Vec<String>) -> Self {
        Self {
            cmd,
            env: Vec::new(),
            working_dir: None,
            stdin: false,
            tty: false,
        }
    }
}

/// exec 输出块。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecChunk {
    /// 标准输出。
    Stdout(Vec<u8>),
    /// 标准错误。
    Stderr(Vec<u8>),
}

/// exec 状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecStatus {
    /// 是否仍在运行。
    pub running: bool,
    /// 退出码（已退出时）。
    pub exit_code: Option<i64>,
    /// 容器内进程 id。
    pub pid: Option<i64>,
}

/// 已启动的 exec 句柄。
pub struct ExecHandle {
    /// exec id。
    pub exec_id: String,
    /// 合并的 stdout/stderr 流。
    pub output: Pin<Box<dyn Stream<Item = Result<ExecChunk, BackendError>> + Send>>,
    /// 标准输入（仅在请求接入时提供）。
    pub input: Option<Pin<Box<dyn AsyncWrite + Send>>>,
}

impl std::fmt::Debug for ExecHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExecHandle")
            .field("exec_id", &self.exec_id)
            .field("has_input", &self.input.is_some())
            .finish()
    }
}

/// 文件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// 普通文件。
    File,
    /// 目录。
    Dir,
    /// 符号链接。
    Symlink,
    /// 其他类型（设备、FIFO 等）。
    Other,
}

impl FileKind {
    /// 给工具输出用的字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
            Self::Symlink => "symlink",
            Self::Other => "other",
        }
    }
}

/// 文件读取结果。
#[derive(Debug, Clone)]
pub struct FileRead {
    /// 读到的内容（最多 max_bytes）。
    pub data: Vec<u8>,
    /// 文件实际大小。
    pub size: u64,
    /// 是否因大小上限被截断。
    pub truncated: bool,
}

/// 目录项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// 名字。
    pub name: String,
    /// 类型（不跟随符号链接）。
    pub kind: FileKind,
    /// 大小。
    pub size: u64,
}

/// 路径元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStat {
    /// 类型（不跟随符号链接）。
    pub kind: FileKind,
    /// 大小。
    pub size: u64,
}

/// 容器后端。
///
/// 只暴露白名单操作；不提供任意镜像、挂载、特权参数入口。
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
        request: ExecRequest,
    ) -> Result<ExecHandle, BackendError>;
    /// 查询 exec 状态。
    async fn inspect_exec(&self, exec_id: &str) -> Result<ExecStatus, BackendError>;
    /// 根据容器内 pid 文件尽力杀掉进程组（wrapper 记录的 pid/pgid）。
    async fn kill_process_group(&self, container: &str, pid_file: &str)
    -> Result<(), BackendError>;
    /// 读文件（最多 max_bytes）。
    async fn read_file(&self, path: &Path, max_bytes: usize) -> Result<FileRead, BackendError>;
    /// 写文件（目标路径已由 fs 层解析并校验）。
    async fn write_file(&self, path: &Path, data: &[u8]) -> Result<(), BackendError>;
    /// 列一层目录。
    async fn list_dir(&self, path: &Path) -> Result<Vec<DirEntry>, BackendError>;
    /// 查元数据（不跟随符号链接）。
    async fn stat_path(&self, path: &Path) -> Result<FileStat, BackendError>;
    /// 递归建目录。
    async fn create_dir_all(&self, path: &Path) -> Result<(), BackendError>;
    /// 删除文件或目录；目录需显式 recursive。
    async fn remove_path(&self, path: &Path, recursive: bool) -> Result<(), BackendError>;
}

// -- 共享的宿主工作目录文件操作 ------------------------------------------------

fn file_kind(meta: &std::fs::Metadata) -> FileKind {
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        FileKind::Symlink
    } else if file_type.is_dir() {
        FileKind::Dir
    } else if file_type.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    }
}

/// 从宿主路径读文件，最多 `max_bytes` 字节。
pub async fn host_read_file(path: &Path, max_bytes: usize) -> Result<FileRead, BackendError> {
    let meta = tokio::fs::metadata(path).await?;
    if meta.is_dir() {
        return Err(BackendError::Runtime(format!(
            "目标是目录，不能当文件读取: {}",
            path.display()
        )));
    }
    let size = meta.len();
    let limit = max_bytes as u64;
    let file = tokio::fs::File::open(path).await?;
    let mut limited = file.take(limit.saturating_add(1));
    let mut data = Vec::new();
    use tokio::io::AsyncReadExt;
    limited.read_to_end(&mut data).await?;
    let truncated = data.len() as u64 > limit;
    if truncated {
        data.truncate(max_bytes);
    }
    Ok(FileRead {
        data,
        size,
        truncated,
    })
}

/// 写宿主文件（拒绝写符号链接和目录）。
pub async fn host_write_file(path: &Path, data: &[u8]) -> Result<(), BackendError> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(BackendError::Runtime(format!(
                "不允许通过符号链接写入: {}",
                path.display()
            )));
        }
        Ok(meta) if meta.is_dir() => {
            return Err(BackendError::Runtime(format!(
                "目标是目录，不能写入: {}",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    tokio::fs::write(path, data).await?;
    Ok(())
}

/// 列一层宿主目录（不跟随符号链接）。
pub async fn host_list_dir(path: &Path) -> Result<Vec<DirEntry>, BackendError> {
    let mut reader = tokio::fs::read_dir(path).await?;
    let mut entries = Vec::new();
    while let Some(entry) = reader.next_entry().await? {
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = tokio::fs::symlink_metadata(entry.path()).await?;
        entries.push(DirEntry {
            name,
            kind: file_kind(&meta),
            size: meta.len(),
        });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(entries)
}

/// 查宿主路径元数据（不跟随符号链接）。
pub async fn host_stat_path(path: &Path) -> Result<FileStat, BackendError> {
    let meta = tokio::fs::symlink_metadata(path).await?;
    Ok(FileStat {
        kind: file_kind(&meta),
        size: meta.len(),
    })
}

/// 递归建目录。
pub async fn host_create_dir_all(path: &Path) -> Result<(), BackendError> {
    tokio::fs::create_dir_all(path).await?;
    Ok(())
}

/// 删除宿主路径。
pub async fn host_remove_path(path: &Path, recursive: bool) -> Result<(), BackendError> {
    let meta = tokio::fs::symlink_metadata(path).await?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        if recursive {
            tokio::fs::remove_dir_all(path).await?;
        } else {
            tokio::fs::remove_dir(path).await.map_err(|error| {
                if error.kind() == io::ErrorKind::DirectoryNotEmpty {
                    BackendError::Runtime(format!(
                        "目录非空，需要 recursive=true 才能删除: {}",
                        path.display()
                    ))
                } else {
                    error.into()
                }
            })?;
        }
    } else {
        tokio::fs::remove_file(path).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    #[tokio::test]
    async fn 宿主文件操作基本行为() {
        let dir = TempDir::new("host-fs");
        let file = dir.0.join("a.txt");
        host_write_file(&file, b"hello world").await.unwrap();
        let read = host_read_file(&file, 5).await.unwrap();
        assert_eq!(read.data, b"hello");
        assert_eq!(read.size, 11);
        assert!(read.truncated);

        let entries = host_list_dir(&dir.0).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].kind, FileKind::File);

        let sub = dir.0.join("sub");
        host_create_dir_all(&sub).await.unwrap();
        host_write_file(&sub.join("b.txt"), b"x").await.unwrap();
        let error = host_remove_path(&sub, false).await.unwrap_err();
        assert!(error.to_string().contains("recursive=true"));
        host_remove_path(&sub, true).await.unwrap();
        assert!(!sub.exists());
    }
}
