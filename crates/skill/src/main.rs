//! the-iris 技能库服务端入口，同时提供 stdio 代理。
//!
//! 用法：
//! - `skill serve` 监听 Unix 域套接字（权限 0600），对外提供 MCP 服务；收到
//!   Ctrl-C 或 SIGTERM 时停止接受新连接并删除套接字文件后退出。
//! - `skill mcp` 把标准输入输出桥接到正在运行的守护进程，客户端只需会说 stdio。
//!
//! 配置路径遵循 XDG：`--config` 优先，其次
//! `XDG_CONFIG_HOME/iris/skill.toml`，缺省 `~/.config/iris/skill.toml`；
//! 文件不存在时按默认值生成。

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use skill::Library;
use skill::config::Config;
use skill::daemon::{self, SkillHandler};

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
    /// 把标准输入输出桥接到正在运行的守护进程。
    Mcp,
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
            let socket = config.socket_path();
            let config_for_socket = config.clone();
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
            let listener = daemon::bind_unix_with(
                &socket,
                daemon::SocketOptions {
                    mode: config_for_socket.socket_mode_bits(),
                    group: if config_for_socket.socket_group.trim().is_empty() {
                        None
                    } else {
                        Some(skill::config::resolve_group(
                            &config_for_socket.socket_group,
                        )?)
                    },
                },
            )
            .await?;
            eprintln!("skill 正在监听 {}", socket.display());
            let handler = SkillHandler::new(library);
            let mut result: Result<(), Box<dyn std::error::Error>> = Ok(());
            tokio::select! {
                served = daemon::serve_unix(listener, handler) => {
                    result = served.map_err(Into::into);
                }
                _ = shutdown_signal() => {
                    eprintln!("skill 收到退出信号，正在关闭");
                }
            }
            match tokio::fs::remove_file(&socket).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    eprintln!("skill：删除套接字 {} 失败：{error}", socket.display())
                }
            }
            result?;
        }
        Command::Mcp => {
            daemon::proxy_stdio(config.socket_path()).await?;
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
