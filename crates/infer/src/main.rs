//! infer 的入口：A2A 推理服务器。
//!
//! 配置只从 `IRIS_INFER__*` 环境变量读（变量表见 `docs/design/config.md`）：
//! 标量与子表按 `__` 分层，`CLIENTS`/`AGENTS`/`TASK_MCP_COMMANDS`/`MCP_COMMANDS`
//! 是装 JSON 文本的单个环境变量。没有配置文件、没有 `--config`，也不生成默认配置。

use clap::{Parser, Subcommand};
use infer::config::Config;

/// 命令行参数。
#[derive(Parser)]
#[command(name = "infer", version, about = "the-iris A2A 推理服务器")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

/// 子命令。
#[derive(Subcommand)]
enum Command {
    /// 启动 A2A 推理服务。
    Serve,
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("infer: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let config = Config::load()?;

    match args.command {
        Command::Serve => {
            let server = infer::server::build(&config).await?;
            eprintln!("infer 正在监听 {}", server.listen());
            if let Some(socket) = server.socket_path() {
                eprintln!("infer 正在监听套接字 {}", socket.display());
            }
            server.run().await?;
        }
    }
    Ok(())
}
