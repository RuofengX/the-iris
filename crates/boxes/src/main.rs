//! boxes 命令行入口。
//!
//! - `boxes serve`：监听 Unix 域套接字，按租户管理 rootless Podman 容器，
//!   提供 MCP 工具。启动时对账孤儿容器，后台定期回收空闲容器。
//! - `boxes mcp --tenant <id>`：把标准输入输出桥接到守护进程，连接绑定
//!   到指定租户。
//!
//! 配置路径：`--config` 优先，其次 `XDG_CONFIG_HOME/iris/boxes.toml`，
//! 缺省 `~/.config/iris/boxes.toml`；文件不存在时按默认值生成。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use boxes::backend::podman::PodmanBackend;
use boxes::config::Config;
use boxes::daemon;
use boxes::service::Service;
use clap::{Parser, Subcommand};

/// 命令行参数。
#[derive(Parser)]
#[command(
    name = "boxes",
    version,
    about = "the-iris rootless Podman 沙盒 MCP 服务"
)]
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
    /// 监听 Unix 域套接字，提供按租户隔离的 MCP 服务。
    Serve,
    /// 把标准输入输出接到守护进程，连接绑定到指定租户。
    Mcp {
        /// 绑定的租户 id（只允许字母、数字、下划线和连字符）。
        #[arg(long)]
        tenant: String,
    },
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("boxes: {error}");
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
            let backend = Arc::new(PodmanBackend::connect(config.podman_socket()).await?);
            let service = Arc::new(Service::new(config.clone(), backend)?);
            let report = service.reconcile().await?;
            eprintln!(
                "boxes 启动对账完成：接管 {} 个容器，清理 {} 个孤儿容器",
                report.adopted, report.removed
            );

            let socket = config.socket_path();
            let group = if config.socket_group.trim().is_empty() {
                None
            } else {
                Some(boxes::config::resolve_group(&config.socket_group)?)
            };
            let options = daemon::SocketOptions {
                mode: config.socket_mode_bits(),
                group,
            };
            let listener = daemon::bind_unix_with(&socket, options).await?;

            let reaper = tokio::spawn({
                let service = Arc::clone(&service);
                let interval = config.reaper_interval();
                async move {
                    let mut ticker = tokio::time::interval(interval);
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    ticker.tick().await;
                    loop {
                        ticker.tick().await;
                        let removed = service.reap_idle(Instant::now()).await;
                        if !removed.is_empty() {
                            eprintln!("boxes：空闲回收租户容器: {}", removed.join(", "));
                        }
                    }
                }
            });

            eprintln!("boxes 正在监听 {}", socket.display());
            let access = Arc::new(boxes::tenant::TenantAccess::new(
                boxes::config::current_uid_gid().0,
                &config.tenants,
            ));
            let mut result: Result<(), Box<dyn std::error::Error>> = Ok(());
            tokio::select! {
                served = daemon::serve_unix(listener, Arc::clone(&service), access) => {
                    result = served.map_err(Into::into);
                }
                _ = shutdown_signal() => {
                    eprintln!("boxes 收到退出信号，停止运行中的租户容器");
                }
            }
            reaper.abort();
            service.shutdown().await;
            match tokio::fs::remove_file(&socket).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => eprintln!("boxes：删除套接字 {} 失败：{error}", socket.display()),
            }
            result?;
        }
        Command::Mcp { tenant } => {
            daemon::proxy_stdio(config.socket_path(), &tenant).await?;
        }
    }
    Ok(())
}

/// 等退出信号：Ctrl-C 或 Unix SIGTERM。
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            eprintln!("boxes：监听 Ctrl-C 失败：{error}");
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                let _ = signal.recv().await;
            }
            Err(error) => {
                eprintln!("boxes：监听 SIGTERM 失败：{error}");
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
