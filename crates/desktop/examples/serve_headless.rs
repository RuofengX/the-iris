//! 无头（不开 Tauri 窗口）启动完整 iris-app 宿主的开发辅助入口。
//!
//! 环境变量：
//! - `IRIS_HEADLESS_LISTEN`：回环监听地址（默认 `127.0.0.1:5195`）
//! - `IRIS_HEADLESS_PEER_LISTEN`：对端 HTTPS 监听地址（默认 `127.0.0.1:47630`）
//! - `IRIS_HEADLESS_DATA_DIR`：数据目录（默认 `target/headless-host-data`）
//! - `IRIS_HEADLESS_DIST`：前端产物目录（默认 `iris-app/dist`）

use std::path::PathBuf;

use iris_app::host::{HostOptions, run};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let listen =
        std::env::var("IRIS_HEADLESS_LISTEN").unwrap_or_else(|_| "127.0.0.1:5195".to_string());
    let peer_listen = std::env::var("IRIS_HEADLESS_PEER_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:47630".to_string());
    let data_dir = std::env::var("IRIS_HEADLESS_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("target/headless-host-data"));
    let dist = std::env::var("IRIS_HEADLESS_DIST")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("iris-app/dist"));

    let shutdown = core::Cancel::new();
    let signal_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        signal_shutdown.cancel();
    });

    run(
        HostOptions {
            listen,
            dist,
            data_dir: Some(data_dir),
            peer_listen: Some(peer_listen),
            allow_mdns: false,
            window_manager: None,
            browser_file_picker: None,
        },
        |ready| eprintln!("无头宿主已就绪：{}", ready.base_url),
        shutdown,
    )
    .await
}
