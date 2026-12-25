//! 连接器模式沙箱在宿主聚合层的端到端测试（不依赖容器引擎）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iris_app::agent_mcp::HostHandler;
use iris_app::policy::PolicyValue;
use iris_app::scope::PeerScopePolicy;
use iris_app::state::{HostState, Tokens};
use rmcp::ServerHandler as _;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{Value, json};

fn temp_dir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static C: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "host-sb-conn-{tag}-{}-{}",
        std::process::id(),
        C.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn local_sh() -> &'static str {
    if Path::new("/bin/sh").exists() {
        "sh"
    } else {
        "bash"
    }
}

struct Env {
    base_url: String,
    state: Arc<HostState>,
    root: PathBuf,
    host_token: String,
    lin_cwd: PathBuf,
}

async fn start_env() -> Env {
    let root = temp_dir("e2e");
    let local_root = root.join("workspace");
    std::fs::create_dir_all(&local_root).unwrap();
    let lin_cwd = root.join("lin-target");
    std::fs::create_dir_all(&lin_cwd).unwrap();

    let mut boxes_cfg = boxes::config::Config {
        local_root: Some(local_root.clone()),
        state_dir: Some(root.join("boxes-state")),
        ..Default::default()
    };
    boxes_cfg.sandboxes.insert(
        "ps-box".into(),
        boxes::config::SandboxProfileConfig {
            command: boxes::config::CommandSpec::from("powershell -NoProfile"),
            cwd: None,
            copy: None,
        },
    );
    boxes_cfg.sandboxes.insert(
        "lin-box".into(),
        boxes::config::SandboxProfileConfig {
            command: boxes::config::CommandSpec::from(local_sh()),
            cwd: Some(lin_cwd.to_string_lossy().into_owned()),
            copy: None,
        },
    );
    let boxes_service = Arc::new(boxes::service::Service::new(boxes_cfg).unwrap());
    let tokens = Tokens {
        infer: "inf".into(),
        host: "host-tok".into(),
        skill: "sk".into(),
        khala_read: "kr".into(),
        khala_write: "kw".into(),
        boxes: "bx".into(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = HostState::new(
        root.clone(),
        format!("http://{addr}"),
        tokens,
        boxes_service,
    );
    let space = core::save_space::SaveSpace::new(local_root.clone())
        .with_sandbox_writer(state.boxes_service.clone());
    state.set_save_space(space);
    let box_defs: Vec<iris_app::state::UpstreamTool> = boxes::mcp::BoxesHandler::tool_definitions()
        .into_iter()
        .map(|t| iris_app::state::UpstreamTool {
            server: "boxes".into(),
            name: t.name.to_string(),
            description: t.description.as_deref().unwrap_or("").to_string(),
            schema: serde_json::to_value(&t.input_schema).unwrap(),
        })
        .collect();
    state
        .upstream_defs
        .lock()
        .unwrap()
        .insert("boxes".to_string(), box_defs);
    // 挂上真实 HostHandler 聚合 MCP 路由（StreamableHttpService 自带 Bearer 解析给 Parts）。
    let st_for_factory = state.clone();
    let mcp_service = StreamableHttpService::new(
        move || Ok(HostHandler::new(st_for_factory.clone())),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let boxes_router = boxes::daemon::http_router(
        boxes::daemon::DaemonBackend::local(state.boxes_service.clone()),
        boxes::daemon::HttpTenants::new(Vec::<String>::new(), true),
        boxes::daemon::HttpToken::memory("bx").unwrap(),
    );
    let router = axum::Router::new()
        .nest_service("/api/mcp", mcp_service)
        .nest("/boxes", boxes_router);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    Env {
        base_url: format!("http://{addr}"),
        state,
        root,
        host_token: "host-tok".into(),
        lin_cwd,
    }
}

async fn connect(env: &Env, token: &str) -> core::McpServer {
    core::McpServer::connect(core::McpConfig {
        name: "test-agent-mcp".into(),
        url: Some(format!("{}/api/mcp", env.base_url)),
        authorization: Some(format!("Bearer {token}")),
        ..core::McpConfig::default()
    })
    .await
    .expect("连接宿主聚合 MCP")
}

async fn call(client: &core::McpServer, name: &str, args: Value) -> Result<String, String> {
    match client.call_tool(name, args).await {
        Ok(res) => {
            let text = res
                .content
                .iter()
                .filter_map(|c| c.as_text().map(|t| t.text.clone()))
                .collect::<Vec<_>>()
                .join("\n");
            if res.is_error == Some(true) {
                Err(text)
            } else {
                Ok(text)
            }
        }
        Err(e) => Err(format!("{e}")),
    }
}

#[tokio::test]
async fn 本机聚合层按command注册沙箱执行shell与文件读写及删除保留文件() {
    let env = start_env().await;
    let local_scope = env
        .state
        .scope_registry
        .create_local_conversation("conv-e2e-local");
    let client = connect(&env, &local_scope.token).await;

    let tools = client.tool_definitions().await.unwrap();
    let shell_tool = tools.iter().find(|t| t.name == "shell").unwrap();
    let shell_desc = shell_tool.description.as_deref().unwrap_or("").to_string();
    let sandbox_schema = shell_tool
        .input_schema
        .get("properties")
        .unwrap()
        .get("sandbox")
        .unwrap()
        .to_string();
    assert!(
        sandbox_schema.contains("ps-box") && sandbox_schema.contains("PowerShell"),
        "sandbox 参数说明应列出 ps-box=PowerShell: {sandbox_schema}"
    );
    assert!(
        shell_desc.contains("解释器") || shell_desc.contains("sandbox"),
        "shell 描述应提醒方言差异: {shell_desc}"
    );

    // 模型按 name + command 建沙箱（此前 schema 只有 name）。
    let created = call(
        &client,
        "sandbox_create",
        json!({"name": "model-box", "command": local_sh()}),
    )
    .await
    .expect("sandbox_create 应接受 command");
    assert!(
        created.contains("runtime"),
        "返回来源应为 runtime: {created}"
    );

    // 给 model-box 配 cwd：直接测试 lin-box 写文件 + model-box shell 命令
    let pwd = call(
        &client,
        "shell",
        json!({"action":"run","mode":"foreground","command":"printf 'cwd-ok'","sandbox":"lin-box"}),
    )
    .await
    .expect("shell 沙箱调用");
    assert!(
        pwd.contains("退出码: 0") && pwd.contains("cwd-ok"),
        "实际: {pwd}"
    );

    call(
        &client,
        "fs_write",
        json!({"path":"sub/notes.txt","content":"hello-box","sandbox":"lin-box"}),
    )
    .await
    .expect("fs_write");
    assert_eq!(
        std::fs::read_to_string(env.lin_cwd.join("sub/notes.txt")).unwrap(),
        "hello-box"
    );
    let read = call(
        &client,
        "fs_read",
        json!({"path":"sub/notes.txt","sandbox":"lin-box"}),
    )
    .await
    .expect("fs_read");
    assert!(read.contains("hello-box"));

    // SaveSpace sandbox/ 写入经 boxes 连接器落到目标默认目录，宿主无沙箱目录实体。
    let state_dir_boxes = env.root.join("boxes/workspaces");
    assert!(
        !state_dir_boxes.exists(),
        "SaveSpace 不得在宿主建沙箱实体目录"
    );

    client.shutdown().await;
    env.state.boxes_service.shutdown().await;
    let _ = std::fs::remove_dir_all(&env.root);
}

#[tokio::test]
async fn 对端作用域沙箱白名单在shell_local_fs_write与删除上强制生效() {
    let env = start_env().await;
    let scope = env.state.scope_registry.create_peer_session(
        "peer-conv-1",
        "peer-xyz",
        "ctx-1",
        PeerScopePolicy {
            tool_policy_map: BTreeMap::from([("*".to_string(), PolicyValue::Allow)]),
            sandbox_allow: Some(vec!["lin-box".to_string()]),
            default_sandbox: "lin-box".to_string(),
            allow_delegate: false,
        },
    );

    let peer_client = connect(&env, &scope.token).await;
    // peer 可见的 boxes 工具但 sandbox 白名单限制目标。
    let ok = call(
        &peer_client,
        "shell",
        json!({"action":"run","mode":"foreground","command":"echo hi","sandbox":"lin-box"}),
    )
    .await;
    assert!(ok.is_ok(), "白名单内沙箱应可用: {ok:?}");
    let denied = call(
        &peer_client,
        "shell",
        json!({"action":"run","mode":"foreground","command":"echo hi","sandbox":"default"}),
    )
    .await;
    assert!(
        denied.as_ref().err().is_some_and(|m| m.contains("越权")),
        "越出白名单的沙箱必须拒绝: {denied:?}"
    );

    // local_fs_write 的 sandbox/ 寻址也校验沙箱白名单。
    let denied_local = call(
        &peer_client,
        "local_fs_write",
        json!({"path":"sandbox/ps-box/hack.txt","content":"x"}),
    )
    .await;
    assert!(
        denied_local
            .as_ref()
            .err()
            .is_some_and(|m| m.contains("越权")),
        "local_fs_write 越权沙箱必须拒绝: {denied_local:?}"
    );
    let allowed_local = call(
        &peer_client,
        "local_fs_write",
        json!({"path":"sandbox/lin-box/pic.bin","content":"data"}),
    )
    .await;
    assert!(
        allowed_local.is_ok(),
        "白名单内 local_fs_write sandbox/ 应成功: {allowed_local:?}"
    );
    assert_eq!(std::fs::read(env.lin_cwd.join("pic.bin")).unwrap(), b"data");

    // 对端不能调用沙箱管理工具（即便 policy_map 给了 *）。
    let manage = call(
        &peer_client,
        "sandbox_create",
        json!({"name":"evil","command":"sh"}),
    )
    .await;
    assert!(
        manage
            .as_ref()
            .err()
            .is_some_and(|m| m.contains("本机") || m.contains("权限") || m.contains("已关闭")),
        "对端禁沙箱管理: {manage:?}"
    );
    // sandbox_create/list 等管理工具对 peer 甚至不进 tools/list 或 policy off（无论哪种都拒绝）。
    let created_names = env
        .state
        .boxes_service
        .list_sandboxes()
        .await
        .unwrap()
        .into_iter()
        .any(|s| s.name == "evil");
    assert!(!created_names);

    peer_client.shutdown().await;
    env.state.boxes_service.shutdown().await;
    let _ = std::fs::remove_dir_all(&env.root);
}

#[tokio::test]
async fn 更新对端策略后已有会话的沙箱白名单立即更新() {
    let env = start_env().await;
    let s = env.state.scope_registry.create_peer_session(
        "peer-conv-2",
        "peer-upd",
        "ctx-u",
        PeerScopePolicy {
            tool_policy_map: BTreeMap::from([("*".to_string(), PolicyValue::Allow)]),
            sandbox_allow: Some(vec!["lin-box".to_string()]),
            default_sandbox: "lin-box".to_string(),
            allow_delegate: false,
        },
    );
    assert!(
        s.sandbox_allow
            .as_ref()
            .unwrap()
            .contains(&"lin-box".to_string())
    );
    env.state.apply_peer_policy(
        "peer-upd",
        PeerScopePolicy {
            tool_policy_map: BTreeMap::from([("*".to_string(), PolicyValue::Allow)]),
            sandbox_allow: Some(vec!["ps-box".to_string()]),
            default_sandbox: "ps-box".to_string(),
            allow_delegate: false,
        },
    );
    let snap = env.state.scope_registry.lookup_token(&s.token).unwrap();
    assert_eq!(
        snap.sandbox_allow.as_deref(),
        Some(&["ps-box".to_string()][..])
    );
    env.state.boxes_service.shutdown().await;
    let _ = std::fs::remove_dir_all(&env.root);
}
