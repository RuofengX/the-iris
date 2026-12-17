//! bollard 实现的 rootless Podman 后端。
//!
//! 仅暴露白名单操作；容器规格全部由服务端按配置构造，不接受模型传入的镜像、
//! 挂载、特权参数。

use std::collections::HashMap;
use std::path::Path;

use async_trait::async_trait;
use bollard::Docker;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{
    ContainerCreateBody, ContainerSummaryStateEnum, ExecInspectResponse, HostConfig,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, ImportImageOptionsBuilder,
    InspectContainerOptions, InspectImageOptions, ListContainersOptionsBuilder,
    RemoveContainerOptionsBuilder, StartContainerOptions, StopContainerOptionsBuilder,
};
use futures::StreamExt;

use super::{
    BackendError, ContainerBackend, ContainerInfo, ContainerSpec, ExecHandle, ImageAction,
    WORKSPACE_MOUNT, archive_exists, decide_image_action,
};
use crate::tenant::{LABEL_MANAGED, LABEL_SPEC, LABEL_TENANT, MANAGED_VALUE};

/// bollard 把超时秒数交给 `tokio::time::timeout` 控每个请求；到期时刻无法
/// 表示的 `u64::MAX` 秒在 tokio 里等于没有超时。
const NO_TIMEOUT_SECS: u64 = u64::MAX;

/// bollard 的超时参数：配置里的 0 表示不限。
fn bollard_timeout(timeout_secs: u64) -> u64 {
    if timeout_secs == 0 {
        NO_TIMEOUT_SECS
    } else {
        timeout_secs
    }
}

/// 容器内杀掉进程组的脚本。
///
/// `$1` 是 wrapper 记录的 pid 文件（shell 进程是 setsid 的会话首进程，pid 即
/// pgid）；先 TERM 整组，等待片刻后 KILL，失败不影响调用方。
///
/// wrapper 刚启动时可能还没写 pid 文件（特别是取消正好落在 start_exec 里），
/// 所以读 pid 文件做有限重试：短间隔、有限次，最多等约 1 秒；仍读不到就放弃，
/// 不无限循环，也不让 kill 调用永久挂起。
const KILL_SCRIPT: &str = r#"p=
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

/// 用 bollard 连接 rootless Podman。
pub struct PodmanBackend {
    docker: Docker,
    socket: String,
}

impl PodmanBackend {
    /// 连接配置指定的 Unix 域套接字，并协商 API 版本。
    ///
    /// `timeout_secs` 为 0 表示不设请求超时。
    pub async fn connect(socket: &str, timeout_secs: u64) -> Result<Self, BackendError> {
        let socket = socket.trim().to_string();
        let docker = Docker::connect_with_unix(
            &socket,
            bollard_timeout(timeout_secs),
            bollard::API_DEFAULT_VERSION,
        )
        .map_err(|error| match &error {
            bollard::errors::Error::SocketNotFoundError(path) => BackendError::Connect {
                socket: socket.clone(),
                message: format!("套接字文件不存在: {path}"),
            },
            other => BackendError::Connect {
                socket: socket.clone(),
                message: other.to_string(),
            },
        })?;
        let docker = docker
            .negotiate_version()
            .await
            .map_err(|error| BackendError::Connect {
                socket: socket.clone(),
                message: format!("协商 API 版本失败: {error}"),
            })?;
        Ok(Self { docker, socket })
    }

    /// 已连接的套接字字符串。
    pub fn socket(&self) -> &str {
        &self.socket
    }

