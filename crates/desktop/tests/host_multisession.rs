//! 多会话、会话作用域与 MCP 权限隔离的集成测试。

use std::collections::BTreeMap;
use std::sync::Arc;

use iris_app::conversations::ConversationStore;
use iris_app::policy::PolicyValue;
use iris_app::state::{HostState, Tokens};

fn temp_dir(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or_default();
    let dir = std::path::PathBuf::from("/tmp").join(format!(
        "iris-app-test-{}-{nanos}-{label}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

/// 测试用 boxes 服务：拿 `/bin/true` 当引擎命令（连接时只跑 `--version` 成功），
/// 不连真实容器引擎。
async fn boxes_service() -> Arc<boxes::service::Service> {
    let backend = boxes::backend::cli::CliBackend::connect(
        vec!["/bin/true".to_string()],
        5,
        boxes::backend::EngineChoice::Podman,
    )
    .await
    .expect("stub cli backend");
    let backend: Arc<dyn boxes::backend::ContainerBackend> = Arc::new(backend);
    let config = boxes::config::Config {
        workspace_root: temp_dir("boxes-ws").display().to_string(),
        ..Default::default()
    };
    Arc::new(boxes::service::Service::new(config, backend).expect("boxes service"))
}

async fn test_state(dir: &std::path::Path) -> Arc<HostState> {
    HostState::new(
        dir.to_path_buf(),
        "http://127.0.0.1:9".to_string(),
        Tokens {
            infer: "infer-token".to_string(),
            host: "host-token".to_string(),
            skill: "skill-token".to_string(),
            khala_read: "kr".to_string(),
            khala_write: "kw".to_string(),
            boxes: "boxes-token".to_string(),
        },
        boxes_service().await,
    )
}

/// 建对端 scope 的测试便捷函数。
fn peer_policy(
    tool_policy_map: BTreeMap<String, PolicyValue>,
    sandbox: Option<&str>,
    default_sandbox: &str,
    allow_delegate: bool,
) -> iris_app::scope::PeerScopePolicy {
    iris_app::scope::PeerScopePolicy {
        tool_policy_map,
        sandbox_allow: sandbox.map(|name| vec![name.to_string()]),
        default_sandbox: default_sandbox.to_string(),
        allow_delegate,
    }
}

#[test]
fn conversation_store_crud_and_legacy_migration() {
    let dir = temp_dir("conv-crud");
    // 旧单会话文件：启动应迁一条会话并把原文件改名 .migrated。
    std::fs::write(
        dir.join("session.json"),
        serde_json::json!({
            "contextId": "ctx-old",
            "messages": [{"id": "m1", "role": "user", "parts": [{"type": "text", "text": "你好"}]}]
        })
        .to_string(),
    )
    .expect("写旧会话");

    let store = ConversationStore::open(&dir);
    let list = store.list();
    assert_eq!(list.len(), 1, "迁移出一条会话");
    assert_eq!(list[0].agent_ref, "local:iris");
    assert_eq!(list[0].context_id.as_deref(), Some("ctx-old"));
    assert!(
        dir.join("session.json.migrated").is_file(),
        "原文件改名备份"
    );
    assert!(!dir.join("session.json").exists());

    // 重复启动幂等：不重复迁移。
    let again = ConversationStore::open(&dir);
    assert_eq!(again.list().len(), 1);

    // CRUD。
    let second = store.create("local:iris", "第二个");
    assert_eq!(store.list().len(), 2);
    assert_eq!(store.get(&second.id).unwrap().title, "第二个");
    assert!(store.set_title(&second.id, "改标题").is_some());
    assert_eq!(store.get(&second.id).unwrap().title, "改标题");
    store.delete(&second.id);
    assert_eq!(store.list().len(), 1);

    // 文件权限 0600、目录 0700。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(dir.join("conversations"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "会话目录 0700");
        let file_mode = std::fs::metadata(
            dir.join("conversations")
                .join(format!("{}.json", list[0].id)),
        )
        .unwrap()
        .permissions()
        .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "会话文件 0600");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn scope_registry_isolates_tokens_and_reset_revokes() {
    let dir = temp_dir("scope");
    let state = test_state(&dir).await;
    let store = &state.conversations;
    let local = store.create("local:iris", "本地");
    let local_scope = state.ensure_local_scope(&local.id);
    assert_eq!(local_scope.scope_id.len(), 19, "sc_+16hex");
    assert!(local_scope.card_admin, "本地会话可管卡片");
    assert_eq!(local_scope.token.len(), 32, "128 位 hex");

    // 对端 scope：默认全关、card_admin=false、沙箱管理强制关。
    let peer_scope = state.ensure_peer_scope(
        "cv-peer",
        "peer123",
        "ctx-1",
        peer_policy(BTreeMap::new(), Some("peer-sbx"), "peer-sbx", false),
    );
    assert!(!peer_scope.card_admin);
    for tool in [
        "local_shell",
        "card_list",
        "card_create",
        "sandbox_list",
        "sandbox_create",
        "settings_get",
    ] {
        assert_eq!(
            state
                .scope_registry
                .policy_for_token(&peer_scope.token, tool),
            Some(PolicyValue::Off),
            "对端默认拿不到 {tool}"
        );
    }
    // 同一 (peer_id, context_id) 复用同一 scope。
    let again = state.ensure_peer_scope(
        "cv-peer",
        "peer123",
        "ctx-1",
        peer_policy(BTreeMap::new(), None, "default", false),
    );
    assert_eq!(again.token, peer_scope.token);

    // 两个 scope 的 session_allowed 互不影响。
    assert!(
        !state
            .scope_registry
            .is_session_allowed(&peer_scope.token, "local_shell")
    );
    state
        .scope_registry
        .allow_for_session(&local_scope.token, "local_shell");
    assert!(
        state
            .scope_registry
            .is_session_allowed(&local_scope.token, "local_shell")
    );
    assert!(
        !state
            .scope_registry
            .is_session_allowed(&peer_scope.token, "local_shell")
    );

    // reset：旧 token 失效，新 token 的 session_allowed 为空。
    state.scope_registry.revoke_conversation(&local.id);
    assert!(
        state
            .scope_registry
            .lookup_token(&local_scope.token)
            .is_none()
    );
    let fresh = state.ensure_local_scope(&local.id);
    assert_ne!(fresh.token, local_scope.token);
    assert!(
        !state
            .scope_registry
            .is_session_allowed(&fresh.token, "local_shell")
    );

    // 切换策略集对本地会话立即生效；对端会话不受影响。
    let mut config = state.config_snapshot();
    config.policy.active = "strict".to_string();
    state.save_config(config).unwrap();
    assert_eq!(
        state
            .scope_registry
            .policy_for_token(&fresh.token, "local_shell"),
        Some(PolicyValue::Off)
    );
    assert_eq!(
        state
            .scope_registry
            .policy_for_token(&peer_scope.token, "local_shell"),
        Some(PolicyValue::Off)
    );

    // MCP 继承：只有登记且在表里的 scope bearer 才 inheritable。
    let host_mcp = core::McpConfig {
        name: "iris-host".to_string(),
        url: Some("http://127.0.0.1:9/api/mcp".to_string()),
        authorization: Some(format!("Bearer {}", fresh.token)),
        ..Default::default()
    };
    assert!(state.scope_registry.is_inheritable_mcp(&host_mcp));
    let rogue = core::McpConfig {
        name: "rogue".to_string(),
        url: Some("http://127.0.0.1:9/api/mcp".to_string()),
        authorization: Some("Bearer not-a-token".to_string()),
        ..Default::default()
    };
    assert!(!state.scope_registry.is_inheritable_mcp(&rogue));

    // 浏览器桥接辅助：本地会话能解析到 scope，对端会话不能。
    let resolved = state
        .resolve_browser_scope_for_conversation(&local.id)
        .expect("本地会话能解析");
    assert_eq!(resolved.0, fresh.token);
    assert!(
        state
            .resolve_browser_scope_for_conversation("cv-peer")
            .is_none()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn concurrent_local_conversations_do_not_interrupt_each_other() {
    let dir = temp_dir("concurrent");
    let state = test_state(&dir).await;
    let a = state.conversations.create("local:iris", "A");
    let b = state.conversations.create("local:iris", "B");
    let ra = state
        .conversations
        .begin_turn(&a.id, core::Cancel::new(), "msg-a".to_string())
        .expect("A 开始");
    let rb = state
        .conversations
        .begin_turn(&b.id, core::Cancel::new(), "msg-b".to_string())
        .expect("B 开始");
    // 已在跑的会话再开回合被拒。
    assert!(
        state
            .conversations
            .begin_turn(&a.id, core::Cancel::new(), "msg-a2".to_string())
            .is_none()
    );
    state.conversations.push_text(&a.id, "text", "只有 A");
    state.conversations.push_text(&b.id, "text", "只有 B");
    // 取消 B 不影响 A。
    state.conversations.abort_turn(&b.id);
    assert!(state.conversations.is_running(&a.id));
    assert!(!state.conversations.is_running(&b.id));
    let assistant_a = state
        .conversations
        .assistant_snapshot(&a.id)
        .expect("A 还有助手消息");
    let text_a: String = assistant_a
        .parts
        .iter()
        .filter_map(|part| match part {
            iris_app::session::MessagePart::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(text_a, "只有 A");
    // 广播频道互不串：A 的事件不会到 B 的订阅端。
    let mut sub_b = state.conversations.subscribe(&b.id);
    state.conversations.emit(
        &a.id,
        "text",
        serde_json::json!({"conversation_id": a.id, "delta": "x"}),
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(60), sub_b.recv())
            .await
            .is_err()
    );
    drop(ra);
    drop(rb);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn non_loopback_listen_is_rejected() {
    let dir = temp_dir("non-loopback");
    let options = iris_app::host::HostOptions {
        listen: "0.0.0.0:0".to_string(),
        dist: dir.clone(),
        data_dir: Some(dir.clone()),
        peer_listen: None,
        allow_mdns: false,
    };
    let outcome = iris_app::host::run(options, |_ready| {}, core::Cancel::new()).await;
    assert!(outcome.is_err(), "非回环监听必须拒绝启动");
    let message = outcome.err().unwrap().to_string();
    assert!(
        message.contains("回环"),
        "错误文本要说明原因，实得：{message}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ask_approval_once_session_deny_for_peer_scope() {
    let dir = temp_dir("approval");
    let state = test_state(&dir).await;
    let base = spawn_api(Arc::clone(&state)).await;

    // 对端会话 scope：只开 `memory_write` 为 ask（不靠默认，因为默认全 off）。
    let mut policy = BTreeMap::new();
    policy.insert("memory_write".to_string(), PolicyValue::Ask);
    let record = state.conversations.find_or_create_peer(
        "peer-ap",
        Some("对端设备"),
        "ctx-ap",
        "local:iris",
        "任务文本",
    );
    let scope = state.ensure_peer_scope(
        &record.id,
        "peer-ap",
        "ctx-ap",
        peer_policy(policy, None, "default", false),
    );
    // 为对端会话建一份助手运行态占位（模拟 A2A 会话上下文）。
    let _turn = state
        .conversations
        .begin_turn(&record.id, core::Cancel::new(), "msg-peer".to_string())
        .expect("对端会话开始");

    // 1) deny：调用 memory_write 应被拒绝（模型侧拿到错误结果）。
    let config = core::McpConfig {
        name: "iris-host".to_string(),
        url: Some(format!("{base}/api/mcp")),
        authorization: Some(format!("Bearer {}", scope.token)),
        ..Default::default()
    };
    let server = Arc::new(
        core::McpServer::connect(config.clone())
            .await
            .expect("连 MCP"),
    );
    let call = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server
                .call_tool(
                    "memory_write",
                    serde_json::json!({"topic": "t", "content": "c"}),
                )
                .await
        })
    };
    // 等审批卡片出现（写进对端会话的 assistant 消息，不串到别的会话）。
    let mut approval_id = None;
    for _ in 0..200 {
        if state.conversations.pending_approvals(&record.id) > 0 {
            let snapshot = state.conversations.assistant_snapshot(&record.id).unwrap();
            for part in &snapshot.parts {
                if let iris_app::session::MessagePart::Tool { approval, .. } = part
                    && let Some(approval) = approval
                {
                    approval_id = Some(approval.id.clone());
                }
            }
        }
        if approval_id.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let approval_id = approval_id.expect("应出现 pending 审批卡片");
    // 用 deny 结束。
    let response = reqwest::Client::new()
        .post(format!("{base}/api/approval/{approval_id}"))
        .json(&serde_json::json!({"decision": "deny"}))
        .send()
        .await
        .expect("提交审批");
    assert!(response.status().is_success(), "审批接口成功");
    let outcome = call.await.expect("join").expect("call_tool 不报错");
    let text = outcome
        .content
        .iter()
        .filter_map(|item| item.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("拒绝"),
        "deny 后模型应拿到拒绝理由，实得：{text}"
    );
    if let Ok(server) = Arc::try_unwrap(server) {
        server.shutdown().await;
    }

    // 2) session：再开一个 scope，先 session 放行，然后第二次调用不再弹审批。
    let mut policy2 = BTreeMap::new();
    policy2.insert("memory_write".to_string(), PolicyValue::Ask);
    let scope2 = state.ensure_peer_scope(
        &record.id,
        "peer-ap",
        "ctx-ap2",
        peer_policy(policy2, None, "default", false),
    );
    let config2 = core::McpConfig {
        name: "iris-host".to_string(),
        url: Some(format!("{base}/api/mcp")),
        authorization: Some(format!("Bearer {}", scope2.token)),
        ..Default::default()
    };
    let server2 = Arc::new(core::McpServer::connect(config2).await.expect("连 MCP"));
    let call2 = {
        let server2 = Arc::clone(&server2);
        tokio::spawn(async move {
            server2
                .call_tool(
                    "memory_write",
                    serde_json::json!({"topic": "t2", "content": "c2"}),
                )
                .await
        })
    };
    let mut approval_id2 = None;
    for _ in 0..200 {
        if state.conversations.pending_approvals(&record.id) > 0 {
            let snapshot = state.conversations.assistant_snapshot(&record.id).unwrap();
            for part in &snapshot.parts {
                if let iris_app::session::MessagePart::Tool { approval, .. } = part
                    && let Some(approval) = approval
                    && approval.decision.is_none()
                {
                    approval_id2 = Some(approval.id.clone());
                }
            }
        }
        if approval_id2.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let approval_id2 = approval_id2.expect("第二次调用也应先弹审批");
    let response = reqwest::Client::new()
        .post(format!("{base}/api/approval/{approval_id2}"))
        .json(&serde_json::json!({"decision": "session"}))
        .send()
        .await
        .expect("提交审批");
    assert!(response.status().is_success());
    let _ = call2.await.expect("join").expect("call_tool 不报错");
    assert!(
        state
            .scope_registry
            .is_session_allowed(&scope2.token, "memory_write"),
        "session 应只写入本 scope"
    );
    assert!(
        !state
            .scope_registry
            .is_session_allowed(&scope.token, "memory_write"),
        "另一个 scope 不受影响"
    );
    if let Ok(server2) = Arc::try_unwrap(server2) {
        server2.shutdown().await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}
/// 起一个真实回环宿主路由（只挂 `/api/*`，不连 infer/khala/boxes），返回 base_url。
async fn spawn_api(state: Arc<HostState>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑回环端口");
    let addr = listener.local_addr().expect("本地地址");
    let base = format!("http://{addr}");
    let router = iris_app::api::router(Arc::clone(&state));
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    base
}

/// 连 `/api/mcp` 并取工具名列表。
async fn mcp_tool_names(base: &str, token: &str) -> Vec<String> {
    let config = core::McpConfig {
        name: "iris-host".to_string(),
        url: Some(format!("{base}/api/mcp")),
        authorization: Some(format!("Bearer {token}")),
        ..Default::default()
    };
    let server = core::McpServer::connect(config).await.expect("连 MCP");
    let tools = server.tool_definitions().await.expect("列工具");
    let names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
    server.shutdown().await;
    names
}

#[tokio::test]
async fn mcp_permissions_are_isolated_per_scope_token() {
    let dir = temp_dir("mcp-scope");
    let state = test_state(&dir).await;
    let base = spawn_api(Arc::clone(&state)).await;

    // 本地会话：拿得到本机工具与 card_*（card_admin=true）。
    let local = state.conversations.create("local:iris", "本地");
    let local_scope = state.ensure_local_scope(&local.id);
    let local_tools = mcp_tool_names(&base, &local_scope.token).await;
    assert!(
        local_tools.iter().any(|name| name == "local_shell"),
        "本地能看到 local_shell"
    );
    assert!(
        local_tools.iter().any(|name| name == "card_list"),
        "本地能看到 card_list"
    );
    // delegate/agent_list 是 infer 原生工具，不在宿主 MCP 重复提供；browser_* 也不在。
    for excluded in ["delegate", "agent_list", "browser_open", "browser_cdp"] {
        assert!(
            !local_tools.iter().any(|name| name == excluded),
            "宿主 MCP 不应返回 {excluded}"
        );
    }

    // 对端 scope：默认拿不到任何本机工具，也拿不到 card_*。
    let peer_scope = state.ensure_peer_scope(
        "cv-peer-mcp",
        "peer-xyz",
        "ctx-mcp",
        peer_policy(BTreeMap::new(), None, "default", false),
    );
    let peer_tools = mcp_tool_names(&base, &peer_scope.token).await;
    assert!(
        peer_tools.is_empty(),
        "对端默认 tools/list 为空，实得 {peer_tools:?}"
    );

    // 给对端 scope 显式开一个 allow 工具后，它只看到那一个。
    let mut policy = BTreeMap::new();
    policy.insert("card_list".to_string(), PolicyValue::Allow);
    let peer_scope2 = state.ensure_peer_scope(
        "cv-peer-mcp2",
        "peer-xyz2",
        "ctx-mcp2",
        peer_policy(policy, None, "default", false),
    );
    let peer_tools2 = mcp_tool_names(&base, &peer_scope2.token).await;
    assert!(
        peer_tools2.is_empty(),
        "对端即使 tool_policy 误配 card_list=allow 也强制不挂载：{peer_tools2:?}"
    );

    // 无效 token：/api/mcp 直接 401。
    let response = reqwest::Client::new()
        .post(format!("{base}/api/mcp"))
        .bearer_auth("not-a-scope-token")
        .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await
        .expect("请求 /api/mcp");
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);

    let _ = std::fs::remove_dir_all(&dir);
}

/// 对端 HTTPS 端口只挂配对路由与门控 A2A 路由，不挂宿主的全权路由。
#[tokio::test]
async fn peer_https_router_surface_is_minimal_and_requires_auth() {
    let dir = temp_dir("peer-surface");
    let state = test_state(&dir).await;
    // 装一份最小 infer Registry：门控 A2A 路由需要它（建不出模型时 iris 仍落库）。
    let registry = iris_app::host::open_test_registry(&dir).await;
    let _ = state.infer_registry.set(registry);
    let peer = iris_app::peer::PeerManager::open(iris_app::peer::PeerOptions {
        data_dir: dir.clone(),
        name: Some("test-host".to_string()),
        enabled: true,
        listen: "127.0.0.1:0".to_string(),
        public_url: None,
        open_pairing: false,
        allow_mdns: false,
        timings: iris_app::peer::PairTimings::default(),
        on_open_pairing_change: None,
    })
    .expect("打开 PeerManager");
    let router = iris_app::peer_a2a::build_peer_router(Arc::clone(&state), peer.clone());

    use tower::ServiceExt;
    // 全权路径一律不存在。
    for path in [
        "/cards",
        "/api/state",
        "/api/mcp",
        "/khala/mcp",
        "/infer/cards",
        "/api/conversations",
    ] {
        let request = axum::http::Request::builder()
            .uri(path)
            .body(axum::body::Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.expect("路由不 panic");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::NOT_FOUND,
            "对端端口不应有 {path}"
        );
    }
    // 未带对端 token 访问 `/agents` 与卡片 A2A 端点：401。
    for (method, path) in [
        ("GET", "/agents"),
        ("GET", "/agents/iris/.well-known/agent-card.json"),
        ("POST", "/agents/iris/jsonrpc"),
    ] {
        let builder = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        let request = if method == "POST" {
            builder
                .body(axum::body::Body::from(
                    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"message/send\"}",
                ))
                .unwrap()
        } else {
            builder.body(axum::body::Body::empty()).unwrap()
        };
        let response = router.clone().oneshot(request).await.expect("路由不 panic");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNAUTHORIZED,
            "未带 token 访问 {method} {path} 应 401"
        );
    }
    // 配对路由仍在（`/healthz` 与 `.well-known/iris-peer`）。
    for path in ["/healthz", "/.well-known/iris-peer"] {
        let request = axum::http::Request::builder()
            .uri(path)
            .body(axum::body::Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.expect("路由不 panic");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::OK,
            "{path} 应可达"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
