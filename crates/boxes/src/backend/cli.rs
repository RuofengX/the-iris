//! 命令行驱动的容器引擎后端：`podman`、`docker`，或带前缀的命令（如
//! `wsl -d iris-app -u iris podman`）。
//!
//! 为什么不复用 bollard：Windows 上 Docker Desktop 走命名管道、WSL 发行版里的
//! podman 走 `wsl -d … podman`，两种都不一定能给出一条本进程能直接打开的套接字；
//! 引擎命令行是用户能直接验证的接线方式。这里只做「把 `ContainerBackend` 的每个
//! 操作翻成一条 CLI 命令并解析其输出」，exec 的分块与退出码仍沿用 bollard 的
//! [`bollard::container::LogOutput`] 与 [`bollard::models::ExecInspectResponse`] 类型，
//! 不另造 chunk/状态枚举；容器规格、镜像顺序与安全默认与 [`super::engine`] 同一套
//! （参数由 [`build_run_args`] 纯函数生成，单测覆盖）。
//!
//! 只暴露白名单操作；参数按「一个参数一个 argv 元素」传给子进程，不拼 shell。

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bollard::container::LogOutput;
use bollard::exec::CreateExecOptions;
use bollard::models::ExecInspectResponse;
use futures::StreamExt as _;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStdin, Command};

use super::{
    BackendError, ContainerBackend, ContainerInfo, ContainerSpec, EngineChoice, EngineKind,
    ExecHandle, ImageAction, WORKSPACE_MOUNT, archive_exists, decide_image_action,
    kill_process_group_options,
};
use crate::tenant::{LABEL_MANAGED, LABEL_SPEC, LABEL_TENANT, MANAGED_VALUE};

/// 通过命令行驱动容器引擎（podman / docker / 可带前缀）。
pub struct CliBackend {
    command: Vec<String>,
    kind: EngineKind,
    timeout: Option<Duration>,
    execs: Arc<Mutex<HashMap<String, CliExec>>>,
    next_exec: AtomicU64,
}

/// 一次 CLI 调用的输出。
#[derive(Debug, Clone)]
struct CliOutput {
    /// 退出码；被信号终止时为 `None`。
    code: Option<i32>,
    /// 标准输出。
    stdout: String,
    /// 标准错误。
    stderr: String,
}

impl CliOutput {
    fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// 给用户看的简短错误文本（优先 stderr，其次 stdout，再退回退出码）。
    fn summary(&self) -> String {
        let stderr = self.stderr.trim();
        if !stderr.is_empty() {
            return stderr.to_string();
        }
        let stdout = self.stdout.trim();
        if !stdout.is_empty() {
            return stdout.to_string();
        }
        match self.code {
            Some(code) => format!("退出码 {}", code),
            None => "被信号终止".to_string(),
        }
    }
}

/// 正在跑或已结束的 exec 子进程。
struct CliExec {
    child: Child,
    running: bool,
    exit_code: Option<i64>,
}

