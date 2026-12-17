//! boxes 命令行入口。
//!
//! - `boxes serve`：监听 Unix 域套接字，按租户管理 rootless Podman 容器，
//!   在 `/tenants/{tenant}/mcp` 上提供 Streamable HTTP MCP 工具。启动时对账
//!   孤儿容器，后台定期回收空闲容器。
//!
//! 配置只从 `IRIS_BOXES__*` 环境变量读（变量表见 `docs/design/config.md`）：
//! 标量按 `__` 分层，`IRIS_BOXES__TENANTS` 是装 JSON 的租户授权。没有配置文件、
//! 没有 `--config`，也不生成默认配置。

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
    #[command(subcommand)]
    command: Command,
}

/// 子命令。
#[derive(Subcommand)]
enum Command {
    /// 监听 Unix 域套接字，提供按租户隔离的 Streamable HTTP MCP 服务。
    Serve,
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
    let config = Config::load()?;

    match args.command {
        Command::Serve => {
            let backend = Arc::new(
                PodmanBackend::connect(config.podman_socket(), config.podman_timeout_secs).await?,
            );
            let service = Arc::new(Service::new(config.clone(), backend)?);

            // 先绑定 Unix 套接字（活着的监听会报 AlreadyRunning，天然就是单实例锁），
            // 再做启动对账；否则第二个实例会先把正在运行实例的容器当孤儿删掉，
            // 然后自己才在绑定时失败。
            let socket = config.socket_path();
            let options = daemon::SocketOptions {
                mode: 0o660,
                group: None,
            };
            let listener = daemon::bind_unix_with(&socket, options).await?;

            let report = service.reconcile().await?;
            eprintln!(
                "boxes 启动对账完成：接管 {} 个容器，清理 {} 个孤儿容器，{} 个清理失败（保留待下次）",
                report.adopted, report.removed, report.failed
            );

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
                _ = core::daemon::shutdown_signal("boxes") => {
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
    }
    Ok(())
}
