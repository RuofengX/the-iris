//! iris-app：单会话桌面智能体的宿主进程。
//!
//! 一个回环端口（默认 `127.0.0.1:4173`）上挂：
//! - `/` 前端静态文件（`iris-app/dist`；开发时用 Vite 的 `/api` 代理）；
//! - `/api/*` 宿主 API（状态、模型配置、对话 SSE、审批、策略、归档）；
//! - `/infer/*` infer 的对外 HTTP（`/cards`、`/provider`、A2A）；
//! - `/khala/*` khala 读/写 MCP（`/khala/mcp`、`/khala/write/mcp`）；
//! - `/boxes/*` boxes 回环 HTTP（租户 MCP 与沙箱管理）；
//! - `/skill/*` skill MCP。
//!
//! 四个模块都在本进程自己的 tokio 运行时里跑（库形态），不另起子进程；各模块的
//! Bearer 凭据在启动时随机生成、只在内存里。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use clap::Parser;

use iris_app_host::api;
use iris_app_host::config::data_dir;
use iris_app_host::state::{HostState, Tokens};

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

/// 随机 token（十六进制）。
fn random_token() -> String {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).expect("生成随机凭据失败");
    hex::encode(bytes)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let dir = data_dir();
    std::fs::create_dir_all(&dir)?;
    let listen: SocketAddr = args.listen.parse()?;

    // 先绑总端口，拿到实际地址（`:0` 时）再配各模块的 base URL。
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    let base_url = format!("http://{addr}");

    let tokens = Tokens {
        infer: random_token(),
        host: random_token(),
        skill: random_token(),
        khala_read: random_token(),
        khala_write: random_token(),
        boxes: random_token(),
    };

    // ---- infer：对外 HTTP 路由（/cards、/provider、/agents/*），嵌在 /infer 前缀下 ----
    let mut infer_cfg = infer::config::Config::default();
    infer_cfg.db = dir.join("infer/infer.db").display().to_string();
    infer_cfg.cards_db = dir.join("infer/cards.db").display().to_string();
    infer_cfg.socket = dir.join("infer/infer.sock").display().to_string();
    infer_cfg.http.listen = String::new();
    // 卡片里的地址指向宿主的前缀，客户端才能连到我们这里。
    infer_cfg.http.public_url = format!("{base_url}/infer");
    // 不在这里预置 `iris` 卡片：建卡要构造模型，而未配置模型时构造不出。
    // 前端保存模型配置后由 `ensure_iris_card` 按需建卡（见 `api::put_provider`）。
    let infer_cfg = infer_cfg.into_embedded(infer::EmbeddedConfig {
        token: tokens.infer.clone(),
        boxes_mcp: None,
    });
    let infer_server = infer::build(&infer_cfg).await?;
    let infer_router = infer_server
        .http_router()
        .ok_or("infer 没有开启对外 HTTP 入口")?;
    eprintln!("infer 已装配（/infer 前缀）");

    // ---- khala：读/写 MCP 路由（/khala/mcp、/khala/write/mcp） ----
    let mut khala_cfg = khala::config::KhalaConfig::default();
    khala_cfg.socket = dir.join("khala/khala.sock").display().to_string();
    khala_cfg.db_dir = dir.join("khala/db").display().to_string();
    khala_cfg.node_socket_dir = dir.join("khala/node-sockets").display().to_string();
    khala_cfg.a2a.socket = infer_cfg.socket.clone();
    let khala_app = Arc::new(khala::daemon::App::from_config(khala_cfg).await?);
    let khala_router = {
        let read =
            khala::daemon::Handler::new(Arc::clone(&khala_app), khala::daemon::Surface::Read);
        let write =
            khala::daemon::Handler::new(Arc::clone(&khala_app), khala::daemon::Surface::Write);
        let read_auth = Arc::new(core::config::EndpointToken::from_token(&tokens.khala_read)?);
        let write_auth = Arc::new(core::config::EndpointToken::from_token(&tokens.khala_write)?);
        // khala 的 mcp_router 内部路径就是 `/mcp`：读端点直接 merge（→ /khala/mcp），
        // 写端点 nest 到 `/write`（→ /khala/write/mcp）。
        Router::new()
            .merge(khala::daemon::mcp_router(read, Some(read_auth)))
            .nest("/write", khala::daemon::mcp_router(write, Some(write_auth)))
    };

    // ---- skill：MCP 路由（/skill/mcp），默认只读扫描本机常见技能目录 ----
    let mut skill_cfg = skill::Config::default();
    skill_cfg.db = dir.join("skill/index.db");
    skill_cfg.read_only = false;
    skill_cfg.dangerous = true;
    let skill_library = Arc::new(skill::Library::open(skill_cfg).await?);
    let summary = skill_library.scan_all().await?;
    eprintln!("skill：已索引 {} 个技能", summary.skill_count);
    let skill_handler = skill::daemon::SkillHandler::with_surface(
        Arc::clone(&skill_library),
        skill::tools::ToolSurface::Dangerous,
    );
    let skill_auth = Some(Arc::new(core::config::EndpointToken::from_token(
        &tokens.skill,
    )?));
    let skill_router = skill::daemon::mcp_router(skill_handler, skill_auth);

    // ---- boxes：租户 MCP + 沙箱管理路由（/boxes/tenants/<t>/mcp、/boxes/sandboxes*） ----
    let mut boxes_cfg = boxes::config::Config::default();
    boxes_cfg.workspace_root = dir.join("boxes/workspaces").display().to_string();
    boxes_cfg.image = std::env::var("IRIS_APP__SANDBOX_IMAGE")
        .unwrap_or_else(|_| "docker.io/library/debian:12-slim".to_string());
    // 引擎接线：环境变量显式给了就照用；否则套接字在就用套接字，不在就调 `podman` 命令行。
    let explicit_engine = std::env::var("IRIS_BOXES__ENGINE_ENDPOINT").is_ok()
        || std::env::var("IRIS_BOXES__ENGINE_CLI").is_ok()
        || std::env::var("IRIS_APP__SANDBOX_ENGINE").is_ok();
    if let Ok(value) = std::env::var("IRIS_APP__SANDBOX_ENGINE") {
        if value.starts_with("unix://") || value.starts_with("npipe://") || value.starts_with("ssh://") {
            boxes_cfg.engine_endpoint = value;
        } else {
            boxes_cfg.engine_cli = value;
        }
    } else if !explicit_engine {
        let default_socket = boxes::config::default_engine_endpoint();
        let socket_path = default_socket.trim_start_matches("unix://");
        if std::path::Path::new(socket_path).exists() {
            boxes_cfg.engine_endpoint = default_socket;
        } else {
            boxes_cfg.engine_cli = "podman".to_string();
        }
    }
    let boxes_backend: Arc<dyn boxes::backend::ContainerBackend> = {
        use boxes::backend::EngineTarget;
        match boxes_cfg.engine_target()? {
            EngineTarget::Cli(command) => Arc::new(
                boxes::backend::cli::CliBackend::connect(
                    command,
                    boxes_cfg.engine_timeout_secs,
                    boxes_cfg.engine_choice()?,
                )
                .await?,
            ),
            EngineTarget::Endpoint(endpoint) => Arc::new(
                boxes::backend::engine::EngineBackend::connect(
                    &format_box_endpoint(&endpoint),
                    boxes_cfg.engine_timeout_secs,
                    boxes_cfg.engine_choice()?,
                )
                .await?,
            ),
        }
    };
    let boxes_service = Arc::new(boxes::service::Service::new(
        boxes_cfg.clone(),
        Arc::clone(&boxes_backend),
    )?);
    let report = boxes_service.reconcile().await?;
    eprintln!(
        "boxes：接管 {} 个容器，清理 {} 个孤儿容器",
        report.adopted, report.removed
    );
    // 默认沙箱始终存在：启动时准备好它的容器。
    match boxes_service.create_sandbox("default").await {
        Ok(_) => {}
        Err(error) => eprintln!("boxes：准备 default 沙箱失败：{error}"),
    }
    let reaper = boxes::daemon::spawn_reaper(
        Arc::clone(&boxes_service),
        boxes_cfg.reaper_interval(),
    );
    let boxes_tenants = boxes::daemon::HttpTenants::new(Vec::<String>::new(), true);
    let boxes_token = boxes::daemon::HttpToken::memory(tokens.boxes.clone())
        .map_err(std::io::Error::other)?;
    let boxes_router = boxes::daemon::http_router(
        boxes::daemon::DaemonBackend::local(Arc::clone(&boxes_service)),
        boxes_tenants,
        boxes_token,
    );

    // ---- 共享状态 ----
    let state = HostState::new(
        dir.clone(),
        base_url.clone(),
        Tokens {
            infer: tokens.infer.clone(),
            host: tokens.host.clone(),
            skill: tokens.skill.clone(),
            khala_read: tokens.khala_read.clone(),
            khala_write: tokens.khala_write.clone(),
            boxes: tokens.boxes.clone(),
        },
        Arc::clone(&boxes_service),
    );
    state.set_runtime(true, None);
    // 上游工具与 `iris` 卡片要连本机 MCP 端点，而端点路由在 `axum::serve` 开始
    // 接受连接后才可用；所以放到后台任务里等服务器起来再连（首次连接会阻塞到
    // 服务器 accept）。
    {
        let state = Arc::clone(&state);
        let base_url = base_url.clone();
        let tokens = tokens.clone();
        tokio::spawn(async move {
            refresh_upstream(&state, &base_url, &tokens).await;
            api::ensure_iris_card(&state).await;
        });
    }

    // ---- 总路由 ----
    let dist = args.dist.clone();
    let app = Router::new()
        .nest("/infer", infer_router)
        .nest("/khala", khala_router)
        .nest("/boxes", boxes_router)
        .nest("/skill", skill_router)
        .merge(api::router(Arc::clone(&state)))
        .route("/healthz", get(|| async { "ok" }))
        .fallback(move |request: axum::http::Request<axum::body::Body>| {
            let dist = dist.clone();
            async move { serve_static(request, dist).await }
        });

    eprintln!("iris-app 打开 {base_url}（调试：host token 在 state.host_token）");
    if std::env::var("IRIS_APP__DEBUG_TOKENS").is_ok() {
        eprintln!("debug host token = {}", state.host_token);
    }
    let shutdown_signal = core::Cancel::new();
    {
        let signal = shutdown_signal.clone();
        tokio::spawn(async move {
            core::daemon::shutdown_signal("iris-app").await;
            signal.cancel();
        });
    }
    let served = axum::serve(listener, app.into_make_service());
    let served = async move { served.await };
    tokio::pin!(served);
    tokio::select! {
        outcome = &mut served => {
            if let Err(error) = outcome {
                eprintln!("服务退出：{error}");
            }
        }
        _ = shutdown_signal.cancelled() => {}
    }
    reaper.abort();
    boxes_service.shutdown().await;
    khala_app.shutdown_all().await;
    Ok(())
}

