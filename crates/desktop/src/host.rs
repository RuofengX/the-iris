//! 宿主装配：把 infer / khala / boxes / skill 四个 crate 挂到同一个回环端口，
//! 再挂 `/api/*` 与前端静态文件。CLI（`iris-app`）与桌面壳（`iris-desktop`）
//! 都只是这个函数的包装。

use std::error::Error;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;

use crate::api;
use crate::config::AppConfig;
use crate::state::{HostState, Tokens};

/// 启动参数。
#[derive(Clone)]
pub struct HostOptions {
    /// 监听地址（必须是回环；`:0` 表示随机空闲端口）。
    pub listen: String,
    /// 前端构建产物目录（`iris-app/dist`）。
    pub dist: PathBuf,
    /// 数据目录；`None` 用默认 `<XDG_DATA_HOME>/iris-app`。
    pub data_dir: Option<PathBuf>,
    /// 对端 HTTPS 监听地址；`None` 用 `config.peer.listen`（或 `IRIS_APP__PEER_LISTEN`）。
    pub peer_listen: Option<String>,
    /// 是否启用 mDNS（测试可关）。
    pub allow_mdns: bool,
    /// 会话窗口管理器槽：桌面壳先建槽交给宿主，`setup` 里拿到 `AppHandle` 后再
    /// 填入实现（无头模式为 `None`，窗口类接口返回 501）。
    pub window_manager: Option<crate::windows::WindowManagerSlot>,
    /// 可选的原生浏览器可执行文件选择器（桌面壳注入 Tauri dialog 插件；无头模式为 None）。
    pub browser_file_picker: Option<std::sync::Arc<crate::browser::FilePickerHook>>,
}

impl std::fmt::Debug for HostOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostOptions")
            .field("listen", &self.listen)
            .field("dist", &self.dist)
            .field("data_dir", &self.data_dir)
            .field("peer_listen", &self.peer_listen)
            .field("allow_mdns", &self.allow_mdns)
            .field("window_manager", &self.window_manager.is_some())
            .field("browser_file_picker", &self.browser_file_picker.is_some())
            .finish()
    }
}

/// 启动完成后拿到的地址。
#[derive(Debug, Clone)]
pub struct RunningHost {
    /// 实际监听地址。
    pub addr: SocketAddr,
    /// 对外地址（`http://127.0.0.1:<port>`）。
    pub base_url: String,
}

/// 随机 token（十六进制）。
fn random_token() -> String {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).expect("生成随机凭据失败");
    hex::encode(bytes)
}

