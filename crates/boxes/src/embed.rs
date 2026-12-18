//! 进程内嵌入入口：宿主进程（`iris-app` 单进程）在自己的 tokio 运行时里直接跑
//! boxes 的 MCP 服务与租户管理，不把 boxes 当子进程拉起来。
//!
//! 与 `boxes serve` 的差别只在装配：
//! - 不绑 Unix 域套接字（配置里的 `socket_path` 不参与，也不删）；
//! - 不装信号处理，也不读 `IRIS_BOXES__HTTP__*` 的监听地址与凭据文件（端口与凭据
//!   由宿主给）；
//! - 生命周期归宿主：传进来的 `shutdown` future 到时先 `service.shutdown()` 停掉
//!   租户容器，再返回。
//!
//! 路由、鉴权、租户隔离、MCP 会话与沙箱管理全部复用 [`crate::daemon`]，这里不另
//! 造一套。

use std::sync::Arc;

use tokio::net::TcpListener;

use crate::backend::{BackendError, ContainerBackend};
use crate::config::{Config, ConfigError};
use crate::daemon::{self, DaemonBackend};
use crate::service::Service;
use crate::tenant::validate_tenant;

/// 嵌入模式用到的参数类型，从 `daemon` 转出方便宿主一处导入。
pub use crate::daemon::{HttpTenants, HttpToken};

/// 嵌入模式运行参数：宿主自己申请回环端口与生成 token。
#[derive(Clone, Debug)]
pub struct EmbeddedOptions {
    /// 对外 HTTP 的 Bearer 凭据（内存，不落盘）。构造时校验：非空、不含空白或控制字符。
    pub token: String,
    /// 允许访问的租户范围（`ALLOW_ALL_TENANTS=true` 时传 [`HttpTenants::new`] 的
    /// 空列表 + `allow_all = true`）。
    pub tenants: HttpTenants,
}

/// 嵌入模式启动失败。
#[derive(Debug, thiserror::Error)]
pub enum EmbeddedError {
    /// 嵌入模式的参数不满足要求（凭据非法、没有租户范围、不接受上游转发等）。
    #[error("嵌入模式参数无效: {0}")]
    Invalid(String),

