//! 容器后端抽象：只负责容器与 exec。
//!
//! 两种接线方式，二选一（由 `IRIS_BOXES__ENGINE_ENDPOINT` 或 `IRIS_BOXES__ENGINE_CLI`
//! 决定）：
//! - [`engine::EngineBackend`]：套接字端点（Unix 套接字 / Windows 命名管道 /
//!   `ssh://` 远端引擎），用 bollard 直接连容器引擎的 Docker 兼容 API；
//! - [`cli::CliBackend`]：调命令行驱动容器引擎（`podman`、`docker`，或带前缀的
//!   `wsl -d iris -u iris podman`），自己解析输出。
//!
//! 引擎种类可以是 rootless Podman（irisOS 原生）或 Docker，`auto` 时套接字模式按
//! `/version` 探测、命令行模式按命令名推断。
//!
//! 文件操作不走后端：它直接作用于宿主上每租户的持久工作目录（该目录以 bind
//! 方式挂到容器 `/workspace`），容器与宿主看到同一份文件；路径安全由
//! `core::safe_fs` 的目录 FD + `openat2` 保证（见 `crate::fs`）。这样避免了
//! Podman archive API 的 tar 历史问题与整目录传输开销，也与
//! `docs/research/toolbox.md` 的方案对比里「宿主直接操作租户工作目录」这条
//! v1 主路径结论一致。
//!
//! 镜像获取顺序：本地 `inspect_image` 已有则直接用；缺失时若配置了自带镜像
//! 归档（docker-archive tar）且文件存在，先从归档导入并确认镜像在本地，全程
//! 不访问网络；归档未配置或文件不存在时才看 `allow_image_pull`，最后都不行
//! 才报错。归档存在但导入失败直接报错，不静默回退到拉取。
//!
//! exec 相关的数据形状直接用 bollard 的上游类型（`CreateExecOptions`、
//! `LogOutput`、`ExecInspectResponse`），不在本地另造同名概念；两种后端与 mock
//! 后端都按同一套上游类型构造，保证单测覆盖的是生产同款接口。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use async_trait::async_trait;
use bollard::container::LogOutput;
use bollard::exec::CreateExecOptions;
use bollard::models::ExecInspectResponse;
use futures::Stream;
use thiserror::Error;
use tokio::io::AsyncWrite;

pub mod cli;
pub mod engine;

#[cfg(test)]
pub mod mock;

/// 容器内工作目录挂载点。
pub const WORKSPACE_MOUNT: &str = "/workspace";

/// 请求的容器引擎种类。
///
/// `Auto` 由后端探测（`/version` 的组件名）：Podman 报 `Podman Engine`，
/// Docker 报 `Engine` / `Docker Engine`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineChoice {
    /// 按引擎的 `/version` 自动探测。
    Auto,
    /// rootless Podman（irisOS 原生）。
    Podman,
    /// Docker 引擎。
    Docker,
}

impl EngineChoice {
    /// 从配置字符串解析（`auto` / `podman` / `docker`）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "podman" => Some(Self::Podman),
            "docker" => Some(Self::Docker),
            _ => None,
        }
    }

    /// 配置字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Podman => "podman",
            Self::Docker => "docker",
        }
    }
}

/// 实际生效的容器引擎种类（决定容器规格里的 Podman 专属参数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineKind {
    /// rootless Podman：`userns_mode=keep-id`、SELinux `:Z`。
    Podman,
    /// Docker：不用 `keep-id`，也不给挂载加 `:Z`。
    Docker,
}

impl EngineKind {
    /// 中文名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Podman => "podman",
            Self::Docker => "docker",
        }
    }
}

/// 解析后的引擎端点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEndpoint {
    /// Unix 域套接字路径（`unix://...` 或绝对路径）。
    Unix(String),
    /// Windows 命名管道（`npipe://...`）。
    NamedPipe(String),
    /// 经 SSH 连远端 Docker 引擎（`ssh://[user@]host[:port]`）。
    Ssh(String),
}