/// 启动整个宿主，直到 `shutdown` 被取消。
///
/// 往数据目录 `startup.log` 追加一行带时间戳的启动路标（Windows GUI 模式无控制台时也能定位卡点）。
fn trace_step(dir: &std::path::Path, message: &str) {
    use std::io::Write as _;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("[{secs}] [host] {}\n", message.replace(['\n', '\r'], " "));
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("startup.log"))
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// `on_ready` 在端口绑定并开始接受连接后调用一次（桌面壳用它拿 `base_url`
/// 去开窗口）。
pub async fn run<F>(
    options: HostOptions,
    on_ready: F,
    shutdown: core::Cancel,
) -> Result<(), Box<dyn Error + Send + Sync>>
where
    F: FnOnce(RunningHost),
{
    let dir = match options.data_dir.clone() {
        Some(dir) => dir,
        None => crate::config::data_dir(),
    };
    std::fs::create_dir_all(&dir)?;
    let listen: SocketAddr = options.listen.parse()?;
    // 宿主的回环端口（持有前端 UI 与全权 `/api/*`）必须只绑回环。
    if !listen.ip().is_loopback() {
        return Err(format!("宿主监听地址必须是回环地址（当前 {}）；拒绝启动", listen).into());
    }

    // 先绑总端口，拿到实际地址（`:0` 时）再配各模块的 base URL。
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    trace_step(
        &dir,
        &format!("主 HTTP 端口已绑定 {addr}（提前 LISTEN，尚未 serve）"),
    );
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
    let mut infer_cfg = infer::config::Config {
        db: dir.join("infer/infer.db").display().to_string(),
        cards_db: dir.join("infer/cards.db").display().to_string(),
        socket: dir.join("infer/infer.sock").display().to_string(),
        ..Default::default()
    };
    infer_cfg.http.listen = String::new();
    // 卡片里的地址指向宿主的前缀，客户端才能连到我们这里。
    infer_cfg.http.public_url = format!("{base_url}/infer");
    // 不在这里预置 `iris` 卡片：建卡要构造模型，而未配置模型时构造不出。
    // 前端保存模型配置后由 `ensure_iris_card` 按需建卡（见 `api::put_provider`）。
    let infer_cfg = infer_cfg.into_embedded(infer::EmbeddedConfig {
        token: tokens.infer.clone(),
        boxes_mcp: None,
    });
    // 宿主自己装配 infer：`infer::build` 把 `Registry` 留在内部，而宿主需要它来
    // 设对端门控、远程目录、MCP 继承与并发上限，所以用 infer 的公开 API 装配同一份。
    let app_cfg = crate::config::load(&dir);
    let local_root = if app_cfg.workspace_root.trim().is_empty() {
        dir.join("workspace")
    } else {
        core::config::expand_home(&app_cfg.workspace_root)
    };
    // boxes 在下方构建后会注入 sandbox_writer 到 save_space；这里先建占位变量名以便后续统一替换。

    eprintln!("infer 已装配（/infer 前缀 + 本机内部入口）");

    // Windows 等非 Unix 平台不用 Unix 套接字：提前申请回环 TCP 监听，给 khala A2A 与内部委派用。
    #[cfg(not(unix))]
    let local_tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    #[cfg(not(unix))]
    let local_tcp_base = format!("http://{}", local_tcp_listener.local_addr()?);

    // ---- khala：读/写 MCP 路由（/khala/mcp、/khala/write/mcp） ----
    let mut khala_cfg = khala::config::KhalaConfig {
        socket: dir.join("khala/khala.sock").display().to_string(),
        db_dir: dir.join("khala/db").display().to_string(),
        node_socket_dir: dir.join("khala/node-sockets").display().to_string(),
        ..Default::default()
    };
    khala_cfg.a2a.socket = infer_cfg.socket.clone();
    #[cfg(not(unix))]
    {
        khala_cfg.a2a.base_url = local_tcp_base.clone();
    }
    trace_step(&dir, "khala App 初始化开始");
    let khala_app = Arc::new(khala::daemon::App::from_config(khala_cfg).await?);
    trace_step(&dir, "khala App 初始化完成");
    let khala_router = {
        let read =
            khala::daemon::Handler::new(Arc::clone(&khala_app), khala::daemon::Surface::Read);
        let write =
            khala::daemon::Handler::new(Arc::clone(&khala_app), khala::daemon::Surface::Write);
        let read_auth = Arc::new(core::config::EndpointToken::from_token(&tokens.khala_read)?);
        let write_auth = Arc::new(core::config::EndpointToken::from_token(
            &tokens.khala_write,
        )?);
        // khala 的 mcp_router 内部路径就是 `/mcp`：读端点直接 merge（→ /khala/mcp），
        // 写端点 nest 到 `/write`（→ /khala/write/mcp）。
        Router::new()
            .merge(khala::daemon::mcp_router(read, Some(read_auth)))
            .nest("/write", khala::daemon::mcp_router(write, Some(write_auth)))
    };

    // ---- skill：MCP 路由（/skill/mcp），默认只读扫描本机常见技能目录 ----
    let skill_cfg = skill::Config {
        db: dir.join("skill/index.db"),
        read_only: false,
        dangerous: true,
        ..Default::default()
    };
    let skill_library = Arc::new(skill::Library::open(skill_cfg).await?);
    trace_step(&dir, "skill 目录扫描开始");
    let summary = skill_library.scan_all().await?;
    trace_step(&dir, "skill 目录扫描完成");
    eprintln!("skill：已索引 {} 个技能", summary.skill_count);
    let skill_handler = skill::daemon::SkillHandler::with_surface(
        Arc::clone(&skill_library),
        skill::tools::ToolSurface::Dangerous,
    );
    let skill_auth = Some(Arc::new(core::config::EndpointToken::from_token(
        &tokens.skill,
    )?));
    let skill_router = skill::daemon::mcp_router(skill_handler, skill_auth);

    // ---- boxes：薄沙箱连接器（按 command 连接沙箱，不管容器生命周期） ----
    let mut boxes_cfg = boxes::config::Config::load().map_err(std::io::Error::other)?;
    boxes_cfg.local_root = Some(local_root.clone());
    boxes_cfg.state_dir = Some(dir.join("boxes"));
    let boxes_service =
        Arc::new(boxes::service::Service::new(boxes_cfg).map_err(std::io::Error::other)?);
    let boxes_tenants = boxes::daemon::HttpTenants::new(Vec::<String>::new(), true);
    let boxes_token =
        boxes::daemon::HttpToken::memory(tokens.boxes.clone()).map_err(std::io::Error::other)?;
    let boxes_router = boxes::daemon::http_router(
        boxes::daemon::DaemonBackend::local(Arc::clone(&boxes_service)),
        boxes_tenants,
        boxes_token,
    );

    let save_space = core::save_space::SaveSpace::new(local_root.clone())
        .with_sandbox_writer(boxes_service.clone());
    trace_step(&dir, "build_infer 开始（默认卡与自建卡 MCP 连接）");
    let (infer_registry, infer_router, infer_uds, infer_store) =
        build_infer(&infer_cfg, &tokens, save_space.clone()).await?;
    trace_step(&dir, "build_infer 完成（全部卡片与 MCP 已就绪或跳过）");
    // 宿主改过的折叠配置在启动时就同步给推理运行时（默认开启）。
    infer_registry
        .shared()
        .set_compact_config(app_cfg.compact.clone());

    // ---- 共享状态 ----
    let peer_listen = resolve_peer_listen(&options, &crate::config::load(&dir));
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
    state.set_save_space(save_space.clone());
    state.set_runtime(true, None);
    state.set_session_store(infer_store);
    let _ = state.infer_registry.set(Arc::clone(&infer_registry));
    if let Some(slot) = options.window_manager.clone() {
        state.set_window_manager_slot(slot);
    }

    // ---- infer 本机 UDS：卡片自调用 / allow_self / 内部委派 / khala 节点派发 ----
    #[cfg(unix)]
    {
        let socket = infer_cfg.socket_path();
        let uds_shutdown = shutdown.clone();
        tokio::spawn(async move {
            if let Err(error) = serve_infer_uds(socket, infer_uds, uds_shutdown).await {
                eprintln!("infer UDS 退出：{error}");
            }
        });
    }
    // 非 Unix 下把同一份内部本地路由（uds_router）跑在回环 TCP 上，供自调用与内部委派用。
    #[cfg(not(unix))]
    {
        infer_registry.set_local_tcp_url(local_tcp_base);
        let tcp_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let served = axum::serve(
                local_tcp_listener,
                infer_uds.into_make_service_with_connect_info::<infer::server::PeerUid>(),
            )
            .with_graceful_shutdown(async move { tcp_shutdown.cancelled().await });
            if let Err(error) = served.await {
                eprintln!("infer 本机 TCP 服务退出：{error}");
            }
        });
    }

    // ---- 对端模块：HTTPS 监听（配对 + 门控 A2A）+ 回环 /api/peers ----
    let config_handle = Arc::clone(&state.config);
    let dir_for_persist = dir.clone();
    let peer_options = crate::peer::PeerOptions {
        data_dir: dir.clone(),
        name: {
            let name = config_handle_name(&state);
            if name.trim().is_empty() {
                None
            } else {
                Some(name)
            }
        },
        enabled: state.config_snapshot().peer.enabled,
        listen: peer_listen.clone(),
        public_url: {
            let value = state.config_snapshot().peer.public_url;
            if value.trim().is_empty() {
                None
            } else {
                Some(value)
            }
        },
        open_pairing: state.config_snapshot().peer.open_pairing,
        allow_mdns: options.allow_mdns,
        timings: crate::peer::PairTimings::default(),
        on_open_pairing_change: Some(Arc::new(move |enabled| {
            let mut config = config_handle
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            config.peer.open_pairing = enabled;
            crate::config::save(&dir_for_persist, &config).map_err(|error| error.to_string())?;
            *config_handle
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = config;
            Ok(())
        })),
    };
    trace_step(&dir, "PeerManager::open 开始（证书与 mDNS 触发）");
    let peer = crate::peer::PeerManager::open(peer_options)?;
    trace_step(&dir, "PeerManager::open 完成（mDNS 已后台非阻塞处理）");
    let _ = state.peer.set(peer.clone());
    // 远程目录：给 infer 的 agent_list / delegate 与 /api/agents 用。
    let directory = crate::peer_a2a::PeerDirectory::new(peer.clone());
    directory.spawn_cache_refresher(shutdown.clone());
    let _ = state.peer_directory.set(Arc::clone(&directory));
    infer_registry.set_remote_agent_directory(directory.clone());
    infer_registry.set_mcp_inheritance(Arc::new(ScopeMcpInheritance::new(Arc::clone(
        &state.scope_registry,
    ))));

    // 给本地子代理提供与父会话完全一致的宿主标准 MCP（iris-host + browser），不因 inherit 过滤丢工具。
    {
        let weak_state = Arc::downgrade(&state);
        infer_registry.set_session_mcp_provider(Arc::new(move |context_id: &str| {
            let Some(state) = weak_state.upgrade() else {
                return Vec::new();
            };
            let scope = state.ensure_context_scope(context_id);
            crate::context_api::context_mcp_configs(&state, &scope)
        }));
    }
    infer_registry.set_tool_policy_filter(Arc::new(|tool: &str| {
        // 原生工具开关：`delegate` / `agent_list` 由策略集开关（默认开）。
        matches!(tool, "delegate" | "agent_list")
    }));

    // 对端 HTTPS 监听器：独立端口，只挂配对路由与门控 A2A 路由。
    let peer_router = crate::peer_a2a::build_peer_router(Arc::clone(&state), peer.clone());
    let peer_handle = if state.config_snapshot().peer.enabled {
        // `:0` 时先绑定拿实际端口（`public_base` 依赖它），再交给 HTTPS 服务。
        let listen_addr: SocketAddr = peer_listen.parse()?;
        let bind_port = if listen_addr.port() == 0 {
            tokio::net::TcpListener::bind(listen_addr)
                .await
                .ok()
                .and_then(|listener| listener.local_addr().ok())
                .map(|local| local.port())
                .unwrap_or(47620)
        } else {
            listen_addr.port()
        };
        peer.set_listen_port(bind_port);
        let resolved = SocketAddr::new(listen_addr.ip(), bind_port).to_string();
        trace_step(&dir, &format!("对端 HTTPS 监听启动尝试 {resolved}"));
        match start_peer_https(peer.clone(), &resolved, peer_router, shutdown.clone()).await {
            Ok(handle) => Some(handle),
            Err(error) => {
                eprintln!("对端 HTTPS 监听启动失败：{error}");
                None
            }
        }
    } else {
        None
    };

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
            // 历史遗留的默认标题「新对话 / 主工作台」自动补齐为可读短标题并后台模型精炼。
            crate::title::backfill_default_titles(&state);
        });
    }

    // ---- 主机浏览器模块（内嵌/外置 Chrome + 18 个 browser_* MCP） ----
    let browser_cfg = state.config_snapshot().browser.clone();
    let mut browser_options = crate::browser::BrowserOptions::new(dir.clone());
    browser_options.executable = if browser_cfg.executable.trim().is_empty() {
        None
    } else {
        Some(browser_cfg.executable.clone())
    };
    browser_options.default_headless = browser_cfg.default_headless;
    browser_options.pkcs11_modules = browser_cfg.pkcs11_modules.clone();
    browser_options.startup_timeout_secs = browser_cfg.startup_timeout_secs;
    let browser_bridge = std::sync::Arc::new(crate::browser_bridge::BrowserBridge::new(
        std::sync::Arc::clone(&state),
    ));
    let browser_manager = std::sync::Arc::new(crate::browser::BrowserManager::new(
        browser_options,
        browser_bridge.clone(),
        Some(browser_bridge),
    ));
    browser_manager.set_save_space(save_space.clone());
    {
        let weak_state = std::sync::Arc::downgrade(&state);
        browser_manager.set_config_persist(std::sync::Arc::new(move |exe, timeout| {
            let state = weak_state
                .upgrade()
                .ok_or_else(|| "宿主已关闭，无法保存浏览器配置".to_string())?;
            let mut cfg = state.config_snapshot();
            cfg.browser.executable = exe.to_string();
            cfg.browser.startup_timeout_secs = timeout;
            state.save_config(cfg)
        }));
        if let Some(picker) = &options.browser_file_picker {
            browser_manager.set_file_picker(std::sync::Arc::clone(picker));
        }
    }
    browser_manager.set_tool_reporter({
        let state = std::sync::Arc::clone(&state);
        std::sync::Arc::new(move |report: crate::browser::ToolReport<'_>| {
            let Some(scope) = state.scope_registry.lookup_scope_id(report.scope_id) else {
                return;
            };
            if !scope.is_local_conversation {
                return;
            }
            let conversation_id = scope.conversation_id.clone();
            let tool_state = match report.state {
                "input-available" => crate::session::ToolState::InputAvailable,
                "output-available" => crate::session::ToolState::OutputAvailable,
                "output-error" => crate::session::ToolState::OutputError,
                _ => return,
            };
            state.conversations.upsert_tool(
                &conversation_id,
                report.call_id,
                crate::conversations::ToolUpdate {
                    name: Some(report.name.to_string()),
                    input: Some(report.input.clone()),
                    state: Some(tool_state),
                    output: report.output.clone(),
                    error_text: report.error_text.map(str::to_string),
                    ..Default::default()
                },
            );
            let mut payload = serde_json::json!({
                "conversation_id": conversation_id,
                "id": report.call_id,
                "name": report.name,
                "input": report.input,
                "state": report.state,
            });
            if let Some(out) = &report.output {
                payload["output"] = out.clone();
            }
            if let Some(err) = &report.error_text {
                payload["errorText"] = serde_json::json!(err);
            }
            state.conversations.emit(&conversation_id, "tool", payload);
        })
    });
    let browser_router = browser_manager.router();

    // ---- 总路由（本地回环） ----
    let dist = options.dist.clone();
    let api_router = api::router(Arc::clone(&state))
        .layer(axum::middleware::from_fn(api_guard))
        .merge(
            peer.api_router()
                .layer(axum::middleware::from_fn(api_guard)),
        );
    let app = Router::new()
        .nest("/infer", infer_router)
        .nest("/khala", khala_router)
        .nest("/boxes", boxes_router)
        .nest("/skill", skill_router)
        .nest("/api/browser", browser_router)
        .merge(api_router)
        .route("/healthz", get(|| async { "ok" }))
        .fallback(move |request: axum::http::Request<axum::body::Body>| {
            let dist = dist.clone();
            async move { serve_static(request, dist).await }
        });

    eprintln!("iris-app 打开 {base_url}（调试：host token 在 state.host_token）");
    trace_step(
        &dir,
        &format!("所有模块就绪，即将调用 on_ready 交付地址 {base_url}"),
    );
    if std::env::var("IRIS_APP__DEBUG_TOKENS").is_ok() {
        eprintln!("debug host token = {}", state.host_token);
    }

    on_ready(RunningHost {
        addr,
        base_url: base_url.clone(),
    });
    trace_step(&dir, "on_ready 已回调完成，开始 axum::serve 接受请求");

    let served = axum::serve(listener, app.into_make_service());
    let served = async move { served.await };
    tokio::pin!(served);
    tokio::select! {
        outcome = &mut served => {
            if let Err(error) = outcome {
                eprintln!("服务退出：{error}");
            }
        }
        _ = shutdown.cancelled() => {}
    }
    state.pending.deny_all();
    browser_manager.shutdown().await;
    if let Some(handle) = peer_handle {
        handle.abort();
    }
    boxes_service.shutdown().await;
    khala_app.shutdown_all().await;
    Ok(())
}

