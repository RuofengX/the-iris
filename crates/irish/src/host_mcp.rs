//! 本机 shell MCP：把当前交互 shell 包装成给 infer 用的工具服务。
//!
//! 服务只在第一次 `::` 时懒启动：监听一个 Unix 域套接字，`irish mcp --socket
//! <路径>` 把 stdio 桥接过来；infer 的任务通过这个 MCP 调用 `shell` 工具。
//! 工具直接在当前交互 shell 的实例上执行（`Shell::run_string`），所以 `cd`、
//! 环境变量等状态会保留。命令执行前会把 `提示符+命令+换行` 写到终端，像用户
//! 自己输入并敲了回车；命令的 stdout/stderr 合并后一边实时写到同一个终端、一边
//! 捕获返回给模型。
//!
//! 协议与传输直接用 `rmcp` 与 [`core::daemon`]：这里只做 shell 执行与终端捕获的
//! 胶水。

use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use brush_core::Shell;
use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_interactive::ShellRef;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::config::Host;
use crate::stream::LineWriter;

/// `shell` 工具名。
pub const TOOL_SHELL: &str = "shell";

/// 本机 MCP 服务启动失败。
#[derive(Debug, Error, Clone)]
pub enum HostMcpError {
    /// 配置的属组找不到。
    #[error("解析套接字属组失败：{0}")]
    Group(String),
    /// 所有候选目录都绑不上。
    #[error("启动本机 MCP 套接字失败：{0}")]
    Bind(String),
}

/// 本机 MCP 服务句柄：drop 时中止服务并删除套接字。
pub struct HostMcp {
    socket: PathBuf,
    task: JoinHandle<()>,
}

impl HostMcp {
    /// 在配置的套接字目录下启动服务；目录不可用时退回运行时目录/临时目录。
    ///
    /// 主目录（默认 `/run/iris/sockets`）用 `0660` 与可选属组，方便同组
    /// `iris-infer` 连接；回退目录收紧为目录 `0700`、套接字 `0600`，只适合
    /// 本机同 uid 调试，跨 uid 要依赖 irisOS 的 setgid 共享目录。
    pub async fn start(
        shell: ShellRef,
        host: &Host,
        line: LineWriter,
    ) -> Result<Self, HostMcpError> {
        let uid = current_euid();
        let pid = std::process::id();
        let file_name = format!("irish-{uid}-{pid}.sock");
        let group = host.socket_group_gid().map_err(HostMcpError::Group)?;
        let primary = host.socket_dir_path().map(|dir| dir.join(&file_name));

        let mut attempts: Vec<(PathBuf, core::daemon::SocketOptions, bool)> = Vec::new();
        if let Some(path) = primary.as_ref() {
            attempts.push((
                path.clone(),
                core::daemon::SocketOptions { mode: 0o660, group },
                false,
            ));
        }
        if let Some(dir) = runtime_dir() {
            attempts.push((
                dir.join("iris").join(&file_name),
                core::daemon::SocketOptions {
                    mode: 0o600,
                    group: None,
                },
                true,
            ));
        }
        attempts.push((
            std::env::temp_dir()
                .join(format!("iris-{uid}"))
                .join(&file_name),
            core::daemon::SocketOptions {
                mode: 0o600,
                group: None,
            },
            true,
        ));

        let mut failures = Vec::new();
        for (path, options, tighten) in attempts {
            if tighten
                && let Some(dir) = path.parent()
                && let Err(error) = create_private_dir(dir)
            {
                failures.push(format!("{}: {error}", path.display()));
                continue;
            }
            match core::daemon::bind_unix_with(&path, options).await {
                Ok(listener) => {
                    if !failures.is_empty() {
                        eprintln!(
                            "irish：本机 MCP 套接字退回 {}（{}）",
                            path.display(),
                            failures.join("；")
                        );
                    }
                    let handler = HostHandler::new(shell, line);
                    let task = tokio::spawn(async move {
                        if let Err(error) =
                            core::daemon::serve_unix(listener, handler, "irish-mcp").await
                        {
                            eprintln!("irish：本机 MCP 服务结束：{error}");
                        }
                    });
                    return Ok(Self { socket: path, task });
                }
                Err(error) => failures.push(format!("{}: {error}", path.display())),
            }
        }
        Err(HostMcpError::Bind(failures.join("；")))
    }

    /// 本机服务的 Unix 套接字路径。
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }
}

impl Drop for HostMcp {
    fn drop(&mut self) {
        self.task.abort();
        if let Err(error) = std::fs::remove_file(&self.socket)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "irish：删除本机 MCP 套接字 {} 失败：{error}",
                self.socket.display()
            );
        }
    }
}

/// 当前进程的有效 uid。
fn current_euid() -> u32 {
    // SAFETY: geteuid 没有参数，也没有副作用。
    unsafe { libc::geteuid() as u32 }
}

/// `$XDG_RUNTIME_DIR`（非空时）。
fn runtime_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    (!dir.is_empty()).then(|| PathBuf::from(dir))
}

