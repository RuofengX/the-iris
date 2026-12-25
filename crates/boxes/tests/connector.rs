//! 薄沙箱连接器的端到端测试（使用真实本地 POSIX shell，不依赖容器引擎）。
//!
//! 全部用例都靠本机 `sh`/`bash` 与 POSIX 命令（`printf`/`find`/`cp`）验证，
//! 所以只在 Unix 跑；Windows 上的连接器测试待补 PowerShell 版本。

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use boxes::config::{CommandSpec, Config, CopyConfig, SandboxProfileConfig};
use boxes::daemon::{DaemonBackend, HttpTenants, HttpToken, http_router};
use boxes::service::Service;
use serde_json::{Value, json};

fn temp_dir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static C: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "boxes-conn-{tag}-{}-{}",
        std::process::id(),
        C.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct TestEnv {
    service: Arc<Service>,
    base_url: String,
    token: String,
    root: PathBuf,
}

async fn start_env(tag: &str, mut config: Config) -> TestEnv {
    let root = temp_dir(tag);
    config.state_dir = Some(root.join("state"));
    if config.local_root.is_none() {
        config.local_root = Some(root.join("host-local"));
        std::fs::create_dir_all(config.local_root.as_ref().unwrap()).unwrap();
    }
    let service = Arc::new(Service::new(config).expect("创建 Service"));
    let token = format!("tok-{tag}-123456");
    let inner = http_router(
        DaemonBackend::local(service.clone()),
        HttpTenants::new(Vec::<String>::new(), true),
        HttpToken::memory(token.clone()).unwrap(),
    );
    let router = axum::Router::new().nest("/boxes", inner);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    TestEnv {
        service,
        base_url: format!("http://{addr}"),
        token,
        root,
    }
}

async fn connect_sandbox(env: &TestEnv, name: &str) -> core::McpServer {
    core::McpServer::connect(core::McpConfig {
        name: format!("boxes-{name}"),
        url: Some(format!("{}/boxes/tenants/{name}/mcp", env.base_url)),
        authorization: Some(format!("Bearer {}", env.token)),
        ..core::McpConfig::default()
    })
    .await
    .expect("连接沙箱 MCP")
}

async fn call_ok(client: &core::McpServer, name: &str, args: Value) -> String {
    let res = client.call_tool(name, args).await.expect("工具调用不报错");
    let text = res
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(res.is_error != Some(true), "工具 {name} 返回错误: {text}");
    text
}

async fn call_err(client: &core::McpServer, name: &str, args: Value) -> String {
    let res = client.call_tool(name, args).await.expect("协议调用成功");
    let text = res
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(res.is_error, Some(true), "预期工具错误但实际成功: {text}");
    text
}

fn parse_json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("JSON 解析失败: {e}\n{text}"))
}

fn local_shell_command() -> &'static str {
    if Path::new("/bin/bash").exists() {
        "/bin/bash"
    } else {
        "sh"
    }
}