/// 回环 `/api/*` 防护：Host 必须回环；拒绝跨站 Origin / Sec-Fetch-Site 与非 JSON
/// Content-Type（`/api/mcp` 走独立 Bearer scope 鉴权，豁免 Content-Type 与 Origin 检查）。
async fn api_guard(
    request: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;

    let headers = request.headers();
    let host_ok = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(is_loopback_host_authority);
    if !host_ok {
        return (StatusCode::FORBIDDEN, "Host 头必须是本机回环地址").into_response();
    }

    if request.uri().path() != "/api/mcp" {
        let cross_site = headers
            .get("sec-fetch-site")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("cross-site"));
        if cross_site {
            return (StatusCode::FORBIDDEN, "拒绝跨站请求").into_response();
        }
        if let Some(origin) = headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
        {
            let allowed = origin.starts_with("http://127.0.0.1:")
                || origin.starts_with("http://localhost:")
                || origin.starts_with("http://[::1]:");
            if !allowed {
                return (StatusCode::FORBIDDEN, "拒绝外源 Origin").into_response();
            }
        }
        if matches!(request.method().as_str(), "POST" | "PUT" | "PATCH") {
            let ct = headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            let has_json = ct.to_ascii_lowercase().starts_with("application/json");
            let has_body = headers
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0)
                > 0;
            if !has_json && (has_body || !ct.is_empty()) {
                return (
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "请求 Content-Type 必须为 application/json",
                )
                    .into_response();
            }
        }
    }
    next.run(request).await
}