    /// 配置校验失败。
    #[error(transparent)]
    Config(#[from] ConfigError),

    /// 连不上容器引擎。
    #[error(transparent)]
    Backend(#[from] BackendError),

    /// 启动对账失败。
    #[error("启动对账失败: {0}")]
    Reconcile(String),

    /// 对外 HTTP 服务出错。
    #[error("对外 HTTP 服务出错: {0}")]
    Io(#[from] std::io::Error),
}

/// 在宿主 Tokio 运行时里启动 boxes：按 `config` 连引擎，建 `Service`，做启动
/// 对账，再在传入的 `TcpListener` 上提供对外 HTTP（租户 MCP 与沙箱管理接口，
/// 全部 Bearer 保护）。
///
/// 不绑 Unix 域套接字、不装信号处理；`shutdown` future 到时先
/// `service.shutdown()` 停掉租户容器再返回 `Ok(())`（工作目录不动，下次启动可
/// 接管）。连引擎沿用 `boxes serve` 的接线判定（`engine_target()`）。
pub async fn serve_tcp_embedded(
    config: Config,
    listener: TcpListener,
    options: EmbeddedOptions,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), EmbeddedError> {
    let prepared = prepare(&config, options)?;
    let backend = connect_backend(&prepared.config).await?;
    let service = Arc::new(Service::new(prepared.config.clone(), backend)?);
    run(service, listener, prepared, shutdown).await
}

/// 同 [`serve_tcp_embedded`]，但容器后端由调用方给（宿主已连好的引擎，或单测的
/// mock 后端）。
pub async fn serve_with_backend(
    config: Config,
    backend: Arc<dyn ContainerBackend>,
    listener: TcpListener,
    options: EmbeddedOptions,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), EmbeddedError> {
    let prepared = prepare(&config, options)?;
    let service = Arc::new(Service::new(prepared.config.clone(), backend)?);
    run(service, listener, prepared, shutdown).await
}

/// 校验过的嵌入参数。
#[derive(Debug)]
struct Prepared {
    config: Config,
    tenants: HttpTenants,
    token: HttpToken,
}

/// 嵌入模式校验：清掉宿主环境里的 `IRIS_BOXES__HTTP__*`（端口与凭据由宿主给），
/// 走统一的 `validate()`，再校验嵌入参数本身。
fn prepare(config: &Config, options: EmbeddedOptions) -> Result<Prepared, EmbeddedError> {
    let invalid = EmbeddedError::Invalid;

    // 嵌入模式不接受上游转发：那是「把请求转给另一个 boxes」，而嵌入是自己在
    // 进程内跑真正的 boxes（直连引擎）。
    if config.upstream_url().is_some() {
        return Err(invalid(
            "嵌入模式不接受 IRIS_BOXES__UPSTREAM__URL：宿主单进程应直连容器引擎".to_string(),
        ));
    }

    let token = HttpToken::memory(options.token).map_err(invalid)?;
    if options.tenants.tenants.is_empty() && !options.tenants.allow_all {
        return Err(invalid(
            "必须给出允许访问的租户列表，或传 allow_all = true".to_string(),
        ));
    }
    for tenant in &options.tenants.tenants {
        if let Err(error) = validate_tenant(tenant) {
            return Err(invalid(format!("租户 id 不合法：{error}")));
        }
    }

    // 监听地址与凭据文件由宿主经参数给，不读配置里的 `HTTP__*`（那是 `boxes serve`
    // 自己的 TCP 端点）。先把 `HTTP__*` 抹掉再走统一的 `validate()`：一方面宿主
    // 环境里残留的 `HTTP__*` 不会把嵌入启动拦下，另一方面其余安全约束照常生效。
    let mut config = config.clone();
    config.http.listen = String::new();
    config.http.tenant = String::new();
    config.http.tenants = Vec::new();
    config.http.allow_all_tenants = false;
    config.http.token_file = String::new();
    config.validate()?;

    Ok(Prepared {
        config,
        tenants: options.tenants,
        token,
    })
}

/// 按配置连容器引擎（套接字或命令行，与 `boxes serve` 同一套接线判定）。
async fn connect_backend(config: &Config) -> Result<Arc<dyn ContainerBackend>, EmbeddedError> {
    use crate::backend::EngineTarget;
    use crate::backend::cli::CliBackend;
    use crate::backend::engine::EngineBackend;

    let choice = config.engine_choice()?;
    match config.engine_target()? {
        EngineTarget::Endpoint(_) => {
            let endpoint = config.engine_endpoint();
            let engine =
                EngineBackend::connect(&endpoint, config.engine_timeout_secs, choice).await?;
            eprintln!(
                "boxes 嵌入模式使用 {} 引擎：{}",
                engine.kind().label(),
                engine.endpoint()
            );
            Ok(Arc::new(engine))
        }
        EngineTarget::Cli(command) => {
            let cli = CliBackend::connect(command, config.engine_timeout_secs, choice).await?;
            eprintln!(
                "boxes 嵌入模式使用 {} CLI：{}",
                cli.kind().label(),
                cli.command_line()
            );
            Ok(Arc::new(cli))
        }
    }
}

/// 装配的实心部分：启动对账 → 后台空闲回收 → 对外 HTTP，直到 `shutdown` 到时。
async fn run(
    service: Arc<Service>,
    listener: TcpListener,
    prepared: Prepared,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), EmbeddedError> {
    // 启动对账：与 `boxes serve` 一致，接管可复用的容器、清理孤儿容器。
    let report = service
        .reconcile()
        .await
        .map_err(EmbeddedError::Reconcile)?;
    eprintln!(
        "boxes 嵌入模式启动对账完成：接管 {} 个容器，清理 {} 个孤儿容器，{} 个清理失败（保留待下次）",
        report.adopted, report.removed, report.failed
    );

    let reaper = daemon::spawn_reaper(Arc::clone(&service), prepared.config.reaper_interval());
    let backend = DaemonBackend::local(Arc::clone(&service));
    let served = axum::serve(
        listener,
        daemon::http_router(backend, prepared.tenants, prepared.token).into_make_service(),
    );
    // axum 0.8 的 `Serve` 实现的是 `IntoFuture` 而不是 `Future`，这里转成普通 future
    // 才能跟 `shutdown` 一起 `select!`。
    let served = async move { served.await };
    tokio::pin!(served);
    tokio::pin!(shutdown);

    let mut result: Result<(), EmbeddedError> = Ok(());
    tokio::select! {
        outcome = &mut served => {
            if let Err(error) = outcome {
                result = Err(EmbeddedError::Io(error));
            }
        }
        _ = &mut shutdown => {}
    }
    reaper.abort();
    service.shutdown().await;
    result
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::backend::mock::MockBackend;
    use crate::service::SandboxInfo;
    use crate::test_util::{TempDir, test_config};

    const TOKEN: &str = "box-secret";

    /// 起一个嵌入服务（mock 后端）与一个关闭触发器。
    async fn start(
        dir: &TempDir,
    ) -> (
        String,
        Arc<MockBackend>,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<Result<(), EmbeddedError>>,
    ) {
        let backend = Arc::new(MockBackend::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(serve_with_backend(
            test_config(dir),
            backend.clone(),
            listener,
            EmbeddedOptions {
                token: TOKEN.to_string(),
                tenants: HttpTenants::new(Vec::<String>::new(), true),
            },
            async move {
                let _ = stopped.await;
            },
        ));
        (format!("http://{addr}"), backend, stop, handle)
    }

    #[tokio::test]
    async fn 嵌入入口先校验参数再连引擎() {
        // `serve_tcp_embedded` 先跑 `prepare` 再连引擎：参数非法时直接报错，
        // 不会白连一次容器引擎。
        let dir = TempDir::new("embed-entry");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let error = serve_tcp_embedded(
            test_config(&dir),
            listener,
            EmbeddedOptions {
                token: "box secret".to_string(),
                tenants: HttpTenants::new(Vec::<String>::new(), true),
            },
            std::future::pending(),
        )
        .await
        .expect_err("非法凭据应在连引擎前被拒");
        assert!(
            matches!(error, EmbeddedError::Invalid(_)),
            "实际: {error:?}"
        );
    }

    #[tokio::test]
    async fn 嵌入模式在宿主运行时里提供_bearer_保护的_mcp_与沙箱管理() {
        let dir = TempDir::new("embed-http");
        let (base, backend, stop, handle) = start(&dir).await;
        let http = reqwest::Client::new();

        // 无凭据：管理与 MCP 入口都 401。
        assert_eq!(
            http.get(format!("{base}/sandboxes"))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(
            http.post(format!("{base}/tenants/alice/mcp"))
                .header("accept", "application/json, text/event-stream")
                .header("content-type", "application/json")
                .body(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                .send()
                .await
                .unwrap()
                .status(),
            401
        );

        // 带凭据：初始列表为空。
        let sandboxes: Vec<SandboxInfo> = http
            .get(format!("{base}/sandboxes"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(sandboxes.is_empty(), "初始没有沙箱：{sandboxes:?}");

        // 新建 → 列表能看到。
        let response = http
            .post(format!("{base}/sandboxes"))
            .bearer_auth(TOKEN)
            .json(&json!({"tenant": "alice"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let info: SandboxInfo = response.json().await.unwrap();
        assert_eq!(info.tenant, "alice");
        assert!(info.running);
        let sandboxes: Vec<SandboxInfo> = http
            .get(format!("{base}/sandboxes"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            sandboxes
                .iter()
                .map(|sandbox| sandbox.tenant.as_str())
                .collect::<Vec<_>>(),
            vec!["alice"]
        );
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);

        // 同一凭据能连租户的 MCP 并真的调工具。
        let alice = core::McpServer::connect(core::McpConfig {
            name: "boxes-embed".to_string(),
            url: Some(format!("{base}/tenants/alice/mcp")),
            authorization: Some(format!("Bearer {TOKEN}")),
            ..core::McpConfig::default()
        })
        .await
        .expect("带正确凭据应完成 MCP 握手");
        let result = alice
            .call_tool("fs_write", json!({"path": "note.txt", "content": "hi"}))
            .await
            .expect("fs_write 调用不应抛协议错误");
        assert_ne!(result.is_error, Some(true), "fs_write 不应失败");
        alice.shutdown().await;

        // 再建一个沙箱，验证 shutdown 时函数会停掉运行中的租户容器。
        let response = http
            .post(format!("{base}/sandboxes"))
            .bearer_auth(TOKEN)
            .json(&json!({"tenant": "bob"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);

        // 删除沙箱：容器与工作目录都清掉。
        let response = http
            .delete(format!("{base}/sandboxes/alice"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(backend.removes().contains(&"boxes-alice".to_string()));

        // shutdown future 触发后函数返回 Ok，且先停掉还在运行的租户容器。
        stop.send(()).unwrap();
        let outcome = handle.await.unwrap();
        assert!(outcome.is_ok(), "实际: {outcome:?}");
        assert!(backend.stops().contains(&"boxes-bob".to_string()));
    }

    #[test]
    fn 嵌入校验拒绝非法凭据与空租户范围_并忽略配置里的_http_字段() {
        let dir = TempDir::new("embed-validate");
        let base = test_config(&dir);
        let ok = |tenants: HttpTenants| EmbeddedOptions {
            token: TOKEN.to_string(),
            tenants,
        };
        let allow_all = || HttpTenants::new(Vec::<String>::new(), true);

        // 内存凭据与凭据文件同一套规则：空、带空白或控制字符都拒。
        for bad in ["", "box secret", "box\tsecret", "box\nsecret"] {
            let error = prepare(
                &base,
                EmbeddedOptions {
                    token: bad.to_string(),
                    tenants: allow_all(),
                },
            )
            .unwrap_err();
            assert!(
                matches!(error, EmbeddedError::Invalid(_)),
                "口令 {bad:?} 应被拒：{error:?}"
            );
        }

        // 没有租户范围：拒。
        let error = prepare(&base, ok(HttpTenants::new(Vec::<String>::new(), false))).unwrap_err();
        assert!(error.to_string().contains("租户"), "实际: {error}");
        // 非法租户 id：拒。
        let error = prepare(&base, ok(HttpTenants::new(["../bad"], false))).unwrap_err();
        assert!(error.to_string().contains("租户"), "实际: {error}");

        // 配置里残留的 HTTP__* （监听地址与凭据文件）不影响嵌入启动，被抹掉。
        let mut config = base.clone();
        config.http.listen = "127.0.0.1:9".to_string();
        config.http.tenant = "iris".to_string();
        config.http.token_file = "/nonexistent/token".to_string();
        let prepared = prepare(&config, ok(HttpTenants::new(["alice"], false))).unwrap();
        assert_eq!(prepared.config.http_listen(), None);
        assert_eq!(prepared.config.http_token_path(), None);
        // 嵌入模式不碰 Unix 套接字：socket_path 保持配置原样，不会被用来监听。
        assert!(!prepared.config.socket_path().exists());

        // 上游转发配置：嵌入模式直接拒。
        let mut upstream = base.clone();
        upstream.upstream.url = "http://127.0.0.1:1/tenants/alice/mcp".to_string();
        upstream.upstream.tenant = "alice".to_string();
        let error = prepare(&upstream, ok(allow_all())).unwrap_err();
        assert!(error.to_string().contains("UPSTREAM"), "实际: {error}");
    }

    #[test]
    fn 内存凭据与凭据文件走同一套_bearer_比较() {
        let memory = HttpToken::memory(TOKEN).unwrap();
        assert!(memory.matches_authorization(Some("Bearer box-secret")));
        assert!(memory.matches_authorization(Some("bearer box-secret")));
        assert!(!memory.matches_authorization(Some("Bearer wrong")));
        assert!(!memory.matches_authorization(Some("Basic box-secret")));
        assert!(!memory.matches_authorization(None));
        assert!(!memory.matches_authorization(Some("box-secret")));

        // 凭据文件仍直接转调 core 的 EndpointToken，语义不变。
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("embed-token-file");
        let path = dir.0.join("token");
        std::fs::write(&path, "box-secret\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let file = HttpToken::file(Arc::new(core::config::EndpointToken::load(&path).unwrap()));
        for header in [
            Some("Bearer box-secret"),
            Some("Bearer wrong"),
            Some("Basic box-secret"),
            None,
        ] {
            assert_eq!(
                file.matches_authorization(header),
                memory.matches_authorization(header),
                "头 {header:?} 的判定应一致"
            );
        }
        // Debug 不泄露凭据。
        assert_eq!(format!("{memory:?}"), "HttpToken(***)");
    }
}