/// 把 `EngineEndpoint` 还原成配置字符串给 `EngineBackend::connect`。
fn format_box_endpoint(endpoint: &boxes::backend::EngineEndpoint) -> String {
    match endpoint {
        boxes::backend::EngineEndpoint::Unix(value) => value.clone(),
        boxes::backend::EngineEndpoint::NamedPipe(value) => format!("npipe://{value}"),
        boxes::backend::EngineEndpoint::Ssh(value) => format!("ssh://{value}"),
    }
}

/// 启动时从各上游 MCP 列表工具，装进 `state.upstream_defs`。
async fn refresh_upstream(state: &Arc<HostState>, base_url: &str, tokens: &Tokens) {
    let servers: Vec<(&str, String, String)> = vec![
        ("skill", format!("{base_url}/skill/mcp"), tokens.skill.clone()),
        (
            "khala-read",
            format!("{base_url}/khala/mcp"),
            tokens.khala_read.clone(),
        ),
        (
            "khala-write",
            format!("{base_url}/khala/write/mcp"),
            tokens.khala_write.clone(),
        ),
        (
            "boxes",
            format!("{base_url}/boxes/tenants/default/mcp"),
            tokens.boxes.clone(),
        ),
    ];
    for (name, url, token) in servers {
        let config = core::McpConfig {
            name: name.to_string(),
            url: Some(url),
            authorization: Some(format!("Bearer {token}")),
            ..core::McpConfig::default()
        };
        match core::McpServer::connect(config).await {
            Ok(server) => match server.tool_definitions().await {
                Ok(tools) => {
                    eprintln!("{name}：{} 个工具", tools.len());
                    iris_app_host::agent_mcp::install_upstream(state, name, &tools);
                }
                Err(error) => eprintln!("{name}：列工具失败：{error}"),
            },
            Err(error) => eprintln!("{name}：连接失败：{error}"),
        }
    }
}

