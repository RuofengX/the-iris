//! CLI 冒烟测试：`skill serve` 监听 Unix 套接字、`skill mcp` 桥接 stdio、
//! SIGTERM 优雅退出并清理套接字。

#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rmcp::RoleClient;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, ContentBlock, Implementation,
};
use rmcp::service::{RunningService, ServiceExt};
use rmcp::transport::TokioChildProcess;
use rmcp::transport::async_rw::AsyncRwTransport;
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::process::Command;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "the-iris-skill-cli-{}-{label}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn skill_bin() -> &'static str {
    env!("CARGO_BIN_EXE_skill")
}

/// skill 子进程的环境变量：套接字、索引库与唯一可写根都在临时目录下。
fn skill_env(
    dir: &std::path::Path,
    agents: &std::path::Path,
    extra: &[(&str, &str)],
) -> Vec<(String, String)> {
    let socket = dir.join("skill.sock");
    let db = dir.join("index.db");
    let roots = json!([{
        "alias": "agents",
        "path": agents.display().to_string(),
        "writable": true
    }])
    .to_string();
    let mut env = vec![
        (
            "IRIS_SKILL__SOCKET".to_string(),
            socket.display().to_string(),
        ),
        ("IRIS_SKILL__DB".to_string(), db.display().to_string()),
        ("IRIS_SKILL__ROOTS".to_string(), roots),
    ];
    env.extend(
        extra
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string())),
    );
    env
}

async fn wait_connect(socket: &std::path::Path) -> Result<UnixStream, String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match UnixStream::connect(socket).await {
            Ok(stream) => return Ok(stream),
            Err(error) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(format!("等待套接字 {} 超时：{error}", socket.display()));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }
}

/// 用 rmcp 客户端经 stdio 拉起 `skill mcp`，完成握手后返回客户端。
async fn connect_proxy(
    env: &[(String, String)],
    extra_args: &[&str],
) -> RunningService<RoleClient, ClientConfig> {
    let mut command = Command::new(skill_bin());
    command
        .arg("mcp")
        .args(extra_args)
        .envs(env.iter().cloned());
    let transport = TokioChildProcess::builder(command)
        .stderr(Stdio::null())
        .spawn()
        .expect("启动 skill mcp 失败")
        .0;
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("the-iris-cli-smoke", "0.1.0"),
    )
    .serve(transport)
    .await
    .expect("stdio 握手失败")
}
#[tokio::test]
async fn serve_与_mcp_代理的端到端冒烟() {
    let tmp = TempDir::new("smoke");
    let agents = tmp.0.join("agents");
    fs::create_dir_all(agents.join("cli-skill")).unwrap();
    fs::write(
        agents.join("cli-skill/SKILL.md"),
        "---\nname: cli-skill\ndescription: CLI 测试技能\n---\n# CLI\n",
    )
    .unwrap();
    let env = skill_env(&tmp.0, &agents, &[]);
    let socket = tmp.0.join("skill.sock");

    let mut server = Command::new(skill_bin())
        .arg("serve")
        .envs(env.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("启动 skill serve 失败");

    let stream = match wait_connect(&socket).await {
        Ok(stream) => stream,
        Err(message) => {
            let _ = server.start_kill();
            let mut stderr = String::new();
            if let Some(mut pipe) = server.stderr.take() {
                use tokio::io::AsyncReadExt;
                let _ = pipe.read_to_string(&mut stderr).await;
            }
            panic!("{message}\n服务端 stderr:\n{stderr}");
        }
    };

    // 直接用 rmcp 客户端通过 Unix 套接字调用技能库。
    let (read, write) = stream.into_split();
    let transport = AsyncRwTransport::<RoleClient, _, _>::new(read, write);
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("the-iris-cli-smoke", "0.1.0"),
    )
    .serve(transport)
    .await
    .expect("Unix 套接字握手失败");
    let tools = client.peer().list_tools(None).await.unwrap();
    assert!(
        tools
            .tools
            .iter()
            .any(|tool| tool.name.as_ref() == "skills_list")
    );
    let args = json!({"source": "agents"}).as_object().unwrap().clone();
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("skills_list").with_arguments(args))
        .await
        .unwrap();
    assert_ne!(result.is_error, Some(true));
    let text = result
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .unwrap()
        .text
        .as_str();
    let listed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["skills"][0]["name"], "cli-skill");
    client.cancel().await.unwrap();

    // skill mcp：stdio 代理到守护进程。
    let proxy = connect_proxy(&env, &[]).await;
    let info = proxy.peer().peer_info().expect("服务端握手信息缺失");
    assert!(
        info.capabilities
            .skills()
            .is_some_and(|skills| skills.directory_read),
        "{:?}",
        info.capabilities
    );
    assert!(info.capabilities.resources.is_some());
    let tools = proxy.peer().list_tools(None).await.unwrap();
    let names: Vec<&str> = tools.tools.iter().map(|tool| tool.name.as_ref()).collect();
    assert!(names.contains(&"skills_list"), "{names:?}");
    assert!(names.contains(&"skill_load"), "{names:?}");
    let result = proxy
        .peer()
        .call_tool(CallToolRequestParams::new("skills_list"))
        .await
        .unwrap();
    assert_ne!(result.is_error, Some(true));
    let text = result
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .unwrap()
        .text
        .as_str();
    let listed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(listed["skills"][0]["name"], "cli-skill");
    proxy.cancel().await.unwrap();

    // SIGTERM 优雅退出并清理套接字。
    let pid = server.id().expect("缺少服务端 pid");
    let status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .await
        .expect("发送 SIGTERM 失败");
    assert!(status.success());
    let exit = tokio::time::timeout(Duration::from_secs(5), server.wait())
        .await
        .expect("等待 serve 退出超时")
        .expect("等待 serve 失败");
    assert!(exit.success(), "serve 退出状态异常：{exit:?}");
    assert!(
        tokio::fs::metadata(&socket).await.is_err(),
        "退出后应清理套接字文件"
    );
}

