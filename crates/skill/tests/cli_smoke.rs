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
use rmcp::service::ServiceExt;
use rmcp::transport::async_rw::AsyncRwTransport;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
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

fn write_config(dir: &std::path::Path, agents: &std::path::Path) -> PathBuf {
    let socket = dir.join("skill.sock");
    let db = dir.join("index.db");
    let config_path = dir.join("skill.toml");
    let text = format!(
        "socket = \"{}\"\ndb = \"{}\"\npage_size = 50\nmax_read_bytes = 4096\n\n[[roots]]\nalias = \"agents\"\npath = \"{}\"\nwritable = true\n",
        socket.display(),
        db.display(),
        agents.display()
    );
    fs::write(&config_path, text).unwrap();
    config_path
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

async fn read_line_value(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    expect_id: u64,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let line = tokio::time::timeout_at(deadline, lines.next_line())
            .await
            .expect("读取 stdio 响应超时")
            .expect("读取 stdio 失败")
            .expect("stdio 提前结束");
        let value: Value = serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("响应不是 JSON：{error}: {line}"));
        if value.get("id").and_then(Value::as_u64) == Some(expect_id) {
            return value;
        }
    }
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
    let config_path = write_config(&tmp.0, &agents);
    let socket = tmp.0.join("skill.sock");

    let mut server = Command::new(skill_bin())
        .args(["--config", config_path.to_str().unwrap(), "serve"])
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
    let mut proxy = Command::new(skill_bin())
        .args(["--config", config_path.to_str().unwrap(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("启动 skill mcp 失败");
    let mut stdin = proxy.stdin.take().unwrap();
    let stdout = proxy.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "cli-smoke", "version": "0.1.0"}
        }
    });
    stdin
        .write_all(format!("{initialize}\n").as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();
    let response = read_line_value(&mut lines, 1).await;
    assert_eq!(
        response["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/skills"]["directoryRead"],
        true,
        "{response}"
    );
    assert!(response["result"]["capabilities"]["resources"].is_object());

    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    stdin
        .write_all(format!("{initialized}\n").as_bytes())
        .await
        .unwrap();
    let list_tools = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    stdin
        .write_all(format!("{list_tools}\n").as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();
    let response = read_line_value(&mut lines, 2).await;
    let names: Vec<&str> = response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"skills_list"), "{names:?}");
    assert!(names.contains(&"skill_load"), "{names:?}");

    let call = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "skills_list", "arguments": {}}
    });
    stdin
        .write_all(format!("{call}\n").as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();
    let response = read_line_value(&mut lines, 3).await;
    let listed: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(listed["skills"][0]["name"], "cli-skill");

    proxy.kill().await.ok();
    let _ = proxy.wait().await;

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
