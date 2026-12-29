//! 浏览器模块集成测试：真实 rmcp 客户端 + 真实 headless Chromium 端到端。
//!
//! 全部测试只用 `--headless=new`，绝不在桌面上开 GUI 窗口。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::routing::get;
use iris_app::browser::manager::BrowserManager;
use iris_app::browser::{BrowserOptions, BrowserScopeInfo, BrowserScopeResolver};
use iris_app::policy::PolicyValue;
use serde_json::{Value, json};

/// 测试用作用域表：token -> (scope_id, 是否本机会话, 策略)。
///
/// 会话 id 与 scope id 用同一个字符串（`resolve_conversation` 默认走 `resolve`）。
/// 一行作用域：scope_id、是否本机会话、策略表。
type ScopeRow = (String, bool, HashMap<String, PolicyValue>);

#[derive(Clone, Default)]
struct TestScopes {
    tokens: Arc<Mutex<HashMap<String, ScopeRow>>>,
}

impl TestScopes {
    fn add(&self, token: &str, scope_id: &str, local: bool, policy: &[(&str, PolicyValue)]) {
        let map: HashMap<String, PolicyValue> = policy
            .iter()
            .map(|(name, value)| ((*name).to_string(), *value))
            .collect();
        self.tokens
            .lock()
            .unwrap()
            .insert(token.to_string(), (scope_id.to_string(), local, map));
    }
}

impl BrowserScopeResolver for TestScopes {
    fn resolve(&self, token: &str) -> Option<BrowserScopeInfo> {
        let guard = self.tokens.lock().unwrap();
        let (scope_id, local, policy) = guard.get(token)?.clone();
        Some(BrowserScopeInfo {
            scope_id,
            is_local_conversation: local,
            policy_for: Arc::new(move |name: &str| {
                // 与宿主 config.json 的 `"*": allow` 语义一致：未列出的工具默认放行。
                policy.get(name).copied().unwrap_or(PolicyValue::Allow)
            }),
        })
    }
}

/// 一条完整的测试环境：临时数据目录、管理器与本地 axum 路由。
struct TestEnv {
    dir: std::path::PathBuf,
    manager: Arc<BrowserManager>,
    scopes: TestScopes,
    base_url: String,
    page_url: String,
    handle: tokio::task::JoinHandle<()>,
}

impl TestEnv {
    async fn start(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("iris-browser-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (page_url, page_router) = test_page_router();
        let scopes = TestScopes::default();
        let resolver: Arc<dyn BrowserScopeResolver> = Arc::new(scopes.clone());
        let options = BrowserOptions {
            data_dir: dir.clone(),
            executable: std::env::var("IRIS_APP__BROWSER_BIN").ok(),
            default_headless: true,
            pkcs11_modules: Vec::new(),
            startup_timeout_secs: 60,
        };
        let manager = Arc::new(BrowserManager::new(options, resolver, None));
        let manager_router = manager.router();
        let app = Router::new()
            .nest("/api/browser", manager_router)
            .merge(page_router);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let page_url = format!("{base_url}{page_url}");
        Self {
            dir,
            manager,
            scopes,
            base_url,
            page_url,
            handle,
        }
    }

    async fn stop(self) {
        self.manager.shutdown().await;
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 本地测试页：按钮、文本 input、password input、新开 tab 的链接。
fn test_page_router() -> (&'static str, Router) {
    const PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>Iris 浏览器测试页</title></head>
<body>
  <h1>测试页</h1>
  <input id="name" type="text" placeholder="name">
  <input id="pwd" type="password" value="top-secret-123">
  <button id="go" onclick="document.getElementById('out').innerText='clicked:' + document.getElementById('name').value">点击</button>
  <a id="newtab" href="/second" target="_blank">新开标签</a>
  <div id="out"></div>
</body></html>"#;
    const SECOND: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>第二页</title></head>
<body><h1>第二页</h1><p>second page body</p></body></html>"#;
    let router = Router::new()
        .route(
            "/page",
            get(move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    PAGE,
                )
            }),
        )
        .route(
            "/second",
            get(move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    SECOND,
                )
            }),
        );
    ("/page", router)
}

