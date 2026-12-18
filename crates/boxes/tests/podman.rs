//! 真实 Podman 端到端测试：默认跳过，没有 Podman 环境时 `cargo test` 不会失败。
//!
//! 手动运行（需要本机 rootless Podman 的 `podman.socket` 与本地镜像）：
//!
//! ```sh
//! # 默认镜像 docker.io/library/debian:12-slim 不存在时，先 podman pull，或加 IRIS_BOXES_TEST_ALLOW_PULL=1
//! IRIS_BOXES_TEST_PODMAN=1 cargo test -p boxes --test podman -- --nocapture
//! # 可选覆盖（三处真实 Podman 测试环境变量命名一致）：
//! IRIS_BOXES_TEST_PODMAN=1 \
//! IRIS_BOXES_TEST_PODMAN_SOCKET=unix:///run/user/1000/podman/podman.sock \
//! IRIS_BOXES_TEST_IMAGE=docker.io/library/alpine:3 \
//! IRIS_BOXES_TEST_ALLOW_PULL=1 \
//! cargo test -p boxes --test podman -- --nocapture
//! ```
//!
//! 覆盖真实 `podman exec` 的 `shell`（前台 `cat`）与 `fs_write` / `fs_read`
//! 各一次；容器与临时工作目录在结束时清理。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use boxes::backend::ContainerBackend;
use boxes::backend::engine::EngineBackend;
use boxes::config::{Config, default_engine_endpoint};
use boxes::fs::{ReadArgs, ReadEncoding, WriteArgs, WriteEncoding};
use boxes::service::Service;
use boxes::shell::{ShellAction, ShellArgs, ShellMode};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "the-iris-boxes-podman-{}-{label}-{id}",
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
async fn 真实_podman_的_shell_与文件读写() {
    if std::env::var("IRIS_BOXES_TEST_PODMAN").ok().as_deref() != Some("1") {
        eprintln!(
            "跳过真实 Podman 测试：设置 IRIS_BOXES_TEST_PODMAN=1 后运行 cargo test -p boxes --test podman -- --nocapture"
        );
        return;
    }

    let dir = TempWorkspace::new("e2e");
    let socket = std::env::var("IRIS_BOXES_TEST_PODMAN_SOCKET")
        .or_else(|_| std::env::var("IRIS_BOXES__ENGINE_ENDPOINT"))
        .unwrap_or_else(|_| default_engine_endpoint());
    let image = std::env::var("IRIS_BOXES_TEST_IMAGE").unwrap_or_else(|_| Config::default().image);
    let allow_image_pull = std::env::var("IRIS_BOXES_TEST_ALLOW_PULL").ok().as_deref() == Some("1");
    let config = Config {
        engine_endpoint: socket,
        image,
        allow_image_pull,
        workspace_root: dir.0.join("workspaces").to_string_lossy().into_owned(),
        socket_path: dir.0.join("boxes.sock").to_string_lossy().into_owned(),
        // 与产品默认一致用 SELinux :Z 重标记；在 enforcing 的宿主（如 bootc 镜像）上，
        // selinux_relabel=false 时容器内读 bind 挂的工作目录会 Permission denied。
        selinux_relabel: true,
        ..Config::default()
    };
    let backend: Arc<dyn ContainerBackend> = match EngineBackend::connect(
        &config.engine_endpoint(),
        config.engine_timeout_secs,
        config.engine_choice().unwrap(),
    )
    .await
    {
        Ok(backend) => Arc::new(backend),
        Err(error) => panic!(
            "真实引擎测试需要可连接的容器引擎（{}）：{error}",
            config.engine_endpoint
        ),
    };
    let service = Service::new(config, backend.clone()).expect("构造 boxes 服务失败");
    let tenant = format!("podman-test-{}", std::process::id());
    let state = service.ensure_ready(&tenant).await.unwrap_or_else(|error| {
        panic!("创建真实租户容器失败（可用镜像缺失时先 podman pull）：{error}")
    });
    let container = state.container_name();

    // 先写文件：宿主工作目录与容器 /workspace 是同一份 bind 挂载。
    let path = "real-podman.txt";
    let content = "hello from boxes real podman";
    let written = boxes::fs::write(
        &state,
        WriteArgs {
            path: path.to_string(),
            content: content.to_string(),
            encoding: WriteEncoding::Utf8,
        },
    )
    .await
    .expect("真实 fs_write 失败");
    assert!(written.contains("\"bytes_written\""), "写入结果：{written}");

    // 真实 podman exec 跑一次 shell 命令，验证容器里能看到刚写的文件。
    let shell_out = boxes::shell::execute(
        &service,
        &state,
        ShellArgs {
            action: ShellAction::Run,
            command: Some(format!("cat /workspace/{path}")),
            mode: ShellMode::Foreground,
            session: None,
            timeout_secs: Some(60),
            input: None,
            raw: false,
            lines: None,
        },
    )
    .await
    .expect("真实 shell 调用失败");
    assert!(shell_out.contains("退出码: 0"), "shell 结果：{shell_out}");
    assert!(
        shell_out.contains(content),
        "容器内应读到文件内容：{shell_out}"
    );

    // 再读一次文件：真实 fs_read 从工作目录读回同样内容。
    let read = boxes::fs::read(
        &state,
        ReadArgs {
            path: path.to_string(),
            offset: None,
            limit: None,
            encoding: ReadEncoding::Auto,
        },
    )
    .await
    .expect("真实 fs_read 失败");
    let read_json: serde_json::Value = serde_json::from_str(&read).expect("读取结果应为 JSON");
    assert_eq!(read_json["encoding"], "utf8", "读取结果：{read}");
    assert_eq!(read_json["content"], content, "读取结果：{read}");

    // 清理：停止并删除测试容器，临时目录由 Drop 删除。
    service.shutdown().await;
    if let Err(error) = backend.remove_container(&container).await {
        eprintln!("删除测试容器 {container} 失败：{error}");
    }
}
