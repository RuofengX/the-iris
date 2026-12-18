//! 本地 WSL2 后端：拉起发行版里的 infer / boxes / khala 并取得连接信息。
//!
//! Windows 上没有 rootless Podman，也不跑 Linux 的 Unix 域套接字；后端服务运行在
//! 同机的 WSL2 发行版里（与 irisOS 同一套二进制），桌面前端通过 WSL2 的本机端口
//! 转发连接回环 TCP 入口。命令行走 `wsl.exe`，所有命令都经 [`CommandRunner`] 注入，
//! 便于在非 Windows 环境用假 runner 单测。
//!
//! 密钥只走 stdin（`configure` 的 JSON），不进命令行参数、不进日志。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use serde_json::json;

use crate::connection::Connection;
use crate::settings::ProviderConfig;

/// 传给后端 stack 的 boxes 引擎配置（Docker / SSH 端点、沙箱镜像）。
///
/// 由 `iris-stack configure` 写进 `config.json`，再渲染到 `boxes.env` 的
/// `IRIS_BOXES__ENGINE` / `IRIS_BOXES__ENGINE_ENDPOINT` / `IRIS_BOXES__IMAGE`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoxesEngine {
    /// 引擎种类：`auto` / `podman` / `docker`。
    pub engine: String,
    /// 引擎端点：`unix://...`、`npipe://...`、`ssh://...`。
    pub endpoint: String,
    /// 沙箱镜像名（空用 stack 默认）。
    pub image: String,
}

/// 发行版内 stack 脚本的位置（由 rootfs 构建脚本安装）。
pub const STACK_PATH: &str = "/usr/libexec/iris/iris-stack";
/// 随应用分发的 WSL rootfs 文件名。
pub const ROOTFS_NAME: &str = "iris-wsl-rootfs.tar";
/// 随应用分发的后端套件文件名（WSL2 一键部署向导用）。
pub const BACKEND_BUNDLE_NAME: &str = "iris-wsl-backend.tar.gz";

/// 一次外部命令的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    /// 退出码（被信号终止时为 -1）。
    pub status: i32,
    /// 标准输出。
    pub stdout: String,
    /// 标准错误。
    pub stderr: String,
}

