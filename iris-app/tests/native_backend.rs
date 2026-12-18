//! 本机原生后端端到端测试：用真实二进制（infer / boxes / khala）跑一遍拉起、
//! 连接、复用与停止。
//!
//! 默认被忽略（需要先构建三个后端二进制、且本机有一个可用的容器引擎）：
//!
//! ```sh
//! IRIS_APP_BIN_DIR=<仓库>/target/debug \
//!   IRIS_APP_E2E_ENGINE_CLI=podman \
//!   cargo test --test native_backend -- --ignored --nocapture
//! ```
//!
//! `IRIS_APP_E2E_ENGINE_CLI` 给 boxes 的引擎命令行（如 `podman`、`wsl -d iris-app -u
//! iris podman`）；也可以改用 `IRIS_APP_E2E_ENGINE_ENDPOINT` 给套接字端点。

use iris_app::backend::NativeBackend;
use iris_app::client::boxes::BoxesApi;
use iris_app::client::infer::InferClient;
use iris_app::settings::{BoxesEngine, Settings};

fn engine() -> BoxesEngine {
    match (
        std::env::var("IRIS_APP_E2E_ENGINE_CLI"),
        std::env::var("IRIS_APP_E2E_ENGINE_ENDPOINT"),
    ) {
        (Ok(command), _) if !command.trim().is_empty() => BoxesEngine::Cli { command },
        (_, Ok(endpoint)) if !endpoint.trim().is_empty() => BoxesEngine::Socket { endpoint },
        _ => panic!("设 IRIS_APP_E2E_ENGINE_CLI 或 IRIS_APP_E2E_ENGINE_ENDPOINT"),
    }
}

#[tokio::test]
#[ignore = "需要真实 infer/boxes/khala 二进制与容器引擎；用 --ignored 显式开启"]
async fn 本机原生后端能被拉起并连接() {
    let data_dir = std::env::temp_dir().join(format!("iris-app-native-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(&data_dir).expect("建临时数据目录");
    let mut settings = Settings::default();
    settings.provider.model = "e2e-model".to_string();
    settings.boxes = engine();

    let backend = NativeBackend::new(data_dir.clone());
    let connection = backend
        .ensure_ready(&settings, Some("sk-e2e-secret"))
        .expect("拉起本机后端");
    assert!(connection.infer_url.starts_with("http://127.0.0.1:"));
    assert_eq!(connection.boxes_tenant, "iris");
    assert!(connection.boxes.is_some());

    // 配置没变、服务还在：复用同一组端口，不重启。
    let reused = backend
        .ensure_ready(&settings, None)
        .expect("复用已运行的后端");
    assert_eq!(reused.infer_url, connection.infer_url);
    assert_eq!(
        reused.boxes.as_ref().map(|endpoint| &endpoint.url),
        connection.boxes.as_ref().map(|endpoint| &endpoint.url)
    );

    // 真连一次 infer 与 boxes（凭据来自刚生成的 0600 文件）。
    let infer = InferClient::new(&connection.infer_url, connection.infer_token.clone());
    assert!(infer.health().await, "infer 应可健康检查");
    let boxes = BoxesApi::new(&connection).expect("构造 boxes 管理客户端");
    let sandboxes = boxes.list_sandboxes().await.expect("列沙箱");
    assert!(
        sandboxes.iter().all(|item| !item.tenant.is_empty()),
        "沙箱列表结构应可解析"
    );

    // 密钥只落在数据目录下 0600 的 provider.key，不进任何配置文件。
    let key = std::fs::read_to_string(data_dir.join("backend/provider.key")).unwrap_or_default();
    assert_eq!(key.trim(), "sk-e2e-secret");

    backend.stop().expect("停掉本机后端");
    let _ = std::fs::remove_dir_all(&data_dir);
}