/// 建一个只有当前用户可访问的目录（0700）。
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    match builder.create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// `shell` 工具参数。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellArgs {
    /// 要执行的 shell 命令；直接交给当前 shell，不解析行首冒号引导符。
    pub command: String,
}

/// 本机 shell MCP 处理器。
#[derive(Clone)]
pub struct HostHandler {
    shell: ShellRef,
    exec: Arc<Mutex<()>>,
    line: LineWriter,
}

impl HostHandler {
    /// 绑定当前 shell、执行互斥锁与终端行状态。
    pub fn new(shell: ShellRef, line: LineWriter) -> Self {
        Self {
            shell,
            exec: Arc::new(Mutex::new(())),
            line,
        }
    }
}

#[tool_router]
impl HostHandler {
    #[tool(
        name = "shell",
        description = "在用户当前交互 shell 里执行命令。命令会像用户输入并敲回车一样打印在同一个终端上，输出也实时显示在终端，并返回退出码与输出供模型继续推理。cd、环境变量等 shell 状态会保留。命令直接交给 shell，不解析行首冒号引导符。"
    )]
    async fn shell(&self, Parameters(args): Parameters<ShellArgs>) -> Result<String, String> {
        execute(&self.shell, &self.exec, &self.line, &args.command)
            .await
            .map_err(tool_error)
    }
}

#[tool_handler(router = Self::tool_router())]
impl ServerHandler for HostHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("irish", env!("CARGO_PKG_VERSION")))
    }
}

fn tool_error(error: impl std::fmt::Display) -> String {
    format!("错误: {error}")
}

/// 在当前 shell 上执行命令，终端输出与返回给模型的输出同时收集。
async fn execute(
    shell_ref: &ShellRef,
    exec: &Mutex<()>,
    line: &LineWriter,
    command: &str,
) -> Result<String, String> {
    // 锁顺序：先执行互斥，再 shell 锁；并发工具调用串行执行。
    let _exec = exec.lock().await;
    let mut shell = shell_ref.lock().await;

    let prompt = shell.compose_prompt().await.unwrap_or_default();
    line.write_line(&format!("{prompt}{command}"));

    let (reader, writer) = std::io::pipe().map_err(|error| format!("创建输出管道失败：{error}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let captured = Arc::new(StdMutex::new(Vec::new()));
    let reader_thread = spawn_reader(
        reader,
        line.clone(),
        Arc::clone(&stop),
        Arc::clone(&captured),
    );

    let writer = OpenFile::from(writer);
    let old_stdout = shell
        .open_files_mut()
        .set_fd(OpenFiles::STDOUT_FD, writer.clone());
    let old_stderr = shell.open_files_mut().set_fd(OpenFiles::STDERR_FD, writer);

    let params = shell.default_exec_params();
    let source_info = brush_core::SourceInfo::from("main");
    let result = shell
        .run_string(command.to_string(), &source_info, &params)
        .await;

    // 无论命令正常结束还是报错，都要把 shell 的 fd 恢复回去。
    restore_fd(&mut shell, OpenFiles::STDOUT_FD, old_stdout);
    restore_fd(&mut shell, OpenFiles::STDERR_FD, old_stderr);
    drop(shell);

    stop.store(true, Ordering::SeqCst);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = reader_thread.join();
    })
    .await;
    let output = captured
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    // 命令输出没有换行结尾时补换行，避免模型后续文字粘在命令输出后。
    line.ensure_newline();

    match result {
        Ok(result) => {
            let code = i32::from(u8::from(&result.exit_code));
            Ok(format_tool_output(code, &output))
        }
        Err(error) => {
            let mut text = format!("命令执行失败：{error}");
            if !output.is_empty() {
                text.push('\n');
                text.push_str(&String::from_utf8_lossy(&output));
            }
            Err(text)
        }
    }
}

/// 恢复 shell 原本的 fd；原本没有映射时移除。
fn restore_fd(shell: &mut Shell, fd: brush_core::ShellFd, old: Option<OpenFile>) {
    match old {
        Some(file) => {
            shell.open_files_mut().set_fd(fd, file);
        }
        None => {
            shell.open_files_mut().remove_fd(fd);
        }
    }
}

/// 后台读管道：一边实时写终端，一边累积一份给模型。
fn spawn_reader(
    mut reader: std::io::PipeReader,
    line: LineWriter,
    stop: Arc<AtomicBool>,
    captured: Arc<StdMutex<Vec<u8>>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let fd = reader.as_raw_fd();
        let mut buffer = [0u8; 4096];
        let mut idle_after_stop = 0;
        loop {
            let stopped = stop.load(Ordering::SeqCst);
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout = if stopped { 20 } else { 50 };
            // SAFETY: pfd 指向本函数内有效的 pollfd，nfds 为 1。
            let ready = unsafe { libc::poll(&mut pfd, 1, timeout) };
            if ready > 0 {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = &buffer[..n];
                        line.write_bytes(chunk);
                        captured
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .extend_from_slice(chunk);
                        idle_after_stop = 0;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            } else if ready == 0 && stopped {
                // 后台进程可能还占着管道写端：短暂排空后收手，不永久等待。
                idle_after_stop += 1;
                if idle_after_stop >= 3 {
                    break;
                }
            } else if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    break;
                }
            }
        }
    })
}

