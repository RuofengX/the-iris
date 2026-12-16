//! the-iris 技能库服务端入口，同时提供 stdio 代理。
//!
//! 用法：
//! - `skill serve` 监听 Unix 域套接字端点：读端点（`socket`，只注册读工具）、
//!   写端点（`<socket>.write`，加创建/改写工具），配置 `dangerous = true` 时
//!   才绑定 dangerous 端点（`<socket>.dangerous`，额外注册 `skill_delete`）。
//!   套接字权限默认 0660，可用 `socket_mode` 配置，另有 `socket_dir`、
//!   `socket_group` 可选；`read_only = true` 时只绑定读端点。收到 Ctrl-C 或
//!   SIGTERM 时停止接受新连接并删除套接字文件后退出。
//! - `skill mcp [--endpoint read|write|dangerous] [--socket <path>]` 把标准
//!   输入输出桥接到守护进程的某个端点，默认读端点（只读），客户端只需会说
//!   stdio。infer 的默认智能体用 `skill mcp` 就是只读的。
//!
//! 配置路径遵循 XDG：`--config` 优先，其次
//! `XDG_CONFIG_HOME/iris/skill.toml`，缺省 `~/.config/iris/skill.toml`；
//! 文件不存在时按默认值生成。

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use skill::Library;
use skill::config::Config;
use skill::daemon::{self, SkillHandler};
use skill::tools::ToolSurface;

/// MCP 端点。
#[derive(Clone, Copy, Debug, ValueEnum)]
enum Endpoint {
    /// 读端点：只注册读工具（默认）。
    Read,
    /// 写端点：读工具加创建/改写工具，不含 `skill_delete`。
    Write,
    /// dangerous 端点：额外注册 `skill_delete`（需配置 `dangerous = true`）。
    Dangerous,
}

impl Endpoint {
    /// 给错误提示用的中文名字。
    fn label(self) -> &'static str {
        match self {
            Self::Read => "读",
            Self::Write => "写",
            Self::Dangerous => "dangerous",
        }
    }
}

