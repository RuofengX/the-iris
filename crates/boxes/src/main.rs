//! boxes 命令行入口。
//!
//! - `boxes serve`：监听 Unix 域套接字，按租户管理沙盒容器，在
//!   `/tenants/{tenant}/mcp` 上提供 Streamable HTTP MCP 工具。启动时对账孤儿容器，
//!   后台定期回收空闲容器。容器引擎由 `IRIS_BOXES__ENGINE`（auto/podman/docker）
//!   与两种接线之一决定：`IRIS_BOXES__ENGINE_ENDPOINT`（套接字：unix://、npipe://、
//!   ssh://）或 `IRIS_BOXES__ENGINE_CLI`（命令行：podman、docker、
//!   `wsl -d <发行版> -u iris podman`）。
//! - 配置了 `IRIS_BOXES__UPSTREAM__*` 时进入转发模式：不连引擎，只服务上游那个
//!   租户，把 MCP 工具调用转给上游 boxes。
//!
//! 配置只从 `IRIS_BOXES__*` 环境变量读（变量表见 `docs/design/config.md`）：
//! 标量按 `__` 分层，`IRIS_BOXES__TENANTS` 是装 JSON 的租户授权。没有配置文件、
//! 没有 `--config`，也不生成默认配置。

use std::sync::Arc;
use std::time::Instant;

use boxes::backend::cli::CliBackend;
use boxes::backend::engine::EngineBackend;
use boxes::backend::{ContainerBackend, EngineTarget};
use boxes::config::Config;
use boxes::daemon::{self, DaemonBackend};
use boxes::service::Service;
use clap::{Parser, Subcommand};

/// 命令行参数。
#[derive(Parser)]
#[command(
    name = "boxes",
    version,
    about = "the-iris 沙盒 MCP 服务（Podman / Docker / SSH / 上游 boxes 转发）"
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
            // 对外 HTTP 端点的配置先取完并校验；缺凭据/租户时启动即失败。
            let http = match (config.http_listen(), config.http_token()?) {
                (Some(listen), Some(token)) => Some((
                    listen,
                    daemon::HttpTenants::from_config(&config),
                    Arc::new(token),
                )),
                (None, _) => None,
                (Some(_), None) => {
                    return Err(
                        "配置了对外 HTTP 监听但缺少 Bearer 凭据文件（IRIS_BOXES__HTTP__TOKEN_FILE）"
                            .into(),
                    );
                }
            };
            // 上游转发模式（IRIS_BOXES__UPSTREAM__*）：不连容器引擎，只服务上游
            // 的那个租户，把 MCP 请求转给上游 boxes。
            let (backend, service): (Arc<DaemonBackend>, Option<Arc<Service>>) = match (
                config.upstream_url(),
                config.upstream_tenant(),
            ) {
                (Some(url), Some(tenant)) => {
                    let token = config.upstream_token()?.ok_or(
                            "配置了 IRIS_BOXES__UPSTREAM__URL 但没有可用的 IRIS_BOXES__UPSTREAM__TOKEN_FILE",
                        )?;
                    let server = core::McpServer::connect(core::McpConfig {
                        name: "boxes-upstream".to_string(),
                        url: Some(url.clone()),
                        authorization: Some(token.authorization()),
                        ..core::McpConfig::default()
                    })
                    .await?;
                    eprintln!("boxes 进入上游转发模式：{url}（租户 {tenant}）");
                    (DaemonBackend::upstream(Arc::new(server), url, tenant), None)
                }
                _ => {
                    let choice = config.engine_choice()?;
                    let backend: Arc<dyn ContainerBackend> = match config.engine_target()? {
                        EngineTarget::Endpoint(_) => {
                            let endpoint = config.engine_endpoint();
                            let engine = EngineBackend::connect(
                                &endpoint,
                                config.engine_timeout_secs,
                                choice,
                            )
                            .await?;
                            eprintln!(
                                "boxes 使用 {} 引擎：{}",
                                engine.kind().label(),
                                engine.endpoint()
                            );
                            Arc::new(engine)
                        }
                        EngineTarget::Cli(command) => {
                            let cli =
                                CliBackend::connect(command, config.engine_timeout_secs, choice)
                                    .await?;
                            eprintln!(
                                "boxes 使用 {} CLI：{}",
                                cli.kind().label(),
                                cli.command_line()
                            );
                            Arc::new(cli)
                        }
                    };
                    let service = Arc::new(Service::new(config.clone(), backend)?);
                    (DaemonBackend::local(Arc::clone(&service)), Some(service))
                }
            };

            // 先绑定 Unix 套接字（活着的监听会报 AlreadyRunning，天然就是单实例锁），
            // 再做启动对账；否则第二个实例会先把正在运行实例的容器当孤儿删掉，
            // 然后自己才在绑定时失败。
            let socket = config.socket_path();
            let options = daemon::SocketOptions {
                mode: 0o660,
                group: None,
            };
            let listener = daemon::bind_unix_with(&socket, options).await?;
            let tcp = match &http {
                Some((listen, _, _)) => Some(tokio::net::TcpListener::bind(listen).await.map_err(
                    |error| {
                        std::io::Error::new(error.kind(), format!("监听 {listen} 失败: {error}"))
                    },
                )?),
                None => None,
            };

            if let Some(service) = &service {
                let report = service.reconcile().await?;
                eprintln!(
                    "boxes 启动对账完成：接管 {} 个容器，清理 {} 个孤儿容器，{} 个清理失败（保留待下次）",
                    report.adopted, report.removed, report.failed
                );
            }

            let reaper = match &service {
                Some(service) => tokio::spawn({
                    let service = Arc::clone(service);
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
                }),
                None => tokio::spawn(std::future::pending::<()>()),
            };

            eprintln!("boxes 正在监听 {}", socket.display());
            if let Some((listen, tenants, _)) = &http {
                eprintln!(
                    "boxes 正在监听 http://{listen}/tenants/<tenant>/mcp（对外 HTTP，需 Bearer 凭据；租户范围：{}）",
                    if tenants.allow_all {
                        "任意合法租户".to_string()
                    } else {
                        tenants.tenants.join(", ")
                    }
                );
            }
            let access = Arc::new(boxes::tenant::TenantAccess::new(
                boxes::config::current_uid_gid().0,
                &config.tenants,
            ));
            let uds_serve = daemon::serve_unix(listener, Arc::clone(&backend), access);
            let tcp_backend = Arc::clone(&backend);
            let tcp_serve = async move {
                match (tcp, http) {
                    (Some(listener), Some((_, tenants, token))) => {
                        daemon::serve_tcp(listener, tcp_backend, tenants, token).await
                    }
                    _ => std::future::pending().await,
                }
            };
            tokio::pin!(uds_serve);
            tokio::pin!(tcp_serve);
            let mut result: Result<(), Box<dyn std::error::Error>> = Ok(());
            tokio::select! {
                served = &mut uds_serve => {
                    result = served.map_err(Into::into);
                }
                served = &mut tcp_serve => {
                    result = served.map_err(Into::into);
                }
                _ = core::daemon::shutdown_signal("boxes") => {
                    eprintln!("boxes 收到退出信号，停止运行中的租户容器");
                }
            }
            reaper.abort();
            if let Some(service) = &service {
                service.shutdown().await;
            }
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