/// 解析并校验引擎端点字符串。
///
/// 只接受三类端点：`unix://...`（或绝对路径）、`npipe://...`、
/// `ssh://...`；明文 `tcp://` 等一律拒绝。空白、控制字符、空值与非法
/// `ssh://` 地址也是配置错。
pub fn parse_engine_endpoint(raw: &str) -> Result<EngineEndpoint, String> {
    let endpoint = raw.trim();
    if endpoint.is_empty() {
        return Err("engine_endpoint 不能为空".to_string());
    }
    if endpoint
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err("engine_endpoint 不能包含空白或控制字符".to_string());
    }
    if let Some(path) = endpoint.strip_prefix("unix://") {
        if !path.starts_with('/') {
            return Err(
                "unix:// 端点必须是绝对路径（如 unix:///run/user/1000/podman/podman.sock）"
                    .to_string(),
            );
        }
        return Ok(EngineEndpoint::Unix(path.to_string()));
    }
    if endpoint.starts_with('/') {
        return Ok(EngineEndpoint::Unix(endpoint.to_string()));
    }
    if let Some(pipe) = endpoint.strip_prefix("npipe://") {
        if pipe.is_empty() {
            return Err("npipe:// 端点不能为空（如 npipe:////./pipe/docker_engine）".to_string());
        }
        return Ok(EngineEndpoint::NamedPipe(endpoint.to_string()));
    }
    if let Some(rest) = endpoint.strip_prefix("ssh://") {
        validate_ssh_address(rest)?;
        return Ok(EngineEndpoint::Ssh(endpoint.to_string()));
    }
    Err(
        "engine_endpoint 只支持 unix://...（或绝对路径）、npipe://... 与 ssh://user@host[:port]"
            .to_string(),
    )
}

/// 解析 `IRIS_BOXES__ENGINE_CLI`：按 ASCII 空白切成程序与固定参数。
///
/// 例：`podman`、`docker`、`wsl -d iris-app -u iris podman`。
/// 整串不能含控制字符（换行、制表符、NUL 等），切分后不能为空。
pub fn parse_engine_cli(raw: &str) -> Result<Vec<String>, String> {
    if raw.chars().any(char::is_control) {
        return Err("engine_cli 不能包含控制字符（换行、制表符、NUL 等）".to_string());
    }
    let tokens: Vec<String> = raw.split_ascii_whitespace().map(str::to_string).collect();
    if tokens.is_empty() {
        return Err("engine_cli 不能为空".to_string());
    }
    Ok(tokens)
}

/// 引擎接线方式：套接字端点（bollard）或命令行（如 `wsl -d iris -u iris podman`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineTarget {
    /// 套接字端点（Unix 套接字 / 命名管道 / SSH）。
    Endpoint(EngineEndpoint),
    /// 命令行：按空白切开的程序与固定参数。
    Cli(Vec<String>),
}

/// 校验 `ssh://` 之后的地址：`[user@]host[:port]`，可选方括号 IPv6。
fn validate_ssh_address(rest: &str) -> Result<(), String> {
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() {
        return Err("ssh:// 端点必须带主机名（ssh://user@host[:port]）".to_string());
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    if host_port.is_empty() {
        return Err("ssh:// 端点缺少主机名（ssh://user@host[:port]）".to_string());
    }
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Err("ssh:// 端点的 IPv6 地址缺少 `]`".to_string());
        };
        let port = tail.strip_prefix(':').unwrap_or("");
        (host, port)
    } else {
        match host_port.rsplit_once(':') {
            Some((host, port)) => (host, port),
            None => (host_port, ""),
        }
    };
    if host.is_empty() {
        return Err("ssh:// 端点缺少主机名（ssh://user@host[:port]）".to_string());
    }
    if !port.is_empty() && port.parse::<u16>().is_err() {
        return Err(format!("ssh:// 端点端口不合法：{port}"));
    }
    Ok(())
}