/// 返回给模型的工具结果。
fn format_tool_output(code: i32, output: &[u8]) -> String {
    let output = String::from_utf8_lossy(output);
    let mut text = format!("退出码: {code}\n");
    if output.is_empty() {
        text.push_str("没有输出\n");
    } else {
        text.push_str("输出:\n");
        text.push_str(&output);
        if !output.ends_with('\n') {
            text.push('\n');
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use rmcp::RoleClient;
    use rmcp::model::{
        CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
        Implementation,
    };
    use rmcp::service::{RunningService, ServiceExt};
    use rmcp::transport::async_rw::AsyncRwTransport;
    use serde_json::{Value, json};
    use tokio::net::UnixStream;

    use super::*;
    use crate::shell as irish_shell;

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_DIR.fetch_add(1, AtomicOrdering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "irish-host-mcp-{}-{label}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn setup() -> (TempDir, HostMcp, RunningService<RoleClient, ClientConfig>) {
        let dir = TempDir::new("socket");
        let settings = irish_shell::Settings::new(false, "irish-test", Vec::new());
        let shell = irish_shell::build(settings, false).await.unwrap();
        let shell: ShellRef = Arc::new(Mutex::new(shell));
        let host = Host {
            socket_dir: dir.0.to_string_lossy().into_owned(),
            command: String::new(),
            socket_group: String::new(),
        };
        let mcp = HostMcp::start(shell, &host, LineWriter::stdout())
            .await
            .expect("启动本机 MCP 失败");
        let socket = mcp.socket_path().to_path_buf();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660, "主目录下套接字应为 0660");

        let stream = UnixStream::connect(&socket).await.expect("连接套接字失败");
        let (read, write) = stream.into_split();
        let transport = AsyncRwTransport::<RoleClient, _, _>::new(read, write);
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("irish-test", "0.1.0"),
        );
        let client = client.serve(transport).await.expect("握手失败");
        (dir, mcp, client)
    }

    async fn call(
        client: &RunningService<RoleClient, ClientConfig>,
        name: &str,
        arguments: Value,
    ) -> CallToolResult {
        let arguments = arguments.as_object().cloned().unwrap_or_default();
        client
            .peer()
            .call_tool(CallToolRequestParams::new(name.to_string()).with_arguments(arguments))
            .await
            .unwrap()
    }

    fn text(result: &CallToolResult) -> String {
        result
            .content
            .first()
            .and_then(ContentBlock::as_text)
            .map(|text| text.text.clone())
            .unwrap_or_default()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 只暴露_shell_工具且命令直接交给_shell() {
        let (_dir, _mcp, client) = setup().await;

        let info = client.peer().peer_info().expect("缺少握手信息");
        assert_eq!(
            info.server_info.as_ref().map(|info| info.name.as_str()),
            Some("irish")
        );
        let tools = client.peer().list_tools(None).await.unwrap();
        let names: Vec<&str> = tools.tools.iter().map(|tool| tool.name.as_ref()).collect();
        assert_eq!(names, [TOOL_SHELL]);
        let required = tools.tools[0]
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .unwrap();
        assert!(required.iter().any(|item| item == "command"));

        let result = call(&client, TOOL_SHELL, json!({"command": "echo hi"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        let output = text(&result);
        assert!(output.contains("退出码: 0"), "实际: {output}");
        assert!(output.contains("hi"), "实际: {output}");

        // 行首冒号在工具里就是普通 shell 命令，不当成 AI 引导符。
        let result = call(&client, TOOL_SHELL, json!({"command": "echo :foo"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert!(text(&result).contains(":foo"), "实际: {}", text(&result));

        let result = call(&client, TOOL_SHELL, json!({"command": ": 忽略"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert!(
            text(&result).contains("退出码: 0"),
            "实际: {}",
            text(&result)
        );

        let result = call(&client, TOOL_SHELL, json!({"command": "false"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert!(
            text(&result).contains("退出码: 1"),
            "实际: {}",
            text(&result)
        );

        client.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 保留_cd_与环境状态并在_drop_时清理套接字() {
        let (_dir, mcp, client) = setup().await;
        let socket = mcp.socket_path().to_path_buf();

        let result = call(&client, TOOL_SHELL, json!({"command": "cd /tmp"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        let result = call(&client, TOOL_SHELL, json!({"command": "pwd"})).await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        assert!(
            text(&result).contains("/tmp"),
            "cd 状态应保留：{}",
            text(&result)
        );

        let result = call(
            &client,
            TOOL_SHELL,
            json!({"command": "export IRISH_MCP_TEST=ok"}),
        )
        .await;
        assert_ne!(result.is_error, Some(true), "实际: {}", text(&result));
        let result = call(
            &client,
            TOOL_SHELL,
            json!({"command": "echo $IRISH_MCP_TEST"}),
        )
        .await;
        assert!(
            text(&result).contains("ok"),
            "环境变量应保留：{}",
            text(&result)
        );

        client.cancel().await.unwrap();
        drop(mcp);
        assert!(!socket.exists(), "drop 时应删除套接字");
    }
}
