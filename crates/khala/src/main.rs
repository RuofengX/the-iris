//! khala：可查询推理图库的守护进程入口。
//!
//! 用法：`khala serve` 监听 Unix 域套接字：读端点（查询工具）与写端点（图编辑
//! 等），两者都是 Streamable HTTP MCP（路径 `/mcp`）；收到 Ctrl-C 或 SIGTERM
//! 时停止接受新连接、取消在飞节点、关闭所有图会话、删除套接字文件后正常退出。
//! 节点作用域端点由守护进程在每次节点尝试的随机套接字上直接提供，不再提供
//! stdio 桥接子命令。
//!
//! 配置只从 `IRIS_KHALA__*` 环境变量读（变量表见 `docs/design/config.md`）：
//! 标量与子表按 `__` 分层。没有配置文件、没有 `--config`，也不生成默认配置。

use std::sync::Arc;

use clap::{Parser, Subcommand};
use core::daemon::{SocketOptions, bind_unix_with, shutdown_signal};
use khala::config::KhalaConfig;
use khala::daemon::{self, App, Handler, Surface};

/// 命令行参数。
#[derive(Parser)]
#[command(name = "khala", version, about = "the-iris 可查询推理图库")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

/// 子命令。
#[derive(Subcommand)]
enum Command {
    /// 监听 Unix 域套接字，提供读/写 Streamable HTTP MCP 服务（路径 /mcp）。
    Serve,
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
    let khala_config = KhalaConfig::load()?;

    match args.command {
        Command::Serve => {
            // 写凭据先读完并校验：配置不完整时不要等套接字绑好了才发现。
            let write_auth = match khala_config.write_token()? {
                Some(token) => Some(Arc::new(token)),
                None => {
                    eprintln!(
                        "khala：警告：未配置 IRIS_KHALA__WRITE_TOKEN_FILE，写端点不要求凭据；任何能访问写端点套接字的进程都能写图"
                    );
                    None
                }
            };
            let read_socket = khala_config.control_socket_path();
            let write_socket = daemon::write_socket_path(&read_socket);
            let options = SocketOptions {
                mode: 0o660,
                group: None,
            };
            let read_listener = bind_unix_with(&read_socket, options).await?;
            let write_listener = bind_unix_with(&write_socket, options).await?;
            let app = Arc::new(App::from_config(khala_config).await?);
            eprintln!(
                "khala 正在监听 {}（读）与 {}（写）",
                read_socket.display(),
                write_socket.display()
            );
            let read_serve =
                daemon::serve_mcp(read_listener, Handler::new(app.clone(), Surface::Read));
            let write_serve = daemon::serve_mcp_with_auth(
                write_listener,
                Handler::new(app.clone(), Surface::Write),
                write_auth,
            );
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
                _ = shutdown_signal("khala") => {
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
    }
    Ok(())
}