#[tokio::test]
async fn 工具表为10个且方言描述明确区分shell() {
    let mut cfg = Config::default();
    cfg.sandboxes.insert(
        "ps".to_string(),
        SandboxProfileConfig {
            command: CommandSpec::from("powershell -NoProfile"),
            cwd: None,
            copy: None,
        },
    );
    cfg.sandboxes.insert(
        "fishy".to_string(),
        SandboxProfileConfig {
            command: CommandSpec::from("fish"),
            cwd: None,
            copy: None,
        },
    );
    let env = start_env("tools-desc", cfg).await;

    let def = connect_sandbox(&env, "default").await;
    let tools = def.tool_definitions().await.unwrap();
    let mut names: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "fs_edit",
            "fs_list",
            "fs_mkdir",
            "fs_pull",
            "fs_push",
            "fs_read",
            "fs_remove",
            "fs_stat",
            "fs_write",
            "shell",
        ]
    );
    def.shutdown().await;

    let ps = connect_sandbox(&env, "ps").await;
    let ps_tools = ps.tool_definitions().await.unwrap();
    let ps_shell = ps_tools.iter().find(|t| t.name == "shell").unwrap();
    let desc = ps_shell.description.as_deref().unwrap_or("");
    assert!(
        desc.contains("PowerShell") && desc.contains("不是 Bash"),
        "PowerShell 描述应明确提示非 Bash: {desc}"
    );
    let cmd_schema = ps_shell
        .input_schema
        .get("properties")
        .unwrap()
        .get("command")
        .unwrap()
        .to_string();
    assert!(
        cmd_schema.contains("PowerShell"),
        "command 参数说明应提 PowerShell: {cmd_schema}"
    );
    ps.shutdown().await;

    let fish = connect_sandbox(&env, "fishy").await;
    let f_tools = fish.tool_definitions().await.unwrap();
    let f_shell = f_tools.iter().find(|t| t.name == "shell").unwrap();
    assert!(
        f_shell
            .description
            .as_deref()
            .unwrap_or("")
            .contains("set -x")
    );
    fish.shutdown().await;
}

