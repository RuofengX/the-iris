//! 真实 Podman 的**命令行**引擎接线端到端测试：默认跳过。
//!
//! 手动运行（需要本机 rootless Podman 的命令行与本地镜像）：
//!
//! ```sh
//! IRIS_BOXES_TEST_PODMAN_CLI=1 \
//! IRIS_BOXES_TEST_IMAGE=docker.io/library/alpine:3 \
//! cargo test -p boxes --test cli_podman -- --nocapture
//! ```
//!
//! 用 `IRIS_BOXES_TEST_PODMAN_CLI` 也可以给带前缀的命令（如 `wsl -d iris-app -u iris podman`）。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use boxes::backend::ContainerBackend;
use boxes::backend::cli::CliBackend;
use boxes::config::Config;
use boxes::service::Service;
use boxes::shell::{self, ShellAction, ShellArgs, ShellMode};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "the-iris-boxes-cli-{}-{label}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录失败");
        Self(dir)
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn 真实_podman_命令行的_建容器与前台_shell() {
    let Ok(command) = std::env::var("IRIS_BOXES_TEST_PODMAN_CLI") else {
        eprintln!("跳过真实 Podman 命令行测试：设置 IRIS_BOXES_TEST_PODMAN_CLI=1 后运行");
        return;
    };
    // `=1` 表示用默认的 `podman`。
    let command = if command == "1" {
        vec!["podman".to_string()]
    } else {
        command
            .split_ascii_whitespace()
            .map(str::to_string)
            .collect()
    };
    let dir = TempWorkspace::new("e2e");
    let image = std::env::var("IRIS_BOXES_TEST_IMAGE")
        .unwrap_or_else(|_| "docker.io/library/alpine:3".to_string());
    let config = Config {
        engine_cli: command.join(" "),
        image,
        allow_image_pull: false,
        workspace_root: dir.0.join("workspaces").to_string_lossy().into_owned(),
        socket_path: dir.0.join("boxes.sock").to_string_lossy().into_owned(),
        selinux_relabel: true,
        ..Config::default()
    };
    config.validate().expect("配置应合法");
    let backend: Arc<dyn ContainerBackend> = Arc::new(
        CliBackend::connect(
            config.engine_cli_tokens().unwrap().unwrap(),
            config.engine_timeout_secs,
            config.engine_choice().unwrap(),
        )
        .await
        .expect("连接真实 podman 命令行失败"),
    );
    let service = Service::new(config, backend.clone()).expect("构造 boxes 服务失败");
    let tenant = format!("cli-test-{}", std::process::id());
    let state = service.ensure_ready(&tenant).await.unwrap_or_else(|error| {
        panic!("用命令行建真实租户容器失败（镜像缺失时先 podman pull）：{error}")
    });

    let args = ShellArgs {
        action: ShellAction::Run,
        command: Some("echo hello-from-cli && pwd".to_string()),
        mode: ShellMode::Foreground,
        session: None,
        timeout_secs: Some(60),
        input: None,
        raw: false,
        lines: None,
    };
    let output = shell::execute(&service, &state, args)
        .await
        .expect("前台 shell 应成功");
    assert!(output.contains("退出码: 0"), "实际输出：{output}");
    assert!(output.contains("hello-from-cli"), "实际输出：{output}");
    assert!(output.contains("/workspace"), "实际输出：{output}");

    backend
        .remove_container(&state.container_name())
        .await
        .unwrap();
}
