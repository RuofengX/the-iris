//! infer 的入口：A2A 推理服务器。
//!
//! 配置路径与 irish 一致：`--config` 优先，其次
//! `XDG_CONFIG_HOME/iris/config.toml`，缺省 `~/.config/iris/config.toml`。
//! 但这里**不生成**默认文件：infer 作为系统服务运行时 HOME 是自己的状态目录，
//! 在那里生成一份默认配置会盖掉 `/etc/iris/config.toml` 里的 `[infer]`。

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use core::config::Config;

/// 命令行参数。
#[derive(Parser)]
#[command(name = "infer", version, about = "the-iris A2A 推理服务器")]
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
    let path = args.config.unwrap_or_else(Config::default_path);
    let config = Config::load(&path)?;

    match args.command {
        Command::Serve => {
            let server = infer::server::build(&config).await?;
            eprintln!("infer 正在监听 {}", server.listen());
            server.run().await?;
        }
    }
    Ok(())
}

