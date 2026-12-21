//! iris-app：单会话桌面智能体的宿主进程（命令行入口）。
//!
//! 真正的装配在 `iris_app_host::host`；桌面壳 `iris-desktop` 调用同一个函数，
//! 只是把窗口指到它给出的 `base_url`。

use std::path::PathBuf;

use clap::Parser;

/// 命令行参数。
#[derive(Parser, Debug)]
struct Args {
    /// 监听地址（回环）。
    #[arg(long, env = "IRIS_APP__LISTEN", default_value = "127.0.0.1:4173")]
    listen: String,
    /// 前端构建产物目录（`iris-app/dist`）。
    #[arg(long, env = "IRIS_APP__DIST", default_value = "iris-app/dist")]
    dist: PathBuf,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args = Args::parse();
    let shutdown = core::Cancel::new();
    {
        let signal = shutdown.clone();
        tokio::spawn(async move {
            core::daemon::shutdown_signal("iris-app").await;
            signal.cancel();
        });
    }
    iris_app_host::host::run(
        iris_app_host::host::HostOptions {
            listen: args.listen,
            dist: args.dist,
            data_dir: None,
        },
        |_| {},
        shutdown,
    )
    .await
}