/// 命令行参数。
#[derive(Parser)]
#[command(name = "skill", version, about = "the-iris 技能库服务端")]
struct Args {
    /// 配置文件路径。缺省遵循 XDG 规则。
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

/// 子命令。
#[derive(Subcommand)]
enum Command {
    /// 监听 Unix 域套接字，提供 MCP 技能库服务。
    Serve,
    /// 把标准输入输出桥接到正在运行的守护进程的某个端点。
    Mcp {
        /// 连接哪个端点，默认读端点（只读）。
        #[arg(long, value_enum, default_value_t = Endpoint::Read)]
        endpoint: Endpoint,
        /// 直接指定套接字路径（覆盖按配置推导的路径）。
        #[arg(long)]
        socket: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("skill: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let config_path = match args.config {
        Some(path) => path,
        None => Config::default_path()?,
    };
    let (config, created) = Config::load_or_create(&config_path).await?;
    if created {
        eprintln!("已生成配置：{}", config_path.display());
    }

    match args.command {
        Command::Serve => {
            let read_socket = config.socket_path();
            let write_socket = daemon::write_socket_path(&read_socket);
            let dangerous_socket = daemon::dangerous_socket_path(&read_socket);
            let options = daemon::SocketOptions {
                mode: config.socket_mode_bits(),
                group: if config.socket_group.trim().is_empty() {
                    None
                } else {
                    Some(skill::config::resolve_group(&config.socket_group)?)
                },
            };
            let read_only = config.read_only;
            let dangerous = config.dangerous;
            let library = Arc::new(Library::open(config).await?);
            let summary = library.scan_all().await?;
            eprintln!(
                "skill：已索引 {} 个技能，{} 条诊断",
                summary.skill_count,
                summary.diagnostics.len()
            );
            for diagnostic in &summary.diagnostics {
                if diagnostic.severity != skill::model::Severity::Info {
                    let path = diagnostic
                        .path
                        .as_deref()
                        .map(|path| format!(" ({path})"))
                        .unwrap_or_default();
                    eprintln!(
                        "skill：[{}] {}{}",
                        diagnostic.code, diagnostic.message, path
                    );
                }
            }

            // 读端点总是绑定；写端点与 dangerous 端点按配置裁剪。
            let mut endpoints = vec![(read_socket.clone(), ToolSurface::Read, "读")];
            if !read_only {
                endpoints.push((write_socket.clone(), ToolSurface::Write, "写"));
                if dangerous {
                    endpoints.push((
                        dangerous_socket.clone(),
                        ToolSurface::Dangerous,
                        "dangerous",
                    ));
                }
            }
            let mut listeners = Vec::with_capacity(endpoints.len());
            let mut sockets = Vec::with_capacity(endpoints.len());
            for (socket, _, _) in &endpoints {
                match daemon::bind_unix_with(socket, options).await {
                    Ok(listener) => {
                        listeners.push(listener);
                        sockets.push(socket.clone());
                    }
                    Err(error) => {
                        // 后面的端点绑不上就把已经绑上的套接字文件也清掉。
                        for bound in &sockets {
                            let _ = tokio::fs::remove_file(bound).await;
                        }
                        return Err(error.into());
                    }
                }
            }
            for (socket, _, label) in &endpoints {
                eprintln!("skill 正在监听 {}（{label}）", socket.display());
            }
            if read_only {
                eprintln!("skill：只读模式（read_only = true），只提供读端点");
            }

            // 每个端点一个服务任务；任何一个结束或收到退出信号就整体收手。
            let (done_tx, mut done_rx) = tokio::sync::mpsc::channel(endpoints.len());
            let mut tasks = Vec::with_capacity(endpoints.len());
            for (listener, (_, surface, _)) in listeners.into_iter().zip(endpoints) {
                let handler = SkillHandler::with_surface(Arc::clone(&library), surface);
                let done_tx = done_tx.clone();
                tasks.push(tokio::spawn(async move {
                    let served = daemon::serve_unix(listener, handler).await;
                    let _ = done_tx.send(served).await;
                }));
            }
            drop(done_tx);
            let mut result: Result<(), Box<dyn std::error::Error>> = Ok(());
            tokio::select! {
                _ = shutdown_signal() => {
                    eprintln!("skill 收到退出信号，正在关闭");
                }
                served = done_rx.recv() => {
                    if let Some(served) = served {
                        result = served.map_err(Into::into);
                    }
                }
            }
            for task in &tasks {
                task.abort();
            }
            for socket in &sockets {
                match tokio::fs::remove_file(socket).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        eprintln!("skill：删除套接字 {} 失败：{error}", socket.display())
                    }
                }
            }
            result?;
        }
        Command::Mcp { endpoint, socket } => {
            if config.read_only && !matches!(endpoint, Endpoint::Read) {
                return Err(format!(
                    "配置为只读模式（read_only = true），没有{}端点；只能接读端点",
                    endpoint.label()
                )
                .into());
            }
            if matches!(endpoint, Endpoint::Dangerous) && !config.dangerous {
                return Err(
                    "没有开 dangerous 端点：在配置里设 dangerous = true 后重启 skill serve".into(),
                );
            }
            let read_socket = config.socket_path();
            let socket = socket.unwrap_or_else(|| match endpoint {
                Endpoint::Read => read_socket.clone(),
                Endpoint::Write => daemon::write_socket_path(&read_socket),
                Endpoint::Dangerous => daemon::dangerous_socket_path(&read_socket),
            });
            daemon::proxy_stdio(socket).await?;
        }
    }
    Ok(())
}

/// 等退出信号：Ctrl-C 或 Unix SIGTERM。
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            eprintln!("skill：监听 Ctrl-C 失败：{error}");
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                let _ = signal.recv().await;
            }
            Err(error) => {
                eprintln!("skill：监听 SIGTERM 失败：{error}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