/// 容器后端错误。
#[derive(Debug, Error)]
pub enum BackendError {
    /// 连不上容器引擎（套接字或命令行）。
    #[error(
        "连不上容器引擎 {target}：{message}。套接字端点请确认引擎套接字已启用（rootless Podman 用 systemctl --user enable --now podman.socket）；命令行端点在终端里先运行同样的命令确认可用。"
    )]
    Connect {
        /// 目标：套接字地址或命令行文本。
        target: String,
        /// 具体原因。
        message: String,
    },

    /// 本地缺少镜像，归档不可用且未允许拉取。
    #[error(
        "镜像 `{image}` 本地不存在。请先 `podman load` 或预载镜像、配置 IRIS_BOXES__IMAGE_ARCHIVE 指向镜像归档（docker-archive tar），或设置 allow_image_pull = true 允许按需拉取。"
    )]
    ImageMissing {
        /// 镜像名。
        image: String,
    },

    /// 从本地镜像归档导入失败。
    #[error(
        "从镜像归档 `{archive}` 导入 `{image}` 失败：{message}。请确认该文件是 `podman save` 产出的 docker-archive tar 且包含目标镜像；不会静默回退到网络拉取。可先 `podman load` 预载镜像、修正 IRIS_BOXES__IMAGE_ARCHIVE，或去掉归档配置后设 allow_image_pull = true。"
    )]
    ImageImport {
        /// 镜像名。
        image: String,
        /// 归档文件路径。
        archive: String,
        /// 具体原因。
        message: String,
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
    /// 本地镜像归档（docker-archive tar）；`None` 表示未配置。
    pub image_archive: Option<PathBuf>,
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
/// 必须用 exec id 调 `inspect_exec`；另外命令行后端没有 `StartExecResults`。这里
/// 给它配一个 id，流与输入仍直接用上游类型（分块是 bollard 的 [`LogOutput`]），
/// 不自造 chunk/状态枚举。
pub struct ExecHandle {
    /// exec id。
    pub exec_id: String,
    /// 合并的输出流；沿用 bollard 的 [`LogOutput`] 分块类型。
    pub output: Pin<Box<dyn Stream<Item = Result<LogOutput, BackendError>> + Send>>,
    /// 标准输入；未请求 stdin 时可以是 `None`。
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

/// 容器内杀掉进程组的脚本（两个后端共用）。
///
/// `$1` 是 wrapper 记录的 pid 文件（shell 进程是 setsid 的会话首进程，pid 即
/// pgid）；先 TERM 整组，等待片刻后 KILL，失败不影响调用方。
///
/// wrapper 刚启动时可能还没写 pid 文件（特别是取消正好落在 start_exec 里），
/// 所以读 pid 文件做有限重试：短间隔、有限次，最多等约 1 秒；仍读不到就放弃，
/// 不无限循环，也不让 kill 调用永久挂起。
pub(crate) const KILL_SCRIPT: &str = r#"p=
i=0
while [ "$i" -lt 20 ]; do
  p=$(cat "$1" 2>/dev/null) || p=
  case "$p" in *[!0-9]*|'') p=;; esac
  if [ -n "$p" ]; then break; fi
  sleep 0.05
  i=$((i+1))
done
if [ -z "$p" ]; then exit 0; fi
kill -TERM "-$p" 2>/dev/null || kill -TERM "$p" 2>/dev/null || true
i=0
while [ "$i" -lt 10 ]; do
  if ! kill -0 "-$p" 2>/dev/null && ! kill -0 "$p" 2>/dev/null; then exit 0; fi
  sleep 0.1
  i=$((i+1))
done
kill -KILL "-$p" 2>/dev/null || kill -KILL "$p" 2>/dev/null || true
exit 0
"#;

/// 杀进程组的 exec 参数（两个后端共用同一个脚本与命令行形状）。
pub(crate) fn kill_process_group_options(pid_file: &str) -> CreateExecOptions<String> {
    CreateExecOptions::<String> {
        attach_stdin: Some(false),
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        tty: Some(false),
        detach_keys: None,
        env: None,
        cmd: Some(vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            KILL_SCRIPT.to_string(),
            "boxes".to_string(),
            pid_file.to_string(),
        ]),
        privileged: Some(false),
        user: None,
        working_dir: Some(WORKSPACE_MOUNT.to_string()),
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
    /// 从本地归档（docker-archive tar）导入镜像并确认它已在本地。
    ///
    /// 由后端在本地缺镜像时调用；不访问网络。导入失败直接报
    /// [`BackendError::ImageImport`]，调用方不应静默回退到拉取。
    async fn import_image(&self, image: &str, archive: &Path) -> Result<(), BackendError>;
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

/// 本地缺镜像时的处置决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageAction {
    /// 本地已有镜像，无需动作。
    Present,
    /// 从本地归档导入。
    ImportArchive,
    /// 按配置允许从注册表拉取。
    Pull,
    /// 都不可用，报 [`BackendError::ImageMissing`]。
    Missing,
}

/// 决定本地缺镜像时做什么（纯函数，生产与 mock 共用同一套顺序）。
///
/// 顺序固定为：本地已有 → 归档存在则导入 → `allow_pull` 才拉取 → 报错。
/// 归档存在但导入失败由调用方直接报错，不静默回退到拉取：配置了归档就是
/// 明确要求不访问网络，导入失败说明归档损坏或不匹配，应该暴露出来。
pub fn decide_image_action(local: bool, archive_exists: bool, allow_pull: bool) -> ImageAction {
    if local {
        ImageAction::Present
    } else if archive_exists {
        ImageAction::ImportArchive
    } else if allow_pull {
        ImageAction::Pull
    } else {
        ImageAction::Missing
    }
}

/// 归档路径存在且是普通文件（不是目录）。未配置归档返回 `false`。
pub async fn archive_exists(archive: Option<&Path>) -> bool {
    match archive {
        Some(path) => tokio::fs::metadata(path)
            .await
            .map(|meta| meta.is_file())
            .unwrap_or(false),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 引擎端点解析支持_unix_npipe_ssh() {
        assert_eq!(
            parse_engine_endpoint("unix:///run/user/1000/podman/podman.sock").unwrap(),
            EngineEndpoint::Unix("/run/user/1000/podman/podman.sock".to_string())
        );
        assert_eq!(
            parse_engine_endpoint("/var/run/docker.sock").unwrap(),
            EngineEndpoint::Unix("/var/run/docker.sock".to_string())
        );
        assert_eq!(
            parse_engine_endpoint("npipe:////./pipe/docker_engine").unwrap(),
            EngineEndpoint::NamedPipe("npipe:////./pipe/docker_engine".to_string())
        );
        assert_eq!(
            parse_engine_endpoint("ssh://ops@build-1:2222").unwrap(),
            EngineEndpoint::Ssh("ssh://ops@build-1:2222".to_string())
        );
        assert!(matches!(
            parse_engine_endpoint("ssh://host").unwrap(),
            EngineEndpoint::Ssh(_)
        ));
        assert!(matches!(
            parse_engine_endpoint("ssh://[::1]:22").unwrap(),
            EngineEndpoint::Ssh(_)
        ));
    }

    #[test]
    fn 引擎端点拒绝明文_tcp_与缺主机() {
        for bad in [
            "",
            "tcp://127.0.0.1:2375",
            "http://127.0.0.1:2375",
            "unix://relative/podman.sock",
            "npipe://",
            "ssh://",
            "ssh://user@",
            "ssh://host:notaport",
            "unix:///tmp/a b.sock",
        ] {
            assert!(
                parse_engine_endpoint(bad).is_err(),
                "应拒绝引擎端点 {bad:?}"
            );
        }
    }

    /// 测试 `IRIS_BOXES__ENGINE_CLI` 的解析与校验。
    #[test]
    fn 命令行引擎解析与拒绝控制字符() {
        assert_eq!(
            parse_engine_cli("wsl -d iris -u iris podman").unwrap(),
            vec![
                "wsl".to_string(),
                "-d".to_string(),
                "iris".to_string(),
                "-u".to_string(),
                "iris".to_string(),
                "podman".to_string(),
            ]
        );
        assert_eq!(parse_engine_cli("  docker  ").unwrap(), vec!["docker"]);
        for bad in ["", "   ", "podman\n", "podman\0", "wsl\t-d iris"] {
            assert!(parse_engine_cli(bad).is_err(), "应拒绝 engine_cli {bad:?}");
        }
    }

    #[test]
    fn 引擎接线只有套接字与命令行两类() {
        let endpoint = EngineTarget::Endpoint(
            parse_engine_endpoint("unix:///run/user/1000/podman/podman.sock").unwrap(),
        );
        assert!(matches!(
            endpoint,
            EngineTarget::Endpoint(EngineEndpoint::Unix(_))
        ));
        let cli = EngineTarget::Cli(parse_engine_cli("podman").unwrap());
        assert_eq!(cli, EngineTarget::Cli(vec!["podman".to_string()]));
    }

    #[test]
    fn 引擎种类配置解析() {
        assert_eq!(EngineChoice::parse("auto"), Some(EngineChoice::Auto));
        assert_eq!(EngineChoice::parse("Podman"), Some(EngineChoice::Podman));
        assert_eq!(EngineChoice::parse("docker"), Some(EngineChoice::Docker));
        assert_eq!(EngineChoice::parse("lxc"), None);
    }

    #[test]
    fn 镜像决策顺序_本地_归档_拉取_报错() {
        assert_eq!(decide_image_action(true, true, true), ImageAction::Present);
        assert_eq!(
            decide_image_action(false, true, true),
            ImageAction::ImportArchive
        );
        // 归档不存在才看 allow_pull。
        assert_eq!(decide_image_action(false, false, true), ImageAction::Pull);
        assert_eq!(
            decide_image_action(false, false, false),
            ImageAction::Missing
        );
    }

    #[test]
    fn 错误文案提示三种准备方式() {
        let missing = BackendError::ImageMissing {
            image: "docker.io/library/debian:12-slim".to_string(),
        }
        .to_string();
        assert!(missing.contains("podman load"), "实际: {missing}");
        assert!(
            missing.contains("IRIS_BOXES__IMAGE_ARCHIVE"),
            "实际: {missing}"
        );
        assert!(missing.contains("allow_image_pull"), "实际: {missing}");

        let import = BackendError::ImageImport {
            image: "docker.io/library/debian:12-slim".to_string(),
            archive: "/tmp/image.tar".to_string(),
            message: "坏归档".to_string(),
        }
        .to_string();
        assert!(import.contains("/tmp/image.tar"), "实际: {import}");
        assert!(import.contains("坏归档"), "实际: {import}");
        assert!(import.contains("allow_image_pull"), "实际: {import}");
    }
}