/// 拉起 `skill mcp` 代理，走完握手后返回 tools/list 里的工具名。
async fn proxy_tool_names(env: &[(String, String)], extra_args: &[&str]) -> Vec<String> {
    let proxy = connect_proxy(env, extra_args).await;
    let tools = proxy.peer().list_tools(None).await.unwrap();
    proxy.cancel().await.ok();
    tools
        .tools
        .iter()
        .map(|tool| tool.name.as_ref().to_string())
        .collect()
}

#[tokio::test]
async fn 端点按工具面裁剪_dangerous_与只读模式() {
    let tmp = TempDir::new("endpoints");
    let agents = tmp.0.join("agents");
    fs::create_dir_all(agents.join("cli-skill")).unwrap();
    fs::write(
        agents.join("cli-skill/SKILL.md"),
        "---\nname: cli-skill\ndescription: CLI 测试技能\n---\n# CLI\n",
    )
    .unwrap();
    let env = skill_env(&tmp.0, &agents, &[("IRIS_SKILL__DANGEROUS", "true")]);
    let socket = tmp.0.join("skill.sock");
    let write_socket = tmp.0.join("skill.sock.write");
    let dangerous_socket = tmp.0.join("skill.sock.dangerous");

    let mut server = Command::new(skill_bin())
        .arg("serve")
        .envs(env.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("启动 skill serve 失败");
    for path in [&socket, &write_socket, &dangerous_socket] {
        if let Err(message) = wait_connect(path).await {
            server.start_kill().ok();
            panic!("{} 应处于监听状态：{message}", path.display());
        }
    }

    // 默认 `skill mcp` 接读端点：只有四个读工具。
    let read = proxy_tool_names(&env, &[]).await;
    assert_eq!(read.len(), 4, "读端点工具表: {read:?}");
    assert!(!read.iter().any(|name| name == "skill_create"), "{read:?}");
    // 写端点：加创建/改写工具，但不含 skill_delete。
    let write = proxy_tool_names(&env, &["--endpoint", "write"]).await;
    assert!(write.iter().any(|name| name == "skill_create"), "{write:?}");
    assert!(
        !write.iter().any(|name| name == "skill_delete"),
        "{write:?}"
    );
    // dangerous 端点：才有 skill_delete。
    let dangerous = proxy_tool_names(&env, &["--endpoint", "dangerous"]).await;
    assert!(
        dangerous.iter().any(|name| name == "skill_delete"),
        "{dangerous:?}"
    );
    server.start_kill().ok();
    let _ = server.wait().await;

    // read_only = true：只绑定读端点，没有写/dangerous 端点。
    let readonly_dir = tmp.0.join("readonly");
    fs::create_dir_all(&readonly_dir).unwrap();
    let agents2 = readonly_dir.join("agents");
    fs::create_dir_all(agents2.join("cli-skill")).unwrap();
    fs::write(
        agents2.join("cli-skill/SKILL.md"),
        "---\nname: cli-skill\ndescription: CLI 测试技能\n---\n# CLI\n",
    )
    .unwrap();
    let env2 = skill_env(
        &readonly_dir,
        &agents2,
        &[("IRIS_SKILL__READ_ONLY", "true")],
    );
    let socket2 = readonly_dir.join("skill.sock");
    let mut server2 = Command::new(skill_bin())
        .arg("serve")
        .envs(env2.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("启动 skill serve 失败");
    wait_connect(&socket2).await.unwrap();
    assert!(
        !readonly_dir.join("skill.sock.write").exists(),
        "只读模式不应绑定写端点"
    );
    assert!(
        !readonly_dir.join("skill.sock.dangerous").exists(),
        "只读模式不应绑定 dangerous 端点"
    );
    let names = proxy_tool_names(&env2, &[]).await;
    assert_eq!(names.len(), 4, "{names:?}");

    // 只读模式下接写端点直接报清楚错误。
    let output = Command::new(skill_bin())
        .args(["mcp", "--endpoint", "write"])
        .envs(env2.iter().cloned())
        .stdin(Stdio::null())
        .output()
        .await
        .expect("运行 skill mcp 失败");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("IRIS_SKILL__READ_ONLY"), "实际: {stderr}");
    server2.start_kill().ok();
    let _ = server2.wait().await;
}
