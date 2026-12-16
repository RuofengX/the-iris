//! infer 的入口：A2A 推理服务器。
//!
//! 配置路径：`--config` 优先，缺省 `XDG_CONFIG_HOME/iris/infer.toml`，再其次
//! `~/.config/iris/infer.toml`；低优先级还会读 irisOS 分发的
//! `/etc/iris/infer.toml`、内核 cmdline 的 `irisos.*` 与 `IRIS_*` 环境变量。
//! infer 不读其他模块的配置文件。
//! 这里**不生成**默认文件：infer 作为系统服务运行时 HOME 是自己的状态目录，
//! 在那里生成一份默认配置会盖掉 `/etc/iris/infer.toml` 里的 `[infer]`。

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use core::config::{Config, user_config_path};

/// 配置文件名里的模块名。
const MODULE: &str = "infer";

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
    let path = args.config.unwrap_or_else(|| user_config_path(MODULE));
    let config = Config::load(MODULE, &path)?;

    match args.command {
        Command::Serve => {
            let server = infer::server::build(&config).await?;
            eprintln!("infer 正在监听 {}", server.listen());
            server.run().await?;
        }
    }
    Ok(())
}