impl CliBackend {
    /// 连接并确认命令可用：跑一次 `<cli> --version`，失败给出带命令文本的错误。
    ///
    /// `timeout_secs` 为 0 表示不设请求超时。
    pub async fn connect(
        command: Vec<String>,
        timeout_secs: u64,
        choice: EngineChoice,
    ) -> Result<Self, BackendError> {
        if command.is_empty() {
            return Err(BackendError::Connect {
                socket: String::new(),
                message: "引擎命令行不能为空（如 podman、docker、wsl -d iris -u iris podman）"
                    .to_string(),
            });
        }
        let timeout = (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs));
        let line = command.join(" ");
        let connect_error = |message: String| BackendError::Connect {
            socket: line.clone(),
            message,
        };
        let output = run_cli(&command, &["--version".to_string()], timeout)
            .await
            .map_err(connect_error)?;
        if !output.success() {
            return Err(connect_error(format!(
                "`{line} --version` 失败：{}",
                output.summary()
            )));
        }
        let detected = infer_engine_kind(&command);
        let kind = match choice {
            EngineChoice::Auto => detected,
            EngineChoice::Podman => EngineKind::Podman,
            EngineChoice::Docker => EngineKind::Docker,
        };
        Ok(Self {
            command,
            kind,
            timeout,
            execs: Arc::new(Mutex::new(HashMap::new())),
            next_exec: AtomicU64::new(1),
        })
    }

    /// 命令行文本（空格拼接），日志与错误信息用。
    pub fn command_line(&self) -> String {
        self.command.join(" ")
    }

    /// 实际使用的引擎种类。
    pub fn kind(&self) -> EngineKind {
        self.kind
    }

    /// 跑一条引擎子命令（`args` 是 `<cli>` 之后的参数）。
    async fn run(&self, args: &[String], context: &str) -> Result<CliOutput, BackendError> {
        run_cli(&self.command, args, self.timeout)
            .await
            .map_err(|message| {
                BackendError::runtime(context, format!("{} {}", self.command_line(), message))
            })
    }

    /// 跑一条引擎子命令，非零退出码直接转成运行时错误。
    async fn run_ok(&self, args: &[String], context: &str) -> Result<CliOutput, BackendError> {
        let output = self.run(args, context).await?;
        if !output.success() {
            return Err(BackendError::runtime(
                context,
                format!(
                    "`{} {}` 失败：{}",
                    self.command_line(),
                    args.join(" "),
                    output.summary()
                ),
            ));
        }
        Ok(output)
    }

    fn locks(&self, context: &str, error: impl std::fmt::Display) -> BackendError {
        BackendError::runtime(context, format!("{}：{error}", self.command_line()))
    }

    /// 启动容器（已停止的容器再 start）。
    async fn start_container(&self, name: &str) -> Result<(), BackendError> {
        let output = self
            .run(&["start".to_string(), name.to_string()], "启动容器")
            .await?;
        if output.success() {
            return Ok(());
        }
        if is_no_such(&output.stderr) {
            return Err(BackendError::ContainerNotFound(name.to_string()));
        }
        Err(BackendError::runtime(
            "启动容器",
            format!(
                "`{} start {name}` 失败：{}",
                self.command_line(),
                output.summary()
            ),
        ))
    }

    /// 确保本地有镜像：本地已有 → 归档导入 → 允许时拉取 → 报错。
    async fn ensure_image(
        &self,
        image: &str,
        archive: Option<&Path>,
        allow_pull: bool,
    ) -> Result<(), BackendError> {
        if self.image_present(image).await? {
            return Ok(());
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
            ImageAction::Pull => {
                self.run_ok(&["pull".to_string(), image.to_string()], "拉取镜像")
                    .await?;
                Ok(())
            }
            ImageAction::Missing => Err(BackendError::ImageMissing {
                image: image.to_string(),
            }),
        }
    }

    /// 本地是否已有该镜像（`image inspect` 的 0/非 0）。
    async fn image_present(&self, image: &str) -> Result<bool, BackendError> {
        let output = self
            .run(
                &[
                    "image".to_string(),
                    "inspect".to_string(),
                    image.to_string(),
                ],
                "检查镜像",
            )
            .await?;
        if output.success() {
            return Ok(true);
        }
        if is_no_such_image(&output.stderr) {
            return Ok(false);
        }
        Err(BackendError::runtime(
            "检查镜像",
            format!(
                "`{} image inspect {image}` 失败：{}",
                self.command_line(),
                output.summary()
            ),
        ))
    }

    /// 启动后用 inspect 确认容器确实在运行。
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

