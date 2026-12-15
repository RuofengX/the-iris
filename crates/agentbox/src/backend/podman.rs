//! bollard 实现的 rootless Podman 后端。
//!
//! 仅暴露白名单操作；容器规格全部由服务端按配置构造，不接受模型传入的镜像、
//! 挂载、特权参数。

use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;

use async_trait::async_trait;
use bollard::Docker;
use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{
    ContainerCreateBody, ContainerSummaryStateEnum, HostConfig, ResourcesUlimits,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectContainerOptions,
    InspectImageOptions, ListContainersOptionsBuilder, RemoveContainerOptionsBuilder,
    StartContainerOptions, StopContainerOptionsBuilder,
};
use futures::StreamExt;

use super::{
    BackendError, ContainerBackend, ContainerInfo, ContainerSpec, DirEntry, ExecChunk, ExecHandle,
    ExecRequest, ExecStatus, FileRead, FileStat, WORKSPACE_MOUNT, host_create_dir_all,
    host_list_dir, host_read_file, host_remove_path, host_stat_path, host_write_file,
};
use crate::tenant::{LABEL_MANAGED, LABEL_SPEC, LABEL_TENANT, MANAGED_VALUE};

/// bollard 连接 Podman API 的超时，秒。
const CONNECT_TIMEOUT_SECS: u64 = 120;