    async fn start_container(&self, name: &str) -> Result<(), BackendError> {
        match self
            .docker
            .start_container(name, None::<StartContainerOptions>)
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if is_not_found(&error) => {
                Err(BackendError::ContainerNotFound(name.to_string()))
            }
            Err(error) => Err(BackendError::runtime("启动容器", error)),
        }
    }

    /// 确保本地有镜像：本地已有 → 归档导入 → 允许时拉取 → 报错。
    ///
    /// 归档存在但导入失败时直接报错，不静默回退到网络拉取（即使
    /// `allow_pull` 为真）：配置了归档即明确不访问网络，导入失败应暴露。
    async fn ensure_image(
        &self,
        image: &str,
        archive: Option<&Path>,
        allow_pull: bool,
    ) -> Result<(), BackendError> {
        match self
            .docker
            .inspect_image(image, None::<InspectImageOptions>)
            .await
        {
            Ok(_) => return Ok(()),
            Err(error) if is_not_found(&error) => {}
            Err(error) => return Err(BackendError::runtime("检查镜像", error)),
        }
        let archive_exists = archive_exists(archive).await;
        match decide_image_action(false, archive_exists, allow_pull) {
            ImageAction::Present => Ok(()),
            ImageAction::ImportArchive => match archive {
                Some(path) => self.import_image(image, path).await,
                None => Err(BackendError::ImageMissing {
                    image: image.to_string(),
                }),
            },
            ImageAction::Pull => self.pull_image(image).await,
            ImageAction::Missing => Err(BackendError::ImageMissing {
                image: image.to_string(),
            }),
        }
    }

    /// 从归档拉取镜像。
    async fn pull_image(&self, image: &str) -> Result<(), BackendError> {
        let options = CreateImageOptionsBuilder::default()
            .from_image(image)
            .build();
        let stream = self.docker.create_image(Some(options), None, None);
        futures::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            item.map_err(|error| BackendError::runtime("拉取镜像", error))?;
        }
        Ok(())
    }

    fn map_exec_error(
        &self,
        container: &str,
        context: &str,
        error: bollard::errors::Error,
    ) -> BackendError {
        if is_not_found(&error) {
            BackendError::ContainerNotFound(container.to_string())
        } else {
            BackendError::runtime(context, error)
        }
    }

    /// 启动后用 inspect 确认容器确实在运行；不 running 或不存在给明确错误。
    async fn confirm_running(&self, name: &str) -> Result<ContainerInfo, BackendError> {
        match self.inspect_container(name).await? {
            Some(info) if info.running => Ok(info),
            Some(_) => Err(BackendError::Runtime(format!(
                "容器 {name} 启动后未处于运行状态"
            ))),
            None => Err(BackendError::ContainerNotFound(name.to_string())),
        }
    }
}