impl CommandOutput {
    #[cfg(test)]
    fn ok(stdout: impl Into<String>) -> Self {
        Self {
            status: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    /// 给用户看的简短错误文本（优先 stderr，其次 stdout）。
    pub fn summary(&self) -> String {
        let stderr = self.stderr.trim();
        let stdout = self.stdout.trim();
        if !stderr.is_empty() {
            stderr.to_string()
        } else if !stdout.is_empty() {
            stdout.to_string()
        } else {
            format!("退出码 {}", self.status)
        }
    }
}

/// 命令执行器（真实环境是 `wsl.exe`，测试里是假实现）。
pub trait CommandRunner: Send + Sync {
    /// 运行一个命令；`stdin` 非空时写入标准输入并关闭。
    fn run(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&str>,
    ) -> Result<CommandOutput, String>;

    /// 运行一个命令，`stdin` 可以是任意字节（上传二进制/压缩包）。
    ///
    /// 默认实现只能处理 UTF-8 文本；真实执行器覆盖它直接写字节。
    fn run_bytes(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<CommandOutput, String> {
        let stdin = match stdin {
            Some(bytes) => Some(
                std::str::from_utf8(bytes)
                    .map_err(|_| "该命令执行器不支持二进制标准输入".to_string())?,
            ),
            None => None,
        };
        self.run(program, args, stdin)
    }
}

/// 真实命令执行器：不弹控制台窗口（Windows）。
pub struct RealRunner;

impl CommandRunner for RealRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&str>,
    ) -> Result<CommandOutput, String> {
        self.run_bytes(program, args, stdin.map(str::as_bytes))
    }

    fn run_bytes(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<CommandOutput, String> {
        let mut command = std::process::Command::new(program);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW：不要在桌面应用后面闪黑窗。
            command.creation_flags(0x0800_0000);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("启动 {program} 失败：{error}"))?;
        if let Some(input) = stdin
            && let Some(mut pipe) = child.stdin.take()
        {
            pipe.write_all(input)
                .map_err(|error| format!("写入 {program} 标准输入失败：{error}"))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|error| format!("等待 {program} 结束失败：{error}"))?;
        Ok(CommandOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// 本地 WSL2 后端控制器。
#[derive(Clone)]
pub struct WslBackend {
    runner: Arc<dyn CommandRunner>,
    distro: String,
    tenant: String,
    install_dir: PathBuf,
    rootfs: Option<PathBuf>,
}

impl WslBackend {
    /// 构造控制器。`install_dir` 是 `wsl --import` 的安装目录。
    pub fn new(
        runner: Arc<dyn CommandRunner>,
        distro: impl Into<String>,
        tenant: impl Into<String>,
        install_dir: PathBuf,
        rootfs: Option<PathBuf>,
    ) -> Self {
        Self {
            runner,
            distro: distro.into(),
            tenant: tenant.into(),
            install_dir,
            rootfs,
        }
    }

    /// 发行版名。
    pub fn distro(&self) -> &str {
        &self.distro
    }

    /// 安装目录。
    pub fn install_dir(&self) -> &Path {
        &self.install_dir
    }

    fn wsl_exe() -> String {
        std::env::var("IRIS_APP_WSL_EXE").unwrap_or_else(|_| "wsl.exe".to_string())
    }

    fn run_wsl(&self, args: &[String], stdin: Option<&str>) -> Result<CommandOutput, String> {
        let exe = Self::wsl_exe();
        self.runner
            .run(&exe, args, stdin)
            .map_err(|error| wsl_hint(&error))
    }

    /// 在发行版里执行 `iris-stack <subcommand>`。
    fn stack(
        &self,
        subcommand: &str,
        extra: &[&str],
        stdin: Option<&str>,
    ) -> Result<CommandOutput, String> {
        let mut args = vec![
            "-d".to_string(),
            self.distro.clone(),
            "-u".to_string(),
            "iris".to_string(),
            "--".to_string(),
            STACK_PATH.to_string(),
            subcommand.to_string(),
        ];
        args.extend(extra.iter().map(|arg| (*arg).to_string()));
        self.run_wsl(&args, stdin)
    }

    fn stack_ok(
        &self,
        subcommand: &str,
        extra: &[&str],
        stdin: Option<&str>,
    ) -> Result<CommandOutput, String> {
        let output = self.stack(subcommand, extra, stdin)?;
        if output.status != 0 {
            return Err(format!(
                "后端命令 iris-stack {subcommand} 失败：{}",
                output.summary()
            ));
        }
        Ok(output)
    }

    /// 列出 WSL 发行版（去掉 wsl.exe 输出的 UTF-16 NUL 字节）。
    pub fn list_distros(&self) -> Result<Vec<String>, String> {
        let args = vec!["-l".to_string(), "-q".to_string()];
        let output = self.run_wsl(&args, None)?;
        if output.status != 0 {
            return Err(format!(
                "列 WSL 发行版失败：{}。请确认已安装 WSL2（管理员 PowerShell：wsl --install）",
                output.summary()
            ));
        }
        Ok(parse_distro_list(&output.stdout))
    }

    /// 发行版是否已导入。
    pub fn distro_exists(&self) -> Result<bool, String> {
        Ok(self.list_distros()?.iter().any(|name| name == &self.distro))
    }

    /// 找出 rootfs tar 的位置。
    pub fn resolve_rootfs(&self) -> Result<PathBuf, String> {
        if let Some(path) = &self.rootfs {
            if path.is_file() {
                return Ok(path.clone());
            }
            return Err(format!(
                "指定的 WSL rootfs 不存在：{}。请先运行 iris-app/scripts/build-wsl-rootfs.sh 生成",
                path.display()
            ));
        }
        if let Some(path) = std::env::var_os("IRIS_APP_ROOTFS") {
            let path = PathBuf::from(path);
            if path.is_file() {
                return Ok(path);
            }
            return Err(format!(
                "IRIS_APP_ROOTFS 指向的 rootfs 不存在：{}",
                path.display()
            ));
        }
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            candidates.push(dir.join(ROOTFS_NAME));
            candidates.push(dir.join("share").join(ROOTFS_NAME));
        }
        if let Ok(dir) = std::env::current_dir() {
            candidates.push(dir.join(ROOTFS_NAME));
            candidates.push(dir.join("iris-app").join("dist").join(ROOTFS_NAME));
        }
        for candidate in &candidates {
            if candidate.is_file() {
                return Ok(candidate.clone());
            }
        }
        let list = candidates
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("、");
        Err(format!(
            "找不到 WSL rootfs（{ROOTFS_NAME}）。已查找：{list}；可用 IRIS_APP_ROOTFS 指定，或用 scripts/build-wsl-rootfs.sh 生成"
        ))
    }

    /// 如果发行版还不存在，从 rootfs tar 导入。
    pub fn ensure_distro(&self) -> Result<(), String> {
        if self.distro_exists()? {
            return Ok(());
        }
        let rootfs = self.resolve_rootfs()?;
        std::fs::create_dir_all(&self.install_dir).map_err(|error| {
            format!(
                "创建 WSL 安装目录 {} 失败：{error}",
                self.install_dir.display()
            )
        })?;
        let args = vec![
            "--import".to_string(),
            self.distro.clone(),
            self.install_dir.display().to_string(),
            rootfs.display().to_string(),
            "--version".to_string(),
            "2".to_string(),
        ];
        let output = self.run_wsl(&args, None)?;
        if output.status != 0 {
            return Err(format!(
                "导入 WSL 发行版 {} 失败：{}（需要 Windows 10 2004+ 与已安装的 WSL2）",
                self.distro,
                output.summary()
            ));
        }
        Ok(())
    }

    /// 写入模型配置与非敏感的 provider 设置；`api_key` 只走 stdin。
    ///
    /// `api_key` 为 `None` 时保留发行版里已有的密钥文件（只改模型/地址）。
    /// `boxes` 非空时同时下发 boxes 引擎配置（Docker / SSH 端点）。
    pub fn configure(
        &self,
        provider: &ProviderConfig,
        api_key: Option<&str>,
        boxes: Option<&BoxesEngine>,
    ) -> Result<(), String> {
        let mut payload = json!({
            "provider": { "model": provider.model, "base_url": provider.base_url },
            "api_key": api_key.filter(|key| !key.trim().is_empty()),
            "tenant": self.tenant,
        });
        if let Some(boxes) = boxes {
            payload["boxes"] = json!({
                "engine": boxes.engine,
                "endpoint": boxes.endpoint,
                "image": boxes.image,
            });
        }
        self.stack_ok("configure", &[], Some(&payload.to_string()))?;
        Ok(())
    }

    /// 启动（或确保已启动）后端服务。
    pub fn up(&self) -> Result<(), String> {
        self.stack_ok("up", &[], None)?;
        Ok(())
    }

    /// 停止后端服务。
    pub fn down(&self) -> Result<(), String> {
        self.stack_ok("down", &[], None)?;
        Ok(())
    }

    /// 读后端连接信息 JSON。
    pub fn connection_json(&self) -> Result<String, String> {
        Ok(self.stack_ok("connection", &[], None)?.stdout)
    }

    /// 读服务日志（不传服务名时输出全部）。
    pub fn logs(&self, service: Option<&str>) -> Result<String, String> {
        let extra: Vec<&str> = service.into_iter().collect();
        Ok(self.stack_ok("logs", &extra, None)?.stdout)
    }

    /// 从 WSL 发行版里查出 Windows 宿主地址（WSL 里访问 Windows 上的服务用这个
    /// 地址，不是 127.0.0.1）。取 WSL 默认路由的网关；查不到时退回错误。
    pub fn host_address(&self) -> Result<String, String> {
        let args = vec![
            "-d".to_string(),
            self.distro.clone(),
            "-u".to_string(),
            "iris".to_string(),
            "--".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            "ip route show default | awk '{print $3; exit}'".to_string(),
        ];
        let output = self.run_wsl(&args, None)?;
        let address = output.stdout.trim().to_string();
        if output.status != 0 || address.is_empty() {
            return Err(format!(
                "查不到 WSL 里访问 Windows 宿主的地址：{}",
                output.summary()
            ));
        }
        Ok(address)
    }

    /// 完整启动流程：导入（如需）→ 配置 → 拉起 → 拿连接信息。
    pub fn ensure_ready(
        &self,
        provider: &ProviderConfig,
        api_key: Option<&str>,
        boxes: Option<&BoxesEngine>,
    ) -> Result<Connection, String> {
        self.ensure_distro()?;
        self.configure(provider, api_key, boxes)?;
        self.up()?;
        let json = self.connection_json()?;
        Connection::from_wire(&json)
    }

    /// 只把发行版里的 boxes 拉起来（`iris-stack up-boxes`）并返回连接信息。
    ///
    /// 供 boxes 后端选 WSL2 而主后端不是同一条发行版时使用：不要求配置模型，
    /// 只启动 podman（需要时）与 boxes，connection 里只有 boxes 字段有意义。
    pub fn ensure_boxes_ready(&self) -> Result<Connection, String> {
        self.ensure_distro()?;
        self.stack_ok("up-boxes", &[], None)?;
        let json = self.connection_json()?;
        Connection::from_wire(&json)
    }

    // ---- WSL2 一键部署向导用到的原语 ----

    /// 运行 `wsl.exe` 原始子命令（供向导探测/安装/导入用）。
    pub fn wsl_raw(&self, args: &[String], stdin: Option<&str>) -> Result<CommandOutput, String> {
        self.run_wsl(args, stdin)
    }

    /// `wsl --status`：能跑通说明 WSL 已启用；失败时返回错误文本。
    pub fn wsl_status(&self) -> Result<String, String> {
        let output = self.wsl_raw(&["--status".to_string()], None)?;
        let text = format!("{}\n{}", output.stdout, output.stderr);
        let text = text.replace('\0', "");
        if output.status != 0 {
            let trimmed = text.trim();
            return Err(if trimmed.is_empty() {
                format!("wsl --status 退出码 {}", output.status)
            } else {
                trimmed.to_string()
            });
        }
        Ok(text.trim().to_string())
    }

    /// `wsl --version`（旧版 WSL 不支持时返回错误文本，不影响调用方降级）。
    pub fn wsl_version(&self) -> Result<String, String> {
        let output = self.wsl_raw(&["--version".to_string()], None)?;
        let text = format!("{}\n{}", output.stdout, output.stderr).replace('\0', "");
        if output.status != 0 {
            return Err(text.trim().to_string());
        }
        Ok(text.trim().to_string())
    }

    /// 尝试以非交互方式启用 WSL2（`wsl --install --no-distribution`）。
    ///
    /// 需要管理员权限；调用方根据结果提示用户以管理员 PowerShell 重试并重启。
    pub fn install_wsl(&self) -> Result<CommandOutput, String> {
        self.wsl_raw(
            &["--install".to_string(), "--no-distribution".to_string()],
            None,
        )
    }

    /// 从 rootfs tar 导入发行版，并确认导入后可执行命令。
    pub fn import_rootfs(&self, tar: &Path) -> Result<(), String> {
        std::fs::create_dir_all(&self.install_dir).map_err(|error| {
            format!(
                "创建 WSL 安装目录 {} 失败：{error}",
                self.install_dir.display()
            )
        })?;
        let args = vec![
            "--import".to_string(),
            self.distro.clone(),
            self.install_dir.display().to_string(),
            tar.display().to_string(),
            "--version".to_string(),
            "2".to_string(),
        ];
        let output = self.run_wsl(&args, None)?;
        if output.status != 0 {
            return Err(format!(
                "导入 WSL 发行版 {} 失败：{}（需要 Windows 10 2004+ 与已启用的 WSL2）",
                self.distro,
                output.summary()
            ));
        }
        // 导入后以 root 跑一条命令，确认发行版真的能启动。
        let probe = self.run_in_distro("root", "true")?;
        if probe.status != 0 {
            return Err(format!(
                "导入后的发行版 {} 无法启动：{}",
                self.distro,
                probe.summary()
            ));
        }
        Ok(())
    }

    /// 在发行版里以指定用户执行 `sh -c <script>`。
    pub fn run_in_distro(&self, user: &str, script: &str) -> Result<CommandOutput, String> {
        let args = vec![
            "-d".to_string(),
            self.distro.clone(),
            "-u".to_string(),
            user.to_string(),
            "--".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            script.to_string(),
        ];
        self.run_wsl(&args, None)
    }

    /// 在发行版里以指定用户执行 `sh -c <script>`，并把二进制/文本写入其 stdin。
    pub fn run_in_distro_bytes(
        &self,
        user: &str,
        script: &str,
        stdin: &[u8],
    ) -> Result<CommandOutput, String> {
        let args = vec![
            "-d".to_string(),
            self.distro.clone(),
            "-u".to_string(),
            user.to_string(),
            "--".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            script.to_string(),
        ];
        let exe = Self::wsl_exe();
        self.runner
            .run_bytes(&exe, &args, Some(stdin))
            .map_err(|error| wsl_hint(&error))
    }
}

fn parse_distro_list(stdout: &str) -> Vec<String> {
    stdout
        .replace('\0', "")
        .lines()
        .map(|line| line.trim().trim_start_matches('*').trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

fn wsl_hint(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("no such file") || lower.contains("not found") || lower.contains("os error 2")
    {
        format!("{error}。没找到 wsl.exe：请先安装 WSL2（管理员 PowerShell 运行 wsl --install）")
    } else {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Clone, Debug)]
    struct Call {
        program: String,
        args: Vec<String>,
        stdin: Option<String>,
    }

    struct FakeRunner {
        calls: Mutex<Vec<Call>>,
        handler: Box<
            dyn Fn(&str, &[String], Option<&str>) -> Result<CommandOutput, String> + Send + Sync,
        >,
    }

    impl FakeRunner {
        fn new(
            handler: impl Fn(&str, &[String], Option<&str>) -> Result<CommandOutput, String>
            + Send
            + Sync
            + 'static,
        ) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                handler: Box::new(handler),
            }
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &self,
            program: &str,
            args: &[String],
            stdin: Option<&str>,
        ) -> Result<CommandOutput, String> {
            self.calls.lock().unwrap().push(Call {
                program: program.to_string(),
                args: args.to_vec(),
                stdin: stdin.map(str::to_string),
            });
            (self.handler)(program, args, stdin)
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("iris-app-backend-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn default_handler(
        distros: &'static str,
        connection_json: &'static str,
    ) -> impl Fn(&str, &[String], Option<&str>) -> Result<CommandOutput, String> + Send + Sync {
        move |_program, args, _stdin| {
            if args.iter().any(|arg| arg == "-l") {
                return Ok(CommandOutput::ok(distros));
            }
            if args.iter().any(|arg| arg == "--import") {
                return Ok(CommandOutput::ok(""));
            }
            if args.iter().any(|arg| arg == "connection") {
                return Ok(CommandOutput::ok(connection_json));
            }
            Ok(CommandOutput::ok(""))
        }
    }

    fn connection_json() -> &'static str {
        r#"{"infer_url":"http://127.0.0.1:4720","infer_token":"it","khala_read_url":"http://127.0.0.1:4721/mcp","khala_read_token":"rt","boxes_url":"http://127.0.0.1:4723/tenants/iris/mcp","boxes_token":"bt","boxes_tenant":"iris"}"#
    }

    #[test]
    fn 发行版已存在时不导入并且密钥只走_stdin() {
        let dir = temp_dir("ready");
        let runner = Arc::new(FakeRunner::new(default_handler(
            "Ubuntu\niris-app\n",
            connection_json(),
        )));
        let backend = WslBackend::new(runner.clone(), "iris-app", "iris", dir.join("wsl"), None);
        let provider = ProviderConfig {
            model: "gpt-4o-mini".to_string(),
            base_url: "https://api.example.com/v1".to_string(),
        };
        let connection = backend
            .ensure_ready(&provider, Some("sk-super-secret"), None)
            .unwrap();
        assert_eq!(connection.infer_url, "http://127.0.0.1:4720");
        assert_eq!(connection.infer_token.as_deref(), Some("it"));
        assert!(connection.boxes.is_some());
        let calls = runner.calls();
        assert!(
            calls
                .iter()
                .all(|call| !call.args.iter().any(|arg| arg.contains("sk-super-secret")))
        );
        let configure = calls
            .iter()
            .find(|call| call.args.iter().any(|arg| arg == "configure"))
            .expect("应有 configure 调用");
        let stdin = configure
            .stdin
            .as_deref()
            .expect("configure 应通过 stdin 传配置");
        let payload: serde_json::Value = serde_json::from_str(stdin).unwrap();
        assert_eq!(payload["api_key"], "sk-super-secret");
        assert_eq!(payload["provider"]["model"], "gpt-4o-mini");
        assert_eq!(payload["tenant"], "iris");
        // 所有 stack 命令都带 -d <distro> -u iris -- <stack>。
        let stack_call = calls
            .iter()
            .find(|call| call.args.iter().any(|arg| arg == "up"))
            .unwrap();
        assert_eq!(
            stack_call.program,
            std::env::var("IRIS_APP_WSL_EXE").unwrap_or_else(|_| "wsl.exe".to_string())
        );
        assert_eq!(
            &stack_call.args[..5],
            ["-d", "iris-app", "-u", "iris", "--"]
        );
        assert_eq!(stack_call.args[5], STACK_PATH);
        assert!(
            !calls
                .iter()
                .any(|call| call.args.iter().any(|arg| arg == "--import"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 发行版缺失时从_rootfs_导入() {
        let dir = temp_dir("import");
        let rootfs = dir.join("rootfs.tar");
        std::fs::write(&rootfs, "tar").unwrap();
        let runner = Arc::new(FakeRunner::new(default_handler(
            "Ubuntu\n",
            connection_json(),
        )));
        let backend = WslBackend::new(
            runner.clone(),
            "iris-app",
            "iris",
            dir.join("wsl"),
            Some(rootfs.clone()),
        );
        backend
            .ensure_ready(&ProviderConfig::default(), None, None)
            .unwrap();
        let calls = runner.calls();
        let import = calls
            .iter()
            .find(|call| call.args.iter().any(|arg| arg == "--import"))
            .expect("应调用 wsl --import");
        assert_eq!(import.args[1], "iris-app");
        assert_eq!(import.args[2], dir.join("wsl").display().to_string());
        assert_eq!(import.args[3], rootfs.display().to_string());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 缺_rootfs_时报错并说明怎么生成() {
        let dir = temp_dir("missing-rootfs");
        let runner = Arc::new(FakeRunner::new(default_handler(
            "Ubuntu\n",
            connection_json(),
        )));
        let backend = WslBackend::new(
            runner,
            "iris-app",
            "iris",
            dir.join("wsl"),
            Some(dir.join("not-there.tar")),
        );
        let error = backend
            .ensure_ready(&ProviderConfig::default(), None, None)
            .unwrap_err();
        assert!(error.contains("rootfs"), "错误应提到 rootfs：{error}");
        assert!(
            error.contains("build-wsl-rootfs"),
            "错误应提示生成脚本：{error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 没装_wsl_时给出安装提示() {
        let runner = Arc::new(FakeRunner::new(|_, _, _| {
            Err("启动 wsl.exe 失败：No such file or directory (os error 2)".to_string())
        }));
        let backend = WslBackend::new(
            runner,
            "iris-app",
            "iris",
            PathBuf::from("/tmp/iris-none"),
            None,
        );
        let error = backend.list_distros().unwrap_err();
        assert!(
            error.contains("wsl --install"),
            "错误应提示安装 WSL：{error}"
        );
    }

    #[test]
    fn 发行版列表会去掉_utf16_的_nul_和默认星号() {
        assert_eq!(
            parse_distro_list("Ubuntu\0\r\n* iris-app\0\r\n"),
            vec!["Ubuntu".to_string(), "iris-app".to_string()]
        );
    }

    #[test]
    fn 配置载荷带上_boxes_引擎选项() {
        let dir = temp_dir("boxes-engine");
        let runner = Arc::new(FakeRunner::new(default_handler(
            "iris-app\n",
            connection_json(),
        )));
        let backend = WslBackend::new(runner.clone(), "iris-app", "iris", dir.join("wsl"), None);
        let boxes = BoxesEngine {
            engine: "docker".to_string(),
            endpoint: "unix:///var/run/docker.sock".to_string(),
            image: "docker.io/library/almalinux:10-minimal".to_string(),
        };
        backend
            .ensure_ready(&ProviderConfig::default(), None, Some(&boxes))
            .unwrap();
        let calls = runner.calls();
        let configure = calls
            .iter()
            .find(|call| call.args.iter().any(|arg| arg == "configure"))
            .expect("应有 configure 调用");
        let payload: serde_json::Value =
            serde_json::from_str(configure.stdin.as_deref().expect("configure 走 stdin")).unwrap();
        assert_eq!(payload["boxes"]["engine"], "docker");
        assert_eq!(payload["boxes"]["endpoint"], "unix:///var/run/docker.sock");
        assert_eq!(
            payload["boxes"]["image"],
            "docker.io/library/almalinux:10-minimal"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 只要_boxes_时只跑_up_boxes() {
        let dir = temp_dir("boxes-only");
        let runner = Arc::new(FakeRunner::new(default_handler(
            "iris-app\n",
            connection_json(),
        )));
        let backend = WslBackend::new(runner.clone(), "iris-app", "iris", dir.join("wsl"), None);
        let connection = backend.ensure_boxes_ready().unwrap();
        assert!(connection.boxes.is_some());
        assert_eq!(connection.boxes_tenant, "iris");
        let calls = runner.calls();
        assert!(
            calls
                .iter()
                .any(|call| call.args.iter().any(|arg| arg == "up-boxes")),
            "应调用 iris-stack up-boxes"
        );
        assert!(
            calls
                .iter()
                .all(|call| !call.args.iter().any(|arg| arg == "configure")),
            "up-boxes 不应要求模型配置"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