/// 容器内杀掉进程组的脚本。
///
/// `$1` 是 wrapper 记录的 pid 文件（shell 进程是 setsid 的会话首进程，pid 即
/// pgid）；先 TERM 整组，等待片刻后 KILL，失败不影响调用方。
const KILL_SCRIPT: &str = r#"p=$(cat "$1" 2>/dev/null) || exit 0
case "$p" in *[!0-9]*|'') exit 0;; esac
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
    pub async fn connect(socket: &str) -> Result<Self, BackendError> {
        let socket = socket.trim().to_string();
        let docker =
            Docker::connect_with_unix(&socket, CONNECT_TIMEOUT_SECS, bollard::API_DEFAULT_VERSION)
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

    async fn ensure_image(&self, image: &str, allow_pull: bool) -> Result<(), BackendError> {
        match self
            .docker
            .inspect_image(image, None::<InspectImageOptions>)
            .await
        {
            Ok(_) => return Ok(()),
            Err(error) if is_not_found(&error) => {}
            Err(error) => return Err(BackendError::runtime("检查镜像", error)),
        }
        if !allow_pull {
            return Err(BackendError::ImageMissing {
                image: image.to_string(),
            });
        }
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

/// 按规格构造容器创建参数（纯函数，便于单测安全默认）。
pub fn build_create_body(spec: &ContainerSpec) -> ContainerCreateBody {
    let mount_options = if spec.selinux_relabel { "rw,Z" } else { "rw" };
    let bind = format!(
        "{}:{WORKSPACE_MOUNT}:{mount_options}",
        spec.workspace_host.display()
    );
    let mut tmpfs = HashMap::new();
    tmpfs.insert(
        "/tmp".to_string(),
        format!("rw,noexec,nosuid,nodev,size={}m", spec.tmpfs_size_mb),
    );
    tmpfs.insert(
        "/run".to_string(),
        format!("rw,nosuid,nodev,size={}m", spec.tmpfs_size_mb),
    );

    let host_config = HostConfig {
        readonly_rootfs: Some(spec.read_only_root),
        network_mode: Some(spec.network_mode.clone()),
        cap_drop: Some(vec!["ALL".to_string()]),
        security_opt: Some(vec!["no-new-privileges".to_string()]),
        privileged: Some(false),
        userns_mode: Some("keep-id".to_string()),
        binds: Some(vec![bind]),
        tmpfs: Some(tmpfs),
        memory: Some((spec.limits.memory_mb.saturating_mul(1024 * 1024)) as i64),
        nano_cpus: Some((spec.limits.cpus * 1_000_000_000.0).round() as i64),
        pids_limit: Some(spec.limits.pids_limit as i64),
        ulimits: Some(vec![ResourcesUlimits {
            name: Some("nofile".to_string()),
            soft: Some(spec.limits.nofile as i64),
            hard: Some(spec.limits.nofile as i64),
        }]),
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
        if let Some(existing) = self.inspect_container(&spec.name).await? {
            let managed =
                existing.labels.get(LABEL_MANAGED).map(String::as_str) == Some(MANAGED_VALUE);
            if !managed {
                return Err(BackendError::Runtime(format!(
                    "容器名 {} 已被非 agentbox 容器占用，拒绝接管或删除",
                    spec.name
                )));
            }
            let same_tenant =
                existing.labels.get(LABEL_TENANT).map(String::as_str) == Some(spec.tenant.as_str());
            let same_spec = existing.labels.get(LABEL_SPEC).map(String::as_str)
                == Some(spec.fingerprint.as_str());
            if same_tenant && same_spec {
                if existing.running {
                    return Ok(existing);
                }
                self.start_container(&spec.name).await?;
                return Ok(ContainerInfo {
                    running: true,
                    ..existing
                });
            }
            // 同名容器是旧的 agentbox 规格（例如镜像或限制变了）：重建容器，
            // 保留宿主工作目录里的数据。
            self.remove_container(&spec.name).await?;
        }

        self.ensure_image(&spec.image, spec.allow_pull).await?;
        let body = build_create_body(spec);
        let options = CreateContainerOptionsBuilder::default()
            .name(&spec.name)
            .build();
        let created = self
            .docker
            .create_container(Some(options), body)
            .await
            .map_err(|error| BackendError::runtime("创建容器", error))?;
        self.start_container(&spec.name).await?;
        Ok(ContainerInfo {
            name: spec.name.clone(),
            id: created.id,
            running: true,
            labels: spec.labels.clone(),
        })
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
            Err(error) if is_not_found(&error) => Ok(()),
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
        request: ExecRequest,
    ) -> Result<ExecHandle, BackendError> {
        let options = CreateExecOptions::<String> {
            attach_stdin: Some(request.stdin),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            tty: Some(request.tty),
            detach_keys: None,
            env: if request.env.is_empty() {
                None
            } else {
                Some(request.env)
            },
            cmd: Some(request.cmd),
            privileged: Some(false),
            user: None,
            working_dir: request.working_dir,
        };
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
                    tty: request.tty,
                    output_capacity: None,
                }),
            )
            .await
            .map_err(|error| self.map_exec_error(container, "启动 exec", error))?;
        match started {
            StartExecResults::Attached { output, input } => {
                let mapped = output.map(|item| match item {
                    Ok(LogOutput::StdOut { message })
                    | Ok(LogOutput::Console { message })
                    | Ok(LogOutput::StdIn { message }) => Ok(ExecChunk::Stdout(message.to_vec())),
                    Ok(LogOutput::StdErr { message }) => Ok(ExecChunk::Stderr(message.to_vec())),
                    Err(error) => Err(BackendError::runtime("读取 exec 输出", error)),
                });
                let input = if request.stdin {
                    Some(input)
                } else {
                    drop(input);
                    None
                };
                let output: Pin<
                    Box<dyn futures::Stream<Item = Result<ExecChunk, BackendError>> + Send>,
                > = Box::pin(mapped);
                Ok(ExecHandle {
                    exec_id: exec.id,
                    output,
                    input,
                })
            }
            StartExecResults::Detached => Err(BackendError::Runtime(
                "exec 意外地以 detach 模式启动".to_string(),
            )),
        }
    }

    async fn inspect_exec(&self, exec_id: &str) -> Result<ExecStatus, BackendError> {
        match self.docker.inspect_exec(exec_id).await {
            Ok(response) => Ok(ExecStatus {
                running: response.running.unwrap_or(false),
                exit_code: response.exit_code,
                pid: response.pid,
            }),
            Err(error) if is_not_found(&error) => Ok(ExecStatus::default()),
            Err(error) => Err(BackendError::runtime("查看 exec 状态", error)),
        }
    }

    async fn kill_process_group(
        &self,
        container: &str,
        pid_file: &str,
    ) -> Result<(), BackendError> {
        let request = ExecRequest {
            cmd: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                KILL_SCRIPT.to_string(),
                "agentbox".to_string(),
                pid_file.to_string(),
            ],
            env: Vec::new(),
            working_dir: Some(WORKSPACE_MOUNT.to_string()),
            stdin: false,
            tty: false,
        };
        let mut handle = match self.start_exec(container, request).await {
            Ok(handle) => handle,
            Err(BackendError::ContainerNotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        while let Some(item) = handle.output.next().await {
            item?;
        }
        Ok(())
    }

    async fn read_file(&self, path: &Path, max_bytes: usize) -> Result<FileRead, BackendError> {
        host_read_file(path, max_bytes).await
    }

    async fn write_file(&self, path: &Path, data: &[u8]) -> Result<(), BackendError> {
        host_write_file(path, data).await
    }

    async fn list_dir(&self, path: &Path) -> Result<Vec<DirEntry>, BackendError> {
        host_list_dir(path).await
    }

    async fn stat_path(&self, path: &Path) -> Result<FileStat, BackendError> {
        host_stat_path(path).await
    }

    async fn create_dir_all(&self, path: &Path) -> Result<(), BackendError> {
        host_create_dir_all(path).await
    }

    async fn remove_path(&self, path: &Path, recursive: bool) -> Result<(), BackendError> {
        host_remove_path(path, recursive).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Limits;

    fn sample_spec() -> ContainerSpec {
        let mut labels = HashMap::new();
        labels.insert(LABEL_MANAGED.to_string(), MANAGED_VALUE.to_string());
        labels.insert(LABEL_TENANT.to_string(), "alice".to_string());
        labels.insert(LABEL_SPEC.to_string(), "fp123".to_string());
        ContainerSpec {
            tenant: "alice".to_string(),
            name: "agentbox-alice".to_string(),
            image: "docker.io/library/debian:12-slim".to_string(),
            workspace_host: std::path::PathBuf::from("/home/u/.agents/agentbox/workspaces/alice"),
            allow_pull: false,
            read_only_root: true,
            network_mode: "none".to_string(),
            selinux_relabel: true,
            tmpfs_size_mb: 64,
            limits: Limits::default(),
            user: "1000:1000".to_string(),
            keepalive_cmd: vec!["sleep".to_string(), "infinity".to_string()],
            fingerprint: "fp123".to_string(),
            labels,
        }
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
        assert_eq!(host.memory, Some(512 * 1024 * 1024));
        assert_eq!(host.pids_limit, Some(128));
        assert_eq!(host.nano_cpus, Some(1_000_000_000));
        let ulimits = host.ulimits.unwrap();
        assert_eq!(ulimits[0].name.as_deref(), Some("nofile"));
        assert_eq!(ulimits[0].soft, Some(1024));
        assert_eq!(ulimits[0].hard, Some(1024));

        let binds = host.binds.unwrap();
        assert_eq!(binds.len(), 1);
        assert_eq!(
            binds[0],
            "/home/u/.agents/agentbox/workspaces/alice:/workspace:rw,Z"
        );
        // 绝不把 Podman socket 或宿主根挂进容器。
        assert!(!binds.iter().any(|bind| bind.contains("podman.sock")));
        assert!(!binds.iter().any(|bind| bind.contains(":/:/")));

        let tmpfs = host.tmpfs.unwrap();
        let tmp = tmpfs.get("/tmp").unwrap();
        assert!(tmp.contains("noexec"));
        assert!(tmp.contains("nosuid"));
        assert!(tmp.contains("nodev"));
        assert!(tmp.contains("size=64m"));
        assert!(tmpfs.contains_key("/run"));
    }

    #[test]
    fn 容器规格可配置项生效且仍无特权() {
        let mut spec = sample_spec();
        spec.read_only_root = false;
        spec.selinux_relabel = false;
        spec.network_mode = "agentbox-net".to_string();
        spec.limits.cpus = 0.5;
        let body = build_create_body(&spec);
        let host = body.host_config.unwrap();
        assert_eq!(host.readonly_rootfs, Some(false));
        assert_eq!(host.network_mode.as_deref(), Some("agentbox-net"));
        assert_eq!(host.nano_cpus, Some(500_000_000));
        let binds = host.binds.unwrap();
        assert_eq!(
            binds[0],
            "/home/u/.agents/agentbox/workspaces/alice:/workspace:rw"
        );
        assert_eq!(host.privileged, Some(false));
        assert_eq!(host.cap_drop, Some(vec!["ALL".to_string()]));
        assert_eq!(
            host.security_opt,
            Some(vec!["no-new-privileges".to_string()])
        );
    }

    #[tokio::test]
    #[ignore = "需要本机 rootless Podman socket 与本地镜像；用法见 crates/agentbox/README.md"]
    async fn 真实_podman_端到端() {
        use std::sync::Arc;

        use crate::backend::ContainerBackend;
        use crate::config::{Config, default_podman_socket};
        use crate::fs::{self, ReadArgs, ReadEncoding, WriteArgs, WriteEncoding};
        use crate::service::Service;
        use crate::shell::{self, ShellAction, ShellArgs, ShellMode};
        use crate::tenant::container_name;
        use crate::test_util::TempDir;

        let dir = TempDir::new("podman-it");
        let socket = std::env::var("AGENTBOX_TEST_PODMAN_SOCKET")
            .unwrap_or_else(|_| default_podman_socket());
        let image = std::env::var("AGENTBOX_TEST_IMAGE")
            .unwrap_or_else(|_| "docker.io/library/debian:12-slim".to_string());
        let config = Config {
            podman_socket: socket,
            image,
            allow_image_pull: false,
            workspace_root: dir.0.join("workspaces").to_string_lossy().into_owned(),
            socket_path: dir.0.join("agentbox.sock").to_string_lossy().into_owned(),
            idle_ttl_secs: 60,
            ..Config::default()
        };
        config.validate().unwrap();
        let backend = Arc::new(
            PodmanBackend::connect(config.podman_socket())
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
        request.command = Some("echo agentbox-it".to_string());
        let text = shell::execute(&service, &state, request).await.unwrap();
        assert!(text.contains("agentbox-it"), "实际: {text}");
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
            &service,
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
            &service,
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
