//! 真实 infer + 真实 khala 的节点作用域测试。
//!
//! khala 守护进程把一个节点交给 infer，节点任务的工具面是 khala 的节点授权工具
//! （`submit` / `fail` / `cancel`），不继承智能体固定的工具。把节点任务当父任务
//! 的任务（`allow_self` 子任务发的就是这种请求）拿不到任何节点工具，不能替父节点
//! `submit` / `fail` / `cancel`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use a2a::Message;
use a2a::Part;
use a2a::Role;
use a2a::SendMessageRequest;
use a2a_client::auth::AuthInterceptor;
use a2a_client::{A2AClient, A2AClientFactory, Transport};
use core::SessionStore;
use core::tool::{McpConfig, McpServer};
use futures::StreamExt;
use rig_core::DynModel;
use rig_core::completion::Usage;
use rig_core::operation::Completion;
use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
use rig_core::tool::{DynamicTool, ToolContext, ToolOutput};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use core::protocol::META_PARENT_TASK_ID;
use infer::config::InferAgent;
use infer::{AgentRuntime, Shared, TaskMcpPolicy, assemble, build_card};

const AGENT: &str = "test";
const TOKEN: &str = "t0k";

/// khala 二进制：`cargo test --workspace` 会先把它编到同一个 target 目录。
fn khala_bin() -> Option<PathBuf> {
    let bin = std::env::current_exe()
        .ok()?
        .parent()?
        .parent()?
        .join("khala");
    bin.exists().then_some(bin)
}

/// 一轮流式回复，用量全空。
fn turn(events: impl IntoIterator<Item = MockStreamEvent>) -> Vec<MockStreamEvent> {
    let mut events: Vec<MockStreamEvent> = events.into_iter().collect();
    events.push(MockStreamEvent::final_response(Usage::default()));
    events
}

/// 智能体固定工具：节点任务与子任务都不该继承它。
fn quick_tool() -> DynamicTool {
    DynamicTool::new_with_context(
        rig_core::completion::message::ToolName::new("quick").unwrap(),
        "立刻返回",
        json!({"type": "object", "properties": {}}),
        |_context: &mut ToolContext, _arguments: Value| {
            Box::pin(async move { Ok(ToolOutput::text("好了")) })
        },
    )
}

async fn connect_mcp(khala: &Path, args: &[String]) -> McpServer {
    let config = McpConfig {
        name: "khala".to_string(),
        command: khala.display().to_string(),
        args: args.to_vec(),
        ..McpConfig::default()
    };
    tokio::time::timeout(Duration::from_secs(10), McpServer::connect(config))
        .await
        .expect("连接 khala mcp 超时")
        .expect("连接 khala mcp 失败")
}

/// 发一个 khala MCP 工具调用，结果按 JSON 解析。
async fn call_json(tools: &[DynamicTool], name: &str, args: Value) -> Value {
    let tool = tools
        .iter()
        .find(|tool| tool.name().as_str() == name)
        .unwrap_or_else(|| panic!("没有 {name} 工具"));
    let output = tokio::time::timeout(Duration::from_secs(30), tool.run(args))
        .await
        .expect("调用 khala 工具超时")
        .unwrap_or_else(|error| panic!("{name} 失败: {error}"));
    serde_json::from_str(output.as_text().expect("结果应当是文本"))
        .unwrap_or_else(|error| panic!("{name} 结果不是 JSON: {error}"))
}