#[tokio::test]
async fn 本地shell沙箱全套工具与分页拼接一致() {
    let target_dir = temp_dir("work-target");
    let mut cfg = Config::default();
    cfg.sandboxes.insert(
        "work".to_string(),
        SandboxProfileConfig {
            command: CommandSpec::from(local_shell_command()),
            cwd: Some(target_dir.to_string_lossy().into_owned()),
            copy: None,
        },
    );
    let env = start_env("local-all", cfg).await;
    let client = connect_sandbox(&env, "work").await;

    // shell 前台退出码与输出分流
    let out = call_ok(&client, "shell", json!({"action":"run","mode":"foreground","command":"printf 'out1'; printf 'err1' >&2; exit 7"})).await;
    assert!(out.contains("退出码: 7"), "实际: {out}");
    assert!(out.contains("out1") && out.contains("err1"), "实际: {out}");

    // 后台会话 send / output / list / kill
    call_ok(
        &client,
        "shell",
        json!({"action":"run","command":"cat","session":"cat1"}),
    )
    .await;
    call_ok(
        &client,
        "shell",
        json!({"action":"send","session":"cat1","input":"ping-pong"}),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let got = call_ok(
        &client,
        "shell",
        json!({"action":"output","session":"cat1"}),
    )
    .await;
    assert!(got.contains("ping-pong"), "后台输出应有 ping-pong: {got}");
    call_ok(&client, "shell", json!({"action":"kill","session":"cat1"})).await;
    assert_eq!(
        call_ok(&client, "shell", json!({"action":"list"}))
            .await
            .trim(),
        "没有会话"
    );

    // 文本 \r\n 保留与行分页拼接
    let text = "l1\r\nl2中文\nl3\nl4";
    call_ok(
        &client,
        "fs_write",
        json!({"path":"note.txt","content":text}),
    )
    .await;
    let page1 =
        parse_json(&call_ok(&client, "fs_read", json!({"path":"note.txt","limit":2})).await);
    let page2 =
        parse_json(&call_ok(&client, "fs_read", json!({"path":"note.txt","offset":2})).await);
    let joined = format!(
        "{}{}",
        page1["content"].as_str().unwrap(),
        page2["content"].as_str().unwrap()
    );
    assert_eq!(joined, text, "分页拼接应与原文逐字节一致");
    assert_eq!(page1["total_lines"], 4);
    assert_eq!(page1["truncated"], true);

    // 二进制写入 base64 与读取分页
    let bin: Vec<u8> = (0..5000u32).map(|i| (i % 256) as u8).collect();
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bin);
    call_ok(
        &client,
        "fs_write",
        json!({"path":"bin.dat","content":b64,"encoding":"base64"}),
    )
    .await;
    let auto = parse_json(
        &call_ok(
            &client,
            "fs_read",
            json!({"path":"bin.dat","encoding":"auto"}),
        )
        .await,
    );
    assert_eq!(auto["encoding"], "base64");
    let dec = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        auto["content"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(dec, bin);

    // fs_edit 唯一/多次/全部替换
    call_ok(
        &client,
        "fs_edit",
        json!({"path":"note.txt","old_string":"l3","new_string":"L3"}),
    )
    .await;
    let err = call_err(
        &client,
        "fs_edit",
        json!({"path":"note.txt","old_string":"l","new_string":"X"}),
    )
    .await;
    assert!(
        err.contains("次") || err.contains("old_string"),
        "实际: {err}"
    );
    call_ok(
        &client,
        "fs_edit",
        json!({"path":"note.txt","old_string":"l","new_string":"X","replace_all":true}),
    )
    .await;

    // 目录工具：mkdir / list / stat / remove
    let mk = parse_json(&call_ok(&client, "fs_mkdir", json!({"path":"sub/deep"})).await);
    assert_eq!(mk["created"], true);
    let mk2 = parse_json(&call_ok(&client, "fs_mkdir", json!({"path":"sub/deep"})).await);
    assert_eq!(mk2["created"], false);
    call_ok(
        &client,
        "fs_write",
        json!({"path":"sub/deep/a.txt","content":"a"}),
    )
    .await;
    let listed =
        parse_json(&call_ok(&client, "fs_list", json!({"path":"sub","recursive":true})).await);
    let paths: Vec<&str> = listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert!(
        paths.contains(&"sub/deep/a.txt"),
        "列表应含嵌套文件: {paths:?}"
    );
    let only1 = parse_json(&call_ok(&client, "fs_list", json!({"path":"sub","max_depth":0})).await);
    assert!(
        only1["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["path"] != "sub/deep/a.txt")
    );
    let st = parse_json(&call_ok(&client, "fs_stat", json!({"path":"bin.dat"})).await);
    assert_eq!(st["size"], 5000);
    assert!(
        call_err(&client, "fs_remove", json!({"path":"sub"}))
            .await
            .contains("recursive")
    );
    call_ok(&client, "fs_remove", json!({"path":"sub","recursive":true})).await;

    client.shutdown().await;
    let _ = std::fs::remove_dir_all(&target_dir);
    let _ = std::fs::remove_dir_all(&env.root);
}

#[tokio::test]
async fn 多沙箱隔离删除不删目标文件与未注册沙箱拒绝() {
    let mut cfg = Config::default();
    cfg.sandboxes.insert(
        "fixed".to_string(),
        SandboxProfileConfig {
            command: CommandSpec::from(local_shell_command()),
            cwd: None,
            copy: None,
        },
    );
    let env = start_env("multi", cfg).await;

    let d_a = env.root.join("a");
    let d_b = env.root.join("b");
    env.service
        .create_sandbox_config(
            "sa",
            SandboxProfileConfig {
                command: CommandSpec::from(local_shell_command()),
                cwd: Some(d_a.to_string_lossy().into_owned()),
                copy: None,
            },
        )
        .await
        .unwrap();
    env.service
        .create_sandbox_config(
            "sb",
            SandboxProfileConfig {
                command: CommandSpec::from(local_shell_command()),
                cwd: Some(d_b.to_string_lossy().into_owned()),
                copy: None,
            },
        )
        .await
        .unwrap();

    let ca = connect_sandbox(&env, "sa").await;
    let cb = connect_sandbox(&env, "sb").await;
    call_ok(&ca, "fs_write", json!({"path":"only-a.txt","content":"A"})).await;
    call_ok(&cb, "fs_write", json!({"path":"only-b.txt","content":"B"})).await;
    assert_eq!(
        std::fs::read_to_string(d_a.join("only-a.txt")).unwrap(),
        "A"
    );
    assert_eq!(
        std::fs::read_to_string(d_b.join("only-b.txt")).unwrap(),
        "B"
    );
    assert!(
        call_err(&ca, "fs_read", json!({"path":"only-b.txt"}))
            .await
            .contains("不存在")
    );

    ca.shutdown().await;
    cb.shutdown().await;

    env.service.delete_sandbox("sb").await.unwrap();
    assert_eq!(
        std::fs::read_to_string(d_b.join("only-b.txt")).unwrap(),
        "B",
        "删除连接后目标文件必须保留"
    );
    assert!(env.service.delete_sandbox("default").await.is_err());
    assert!(
        env.service.delete_sandbox("fixed").await.is_err(),
        "静态配置沙箱不可删"
    );
    assert!(
        env.service.ensure_ready("ghost-sandbox").await.is_err(),
        "未注册沙箱不应隐式连接"
    );

    let _ = std::fs::remove_dir_all(&env.root);
}

#[tokio::test]
async fn 二进制复制不经上下文且自定义模板优先与回退() {
    let target_dir = temp_dir("copy-target");
    let host_local = temp_dir("copy-host-local");
    let cfg = Config {
        local_root: Some(host_local.clone()),
        ..Default::default()
    };
    let env = start_env("copy", cfg).await;

    env.service
        .create_sandbox_config(
            "dst",
            SandboxProfileConfig {
                command: CommandSpec::from(local_shell_command()),
                cwd: Some(target_dir.to_string_lossy().into_owned()),
                copy: None,
            },
        )
        .await
        .unwrap();
    let client = connect_sandbox(&env, "dst").await;

    let big: Vec<u8> = (0..3 * 1024 * 1024 + 17)
        .map(|i| ((i * 37) % 251) as u8)
        .collect();
    std::fs::write(host_local.join("blob.bin"), &big).unwrap();
    let pushed = call_ok(
        &client,
        "fs_push",
        json!({"local_path":"local/blob.bin","path":"out/blob.bin"}),
    )
    .await;
    let pj = parse_json(&pushed);
    assert_eq!(pj["bytes_written"], big.len() as u64);
    assert!(
        pushed.len() < 500,
        "返回文本不应携带 base64 正文: {}",
        pushed.len()
    );
    assert_eq!(std::fs::read(target_dir.join("out/blob.bin")).unwrap(), big);

    let pulled = call_ok(
        &client,
        "fs_pull",
        json!({"path":"out/blob.bin","local_path":"copy-back.bin"}),
    )
    .await;
    let plj = parse_json(&pulled);
    assert_eq!(plj["bytes_written"], big.len() as u64);
    assert_eq!(
        std::fs::read(host_local.join("copy-back.bin")).unwrap(),
        big
    );

    assert!(
        call_err(
            &client,
            "fs_push",
            json!({"local_path":"../escape","path":"x"})
        )
        .await
        .contains("工作目录")
    );
    client.shutdown().await;

    // 自定义 upload 模板：cp 命令 + 一个故意失败的模板验证不静默回退。
    env.service
        .create_sandbox_config(
            "custom-ok",
            SandboxProfileConfig {
                command: CommandSpec::from(local_shell_command()),
                cwd: Some(target_dir.to_string_lossy().into_owned()),
                copy: Some(CopyConfig {
                    upload: Some(CommandSpec::from(vec![
                        "cp".to_string(),
                        "{local}".to_string(),
                        "{remote}".to_string(),
                    ])),
                    download: None,
                }),
            },
        )
        .await
        .unwrap();
    let cok = connect_sandbox(&env, "custom-ok").await;
    let r = call_ok(
        &cok,
        "fs_push",
        json!({"local_path":"blob.bin","path":"custom-copied.bin"}),
    )
    .await;
    assert_eq!(parse_json(&r)["method"], "custom");
    assert_eq!(
        std::fs::read(target_dir.join("custom-copied.bin")).unwrap(),
        big
    );
    cok.shutdown().await;

    env.service
        .create_sandbox_config(
            "custom-bad",
            SandboxProfileConfig {
                command: CommandSpec::from(local_shell_command()),
                cwd: Some(target_dir.to_string_lossy().into_owned()),
                copy: Some(CopyConfig {
                    upload: Some(CommandSpec::from("sh -c 'exit 9'")),
                    download: None,
                }),
            },
        )
        .await
        .unwrap();
    let cbad = connect_sandbox(&env, "custom-bad").await;
    let err = call_err(
        &cbad,
        "fs_push",
        json!({"local_path":"blob.bin","path":"never.bin"}),
    )
    .await;
    assert!(
        err.contains("自定义 upload"),
        "自定义模板失败应报自定义错误而非静默回退: {err}"
    );
    cbad.shutdown().await;

    let _ = std::fs::remove_dir_all(&target_dir);
    let _ = std::fs::remove_dir_all(&host_local);
    let _ = std::fs::remove_dir_all(&env.root);
}

#[tokio::test]
async fn 默认工作根是shell默认目录不探测workspace() {
    let tmp = temp_dir("default-cwd");
    let cache = boxes::probe::probe_target(&Config::default(), &CommandSpec::from("sh"), None)
        .await
        .unwrap();
    assert!(!cache.work_root.is_empty());
    // 显式 cwd 覆盖时工作根就是它。
    let cache2 = boxes::probe::probe_target(
        &Config::default(),
        &CommandSpec::from("sh"),
        Some(tmp.to_string_lossy().as_ref()),
    )
    .await
    .unwrap();
    assert_eq!(cache2.work_root, tmp.to_string_lossy());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn 对端fail_closed与模板自动实例化及runtime持久化() {
    let env = start_env("peer-fc", Config::default()).await;
    assert!(
        env.service.ensure_ready("peer-0123456789ab").await.is_err(),
        "未配模板的对端沙箱必须 fail-closed"
    );
    drop(env);

    let mut cfg = Config {
        peer_command_template: Some(CommandSpec::from("sh")),
        ..Default::default()
    };
    let state_dir = temp_dir("peer-state");
    cfg.state_dir = Some(state_dir.clone());
    cfg.sandboxes.insert(
        "s1".to_string(),
        SandboxProfileConfig {
            command: CommandSpec::from("sh"),
            cwd: None,
            copy: None,
        },
    );
    let s1 = Service::new(cfg.clone()).unwrap();
    s1.create_sandbox("runtime-sb", CommandSpec::from("sh"))
        .await
        .unwrap();
    assert!(
        s1.get_or_materialize("peer-aabbccdd").is_ok(),
        "配了模板后 peer 沙箱可由模板实例化"
    );

    let s2 = Service::new(cfg).unwrap();
    let list = s2.list_sandboxes().await.unwrap();
    assert!(
        list.iter()
            .any(|i| i.name == "runtime-sb" && i.source == "runtime"),
        "runtime 沙箱应持久化重载"
    );
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[tokio::test]
async fn http鉴权与沙箱管理接口() {
    let env = start_env("http-guard", Config::default()).await;
    let http = reqwest::Client::new();
    let url = format!("{}/boxes/sandboxes", env.base_url);

    assert_eq!(http.get(&url).send().await.unwrap().status(), 401);
    let r = http.get(&url).bearer_auth(&env.token).send().await.unwrap();
    assert_eq!(r.status(), 200);

    // 旧格式缺 command 返回 400。
    let old = http
        .post(&url)
        .bearer_auth(&env.token)
        .json(&json!({"tenant":"old"}))
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 400);

    let new = http
        .post(&url)
        .bearer_auth(&env.token)
        .json(&json!({"name":"api-sb","command":"sh"}))
        .send()
        .await
        .unwrap();
    assert_eq!(new.status(), 200);
    let del = http
        .delete(format!("{url}/api-sb"))
        .bearer_auth(&env.token)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 200);
    let _ = std::fs::remove_dir_all(&env.root);
}
