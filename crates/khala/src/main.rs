//! khala：多图守护进程的入口，同时提供 stdio 代理。
//!
//! 用法：
//! - `khala serve` 监听 Unix 域套接字，对外提供 MCP 接口；收到 Ctrl-C 或
//!   SIGTERM 时停止接受新连接、关闭所有图会话、删除套接字文件后正常退出。
//! - `khala mcp` 把标准输入输出桥接到正在运行的守护进程，客户端只需会说 stdio。
//!
//! 配置路径与 irish 一致：`--config` 优先，其次
//! `XDG_CONFIG_HOME/iris/config.toml`，缺省 `~/.config/iris/config.toml`；
//! 文件不存在时按默认值生成。

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use iris_core::config::Config;
use khala::daemon::{self, App, DaemonHandler};

/// 命令行参数。
#[derive(Parser)]
#[command(name = "khala", version, about = "the-iris 多图守护进程")]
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
    /// 监听 Unix 域套接字，提供 MCP 服务。
    Serve,
    /// 把标准输入输出接到正在运行的守护进程。
    Mcp,
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("khala: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let config_path = args.config.unwrap_or_else(Config::default_path);
    let (config, created) = Config::load_or_create(&config_path)?;
    if created {
        eprintln!("已生成配置：{}", config_path.display());
    }

    match args.command {
        Command::Serve => {
            let socket = config.daemon_socket();
            let listener = daemon::bind_unix(&socket).await?;
            let app = Arc::new(App::from_config(config).await?);
            eprintln!("khala 正在监听 {}", socket.display());
            let mut result: Result<(), Box<dyn std::error::Error>> = Ok(());
            tokio::select! {
                served = daemon::serve_unix(listener, DaemonHandler::new(app.clone())) => {
                    result = served.map_err(Into::into);
                }
                _ = shutdown_signal() => {
                    eprintln!("khala 收到退出信号，关闭图会话");
                    app.shutdown_all().await;
                }
            }
            // 套接字文件是自己绑定的，退出时清理；NotFound 忽略。
            match tokio::fs::remove_file(&socket).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => eprintln!("khala：删除套接字 {} 失败：{error}", socket.display()),
            }
            result?;
        }
        Command::Mcp => {
            daemon::proxy_stdio(config.daemon_socket()).await?;
        }
    }
    Ok(())
}

/// 等退出信号：Ctrl-C 或 Unix SIGTERM。
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            eprintln!("khala：监听 Ctrl-C 失败：{error}");
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                let _ = signal.recv().await;
            }
            Err(error) => {
                eprintln!("khala：监听 SIGTERM 失败：{error}");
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