/// 跑一条引擎命令，返回输出；只有程序起不来或超时才返回 `Err`（带命令文本与原因）。
async fn run_cli(
    command: &[String],
    args: &[String],
    timeout: Option<Duration>,
) -> Result<CliOutput, String> {
    let mut process = Command::new(&command[0]);
    process
        .args(&command[1..])
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    no_window(&mut process);
    let child = process
        .spawn()
        .map_err(|error| format!("启动失败：{error}"))?;
    let waiting = async move {
        child
            .wait_with_output()
            .await
            .map_err(|error| format!("等待结束失败：{error}"))
    };
    let output = match timeout {
        Some(limit) => tokio::time::timeout(limit, waiting)
            .await
            .map_err(|_| format!("超时（{} 秒）", limit.as_secs()))??,
        None => waiting.await?,
    };
    Ok(CliOutput {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

#[cfg(windows)]
fn no_window(command: &mut Command) {
    use std::os::windows::process::CommandExt as _;
    // CREATE_NO_WINDOW：不要在桌面应用后面闪黑窗。
    command.creation_flags(0x0800_0000);
}

/// 命令输出的「不存在」判断（docker: `No such object`/`No such container`，
/// podman: `no such container`/`no such object`；大小写不敏感）。
pub fn is_no_such(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("no such object") || lower.contains("no such container")
}

/// 镜像不存在的判断（docker: `No such image`，podman: `no such image`/`image not known`）。
pub fn is_no_such_image(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("no such image") || lower.contains("image not known")
}

/// 按命令行里的程序名推断引擎种类：任一 token 的文件名主干含 `podman` 即 podman，
/// 否则按 Docker（Docker 兼容 API 的基准行为）。
pub fn infer_engine_kind(command: &[String]) -> EngineKind {
    let podman = command.iter().any(|token| {
        Path::new(token)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(|stem| stem.to_ascii_lowercase().contains("podman"))
            .unwrap_or_else(|| token.to_ascii_lowercase().contains("podman"))
    });
    if podman {
        EngineKind::Podman
    } else {
        EngineKind::Docker
    }
}

/// 解析 `inspect` 的 JSON 数组输出成 [`ContainerInfo`]。
///
/// 空数组返回 `Ok(None)`（不存在）；非数组或字段类型不符返回 `Err`。
pub fn parse_inspect_container(json: &str) -> Result<Option<ContainerInfo>, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|error| format!("解析 inspect 输出失败：{error}"))?;
    let list = value
        .as_array()
        .ok_or_else(|| "inspect 输出不是 JSON 数组".to_string())?;
    let Some(first) = list.first() else {
        return Ok(None);
    };
    let id = first["Id"].as_str().unwrap_or("").to_string();
    let name = first["Name"]
        .as_str()
        .unwrap_or("")
        .trim_start_matches('/')
        .to_string();
    let running = first["State"]["Running"].as_bool().unwrap_or(false);
    let mut labels = HashMap::new();
    if let Some(map) = first["Config"]["Labels"].as_object() {
        for (key, value) in map {
            if let Some(value) = value.as_str() {
                labels.insert(key.clone(), value.to_string());
            }
        }
    }
    Ok(Some(ContainerInfo {
        name,
        id,
        running,
        labels,
    }))
}

/// 按容器规格与引擎种类构造 `run -d` 的参数（纯函数，便于单测安全默认）。
///
/// Podman 专属：`--userns=keep-id` 与挂载的 SELinux `:Z` 重标记；Docker 不支持
/// 这两项，省略。标签按键排序，保证同样的规格生成同样的 argv。
pub fn build_run_args(spec: &ContainerSpec, kind: EngineKind) -> Vec<String> {
    let mount_options = match kind {
        EngineKind::Podman if spec.selinux_relabel => "rw,Z",
        _ => "rw",
    };
    let mut args = vec![
        "run".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        spec.name.clone(),
    ];
    if spec.read_only_root {
        args.push("--read-only".to_string());
    }
    args.push("--network".to_string());
    args.push(spec.network_mode.clone());
    args.push("--cap-drop".to_string());
    args.push("ALL".to_string());
    args.push("--security-opt".to_string());
    args.push("no-new-privileges".to_string());
    if kind == EngineKind::Podman {
        args.push("--userns=keep-id".to_string());
    }
    if !spec.user.trim().is_empty() {
        args.push("--user".to_string());
        args.push(spec.user.clone());
    }
    args.push("-v".to_string());
    args.push(format!(
        "{}:{WORKSPACE_MOUNT}:{mount_options}",
        spec.workspace_host.display()
    ));
    args.push("--tmpfs".to_string());
    args.push("/tmp:rw,noexec,nosuid,nodev".to_string());
    args.push("--tmpfs".to_string());
    args.push("/run:rw,nosuid,nodev".to_string());
    let mut labels: Vec<(&String, &String)> = spec.labels.iter().collect();
    labels.sort_by(|left, right| left.0.cmp(right.0));
    for (key, value) in labels {
        args.push("--label".to_string());
        args.push(format!("{key}={value}"));
    }
    args.push("-w".to_string());
    args.push(WORKSPACE_MOUNT.to_string());
    args.push(spec.image.clone());
    args.extend(spec.keepalive_cmd.iter().cloned());
    args
}

/// 把 exec 参数翻成 `exec ... <container> <cmd...>` 的 argv。
pub fn build_exec_args(container: &str, options: &CreateExecOptions<String>) -> Vec<String> {
    let mut args = vec!["exec".to_string()];
    if options.tty.unwrap_or(false) {
        args.push("-t".to_string());
    }
    if options.attach_stdin.unwrap_or(false) {
        args.push("-i".to_string());
    }
    if let Some(dir) = &options.working_dir {
        args.push("-w".to_string());
        args.push(dir.clone());
    }
    if let Some(user) = &options.user {
        args.push("-u".to_string());
        args.push(user.clone());
    }
    for env in options.env.clone().unwrap_or_default() {
        args.push("-e".to_string());
        args.push(env);
    }
    args.push(container.to_string());
    args.extend(options.cmd.clone().unwrap_or_default());
    args
}

#[async_trait]
impl ContainerBackend for CliBackend {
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
            replace_existing = true;
        }

        self.ensure_image(&spec.image, spec.image_archive.as_deref(), spec.allow_pull)
            .await?;
        if replace_existing {
            self.remove_container(&spec.name).await?;
        }
        let args = build_run_args(spec, self.kind);
        self.run_ok(&args, "创建容器").await?;
        self.confirm_running(&spec.name).await
    }

    async fn import_image(&self, image: &str, archive: &Path) -> Result<(), BackendError> {
        let archive_text = archive.display().to_string();
        let import_error = |message: String| BackendError::ImageImport {
            image: image.to_string(),
            archive: archive_text.clone(),
            message,
        };
        self.run(
            &["load".to_string(), "-i".to_string(), archive_text.clone()],
            "导入镜像",
        )
        .await
        .map_err(|error| import_error(error.to_string()))?;
        match self.image_present(image).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(import_error(format!(
                "归档已处理但本地仍找不到镜像 `{image}`"
            ))),
            Err(error) => Err(import_error(error.to_string())),
        }
    }

    async fn inspect_container(&self, name: &str) -> Result<Option<ContainerInfo>, BackendError> {
        let output = self
            .run(
                &[
                    "inspect".to_string(),
                    "--type".to_string(),
                    "container".to_string(),
                    name.to_string(),
                ],
                "查看容器",
            )
            .await?;
        if !output.success() {
            if is_no_such(&output.stderr) {
                return Ok(None);
            }
            return Err(BackendError::runtime(
                "查看容器",
                format!(
                    "`{} inspect --type container {name}` 失败：{}",
                    self.command_line(),
                    output.summary()
                ),
            ));
        }
        parse_inspect_container(&output.stdout)
            .map_err(|message| BackendError::runtime("查看容器", message))
    }

    async fn list_managed_containers(&self) -> Result<Vec<ContainerInfo>, BackendError> {
        let filter = format!("label={LABEL_MANAGED}={MANAGED_VALUE}");
        let output = self
            .run_ok(
                &[
                    "ps".to_string(),
                    "-a".to_string(),
                    "--filter".to_string(),
                    filter,
                    "--format".to_string(),
                    "{{.ID}}".to_string(),
                ],
                "列出容器",
            )
            .await?;
        let mut result = Vec::new();
        for line in output.stdout.lines() {
            let id = line.trim();
            if id.is_empty() {
                continue;
            }
            if let Some(info) = self.inspect_container(id).await? {
                result.push(info);
            }
        }
        Ok(result)
    }

    async fn stop_container(&self, name: &str) -> Result<(), BackendError> {
        let output = self
            .run(
                &[
                    "stop".to_string(),
                    "-t".to_string(),
                    "5".to_string(),
                    name.to_string(),
                ],
                "停止容器",
            )
            .await?;
        if output.success() || is_no_such(&output.stderr) || is_already_stopped(&output.stderr) {
            return Ok(());
        }
        Err(BackendError::runtime(
            "停止容器",
            format!(
                "`{} stop {name}` 失败：{}",
                self.command_line(),
                output.summary()
            ),
        ))
    }

    async fn remove_container(&self, name: &str) -> Result<(), BackendError> {
        let output = self
            .run(
                &["rm".to_string(), "-f".to_string(), name.to_string()],
                "删除容器",
            )
            .await?;
        if output.success() || is_no_such(&output.stderr) {
            return Ok(());
        }
        Err(BackendError::runtime(
            "删除容器",
            format!(
                "`{} rm -f {name}` 失败：{}",
                self.command_line(),
                output.summary()
            ),
        ))
    }

    async fn start_exec(
        &self,
        container: &str,
        options: CreateExecOptions<String>,
    ) -> Result<ExecHandle, BackendError> {
        if options.privileged == Some(true) {
            return Err(BackendError::Runtime(
                "exec 不支持 privileged 模式".to_string(),
            ));
        }
        if self.inspect_container(container).await?.is_none() {
            return Err(BackendError::ContainerNotFound(container.to_string()));
        }
        let wants_stdin = options.attach_stdin.unwrap_or(false);
        let args = build_exec_args(container, &options);
        let mut process = Command::new(&self.command[0]);
        process
            .args(&self.command[1..])
            .args(&args)
            .stdin(if wants_stdin {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        no_window(&mut process);
        let mut child = process
            .spawn()
            .map_err(|error| self.locks("启动 exec", error))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| BackendError::Runtime("子进程没有标准输出管道".to_string()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| BackendError::Runtime("子进程没有标准错误管道".to_string()))?;
        let input: Option<ChildStdin> = child.stdin.take();

        let (sender, receiver) =
            futures::channel::mpsc::unbounded::<Result<LogOutput, BackendError>>();
        let out_sender = sender.clone();
        tokio::spawn(async move {
            read_chunks(stdout, out_sender, |message| LogOutput::StdOut {
                message: message.into(),
            })
            .await;
        });
        let err_sender = sender;
        tokio::spawn(async move {
            read_chunks(stderr, err_sender, |message| LogOutput::StdErr {
                message: message.into(),
            })
            .await;
        });

        let number = self.next_exec.fetch_add(1, Ordering::Relaxed);
        let exec_id = format!("cli-{number}");
        self.execs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                exec_id.clone(),
                CliExec {
                    child,
                    running: true,
                    exit_code: None,
                },
            );
        Ok(ExecHandle {
            exec_id,
            output: Box::pin(receiver),
            input: input.map(|stdin| Box::pin(stdin) as _),
        })
    }

    async fn inspect_exec(&self, exec_id: &str) -> Result<ExecInspectResponse, BackendError> {
        let mut guard = self.execs.lock().unwrap_or_else(|error| error.into_inner());
        let Some(exec) = guard.get_mut(exec_id) else {
            return Err(BackendError::Runtime(format!("exec {exec_id} 不存在")));
        };
        if exec.running {
            match exec.child.try_wait() {
                Ok(Some(status)) => {
                    exec.running = false;
                    exec.exit_code = status.code().map(i64::from);
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(BackendError::runtime(
                        "查看 exec 状态",
                        format!("{}：{error}", self.command_line()),
                    ));
                }
            }
        }
        Ok(ExecInspectResponse {
            running: Some(exec.running),
            exit_code: exec.exit_code,
            ..Default::default()
        })
    }

    async fn kill_process_group(
        &self,
        container: &str,
        pid_file: &str,
    ) -> Result<(), BackendError> {
        let options = kill_process_group_options(pid_file);
        let handle = match self.start_exec(container, options).await {
            Ok(handle) => handle,
            Err(BackendError::ContainerNotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        let mut output = handle.output;
        while let Some(item) = output.next().await {
            item?;
        }
        Ok(())
    }
}

/// 把一条管道按块读出来，转成 [`LogOutput`] 分块塞进通道；出错就报错并结束。
async fn read_chunks<R>(
    mut reader: R,
    sender: futures::channel::mpsc::UnboundedSender<Result<LogOutput, BackendError>>,
    wrap: impl Fn(Vec<u8>) -> LogOutput,
) where
    R: AsyncRead + Unpin,
{
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => return,
            Ok(read) => {
                let chunk = buffer[..read].to_vec();
                if sender.unbounded_send(Ok(wrap(chunk))).is_err() {
                    return;
                }
            }
            Err(error) => {
                let _ = sender.unbounded_send(Err(BackendError::runtime("读取输出", error)));
                return;
            }
        }
    }
}