/// 前端静态文件；任何找不到的路径都回 `index.html`（单页应用）。
async fn serve_static(
    request: axum::http::Request<axum::body::Body>,
    dist: std::path::PathBuf,
) -> axum::response::Response {
    let path = request.uri().path().to_string();
    let relative = path.trim_start_matches('/');
    if relative.contains("..") {
        return (axum::http::StatusCode::NOT_FOUND, "没有这个文件").into_response();
    }
    let index = dist.join("index.html");
    let candidate = if relative.is_empty() {
        index.clone()
    } else if dist.join(relative).is_file() {
        dist.join(relative)
    } else {
        index
    };
    match tokio::fs::read(&candidate).await {
        Ok(bytes) => {
            let content_type = match candidate.extension().and_then(|ext| ext.to_str()) {
                Some("html") => "text/html; charset=utf-8",
                Some("js") => "text/javascript; charset=utf-8",
                Some("css") => "text/css; charset=utf-8",
                Some("svg") => "image/svg+xml",
                Some("png") => "image/png",
                Some("ico") => "image/x-icon",
                Some("json") => "application/json",
                _ => "application/octet-stream",
            };
            ([(header::CONTENT_TYPE, content_type)], bytes).into_response()
        }
        Err(_) => (
            axum::http::StatusCode::NOT_FOUND,
            "前端还没构建：在 iris-app/ 里跑 npm run build，或 npm run dev 用 Vite 开发服务器（5173）。",
        )
            .into_response(),
    }
}
