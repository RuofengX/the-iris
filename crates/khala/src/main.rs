//! khala：可查询推理图库的守护进程入口，同时提供 stdio 代理。
//!
//! 用法：
//! - `khala serve` 监听 Unix 域套接字：读端点（查询工具）与写端点（图编辑等）；
//!   收到 Ctrl-C 或 SIGTERM 时停止接受新连接、取消在飞节点、关闭所有图会话、
//!   删除套接字文件后正常退出。
//! - `khala mcp [--endpoint read|write]` 把标准输入输出桥接到读/写端点，
//!   客户端只需会说 stdio。
//! - `khala node-mcp --socket <path>` 把 stdio 桥接到节点作用域端点；路径就是
//!   本次节点尝试的凭据（由 khala 放进 A2A metadata，交给 infer 侧环境）。
//!
//! 配置路径：`--config` 优先，缺省 `XDG_CONFIG_HOME/iris/khala.toml`，再其次
//! `~/.config/iris/khala.toml`；低优先级还会读 irisOS 分发的
//! `/etc/iris/khala.toml`、内核 cmdline 的 `irisos.*` 与 `IRIS_*` 环境变量。
//! khala 不读 infer 与 irish 的配置文件。

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use core::config::{Config, user_config_path};
use khala::config::{KhalaConfig, MODULE};
use khala::daemon::{self, App, ReadHandler, WriteHandler};

/// 命令行参数。
#[derive(Parser)]
#[command(name = "khala", version, about = "the-iris 可查询推理图库")]
struct Args {
    /// 配置文件路径。缺省遵循 XDG 规则。
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

/// MCP 端点。
#[derive(Clone, Copy, Debug, ValueEnum)]
enum Endpoint {
    /// 读端点：只查询。
    Read,
    /// 写端点：图编辑、运行控制、经验与方法写入。
    Write,
}

/// 子命令。
#[derive(Subcommand)]
enum Command {
    /// 监听 Unix 域套接字，提供读/写 MCP 服务。
    Serve,
    /// 把标准输入输出接到守护进程的读或写端点。
    Mcp {
        /// 连接哪个端点，默认读端点。
        #[arg(long, value_enum, default_value_t = Endpoint::Read)]
        endpoint: Endpoint,
        /// 直接指定套接字路径（覆盖按配置推导的路径）。
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// 把标准输入输出接到节点作用域 MCP 端点。
    NodeMcp {
        /// 节点作用域套接字路径（凭据）。
        #[arg(long)]
        socket: PathBuf,
    },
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
    let config_path = args.config.unwrap_or_else(|| user_config_path(MODULE));
    // 不用 load_or_create：在 iris 用户家目录生成默认配置会盖掉
    // /etc/iris/khala.toml 里的 [daemon] socket_path（跨 UID 通道）。
    let config = Config::load(MODULE, &config_path)?;
    let khala_config = KhalaConfig::load(&config_path)?;

    match args.command {
        Command::Serve => {
            let read_socket = khala_config.control_socket_path(&config.daemon_socket());
            let write_socket = daemon::write_socket_path(&read_socket);
            let options = daemon::SocketOptions {
                mode: khala_config.socket_mode_bits(),
                group: if khala_config.socket_group.trim().is_empty() {
                    None
                } else {
                    Some(khala::config::resolve_group(&khala_config.socket_group)?)
                },
            };
            let read_listener = daemon::bind_unix_with(&read_socket, options).await?;
            let write_listener = daemon::bind_unix_with(&write_socket, options).await?;
            let app = Arc::new(App::from_config(config, khala_config).await?);
            eprintln!(
                "khala 正在监听 {}（读）与 {}（写）",
                read_socket.display(),
                write_socket.display()
            );
            let read_serve = daemon::serve_unix(read_listener, ReadHandler::new(app.clone()));
            let write_serve = daemon::serve_unix(write_listener, WriteHandler::new(app.clone()));
            tokio::pin!(read_serve);
            tokio::pin!(write_serve);
            let mut result: Result<(), Box<dyn std::error::Error>> = Ok(());
            tokio::select! {
                served = &mut read_serve => {
                    result = served.map_err(Into::into);
                }
                served = &mut write_serve => {
                    result = served.map_err(Into::into);
                }
                _ = shutdown_signal() => {
                    eprintln!("khala 收到退出信号，关闭图会话");
                    app.shutdown_all().await;
                }
            }
            for socket in [&read_socket, &write_socket] {
                match tokio::fs::remove_file(socket).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        eprintln!("khala：删除套接字 {} 失败：{error}", socket.display())
                    }
                }
            }
            result?;
        }
        Command::Mcp { endpoint, socket } => {
            let read_socket = khala_config.control_socket_path(&config.daemon_socket());
            let socket = socket.unwrap_or_else(|| match endpoint {
                Endpoint::Read => read_socket.clone(),
                Endpoint::Write => daemon::write_socket_path(&read_socket),
            });
            daemon::proxy_stdio(socket).await?;
        }
        Command::NodeMcp { socket } => {
            daemon::proxy_stdio(socket).await?;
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