/// 已经停止（docker `stop` 返回 `is already stopped`）。
fn is_already_stopped(stderr: &str) -> bool {
    stderr.to_ascii_lowercase().contains("already stopped")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tokio::io::AsyncWriteExt as _;

    use super::*;
    use crate::backend::ContainerBackend;
    use crate::test_util::TempDir;

    fn sample_spec() -> ContainerSpec {
        let mut labels = HashMap::new();
        labels.insert(LABEL_MANAGED.to_string(), MANAGED_VALUE.to_string());
        labels.insert(LABEL_TENANT.to_string(), "alice".to_string());
        labels.insert(LABEL_SPEC.to_string(), "fp-1".to_string());
        ContainerSpec {
            tenant: "alice".to_string(),
            name: "boxes-alice".to_string(),
            image: "docker.io/library/debian:12-slim".to_string(),
            workspace_host: PathBuf::from("/home/alice/.agents/boxes/workspaces/alice"),
            allow_pull: false,
            image_archive: None,
            read_only_root: true,
            network_mode: "none".to_string(),
            selinux_relabel: true,
            user: "1000:1000".to_string(),
            keepalive_cmd: vec!["sleep".to_string(), "infinity".to_string()],
            fingerprint: "fp-1".to_string(),
            labels,
        }
    }

    fn has_pair(args: &[String], first: &str, second: &str) -> bool {
        args.windows(2)
            .any(|pair| pair[0] == first && pair[1] == second)
    }

    #[test]
    fn 引擎种类按命令名推断() {
        let command =
            |text: &str| -> Vec<String> { text.split_whitespace().map(str::to_string).collect() };
        assert_eq!(infer_engine_kind(&command("podman")), EngineKind::Podman);
        assert_eq!(
            infer_engine_kind(&command("wsl -d iris -u iris podman")),
            EngineKind::Podman
        );
        assert_eq!(
            infer_engine_kind(&command("/usr/bin/podman-remote")),
            EngineKind::Podman
        );
        assert_eq!(infer_engine_kind(&command("docker")), EngineKind::Docker);
        assert_eq!(
            infer_engine_kind(&command("wsl -d docker-desktop docker.exe")),
            EngineKind::Docker
        );
    }

    #[test]
    fn 不存在的输出判断() {
        assert!(is_no_such("Error: No such object: boxes-alice"));
        assert!(is_no_such(
            "Error response from daemon: No such container: boxes-alice"
        ));
        assert!(is_no_such("no such container"));
        assert!(!is_no_such("permission denied"));
        assert!(is_no_such_image("Error: No such image: foo"));
        assert!(is_no_such_image("image not known"));
        assert!(!is_no_such_image("permission denied"));
        assert!(is_already_stopped(
            "Error response from daemon: container is already stopped"
        ));
    }

    #[test]
    fn inspect_输出解析() {
        let json = r#"[{"Id":"abc123","Name":"/boxes-alice","State":{"Running":true},"Config":{"Labels":{"iris.boxes.managed":"true","iris.boxes.tenant":"alice"}}}]"#;
        let info = parse_inspect_container(json).unwrap().unwrap();
        assert_eq!(info.id, "abc123");
        assert_eq!(info.name, "boxes-alice");
        assert!(info.running);
        assert_eq!(
            info.labels.get(LABEL_TENANT).map(String::as_str),
            Some("alice")
        );
        // 空数组 = 不存在。
        assert_eq!(parse_inspect_container("[]").unwrap(), None);
        // 非数组是解析错。
        assert!(parse_inspect_container("{}").is_err());
        assert!(parse_inspect_container("not json").is_err());
    }

    #[test]
    fn 命令行容器规格默认安全() {
        let spec = sample_spec();
        let args = build_run_args(&spec, EngineKind::Podman);
        assert!(args.iter().any(|arg| arg == "--read-only"));
        assert!(has_pair(&args, "--network", "none"));
        assert!(has_pair(&args, "--cap-drop", "ALL"));
        assert!(has_pair(&args, "--security-opt", "no-new-privileges"));
        assert!(args.iter().any(|arg| arg == "--userns=keep-id"));
        assert!(has_pair(&args, "--user", "1000:1000"));
        assert!(has_pair(
            &args,
            "-v",
            "/home/alice/.agents/boxes/workspaces/alice:/workspace:rw,Z"
        ));
        assert!(has_pair(&args, "--tmpfs", "/tmp:rw,noexec,nosuid,nodev"));
        assert!(has_pair(&args, "--tmpfs", "/run:rw,nosuid,nodev"));
        assert!(has_pair(&args, "-w", "/workspace"));
        // 不含任何特权或额外挂载参数。
        for forbidden in [
            "--privileged",
            "--pid",
            "--ipc",
            "--device",
            "--network=host",
        ] {
            assert!(
                !args.iter().any(|arg| arg == forbidden),
                "不应出现 {forbidden}"
            );
        }
        // 全部标签都在，且按键排序（同样的规格生成同样的 argv）。
        assert!(has_pair(&args, "--label", "iris.boxes.managed=true"));
        assert!(has_pair(&args, "--label", "iris.boxes.spec=fp-1"));
        assert!(has_pair(&args, "--label", "iris.boxes.tenant=alice"));
        let labels: Vec<&String> = args
            .iter()
            .filter(|arg| arg.starts_with("iris.boxes."))
            .collect();
        let mut sorted = labels.clone();
        sorted.sort();
        assert_eq!(labels, sorted);
        // 镜像与保活命令在最后。
        let tail: Vec<&str> = args[args.len() - 3..].iter().map(String::as_str).collect();
        assert_eq!(
            tail,
            vec!["docker.io/library/debian:12-slim", "sleep", "infinity"]
        );
        assert_eq!(args[0], "run");
        assert!(has_pair(&args, "--name", "boxes-alice"));
    }

    #[test]
    fn docker_引擎不用_podman_专属参数() {
        let spec = sample_spec();
        let args = build_run_args(&spec, EngineKind::Docker);
        assert!(!args.iter().any(|arg| arg == "--userns=keep-id"));
        assert!(has_pair(
            &args,
            "-v",
            "/home/alice/.agents/boxes/workspaces/alice:/workspace:rw"
        ));
        // 其余安全默认不变。
        assert!(args.iter().any(|arg| arg == "--read-only"));
        assert!(has_pair(&args, "--cap-drop", "ALL"));
        assert!(has_pair(&args, "--security-opt", "no-new-privileges"));
    }

    #[test]
    fn exec_参数按选项构造() {
        let options = CreateExecOptions::<String> {
            attach_stdin: Some(true),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            tty: Some(false),
            detach_keys: None,
            env: Some(vec!["HOME=/workspace".to_string()]),
            cmd: Some(vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "echo hi".to_string(),
            ]),
            privileged: Some(false),
            user: Some("root".to_string()),
            working_dir: Some("/workspace".to_string()),
        };
        let args = build_exec_args("boxes-alice", &options);
        assert_eq!(
            args,
            vec![
                "exec",
                "-i",
                "-w",
                "/workspace",
                "-u",
                "root",
                "-e",
                "HOME=/workspace",
                "boxes-alice",
                "/bin/sh",
                "-c",
                "echo hi",
            ]
        );
    }

    /// 假引擎脚本：按子命令模拟一个最小容器引擎，状态存在脚本旁边的 `state/` 里。
    const FAKE_CLI: &str = r#"#!/bin/sh