#[tokio::test]
async fn 节点任务的子代理不能_submit_fail_cancel_父节点() {
    let Some(khala) = khala_bin() else {
        eprintln!(
            "跳过：找不到 khala 二进制（先 cargo build -p khala，或直接 cargo test --workspace）"
        );
        return;
    };
    // khala 放进 `iris.mcp` 的命令是字面量 `khala`，它在 PATH 里才起得来。
    let bin_dir = khala.parent().expect("khala 所在目录");
    let path = std::env::var("PATH").unwrap_or_default();
    // SAFETY: 这个测试二进制里只有这一条测试，改环境变量不会影响别的测试。
    unsafe {
        std::env::set_var("PATH", format!("{}:{path}", bin_dir.display()));
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or_default();
    // 临时目录名要短：节点套接字的路径不能超过 Unix 套接字地址长度。
    let dir = std::env::temp_dir().join(format!("ik-{}-{}", std::process::id(), nanos % 1_000_000));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let node_sockets = dir.join("ns");

    // 测试用 infer：模型在节点任务里直接回答；把节点任务当父任务的下一个任务里
    // 试着调 khala 的节点工具 submit。
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定端口");
    let addr = listener.local_addr().expect("本机地址");
    let base = format!("http://{addr}");
    let store = SessionStore::open(dir.join("infer.db"))
        .await
        .expect("打开会话库");
    let shared = Arc::new(Shared {
        store,
        tokens: HashMap::from([(TOKEN.to_string(), "tester".to_string())]),
        uids: HashMap::new(),
        lineage: Mutex::new(HashMap::new()),
        task_owners: Mutex::new(HashMap::new()),
        task_tools: Mutex::new(HashMap::new()),
        node_sockets: Mutex::new(HashMap::new()),
        terminal_task_limit: Some(256),
        task_mcp: TaskMcpPolicy {
            mcp_urls: vec![],
            commands: vec!["khala".to_string()],
            mcp_commands: Vec::new(),
            node_socket_dir: Some(node_sockets.clone()),
            host_socket_dir: None,
        },
    });
    let spec = InferAgent {
        id: AGENT.to_string(),
        name: "测试智能体".to_string(),
        description: "用于测试".to_string(),
        ..Default::default()
    };
    let card = build_card(&spec, &base, AGENT);
    let mock = MockCompletionModel::from_stream_turns([
        // khala 派下来的节点任务：直接回答
        turn([MockStreamEvent::text("父任务完成")]),
        // 把节点任务当父任务的子任务：想替父节点 submit
        turn([MockStreamEvent::tool_call("call_1", "submit", json!({}))]),
    ]);
    let model: DynModel<Completion> = mock.clone().into();
    let self_tool = core::A2aCardBuilder::new(card.clone())
        .allow_self(true)
        .self_url(format!("{base}/agents/{AGENT}"))
        .bearer_token(TOKEN)
        .name("self_call")
        .build()
        .await
        .expect("构造自调用工具");
    let runtime = AgentRuntime {
        id: AGENT.to_string(),
        card: card.clone(),
        model,
        tools: vec![quick_tool()],
        self_tools: HashMap::from([("tester".to_string(), self_tool)]),
        system_prompt: "你是节点测试智能体。".to_string(),
        temperature: None,
    };
    let server = assemble(Arc::clone(&shared), vec![runtime], Some(card.clone()), "");
    let router = server.router();
    let infer_serve = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // 真的 khala 守护进程：读/写控制端点与节点作用域套接字都在临时目录下。
    let read_socket = dir.join("k.sock");
    let write_socket = dir.join("k.sock.write");
    let mut khala_serve = Command::new(&khala)
        .arg("serve")
        .env("IRIS_KHALA__SOCKET", read_socket.display().to_string())
        .env("IRIS_KHALA__DB_DIR", dir.join("db").display().to_string())
        .env(
            "IRIS_KHALA__NODE_SOCKET_DIR",
            node_sockets.display().to_string(),
        )
        .env(
            "IRIS_KHALA__A2A__CARD_URL",
            format!("{base}/agents/{AGENT}"),
        )
        .env("IRIS_KHALA__A2A__BEARER_TOKEN_ENV", "KHALA_TEST_TOKEN")
        .env("KHALA_TEST_TOKEN", TOKEN)
        .env("IRIS_KHALA__RETRIES", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("启动 khala serve 失败");
    let stderr = khala_serve.stderr.take().expect("stderr 管道");
    let mut lines = BufReader::new(stderr).lines();
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(line) = lines.next_line().await.expect("读 khala serve stderr 失败") {
            if line.contains("正在监听") {
                return;
            }
        }
        panic!("khala serve 提前退出");
    })
    .await
    .expect("等 khala serve 启动超时");
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

    // 经真 khala 的写端点建图并开跑：create_graph 会建一个交给 infer 的 goal 节点。
    let write_socket_arg = write_socket.display().to_string();
    let write = connect_mcp(
        &khala,
        &[
            "mcp".to_string(),
            "--endpoint".to_string(),
            "write".to_string(),
            "--socket".to_string(),
            write_socket_arg,
        ],
    )
    .await;
    let write_tools = write.tools(false).await.expect("取写端点工具");
    let created = call_json(
        &write_tools,
        "create_graph",
        json!({"goal": "节点作用域测试"}),
    )
    .await;
    let graph = created["graph"].as_str().expect("图 id").to_string();
    // 节点任务很快结束，但任务登记表只在活动期间有它；采集器在任务结束前
    // 把 task id 记下来（之后任务结束就会被清理）。
    let seen_task: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let poller = {
        let seen = Arc::clone(&seen_task);
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            loop {
                if let Some(id) = shared
                    .task_owners
                    .lock()
                    .expect("任务归属表锁")
                    .keys()
                    .next()
                    .cloned()
                {
                    *seen.lock().expect("采集锁") = Some(id);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
    };
    call_json(&write_tools, "run_graph", json!({"graph": graph})).await;

    // 等 goal 节点跑完。
    let read_socket_arg = read_socket.display().to_string();
    let read = connect_mcp(
        &khala,
        &[
            "mcp".to_string(),
            "--endpoint".to_string(),
            "read".to_string(),
            "--socket".to_string(),
            read_socket_arg,
        ],
    )
    .await;
    let read_tools = read.tools(false).await.expect("取读端点工具");
    let deadline = Instant::now() + Duration::from_secs(30);
    let goal = loop {
        let got = call_json(&read_tools, "get_graph", json!({"graph": graph})).await;
        let goal = got["nodes"]
            .as_array()
            .and_then(|nodes| nodes.iter().find(|node| node["id"] == "goal"))
            .cloned()
            .expect("图里要有 goal 节点");
        if goal["status"] == "done" {
            break goal;
        }
        assert!(Instant::now() < deadline, "节点没跑完: {goal}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(goal["result"], "父任务完成");

    tokio::time::timeout(Duration::from_secs(20), poller)
        .await
        .expect("等节点任务登记超时")
        .expect("采集任务 id 失败");
    let parent_task = seen_task
        .lock()
        .expect("采集锁")
        .clone()
        .expect("节点任务该已登记");

    // 任务结束后归属/谱系/工具/节点套接字登记都清理。
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let clean = shared.task_owners.lock().unwrap().is_empty()
                && shared.lineage.lock().unwrap().is_empty()
                && shared.task_tools.lock().unwrap().is_empty()
                && shared.node_sockets.lock().unwrap().is_empty();
            if clean {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("节点任务结束后登记表该清空");

    // 拿已结束的节点任务当父任务：不再登记，不能继承或借用节点工具。
    let factory = A2AClientFactory::builder()
        .with_interceptor(Arc::new(AuthInterceptor::bearer(TOKEN.to_string())));
    let client: Arc<A2AClient<Box<dyn Transport>>> = Arc::new(
        factory
            .build()
            .create_from_card(&card)
            .await
            .expect("按卡片建立客户端"),
    );
    let ask = SendMessageRequest {
        message: Message::new(Role::User, vec![Part::text("子任务".to_string())]),
        configuration: None,
        metadata: Some(HashMap::from([(
            META_PARENT_TASK_ID.to_string(),
            Value::String(parent_task.clone()),
        )])),
        tenant: None,
    };
    let mut refusal = None;
    match client.send_streaming_message(&ask).await {
        Err(error) => refusal = Some(error),
        Ok(mut stream) => {
            while let Some(event) = stream.next().await {
                if let Err(error) = event {
                    refusal = Some(error);
                    break;
                }
            }
        }
    }
    let refusal = refusal.expect("引用已结束父任务的子任务该被拒");
    assert_eq!(
        refusal.code,
        a2a::error_code::INVALID_PARAMS,
        "实际: {refusal:?}"
    );
    assert!(
        refusal.message.contains("父任务"),
        "实际: {}",
        refusal.message
    );

    // 模型收到的工具表：节点任务只有 khala 的节点授权工具；子任务在进入推理前就被拒。
    let requests = mock.requests();
    assert_eq!(requests.len(), 1, "只有节点任务进入模型");
    let mut parent_tools: Vec<String> = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str().to_string())
        .collect();
    parent_tools.sort();
    assert_eq!(
        parent_tools,
        vec![
            "cancel".to_string(),
            "fail".to_string(),
            "submit".to_string()
        ],
        "节点任务只拿节点授权工具，不继承智能体的固定工具与自调用工具"
    );

    let _ = write.shutdown().await;
    let _ = read.shutdown().await;
    khala_serve.kill().await.ok();
    let _ = khala_serve.wait().await;
    infer_serve.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