/// 建一个真实的 rmcp Streamable HTTP 客户端，带 Bearer token。
async fn connect_mcp(
    base_url: &str,
    token: &str,
) -> Result<rmcp::service::RunningService<rmcp::RoleClient, rmcp::model::ClientConfig>, String> {
    use rmcp::RoleClient;
    use rmcp::ServiceExt;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    let url = format!("{base_url}/api/browser/mcp");
    let mut config = StreamableHttpClientTransportConfig::with_uri(url);
    config.custom_headers.insert(
        axum::http::HeaderName::from_static("authorization"),
        axum::http::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|e| format!("{e}"))?,
    );
    let transport = StreamableHttpClientTransport::from_config(config);
    let client: rmcp::model::ClientConfig = rmcp::model::ClientConfig::default();
    <rmcp::model::ClientConfig as ServiceExt<RoleClient>>::serve(client, transport)
        .await
        .map_err(|error| error.to_string())
}

/// 测试环境默认策略：除 browser_cdp 为 off 外全 allow。
fn default_policy() -> Vec<(&'static str, PolicyValue)> {
    vec![
        ("browser_cdp", PolicyValue::Off),
        ("browser_fill_password", PolicyValue::Allow),
    ]
}

#[allow(dead_code)]
fn allow_all_policy() -> Vec<(&'static str, PolicyValue)> {
    vec![
        ("browser_cdp", PolicyValue::Allow),
        ("browser_fill_password", PolicyValue::Allow),
    ]
}

#[test]
fn browser_工具名与默认策略符合_prd() {
    use iris_app::browser::{BROWSER_TOOL_NAMES, default_policy_entries};
    assert_eq!(BROWSER_TOOL_NAMES.len(), 18);
    let standard: HashMap<&str, &str> = default_policy_entries("standard").into_iter().collect();
    assert_eq!(standard.len(), 18);
    assert_eq!(standard["browser_fill_password"], "ask");
    assert_eq!(standard["browser_cdp"], "off");
    assert_eq!(standard["browser_open"], "allow");
    let strict: HashMap<&str, &str> = default_policy_entries("strict").into_iter().collect();
    assert_eq!(strict["browser_goto"], "ask");
    assert_eq!(strict["browser_click"], "ask");
    let open: HashMap<&str, &str> = default_policy_entries("open").into_iter().collect();
    assert_eq!(open["browser_cdp"], "off");
    assert_eq!(open["browser_fill_password"], "allow");
}

#[tokio::test]
async fn browser_mcp_鉴权与工具过滤() {
    let env = TestEnv::start("mcp-auth").await;
    env.scopes
        .add("tok-local", "scope-a", true, &default_policy());
    env.scopes
        .add("tok-peer", "peer-1", false, &default_policy());

    // 无 token：401。
    let response = reqwest::Client::new()
        .post(format!("{}/api/browser/mcp", env.base_url))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);

    // 无效 token：401。
    let response = reqwest::Client::new()
        .post(format!("{}/api/browser/mcp", env.base_url))
        .header("content-type", "application/json")
        .header("authorization", "Bearer nope")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);

    // PeerSession：403。
    let response = reqwest::Client::new()
        .post(format!("{}/api/browser/mcp", env.base_url))
        .header("content-type", "application/json")
        .header("authorization", "Bearer tok-peer")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 403);

    // 本机会话：恰好 18 个工具，browser_cdp 因 off 不在 list 里。
    let client = connect_mcp(&env.base_url, "tok-local")
        .await
        .expect("连 MCP 失败");
    let tools = client.list_tools(None).await.unwrap().tools;
    let names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
    assert_eq!(names.len(), 17, "实际: {names:?}");
    assert!(!names.iter().any(|name| name == "browser_cdp"));
    // off 工具直接调用也拒。
    let params = rmcp::model::CallToolRequestParams::new("browser_cdp".to_string());
    let result = client.call_tool(params).await.unwrap();
    assert_eq!(result.is_error, Some(true));

    // 策略全放行时恰好 18 个，名字与顺序与 PRD 一致。
    env.scopes
        .add("tok-all", "scope-all", true, &allow_all_policy());
    let client_all = connect_mcp(&env.base_url, "tok-all").await.unwrap();
    let all_tools = client_all.list_tools(None).await.unwrap().tools;
    let mut all_names: Vec<String> = all_tools.iter().map(|tool| tool.name.to_string()).collect();
    let mut expected: Vec<String> = iris_app::browser::BROWSER_TOOL_NAMES
        .iter()
        .map(|name| name.to_string())
        .collect();
    all_names.sort();
    expected.sort();
    assert_eq!(all_names, expected);
    assert_eq!(all_names.len(), 18);
    let _ = client_all.cancel().await;

    // 全部策略 off 时 list 为空。
    let all_off: Vec<(&str, PolicyValue)> = iris_app::browser::BROWSER_TOOL_NAMES
        .iter()
        .map(|name| (*name, PolicyValue::Off))
        .collect();
    env.scopes.add("tok-off", "scope-off", true, &all_off);
    let client_off = connect_mcp(&env.base_url, "tok-off").await.unwrap();
    assert!(client_off.list_tools(None).await.unwrap().tools.is_empty());

    let _ = client.cancel().await;
    let _ = client_off.cancel().await;
    env.stop().await;
}

