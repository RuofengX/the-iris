//! 单进程后端端到端测试：把 infer / boxes / khala 真的在测试进程里跑起来，
//! 连一遍、停一遍。
//!
//! 默认被忽略（需要本机有一个可用的容器引擎；用 `--ignored` 显式开启）：
//!
//! ```sh
//! IRIS_APP_E2E_ENGINE=podman \
//!   cargo test --test native_backend -- --ignored --nocapture
//! ```
//!
//! `IRIS_APP_E2E_ENGINE` 是设置里「容器引擎」那一栏的原文：命令（`podman`、`docker`、
//! `wsl -d iris-app -u iris podman`）或引擎地址（`unix://...`、`npipe://...`）。

use iris_app::backend;
use iris_app::client::boxes::BoxesApi;
use iris_app::client::infer::InferClient;
use iris_app::settings::{ContainerEngine, Settings};

fn engine() -> ContainerEngine {
    ContainerEngine {
        value: std::env::var("IRIS_APP_E2E_ENGINE").unwrap_or_else(|_| "podman".to_string()),
    }
}

#[tokio::test]
#[ignore = "需要本机容器引擎；用 --ignored 显式开启"]
async fn 三个服务在同一个进程里能启动_连上_再停掉() {
    let data_dir =
        std::env::temp_dir().join(format!("iris-app-embedded-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(&data_dir).expect("建临时数据目录");
    let mut settings = Settings::default();
    settings.provider.model = "deepseek-chat".to_string();
    settings.engine = engine();

    let started = backend::start(&settings, Some("sk-e2e-secret"), &data_dir)
        .await
        .expect("启动单进程后端");
    assert!(
        started.warnings.is_empty(),
        "不应有告警：{:?}",
        started.warnings
    );
    let connection = started.connection.clone();
    assert_eq!(connection.boxes_tenant, backend::DEFAULT_TENANT);
    assert!(connection.infer_url.starts_with("http://127.0.0.1:"));
    assert!(connection.boxes.is_some());

    // 真连一次 infer 与 boxes（凭据来自进程内存，不是文件）。
    let infer = InferClient::new(&connection.infer_url, connection.infer_token.clone());
    assert!(infer.health().await, "infer 应可健康检查");
    let cards = infer.list_cards().await.expect("列卡片");
    assert!(
        cards.iter().any(|card| card.id == "iris"),
        "应有默认卡片 iris"
    );
    let boxes = BoxesApi::new(&connection).expect("构造 boxes 管理客户端");
    let _ = boxes.list_sandboxes().await.expect("列沙箱");

    // 密钥只落在 0600 的 provider.key。
    let key = std::fs::read_to_string(data_dir.join("backend/provider.key")).unwrap_or_default();
    assert_eq!(key.trim(), "sk-e2e-secret");
    // 进程内 token 不落盘。
    assert!(
        !data_dir.join("backend/infer.token").exists(),
        "单进程模式不应该把 token 写进文件"
    );

    started.stop().await;
    let _ = std::fs::remove_dir_all(&data_dir);
}