fn is_loopback_host_authority(authority: &str) -> bool {
    let host = authority.trim();
    if let Some(rest) = host.strip_prefix('[') {
        let addr = rest.split(']').next().unwrap_or("");
        return addr == "::1";
    }
    let name = host.split(':').next().unwrap_or("");
    name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost")
}

/// 对端 HTTPS 监听地址：`HostOptions.peer_listen` → `IRIS_APP__PEER_LISTEN`
/// → `config.peer.listen`。
fn resolve_peer_listen(options: &HostOptions, config: &AppConfig) -> String {
    if let Some(value) = &options.peer_listen
        && !value.trim().is_empty()
    {
        return value.trim().to_string();
    }
    if let Ok(value) = std::env::var("IRIS_APP__PEER_LISTEN")
        && !value.trim().is_empty()
    {
        return value.trim().to_string();
    }
    let configured = config.peer.listen.trim();
    if configured.is_empty() {
        "127.0.0.1:47620".to_string()
    } else {
        configured.to_string()
    }
}

/// 设备名（`config.peer.name`）。
fn config_handle_name(state: &HostState) -> String {
    state.config_snapshot().peer.name
}

/// 起对端 HTTPS 监听器（rustls，只挂传进来的路由）。
async fn start_peer_https(
    peer: crate::peer::PeerManager,
    listen: &str,
    router: Router,
    shutdown: core::Cancel,
) -> Result<tokio::task::JoinHandle<()>, Box<dyn Error + Send + Sync>> {
    let addr: SocketAddr = listen.parse()?;
    let tls = peer.tls_server_config()?;
    let acceptor = a2a_server::tls::axum_server::tls_rustls::RustlsConfig::from_config(tls);
    let server = a2a_server::tls::axum_server::bind_rustls(addr, acceptor);
    let handle = tokio::spawn(async move {
        let served = server.serve(router.into_make_service_with_connect_info::<SocketAddr>());
        tokio::pin!(served);
        tokio::select! {
            outcome = &mut served => {
                if let Err(error) = outcome {
                    eprintln!("对端 HTTPS 服务退出：{error}");
                }
            }
            _ = shutdown.cancelled() => {}
        }
    });
    Ok(handle)
}