/// 从工具结果里取第一段文本。
fn result_text(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .iter()
        .find_map(|block| match block {
            rmcp::model::ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

async fn call_tool(
    client: &rmcp::service::RunningService<rmcp::RoleClient, rmcp::model::ClientConfig>,
    name: &str,
    args: Value,
) -> rmcp::model::CallToolResult {
    let mut params = rmcp::model::CallToolRequestParams::new(name.to_string());
    params.arguments = match args {
        Value::Null => None,
        Value::Object(map) => Some(map),
        _ => panic!("参数必须是对象"),
    };
    client.call_tool(params).await.expect("call_tool 协议错误")
}

#[tokio::test]
async fn browser_headless_端到端_cdp_链路() {
    let env = TestEnv::start("cdp-e2e").await;
    env.scopes.add("tok-a", "scope-a", true, &default_policy());
    env.scopes.add("tok-b", "scope-b", true, &default_policy());
    let client = connect_mcp(&env.base_url, "tok-a").await.unwrap();
    let other = connect_mcp(&env.base_url, "tok-b").await.unwrap();

    // 1) open headless=true
    let result = call_tool(
        &client,
        "browser_open",
        json!({"headless": true, "url": env.page_url}),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "open 失败: {}",
        result_text(&result)
    );
    let opened: Value = serde_json::from_str(&result_text(&result)).unwrap();
    let instance_id = opened["instance_id"].as_str().unwrap().to_string();
    assert!(instance_id.starts_with("bi_"));
    assert_eq!(opened["headless"], json!(true));
    let tab_id = opened["tabs"][0]["tab_id"].as_str().unwrap().to_string();
    assert!(!tab_id.is_empty());

    // 2) goto
    let result = call_tool(
        &client,
        "browser_goto",
        json!({"instance_id": instance_id, "url": env.page_url}),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "goto 失败: {}",
        result_text(&result)
    );
    let goto: Value = serde_json::from_str(&result_text(&result)).unwrap();
    assert_eq!(goto["tab_id"], json!(tab_id));

    // 3) read：password 值不得出现
    for _ in 0..10 {
        let result = call_tool(
            &client,
            "browser_read",
            json!({"instance_id": instance_id, "tab_id": tab_id}),
        )
        .await;
        assert_ne!(
            result.is_error,
            Some(true),
            "read 失败: {}",
            result_text(&result)
        );
        let text = result_text(&result);
        assert!(!text.contains("top-secret-123"), "password 值泄露: {text}");
        let read: Value = serde_json::from_str(&text).unwrap();
        if read["title"] == json!("Iris 浏览器测试页") {
            let elements = read["elements"].as_array().unwrap();
            let name_ref = elements
                .iter()
                .find(|entry| {
                    entry["tag"] == json!("input") && entry.get("input_type").is_none()
                        || entry["input_type"] == json!("text")
                        || entry["value"] == json!("")
                })
                .and_then(|entry| entry["ref"].as_str());
            assert!(name_ref.is_some(), "找不到文本输入框元素: {read}");
            let pwd = elements
                .iter()
                .find(|entry| entry["input_type"] == json!("password"));
            assert!(pwd.is_some(), "找不到 password 输入框: {read}");
            assert_eq!(pwd.unwrap()["value"], json!(""));
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    // 4) 找文本输入框 ref，中文输入
    let read: Value = serde_json::from_str(&result_text(
        &call_tool(
            &client,
            "browser_read",
            json!({"instance_id": instance_id, "tab_id": tab_id}),
        )
        .await,
    ))
    .unwrap();
    let elements = read["elements"].as_array().unwrap();
    let field = elements
        .iter()
        .find(|entry| entry["tag"] == json!("input") && entry["input_type"] != json!("password"));
    let field_ref = field.expect("找不到文本输入框")["ref"]
        .as_str()
        .unwrap()
        .to_string();
    let result = call_tool(
        &client,
        "browser_type",
        json!({"instance_id": instance_id, "tab_id": tab_id, "ref": field_ref, "text": "中文测试"}),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "type 失败: {}",
        result_text(&result)
    );

    // 5) click 按钮
    let button = elements
        .iter()
        .find(|entry| entry["tag"] == json!("button"))
        .expect("找不到按钮");
    let button_ref = button["ref"].as_str().unwrap().to_string();
    let result = call_tool(
        &client,
        "browser_click",
        json!({"instance_id": instance_id, "tab_id": tab_id, "ref": button_ref}),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "click 失败: {}",
        result_text(&result)
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let read: Value = serde_json::from_str(&result_text(
        &call_tool(
            &client,
            "browser_read",
            json!({"instance_id": instance_id, "tab_id": tab_id}),
        )
        .await,
    ))
    .unwrap();
    let body = read["text"].as_str().unwrap();
    assert!(
        body.contains("clicked:中文测试"),
        "点击后正文没有变化: {body}"
    );

    // 6) 标签：tabs / open_tab / switch_tab / close_tab
    let result = call_tool(&client, "browser_tabs", json!({"instance_id": instance_id})).await;
    let tabs: Value = serde_json::from_str(&result_text(&result)).unwrap();
    assert!(!tabs["tabs"].as_array().unwrap().is_empty());

    let result = call_tool(
        &client,
        "browser_open_tab",
        json!({"instance_id": instance_id, "url": format!("{}/second", env.base_url)}),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "open_tab 失败: {}",
        result_text(&result)
    );
    let new_tab: Value = serde_json::from_str(&result_text(&result)).unwrap();
    let new_tab_id = new_tab["tab_id"].as_str().unwrap().to_string();
    assert_ne!(new_tab_id, tab_id);
    assert_eq!(new_tab["active"], json!(true));

    let result = call_tool(
        &client,
        "browser_switch_tab",
        json!({"instance_id": instance_id, "tab_id": tab_id}),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "switch_tab 失败: {}",
        result_text(&result)
    );

    let result = call_tool(
        &client,
        "browser_close_tab",
        json!({"instance_id": instance_id, "tab_id": new_tab_id}),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "close_tab 失败: {}",
        result_text(&result)
    );
    let after: Value = serde_json::from_str(&result_text(&result)).unwrap();
    assert_eq!(after["tabs"].as_array().unwrap().len(), 1);

    // 7) 跨 scope 操作实例被拒
    let result = call_tool(
        &other,
        "browser_goto",
        json!({"instance_id": instance_id, "url": env.page_url}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(result_text(&result).contains("无权"));

    // 8) 多实例 Cookie 隔离
    let result = call_tool(
        &client,
        "browser_open",
        json!({"headless": true, "url": format!("{}/second", env.base_url)}),
    )
    .await;
    let second: Value = serde_json::from_str(&result_text(&result)).unwrap();
    let second_id = second["instance_id"].as_str().unwrap().to_string();
    assert_ne!(second_id, instance_id);
    let profiles = env.dir.join("browser-profiles");
    assert!(profiles.join(&instance_id).is_dir());
    assert!(profiles.join(&second_id).is_dir());

    // 清理
    let _ = call_tool(
        &client,
        "browser_close",
        json!({"instance_id": instance_id}),
    )
    .await;
    let _ = call_tool(&client, "browser_close", json!({"instance_id": second_id})).await;
    let _ = client.cancel().await;
    let _ = other.cancel().await;
    env.stop().await;
}

/// 模拟界面操作：调回环管理 API。
async fn post_json(client: &reqwest::Client, url: &str, body: Value) -> reqwest::Response {
    client
        .post(url)
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn browser_锁定与解锁状态机() {
    let env = TestEnv::start("lock").await;
    env.scopes.add("tok-a", "scope-a", true, &default_policy());
    let client = connect_mcp(&env.base_url, "tok-a").await.unwrap();
    let http = reqwest::Client::new();

    let opened: Value = serde_json::from_str(&result_text(
        &call_tool(
            &client,
            "browser_open",
            json!({"headless": true, "url": env.page_url}),
        )
        .await,
    ))
    .unwrap();
    let instance_id = opened["instance_id"].as_str().unwrap().to_string();

    // 新实例默认 locked。
    let detail: Value = http
        .get(format!(
            "{}/api/browser/instances/{}?",
            env.base_url, instance_id
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["input_state"], json!("locked"));
    assert_eq!(detail["window_mode"], json!("embedded"));

    // 拿 ticket + view_token。
    let ticket: Value = post_json(
        &http,
        &format!("{}/api/browser/ticket", env.base_url),
        json!({"instance_id": instance_id}),
    )
    .await
    .json()
    .await
    .unwrap();
    let view_token = ticket["view_token"].as_str().unwrap().to_string();

    // locked 下 /input 返回 409。
    let response = post_json(
        &http,
        &format!("{}/api/browser/input", env.base_url),
        json!({
            "instance_id": instance_id,
            "view_token": view_token,
            "kind": "text",
            "text": "x",
        }),
    )
    .await;
    assert_eq!(response.status().as_u16(), 409);

    // unlock 后 /input 正常接收。
    let response = post_json(
        &http,
        &format!(
            "{}/api/browser/instances/{}/control",
            env.base_url, instance_id
        ),
        json!({"action": "unlock"}),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let response = post_json(
        &http,
        &format!("{}/api/browser/input", env.base_url),
        json!({
            "instance_id": instance_id,
            "view_token": view_token,
            "kind": "mouse",
            "x": 1.0,
            "y": 1.0,
            "button": "none",
        }),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);

    // unlocked 期间：全部 18 个工具立即报「目前用户正在操作，请稍等」，每个 < 500ms。
    use iris_app::browser::{BROWSER_TOOL_NAMES, USER_BUSY_MESSAGE};
    let sample_args = json!({
        "instance_id": instance_id,
        "tab_id": "x",
        "url": env.page_url,
        "ref": "e1",
        "text": "hi",
        "keys": ["ENTER"],
        "reason": "pin",
        "method": "Page.enable",
        "headless": true,
    });
    for name in BROWSER_TOOL_NAMES {
        let started = std::time::Instant::now();
        let args = match name {
            "browser_list" => json!({}),
            "browser_open" => json!({"headless": true}),
            _ => sample_args.clone(),
        };
        let result = call_tool(&client, name, args).await;
        let elapsed = started.elapsed();
        assert_eq!(result.is_error, Some(true), "{name} 应该报错");
        assert!(
            result_text(&result).contains(USER_BUSY_MESSAGE),
            "{name} 错误文本不对: {}",
            result_text(&result)
        );
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "{name} 用了 {elapsed:?}"
        );
    }

    // lock 后恢复：goto / read 正常。
    let response = post_json(
        &http,
        &format!(
            "{}/api/browser/instances/{}/control",
            env.base_url, instance_id
        ),
        json!({"action": "lock"}),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let result = call_tool(
        &client,
        "browser_goto",
        json!({"instance_id": instance_id, "url": env.page_url}),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "lock 后 goto 应恢复: {}",
        result_text(&result)
    );
    let result = call_tool(&client, "browser_read", json!({"instance_id": instance_id})).await;
    assert_ne!(
        result.is_error,
        Some(true),
        "lock 后 read 应恢复: {}",
        result_text(&result)
    );

    // handoff：locked → unlocked 并立即返回；之后其它工具立即报稍等。
    let result = call_tool(
        &client,
        "browser_handoff",
        json!({"instance_id": instance_id, "reason": "pin", "message": "请输 PIN"}),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "handoff 失败: {}",
        result_text(&result)
    );
    let handoff: Value = serde_json::from_str(&result_text(&result)).unwrap();
    assert_eq!(handoff["status"], json!("unlocked_for_user"));
    let result = call_tool(&client, "browser_tabs", json!({"instance_id": instance_id})).await;
    assert_eq!(result.is_error, Some(true));
    assert!(result_text(&result).contains(USER_BUSY_MESSAGE));

    // 再次 lock 交还，关闭实例。
    let _ = post_json(
        &http,
        &format!(
            "{}/api/browser/instances/{}/control",
            env.base_url, instance_id
        ),
        json!({"action": "lock"}),
    )
    .await;
    let _ = call_tool(
        &client,
        "browser_close",
        json!({"instance_id": instance_id}),
    )
    .await;
    let _ = client.cancel().await;
    env.stop().await;
}

#[tokio::test]
async fn browser_密码库_origin_匹配与零明文() {
    let env = TestEnv::start("secrets").await;
    env.scopes
        .add("tok-a", "scope-a", true, &allow_all_policy());
    let client = connect_mcp(&env.base_url, "tok-a").await.unwrap();
    let http = reqwest::Client::new();
    let base = env.base_url.clone();

    // 写入一条密码（origin 就是测试页 origin）。
    let secret: Value = post_json(
        &http,
        &format!("{base}/api/browser/secrets"),
        json!({
            "label": "测试站",
            "origin": base.clone(),
            "username": "alice",
            "password": "super-secret-pw"
        }),
    )
    .await
    .json()
    .await
    .unwrap();
    let secret_id = secret["secret"]["id"].as_str().unwrap().to_string();

    // GET 不返回明文。
    let listed = http
        .get(format!("{base}/api/browser/secrets"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !listed.contains("super-secret-pw"),
        "列表泄露了明文: {listed}"
    );
    assert!(listed.contains("alice"));
    // 磁盘文件是 0600 且含明文（仅宿主可读）。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = env.dir.join("browser/secrets.json");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "密码库文件应为 0600，实得 {mode:o}");
    }

    // 开页并 fill_password：按 origin 精确匹配，不返回明文。
    let opened: Value = serde_json::from_str(&result_text(
        &call_tool(
            &client,
            "browser_open",
            json!({"headless": true, "url": env.page_url}),
        )
        .await,
    ))
    .unwrap();
    let instance_id = opened["instance_id"].as_str().unwrap().to_string();
    let result = call_tool(
        &client,
        "browser_fill_password",
        json!({"instance_id": instance_id}),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "fill_password 失败: {}",
        result_text(&result)
    );
    assert!(!result_text(&result).contains("super-secret-pw"));

    // 页面上 password 输入框已填（read 不回显）。
    let read =
        result_text(&call_tool(&client, "browser_read", json!({"instance_id": instance_id})).await);
    assert!(!read.contains("super-secret-pw"));

    // origin 不匹配 → 拒，不自动匹配。
    let result = call_tool(
        &client,
        "browser_fill_password",
        json!({"instance_id": instance_id, "origin": "https://evil.example"}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(result_text(&result).contains("不会跨 origin"));

    // DELETE 删掉后不再匹配。
    let response = http
        .delete(format!("{base}/api/browser/secrets/{secret_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let result = call_tool(
        &client,
        "browser_fill_password",
        json!({"instance_id": instance_id}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));

    let _ = call_tool(
        &client,
        "browser_close",
        json!({"instance_id": instance_id}),
    )
    .await;
    let _ = client.cancel().await;
    env.stop().await;
}

#[tokio::test]
async fn browser_cdp_黑名单与参数与_csrf_红线() {
    let env = TestEnv::start("cdp-blacklist").await;
    env.scopes
        .add("tok-a", "scope-a", true, &allow_all_policy());
    let client = connect_mcp(&env.base_url, "tok-a").await.unwrap();
    let http = reqwest::Client::new();
    let base = env.base_url.clone();

    let opened: Value = serde_json::from_str(&result_text(
        &call_tool(
            &client,
            "browser_open",
            json!({"headless": true, "url": env.page_url}),
        )
        .await,
    ))
    .unwrap();
    let instance_id = opened["instance_id"].as_str().unwrap().to_string();

    // 黑名单方法一律拒。
    for method in [
        "Runtime.evaluate",
        "Runtime.callFunctionOn",
        "Runtime.getProperties",
        "Browser.close",
    ] {
        let result = call_tool(
            &client,
            "browser_cdp",
            json!({"instance_id": instance_id, "method": method}),
        )
        .await;
        assert_eq!(result.is_error, Some(true), "{method} 应被拒");
        assert!(
            result_text(&result).contains("黑名单"),
            "实际: {}",
            result_text(&result)
        );
    }
    // 白名单方法可透传（Page.getLayoutMetrics）。
    let result = call_tool(
        &client,
        "browser_cdp",
        json!({"instance_id": instance_id, "method": "Page.getLayoutMetrics"}),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "白名单方法应可用: {}",
        result_text(&result)
    );

    // URL 白名单：file:/javascript:/data:/chrome: 拒。
    for url in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/html,x",
        "chrome://settings",
    ] {
        let result = call_tool(
            &client,
            "browser_goto",
            json!({"instance_id": instance_id, "url": url}),
        )
        .await;
        assert_eq!(result.is_error, Some(true), "{url} 应被拒");
    }
    // 未声明参数（args）被 deny_unknown_fields 拒。
    let result = call_tool(
        &client,
        "browser_open",
        json!({"headless": true, "args": ["--no-sandbox"]}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));

    // click：ref 与坐标二选一，都给或缺都拒。
    let result = call_tool(
        &client,
        "browser_click",
        json!({"instance_id": instance_id, "ref": "e1", "x": 1.0, "y": 2.0}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    let result = call_tool(
        &client,
        "browser_click",
        json!({"instance_id": instance_id}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));

    // CSRF：非 JSON 的 POST 拒；cross-site 拒；外源 Origin 拒。
    let response = http
        .post(format!(
            "{base}/api/browser/instances/{instance_id}/control"
        ))
        .header("content-type", "text/plain")
        .body("{\"action\":\"lock\"}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 415);
    let response = http
        .post(format!(
            "{base}/api/browser/instances/{instance_id}/control"
        ))
        .header("content-type", "application/json")
        .header("sec-fetch-site", "cross-site")
        .body("{\"action\":\"lock\"}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 403);
    let response = http
        .post(format!(
            "{base}/api/browser/instances/{instance_id}/control"
        ))
        .header("content-type", "application/json")
        .header("origin", "https://evil.example")
        .body("{\"action\":\"lock\"}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 403);
    // 回环 origin 放行。
    let response = http
        .post(format!(
            "{base}/api/browser/instances/{instance_id}/control"
        ))
        .header("content-type", "application/json")
        .header("origin", "http://localhost:5173")
        .body("{\"action\":\"lock\"}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);

    let _ = call_tool(
        &client,
        "browser_close",
        json!({"instance_id": instance_id}),
    )
    .await;
    let _ = client.cancel().await;
    env.stop().await;
}

#[tokio::test]
async fn browser_save_与_screenshot_save_as_写入统一目录空间() {
    use base64::Engine;

    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO7Z0ioAAAAASUVORK5CYII=")
        .unwrap();

    let env = TestEnv::start("save-tools").await;
    let local_root = env.dir.join("local-ws");
    let sb_root = env.dir.join("sim-target-fs");
    struct SimTargetWriter {
        root: std::path::PathBuf,
    }
    #[async_trait::async_trait]
    impl core::save_space::SandboxWriter for SimTargetWriter {
        async fn write_sandbox_file(
            &self,
            name: &str,
            rel: &std::path::Path,
            bytes: &[u8],
        ) -> Result<String, String> {
            let dest = self.root.join(name).join(rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::write(&dest, bytes).map_err(|e| e.to_string())?;
            Ok(dest.to_string_lossy().into_owned())
        }
    }
    let base_space = core::save_space::SaveSpace::new(local_root.clone()).with_sandbox_writer(
        std::sync::Arc::new(SimTargetWriter {
            root: sb_root.clone(),
        }),
    );
    env.manager.set_save_space(base_space.clone());

    let png_for_route = png_bytes.clone();
    let mini = Router::new()
        .route(
            "/",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    r#"<!doctype html><html><body style="margin:0"><img id="logo" src="/logo.png" width="64" height="64" style="position:fixed;left:10px;top:10px"><div id="card" style="width:80px;height:40px;background:#369"></div></body></html>"#,
                )
            }),
        )
        .route(
            "/logo.png",
            get(move || {
                let bytes = png_for_route.clone();
                async move { ([(axum::http::header::CONTENT_TYPE, "image/png")], bytes) }
            }),
        );
    let mini_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mini_addr = mini_listener.local_addr().unwrap();
    let mini_handle = tokio::spawn(async move {
        let _ = axum::serve(mini_listener, mini).await;
    });

    env.scopes
        .add("tok-save", "scope-save", true, &default_policy());
    let client = connect_mcp(&env.base_url, "tok-save").await.unwrap();

    let mut open_params = rmcp::model::CallToolRequestParams::new("browser_open".to_string());
    open_params.arguments = Some(
        serde_json::json!({"url": format!("http://{mini_addr}/"), "headless": true, "display": "embedded"})
            .as_object()
            .unwrap()
            .clone(),
    );
    let opened = client.call_tool(open_params).await.unwrap();
    assert_ne!(opened.is_error, Some(true), "browser_open 失败: {opened:?}");
    let opened_json = opened
        .structured_content
        .clone()
        .unwrap_or_else(|| serde_json::json!({}));
    let instance_id = opened_json
        .get("instance_id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let text = format!("{opened:?}");
            let pos = text.find("bi_").expect("应返回 instance_id");
            text[pos..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect()
        });
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;

    let call_browser_tool = |name: &str, args: serde_json::Value| {
        let mut params = rmcp::model::CallToolRequestParams::new(name.to_string());
        params.arguments = Some(args.as_object().unwrap().clone());
        let client = client.clone();
        async move { client.call_tool(params).await.unwrap() }
    };

    // 1) 原图保存到指定沙箱 team-b 的 /workspace/pics/logo.png
    let r1 = call_browser_tool(
        "browser_save",
        serde_json::json!({"instance_id": instance_id, "selector": "img#logo", "save_as": "sandbox/team-b/pics/logo.png"}),
    )
    .await;
    assert_ne!(r1.is_error, Some(true), "browser_save 原图保存失败: {r1:?}");
    let saved_img =
        std::fs::read(sb_root.join("team-b/pics/logo.png")).expect("沙箱目标文件应已写入");
    assert_eq!(saved_img, png_bytes, "img 应优先保存原图字节");

    // 2) 非图片元素回退区域截图保存到宿主 local/
    let r2 = call_browser_tool(
        "browser_save",
        serde_json::json!({"instance_id": instance_id, "selector": "div#card", "save_as": "local/shots/card.png"}),
    )
    .await;
    assert_ne!(r2.is_error, Some(true), "browser_save 区域截图失败: {r2:?}");
    let saved_div = std::fs::read(local_root.join("shots/card.png")).expect("宿主目标文件应已写入");
    assert!(
        saved_div.starts_with(b"\x89PNG\r\n\x1a\n"),
        "区域截图应为 PNG"
    );

    // 3) browser_screenshot 带 save_as 额外保存，同时仍返回图像块
    let r3 = call_browser_tool(
        "browser_screenshot",
        serde_json::json!({"instance_id": instance_id, "save_as": "sandbox/default/full.png"}),
    )
    .await;
    assert_ne!(r3.is_error, Some(true), "screenshot save_as 失败: {r3:?}");
    assert!(
        std::fs::read(sb_root.join("default/full.png"))
            .unwrap()
            .starts_with(b"\x89PNG")
    );

    // 4) 路径越界与缺前缀拒绝
    for bad in ["local/../evil.png", "evil.png", "/tmp/evil.png"] {
        let rb = call_browser_tool(
            "browser_save",
            serde_json::json!({"instance_id": instance_id, "selector": "div#card", "save_as": bad}),
        )
        .await;
        assert_eq!(rb.is_error, Some(true), "危险路径必须拒绝：{bad}");
    }

    // 5) 权限开关：关闭 local 权限后写 local/ 拒绝，写 sandbox/ 仍放行
    env.manager
        .set_save_space(base_space.clone().with_permissions(false, true));
    let deny_local = call_browser_tool(
        "browser_save",
        serde_json::json!({"instance_id": instance_id, "selector": "div#card", "save_as": "local/deny.png"}),
    )
    .await;
    assert_eq!(
        deny_local.is_error,
        Some(true),
        "allow_local=false 必须拒绝写宿主"
    );
    let allow_sb = call_browser_tool(
        "browser_save",
        serde_json::json!({"instance_id": instance_id, "selector": "div#card", "save_as": "sandbox/team-c/ok.png"}),
    )
    .await;
    assert_ne!(
        allow_sb.is_error,
        Some(true),
        "allow_sandbox=true 应可写指定沙箱"
    );

    let _ = client.cancel().await;
    mini_handle.abort();
    env.stop().await;
}