set -e
STATE="$(dirname "$0")/state"
mkdir -p "$STATE/containers" "$STATE/by-name" "$STATE/images"
cmd="$1"; shift
enc() { printf '%s' "$1" | tr '/:' '__'; }
resolve() {
  # 名字或 id 任一能定位到容器 id
  if [ -f "$STATE/by-name/$1" ]; then cat "$STATE/by-name/$1"; return 0; fi
  if [ -d "$STATE/containers/$1" ]; then printf '%s' "$1"; return 0; fi
  return 1
}
case "$cmd" in
  --version) echo "podman version 6.2.1"; exit 0;;
  image)
    sub="$1"; shift
    if [ "$sub" = "inspect" ]; then
      if [ -f "$STATE/images/$(enc "$1")" ]; then echo '[{"Id":"img"}]'; exit 0; fi
      echo "Error: No such image: $1" >&2; exit 125
    fi
    echo "unsupported image $sub" >&2; exit 1;;
  pull)
    touch "$STATE/images/$(enc "$1")"; echo "pulled $1"; exit 0;;
  load)
    # load -i <archive>：归档文件第一行是镜像名
    image=$(head -n 1 "$2")
    touch "$STATE/images/$(enc "$image")"; echo "Loaded image: $image"; exit 0;;
  ps)
    for dir in "$STATE"/containers/*; do
      [ -d "$dir" ] || continue
      if grep -q '^iris.boxes.managed=true$' "$dir/labels" 2>/dev/null; then basename "$dir"; fi
    done; exit 0;;
  inspect)
    shift; shift  # --type container
    id=$(resolve "$1") || { echo "Error: No such object: $1" >&2; exit 125; }
    dir="$STATE/containers/$id"
    name=$(cat "$dir/name")
    running=$(cat "$dir/running")
    labels="{"
    first=1
    while IFS= read -r line; do
      [ -n "$line" ] || continue
      key=${line%%=*}
      value=${line#*=}
      if [ "$first" = 1 ]; then first=0; else labels="$labels,"; fi
      labels="$labels\"$key\":\"$value\""
    done < "$dir/labels"
    labels="$labels}"
    printf '[{"Id":"%s","Name":"/%s","State":{"Running":%s},"Config":{"Labels":%s}}]\n' \
      "$id" "$name" "$running" "$labels"
    exit 0;;
  run)
    shift  # -d
    name=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --name) name="$2"; shift 2;;
        --read-only|--userns=keep-id) shift;;
        --network|--cap-drop|--security-opt|--user|-v|--tmpfs|-w) shift 2;;
        --label)
          mkdir -p "$STATE/pending-labels"
          printf '%s\n' "$2" >> "$STATE/pending-labels/labels"
          shift 2;;
        *) break;;
      esac
    done
    id="cid$(date +%s%N | tail -c 8)"
    dir="$STATE/containers/$id"
    mkdir -p "$dir"
    printf '%s' "$id" > "$dir/id"
    printf '%s' "$name" > "$dir/name"
    printf 'true' > "$dir/running"
    cp "$STATE/pending-labels/labels" "$dir/labels"
    rm -f "$STATE/pending-labels/labels"
    printf '%s' "$id" > "$STATE/by-name/$name"
    echo "$id"
    exit 0;;
  start)
    id=$(resolve "$1") || { echo "Error: No such container: $1" >&2; exit 125; }
    printf 'true' > "$STATE/containers/$id/running"; echo "$id"; exit 0;;
  stop)
    shift  # -t
    shift  # seconds
    id=$(resolve "$1") || { echo "Error: No such container: $1" >&2; exit 125; }
    printf 'false' > "$STATE/containers/$id/running"; echo "$id"; exit 0;;
  rm)
    shift  # -f
    id=$(resolve "$1") || { echo "Error: No such container: $1" >&2; exit 125; }
    name=$(cat "$STATE/containers/$id/name")
    rm -rf "$STATE/containers/$id" "$STATE/by-name/$name"
    echo "$id"; exit 0;;
  exec)
    while [ $# -gt 0 ]; do
      case "$1" in
        -i|-t) shift;;
        -w|-u|-e) shift 2;;
        *) break;;
      esac
    done
    container="$1"; shift
    if ! resolve "$container" >/dev/null; then
      echo "Error: No such container: $container" >&2; exit 125
    fi
    exec "$@";;
  *) echo "unsupported command $cmd" >&2; exit 1;;
esac
"#;

    fn fake_cli() -> (TempDir, CliBackend) {
        let dir = TempDir::new("cli-backend");
        // 脚本名带 podman：引擎种类推断按程序名（真机上就是 `podman` / `wsl … podman`）。
        let script = dir.0.join("fake-podman");
        std::fs::write(&script, FAKE_CLI).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // 假脚本需要 `head`、`tr`、`date` 等在 PATH 里。
        let backend =
            CliBackend::connect(vec![script.display().to_string()], 0, EngineChoice::Auto);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let backend = runtime.block_on(backend).expect("连接假 CLI");
        (dir, backend)
    }

    /// 用临时目录与假 CLI 后端跑完整生命周期。
    #[test]
    fn 命令行后端端到端_建容器_exec_停止删除() {
        let (dir, backend) = fake_cli();
        assert_eq!(backend.kind(), EngineKind::Podman);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut spec = sample_spec();
            spec.allow_pull = true;
            spec.image_archive = None;

            // 首次创建：拉镜像并建容器。
            let info = backend.ensure_container(&spec).await.expect("创建容器");
            assert_eq!(info.name, "boxes-alice");
            assert!(info.running);
            assert_eq!(
                info.labels.get(LABEL_TENANT).map(String::as_str),
                Some("alice")
            );

            // 同租户同指纹：复用，不再新建。
            let again = backend.ensure_container(&spec).await.expect("复用容器");
            assert_eq!(again.id, info.id);

            // 已停止的容器：start 再确认在运行。
            backend.stop_container("boxes-alice").await.unwrap();
            let stopped = backend
                .inspect_container("boxes-alice")
                .await
                .unwrap()
                .unwrap();
            assert!(!stopped.running);
            let started = backend.ensure_container(&spec).await.unwrap();
            assert!(started.running);

            // 规格指纹变了：删旧建新。
            spec.fingerprint = "fp-2".to_string();
            spec.labels
                .insert(LABEL_SPEC.to_string(), "fp-2".to_string());
            let replaced = backend.ensure_container(&spec).await.unwrap();
            assert_ne!(replaced.id, info.id);

            // 列带管理标签的容器。
            let listed = backend.list_managed_containers().await.unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].name, "boxes-alice");

            // exec：拿输出、拿退出码。
            let options = CreateExecOptions::<String> {
                attach_stdin: Some(false),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                tty: Some(false),
                detach_keys: None,
                env: None,
                cmd: Some(vec!["echo".to_string(), "hello".to_string()]),
                privileged: Some(false),
                user: None,
                working_dir: Some("/workspace".to_string()),
            };
            let handle = backend.start_exec("boxes-alice", options).await.unwrap();
            let mut output = handle.output;
            let mut stdout = Vec::new();
            while let Some(item) = output.next().await {
                if let LogOutput::StdOut { message } = item.unwrap() {
                    stdout.extend_from_slice(&message);
                }
            }
            assert_eq!(String::from_utf8_lossy(&stdout), "hello\n");
            let mut status = backend.inspect_exec(&handle.exec_id).await.unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while status.running.unwrap_or(false) && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
                status = backend.inspect_exec(&handle.exec_id).await.unwrap();
            }
            assert_eq!(status.running, Some(false));
            assert_eq!(status.exit_code, Some(0));

            // exec：带标准输入。
            let options = CreateExecOptions::<String> {
                attach_stdin: Some(true),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                tty: Some(false),
                detach_keys: None,
                env: None,
                cmd: Some(vec!["cat".to_string()]),
                privileged: Some(false),
                user: None,
                working_dir: None,
            };
            let mut handle = backend.start_exec("boxes-alice", options).await.unwrap();
            let mut input = handle.input.take().expect("应带标准输入");
            input.write_all(b"ping\n").await.unwrap();
            drop(input);
            let mut output = handle.output;
            let mut stdout = Vec::new();
            while let Some(item) = output.next().await {
                if let LogOutput::StdOut { message } = item.unwrap() {
                    stdout.extend_from_slice(&message);
                }
            }
            assert!(String::from_utf8_lossy(&stdout).contains("ping"));

            // 杀进程组：用不存在的 pid，脚本立即退出。
            backend
                .kill_process_group("boxes-alice", "/tmp/boxes-none/pid")
                .await
                .unwrap();
            // 容器不存在时杀进程组视为成功。
            backend
                .kill_process_group("boxes-missing", "/tmp/boxes-none/pid")
                .await
                .unwrap();

            // 删除容器后 inspect 返回 None。
            backend.remove_container("boxes-alice").await.unwrap();
            assert!(
                backend
                    .inspect_container("boxes-alice")
                    .await
                    .unwrap()
                    .is_none()
            );
            // 删除不存在的容器视为成功。
            backend.remove_container("boxes-alice").await.unwrap();
            backend.stop_container("boxes-alice").await.unwrap();
        });
        drop(dir);
    }

    #[test]
    fn 命令行后端_缺镜像按归档导入并复查() {
        let (dir, backend) = fake_cli();
        let archive = dir.0.join("image.tar");
        // 假脚本把归档第一行当镜像名。
        std::fs::write(&archive, "docker.io/library/debian:12-slim\nrest\n").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut spec = sample_spec();
            spec.allow_pull = false;
            spec.image_archive = Some(archive.clone());
            let info = backend
                .ensure_container(&spec)
                .await
                .expect("归档导入后建容器");
            assert!(info.running);
        });
        drop(dir);
    }

    #[test]
    fn 命令行后端_归档缺失且不允许拉取时报镜像缺失() {
        let (dir, backend) = fake_cli();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut spec = sample_spec();
            spec.allow_pull = false;
            spec.image_archive = Some(dir.0.join("missing.tar"));
            let error = backend.ensure_container(&spec).await.unwrap_err();
            assert!(
                matches!(error, BackendError::ImageMissing { .. }),
                "实际：{error}"
            );
        });
        drop(dir);
    }
}