/// 把 infer 的本机 UDS 路由跑起来（绑定与删除套接字）。
#[cfg(unix)]
async fn serve_infer_uds(
    socket: std::path::PathBuf,
    router: Router,
    shutdown: core::Cancel,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = tokio::net::UnixListener::bind(&socket)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o660));
    }
    let cancel = shutdown.clone();
    // UDS 必须带 PeerUid 连接来源信息，否则本机请求主体会落到 uid:unknown。
    let served = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<infer::server::PeerUid>(),
    )
    .with_graceful_shutdown(async move { cancel.cancelled().await });
    if let Err(error) = served.await {
        eprintln!("infer UDS 服务退出：{error}");
    }
    let _ = std::fs::remove_file(&socket);
    Ok(())
}

/// 把 `ScopeRegistry` 的 `is_inheritable_mcp` 接给 infer 的 `McpInheritance`。
struct ScopeMcpInheritance {
    registry: Arc<crate::scope::ScopeRegistry>,
}

impl ScopeMcpInheritance {
    fn new(registry: Arc<crate::scope::ScopeRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait::async_trait]
impl infer::McpInheritance for ScopeMcpInheritance {
    async fn inheritable(&self, config: &core::McpConfig) -> bool {
        self.registry.is_inheritable_mcp(config)
    }
}

/// 测试用：建一份最小 infer `Registry`（不连外部服务），供对端门控与远程目录测试使用。
pub async fn open_test_registry(dir: &std::path::Path) -> Arc<infer::Registry> {
    let store = core::store::SessionStore::open(dir.join("infer/infer.db"))
        .await
        .expect("打开 infer 会话库");
    let shared = Arc::new(infer::Shared::new(store, Some(64)));
    let model: infer::cards::ModelFactory =
        Arc::new(|_reference: &str| Err("测试未配置模型".to_string()));
    infer::Registry::open_with_tasks(
        infer::cards::RegistryOptions {
            store_path: dir.join("infer/cards.db"),
            seed: Vec::new(),
            base: "http://localhost".to_string(),
            socket: dir.join("infer/infer.sock"),
            tools: Vec::new(),
            model,
            shared,
            provider_key_file: dir.join("infer/provider.key"),
            runtime_provider: Arc::new(std::sync::RwLock::new(None)),
        },
        dir.join("infer/tasks.db"),
    )
    .await
    .expect("打开 infer Registry")
}

/// 宿主自己装配 infer：用 infer 公开 API 建出同一份 `Registry`，
/// 同时拿到对外 HTTP 路由（嵌 `/infer`）与本机 UDS 路由。
async fn build_infer(
    config: &infer::config::Config,
    tokens: &Tokens,
    save_space: core::save_space::SaveSpace,
) -> Result<
    (
        Arc<infer::Registry>,
        Router,
        Router,
        core::store::SessionStore,
    ),
    Box<dyn Error + Send + Sync>,
> {
    let store = core::store::SessionStore::open(&config.db).await?;
    let shared = Arc::new(infer::Shared::new(store.clone(), Some(256)));
    shared.set_save_space(save_space);
    let provider_key_file = config
        .cards_db_path()
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.join("provider.key"))
        .unwrap_or_else(|| std::path::PathBuf::from("provider.key"));
    let runtime_provider: Arc<std::sync::RwLock<Option<infer::cards::RuntimeProvider>>> =
        Arc::new(std::sync::RwLock::new(None));
    let model_config = config.clone();
    let model_runtime = Arc::clone(&runtime_provider);
    let model_key_file = provider_key_file.clone();
    let model: infer::cards::ModelFactory = Arc::new(move |reference: &str| {
        let runtime = model_runtime
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        match runtime {
            Some(provider) if !provider.model.trim().is_empty() => {
                let mut resolved = model_config.provider.clone();
                if !provider.base_url.trim().is_empty() {
                    resolved.base_url = Some(provider.base_url.clone());
                }
                if model_key_file.is_file() {
                    resolved.api_key_file = Some(model_key_file.display().to_string());
                }
                let providers = model_config.providers.clone();
                let reference = if reference.trim().is_empty() {
                    provider.model.clone()
                } else {
                    reference.to_string()
                };
                core::config::build_model(&resolved, &providers, &reference)
                    .map_err(|error| error.to_string())
            }
            _ => model_config
                .build_model(reference)
                .map_err(|error| error.to_string()),
        }
    });
    let registry = infer::Registry::open_with_tasks(
        infer::cards::RegistryOptions {
            store_path: config.cards_db_path(),
            seed: config.agents.clone(),
            base: config.base_url(),
            socket: config.socket_path(),
            tools: Vec::new(),
            model,
            shared,
            provider_key_file,
            runtime_provider,
        },
        config.tasks_db_path(),
    )
    .await?;
    let auth = Arc::new(infer::ExternalAuth::new(tokens.infer.clone(), None));
    let http = infer::external_router(Arc::clone(&registry), auth);
    let uds = infer::uds_router(Arc::clone(&registry));
    Ok((registry, http, uds, store))
}