/// 404 表示资源不存在。
fn is_not_found(error: &bollard::errors::Error) -> bool {
    matches!(
        error,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

/// 304 表示容器已经停止。
fn is_already_stopped(error: &bollard::errors::Error) -> bool {
    matches!(
        error,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 304,
            ..
        }
    )
}

/// 按规格构造容器创建参数（纯函数，便于单测安全默认）。
pub fn build_create_body(spec: &ContainerSpec) -> ContainerCreateBody {
    let mount_options = if spec.selinux_relabel { "rw,Z" } else { "rw" };
    let bind = format!(
        "{}:{WORKSPACE_MOUNT}:{mount_options}",
        spec.workspace_host.display()
    );
    let mut tmpfs = HashMap::new();
    tmpfs.insert("/tmp".to_string(), "rw,noexec,nosuid,nodev".to_string());
    tmpfs.insert("/run".to_string(), "rw,nosuid,nodev".to_string());

    let host_config = HostConfig {
        readonly_rootfs: Some(spec.read_only_root),
        network_mode: Some(spec.network_mode.clone()),
        cap_drop: Some(vec!["ALL".to_string()]),
        security_opt: Some(vec!["no-new-privileges".to_string()]),
        privileged: Some(false),
        userns_mode: Some("keep-id".to_string()),
        binds: Some(vec![bind]),
        tmpfs: Some(tmpfs),
        ..Default::default()
    };

    ContainerCreateBody {
        image: Some(spec.image.clone()),
        cmd: Some(spec.keepalive_cmd.clone()),
        user: Some(spec.user.clone()),
        working_dir: Some(WORKSPACE_MOUNT.to_string()),
        labels: Some(spec.labels.clone()),
        host_config: Some(host_config),
        ..Default::default()
    }
}

#[async_trait]
impl ContainerBackend for PodmanBackend {
    async fn ensure_container(&self, spec: &ContainerSpec) -> Result<ContainerInfo, BackendError> {
        let mut replace_existing = false;
        if let Some(existing) = self.inspect_container(&spec.name).await? {
            let managed =
                existing.labels.get(LABEL_MANAGED).map(String::as_str) == Some(MANAGED_VALUE);
            if !managed {
                return Err(BackendError::Runtime(format!(
                    "容器名 {} 已被非 boxes 容器占用，拒绝接管或删除",
                    spec.name
                )));
            }
            let same_tenant =
                existing.labels.get(LABEL_TENANT).map(String::as_str) == Some(spec.tenant.as_str());
            let same_spec = existing.labels.get(LABEL_SPEC).map(String::as_str)
                == Some(spec.fingerprint.as_str());
            if same_tenant && same_spec {
                if !existing.running {
                    self.start_container(&spec.name).await?;
                }
                return self.confirm_running(&spec.name).await;
            }
            // 同名容器是旧的 boxes 规格（例如镜像或限制变了）：重建容器，
            // 保留宿主工作目录里的数据。先确保镜像可用再删旧容器，拉取失败时
            // 旧容器还在，不会把租户搞成既没旧容器也没新镜像。
            replace_existing = true;
        }

        self.ensure_image(&spec.image, spec.image_archive.as_deref(), spec.allow_pull)
            .await?;
        if replace_existing {
            self.remove_container(&spec.name).await?;
        }
        let body = build_create_body(spec);
        let options = CreateContainerOptionsBuilder::default()
            .name(&spec.name)
            .build();
        self.docker
            .create_container(Some(options), body)
            .await
            .map_err(|error| BackendError::runtime("创建容器", error))?;
        self.start_container(&spec.name).await?;
        self.confirm_running(&spec.name).await
    }

    async fn import_image(&self, image: &str, archive: &Path) -> Result<(), BackendError> {
        let archive_text = archive.display().to_string();
        let import_error = |message: String| BackendError::ImageImport {
            image: image.to_string(),
            archive: archive_text.clone(),
            message,
        };
        let file = tokio::fs::File::open(archive)
            .await
            .map_err(|error| import_error(format!("打开归档文件失败: {error}")))?;
        // 归档可能很大，用 ReaderStream 逐块喂给 bollard，不把整个文件读进内存。
        // 请求超时与取消沿用连接时的 podman_timeout_secs 与任务取消。
        let body = bollard::body_try_stream(tokio_util::io::ReaderStream::new(file));
        let options = ImportImageOptionsBuilder::default().build();
        let response = self.docker.import_image(options, body, None);
        futures::pin_mut!(response);
        while let Some(item) = response.next().await {
            item.map_err(|error| import_error(format!("上传归档失败: {error}")))?;
        }
        // 上传成功不代表归档里一定有目标镜像：再 inspect 确认一次。
        match self
            .docker
            .inspect_image(image, None::<InspectImageOptions>)
            .await
        {
            Ok(_) => Ok(()),
            Err(error) => Err(import_error(format!(
                "归档已处理但本地仍找不到镜像 `{image}`: {error}"
            ))),
        }
    }

    async fn inspect_container(&self, name: &str) -> Result<Option<ContainerInfo>, BackendError> {
        match self
            .docker
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
        {
            Ok(response) => {
                let labels = response
                    .config
                    .and_then(|config| config.labels)
                    .unwrap_or_default();
                let running = response
                    .state
                    .and_then(|state| state.running)
                    .unwrap_or(false);
                let name = response
                    .name
                    .map(|name| name.trim_start_matches('/').to_string())
                    .unwrap_or_else(|| name.to_string());
                Ok(Some(ContainerInfo {
                    name,
                    id: response.id.unwrap_or_default(),
                    running,
                    labels,
                }))
            }
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(BackendError::runtime("查看容器", error)),
        }
    }

    async fn list_managed_containers(&self) -> Result<Vec<ContainerInfo>, BackendError> {
        let mut filters: HashMap<String, Vec<String>> = HashMap::new();
        filters.insert(
            "label".to_string(),
            vec![format!("{LABEL_MANAGED}={MANAGED_VALUE}")],
        );
        let options = ListContainersOptionsBuilder::default()
            .all(true)
            .filters(&filters)
            .build();
        let summaries = self
            .docker
            .list_containers(Some(options))
            .await
            .map_err(|error| BackendError::runtime("列出容器", error))?;
        let mut result = Vec::with_capacity(summaries.len());
        for summary in summaries {
            let name = summary
                .names
                .and_then(|names| names.into_iter().next())
                .map(|name| name.trim_start_matches('/').to_string())
                .unwrap_or_default();
            let running = matches!(summary.state, Some(ContainerSummaryStateEnum::RUNNING));
            result.push(ContainerInfo {
                name,
                id: summary.id.unwrap_or_default(),
                running,
                labels: summary.labels.unwrap_or_default(),
            });
        }
        Ok(result)
    }

    async fn stop_container(&self, name: &str) -> Result<(), BackendError> {
        let options = StopContainerOptionsBuilder::default().t(5).build();
        match self.docker.stop_container(name, Some(options)).await {
            Ok(_) => Ok(()),
            // 容器不存在、或已经停止（304）都视为停止成功，保证重试不会卡住。
            Err(error) if is_not_found(&error) || is_already_stopped(&error) => Ok(()),
            Err(error) => Err(BackendError::runtime("停止容器", error)),
        }
    }

    async fn remove_container(&self, name: &str) -> Result<(), BackendError> {
        let options = RemoveContainerOptionsBuilder::default()
            .force(true)
            .v(false)
            .build();
        match self.docker.remove_container(name, Some(options)).await {
            Ok(()) => Ok(()),
            Err(error) if is_not_found(&error) => Ok(()),
            Err(error) => Err(BackendError::runtime("删除容器", error)),
        }
    }

    async fn start_exec(
        &self,
        container: &str,
        options: CreateExecOptions<String>,
    ) -> Result<ExecHandle, BackendError> {
        let tty = options.tty.unwrap_or(false);
        let exec = self
            .docker
            .create_exec(container, options)
            .await
            .map_err(|error| self.map_exec_error(container, "创建 exec", error))?;
        let started = self
            .docker
            .start_exec(
                &exec.id,
                Some(StartExecOptions {
                    detach: false,
                    tty,
                    output_capacity: None,
                }),
            )
            .await
            .map_err(|error| self.map_exec_error(container, "启动 exec", error))?;
        if matches!(started, StartExecResults::Detached) {
            return Err(BackendError::Runtime(
                "exec 意外地以 detach 模式启动".to_string(),
            ));
        }
        Ok(ExecHandle {
            exec_id: exec.id,
            results: started,
        })
    }

    async fn inspect_exec(&self, exec_id: &str) -> Result<ExecInspectResponse, BackendError> {
        match self.docker.inspect_exec(exec_id).await {
            Ok(response) => Ok(response),
            Err(error) if is_not_found(&error) => Ok(ExecInspectResponse::default()),
            Err(error) => Err(BackendError::runtime("查看 exec 状态", error)),
        }
    }

    async fn kill_process_group(
        &self,
        container: &str,
        pid_file: &str,
    ) -> Result<(), BackendError> {
        let options = CreateExecOptions::<String> {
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
        };
        let ExecHandle { results, .. } = match self.start_exec(container, options).await {
            Ok(handle) => handle,
            Err(BackendError::ContainerNotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        let StartExecResults::Attached { mut output, .. } = results else {
            return Ok(());
        };
        while let Some(item) = output.next().await {
            item.map_err(|error| BackendError::runtime("读取 kill 输出", error))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec() -> ContainerSpec {
        let mut labels = HashMap::new();
        labels.insert(LABEL_MANAGED.to_string(), MANAGED_VALUE.to_string());
        labels.insert(LABEL_TENANT.to_string(), "alice".to_string());
        labels.insert(LABEL_SPEC.to_string(), "fp123".to_string());
        ContainerSpec {
            tenant: "alice".to_string(),
            name: "boxes-alice".to_string(),
            image: "docker.io/library/debian:12-slim".to_string(),
            workspace_host: std::path::PathBuf::from("/home/u/.agents/boxes/workspaces/alice"),
            allow_pull: false,
            image_archive: None,
            read_only_root: true,
            network_mode: "none".to_string(),
            selinux_relabel: true,
            user: "1000:1000".to_string(),
            keepalive_cmd: vec!["sleep".to_string(), "infinity".to_string()],
            fingerprint: "fp123".to_string(),
            labels,
        }
    }

    #[test]
    fn 超时配置_0_表示不限() {
        assert_eq!(bollard_timeout(0), u64::MAX);
        assert_eq!(bollard_timeout(30), 30);
    }

    #[tokio::test]
    async fn 不限超时的请求不会被_tokio_打断() {
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(bollard_timeout(0)), async {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                "done"
            })
            .await;
        assert_eq!(outcome.unwrap(), "done");
    }

    #[test]
    fn 容器规格默认安全() {
        let body = build_create_body(&sample_spec());
        assert_eq!(
            body.image.as_deref(),
            Some("docker.io/library/debian:12-slim")
        );
        assert_eq!(body.user.as_deref(), Some("1000:1000"));
        assert_eq!(body.working_dir.as_deref(), Some("/workspace"));
        assert_eq!(
            body.cmd,
            Some(vec!["sleep".to_string(), "infinity".to_string()])
        );
        let labels = body.labels.unwrap();
        assert_eq!(labels.get(LABEL_TENANT).map(String::as_str), Some("alice"));
        assert_eq!(labels.get(LABEL_SPEC).map(String::as_str), Some("fp123"));

        let host = body.host_config.unwrap();
        assert_eq!(host.readonly_rootfs, Some(true));
        assert_eq!(host.cap_drop, Some(vec!["ALL".to_string()]));
        let security_opt = host.security_opt.unwrap();
        assert!(security_opt.iter().any(|opt| opt == "no-new-privileges"));
        assert!(!security_opt.iter().any(|opt| opt.contains("unconfined")));
        assert_eq!(host.privileged, Some(false));
        assert_eq!(host.userns_mode.as_deref(), Some("keep-id"));
        assert_eq!(host.network_mode.as_deref(), Some("none"));
        // 不给容器设资源配额：沙盒容器共享系统内存与 CPU。
        assert_eq!(host.memory, None);
        assert_eq!(host.nano_cpus, None);
        assert_eq!(host.pids_limit, None);
        assert_eq!(host.ulimits, None);

        let binds = host.binds.unwrap();
        assert_eq!(binds.len(), 1);
        assert_eq!(
            binds[0],
            "/home/u/.agents/boxes/workspaces/alice:/workspace:rw,Z"
        );
        // 绝不把 Podman socket 或宿主根挂进容器。
        assert!(!binds.iter().any(|bind| bind.contains("podman.sock")));
        assert!(!binds.iter().any(|bind| bind.contains(":/:/")));

        let tmpfs = host.tmpfs.unwrap();
        let tmp = tmpfs.get("/tmp").unwrap();
        assert!(tmp.contains("noexec"));
        assert!(tmp.contains("nosuid"));
        assert!(tmp.contains("nodev"));
        assert!(!tmp.contains("size="));
        assert!(tmpfs.contains_key("/run"));
    }

    #[test]
    fn 容器规格可配置项生效且仍无特权() {
        let mut spec = sample_spec();
        spec.read_only_root = false;
        spec.selinux_relabel = false;
        spec.network_mode = "boxes-net".to_string();
        let body = build_create_body(&spec);
        let host = body.host_config.unwrap();
        assert_eq!(host.readonly_rootfs, Some(false));
        assert_eq!(host.network_mode.as_deref(), Some("boxes-net"));
        let binds = host.binds.unwrap();
        assert_eq!(
            binds[0],
            "/home/u/.agents/boxes/workspaces/alice:/workspace:rw"
        );
        assert_eq!(host.privileged, Some(false));
        assert_eq!(host.cap_drop, Some(vec!["ALL".to_string()]));
        assert_eq!(
            host.security_opt,
            Some(vec!["no-new-privileges".to_string()])
        );
    }

    /// 杀掉进程组脚本：pid 文件晚于 kill 调用出现时会有限重试，不会立刻静默
    /// 退出。用假 pid（999999 不存在）验证脚本等到文件出现、合法退出且不真杀进程。
    #[test]
    fn 杀进程组脚本对_pid_文件有限重试() {
        let dir = crate::test_util::TempDir::new("kill-script");
        let pid_file = dir.0.join("pid");
        let writer_path = pid_file.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            std::fs::write(writer_path, "999999").unwrap();
        });
        let start = std::time::Instant::now();
        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(KILL_SCRIPT)
            .arg("boxes")
            .arg(&pid_file)
            .status()
            .expect("运行 KILL_SCRIPT 失败");
        writer.join().unwrap();
        assert!(status.success(), "脚本应正常退出: {status}");
        assert!(
            start.elapsed() >= std::time::Duration::from_millis(120),
            "脚本应等待 pid 文件出现，实际耗时 {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn 真实_podman_端到端() {
        if std::env::var("IRIS_BOXES_TEST_PODMAN").ok().as_deref() != Some("1") {
            eprintln!("跳过真实 Podman 测试：设置 IRIS_BOXES_TEST_PODMAN=1 后运行");
            return;
        }
        use std::sync::Arc;

        use crate::backend::ContainerBackend;
        use crate::config::{Config, default_podman_socket};
        use crate::fs::{self, ReadArgs, ReadEncoding, WriteArgs, WriteEncoding};
        use crate::service::Service;
        use crate::shell::{self, ShellAction, ShellArgs, ShellMode};
        use crate::tenant::container_name;
        use crate::test_util::TempDir;

        let dir = TempDir::new("podman-it");
        let socket = std::env::var("IRIS_BOXES_TEST_PODMAN_SOCKET")
            .or_else(|_| std::env::var("IRIS_BOXES__PODMAN_SOCKET"))
            .unwrap_or_else(|_| default_podman_socket());
        let image = std::env::var("IRIS_BOXES_TEST_IMAGE")
            .unwrap_or_else(|_| "docker.io/library/debian:12-slim".to_string());
        let allow_image_pull =
            std::env::var("IRIS_BOXES_TEST_ALLOW_PULL").ok().as_deref() == Some("1");
        let config = Config {
            podman_socket: socket,
            image,
            allow_image_pull,
            workspace_root: dir.0.join("workspaces").to_string_lossy().into_owned(),
            socket_path: dir.0.join("boxes.sock").to_string_lossy().into_owned(),
            idle_ttl_secs: 60,
            ..Config::default()
        };
        config.validate().unwrap();
        let backend = Arc::new(
            PodmanBackend::connect(config.podman_socket(), config.podman_timeout_secs)
                .await
                .expect("连接 rootless Podman 失败：请先启用 podman.socket 并预载镜像"),
        );
        let service = Service::new(config, backend.clone()).unwrap();
        let tenant = format!("it-{}", std::process::id());
        let state = service.ensure_ready(&tenant).await.unwrap();

        let shell_args = |action| ShellArgs {
            action,
            command: None,
            mode: ShellMode::Foreground,
            session: None,
            timeout_secs: Some(30),
            input: None,
            raw: false,
            lines: None,
        };

        let mut request = shell_args(ShellAction::Run);
        request.command = Some("echo boxes-it".to_string());
        let text = shell::execute(&service, &state, request).await.unwrap();
        assert!(text.contains("boxes-it"), "实际: {text}");
        assert!(text.contains("退出码: 0"), "实际: {text}");

        let mut request = shell_args(ShellAction::Run);
        request.mode = ShellMode::Background;
        request.command = Some("printf 'bg-ready\\n'; sleep 30".to_string());
        request.session = Some("it".to_string());
        let reply = shell::execute(&service, &state, request).await.unwrap();
        assert!(reply.contains("会话 it"), "实际: {reply}");
        let mut output = String::new();
        for _ in 0..100 {
            let mut request = shell_args(ShellAction::Output);
            request.session = Some("it".to_string());
            request.lines = Some(50);
            output = shell::execute(&service, &state, request).await.unwrap();
            if output.contains("bg-ready") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(output.contains("bg-ready"), "实际: {output}");
        let mut kill = shell_args(ShellAction::Kill);
        kill.session = Some("it".to_string());
        shell::execute(&service, &state, kill).await.unwrap();

        fs::write(
            &state,
            WriteArgs {
                path: "it/note.txt".to_string(),
                content: "hello podman".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        let read = fs::read(
            &state,
            ReadArgs {
                path: "it/note.txt".to_string(),
                offset: None,
                limit: None,
                encoding: ReadEncoding::Auto,
            },
        )
        .await
        .unwrap();
        assert!(read.contains("hello podman"), "实际: {read}");

        let _ = backend.remove_container(&container_name(&tenant)).await;
        drop(state);
    }
}