/// 启动时从各上游 MCP 列表工具，装进 `state.upstream_defs`。
async fn refresh_upstream(state: &Arc<HostState>, base_url: &str, tokens: &Tokens) {
    let servers: Vec<(&str, String, String)> = vec![
        (
            "skill",
            format!("{base_url}/skill/mcp"),
            tokens.skill.clone(),
        ),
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
                    crate::agent_mcp::install_upstream(state, name, &tools);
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
    let response = match tokio::fs::read(&candidate).await {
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
    };
    let mut response = response;
    // Tauri 窗口以 http://127.0.0.1:<port> 外部源加载本页面，tauri.conf.json 的 CSP 不作用于它，
    // 必须在 axum HTTP 响应头下发。禁 unsafe-inline/unsafe-eval 脚本；srcdoc 沙箱继承父页 CSP，
    // 仅按精确 SHA-256 哈希放行官方固定桥接脚本（模型自写内联脚本仍被拦截）。
    let script_hash = include_str!("../assets/card-bridge-script-hash.txt").trim();
    let csp = format!(
        "default-src 'self'; script-src 'self' {script_hash}; worker-src 'self' blob:; connect-src 'self' ws://127.0.0.1:* ws://localhost:* wss://127.0.0.1:* wss://localhost:*; img-src 'self' data: blob:; font-src 'self' data:; style-src 'self' 'unsafe-inline'; frame-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'self'"
    );
    if let Ok(value) = axum::http::HeaderValue::from_str(&csp) {
        response
            .headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, value);
    }
    response
}
