//! khala 守护进程核心的库内测试。
//!
//! 全部用临时目录与注入的 mock 模型/工具，不碰真实 HOME 与网络。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rig_core::completion::Usage;
use rig_core::completion::message::ToolName;
use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use rig_core::wasm_compat::WasmBoxedFuture;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
    Implementation,
};
use rmcp::service::RunningService;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Map, Value, json};
use tokio::net::UnixStream;
use tokio::sync::{Barrier, Notify};

use super::ops;
use super::session::{GraphHandle, NodeToolsContext};
use super::storage::{self, MAX_CONTEXTS, MAX_LOG, MAX_NODES};
use super::tools::{connect_mcp_tools, is_self_mcp_entry};
use super::*;
use crate::graph::GraphStatus;
use crate::graph::{
    Actor, Agent, Entry, Graph, LogEntry, Node, NodeStatus, Role, ToolsFactory, TryModelFactory,
    WriteOp,
};
use iris_core::config::Config;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// 每个测试独立的临时目录，结束时清掉。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "the-iris-daemon-core-{}-{label}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_config(dir: &Path) -> Config {
    let mut config = Config::default();
    config.daemon.graphs_dir = dir.join("graphs").display().to_string();
    config.daemon.socket_path = dir.join("khala.sock").display().to_string();
    config.daemon.max_graphs = 8;
    config.daemon.max_parallel_nodes = 2;
    config.daemon.model_concurrency = 2;
    config.agent.retries = 0;
    config.agent.backoff_secs = 0;
    config
}

fn turn(mut events: Vec<MockStreamEvent>, usage: Usage) -> Vec<MockStreamEvent> {
    events.push(MockStreamEvent::final_response(usage));
    events
}

fn text_turn(text: &str) -> Vec<MockStreamEvent> {
    turn(vec![MockStreamEvent::text(text)], Usage::default())
}

fn tool_call_turn(name: &str) -> Vec<MockStreamEvent> {
    turn(
        vec![MockStreamEvent::tool_call("call_1", name, json!({}))],
        Usage::default(),
    )
}

fn try_model_factory(model: MockCompletionModel) -> TryModelFactory {
    Arc::new(move |_agent: &Agent| Ok(model.clone().erase()))
}

async fn app_with(config: Config, model: MockCompletionModel, tools: GraphToolsFactory) -> App {
    App::new(config, try_model_factory(model), tools)
        .await
        .expect("构造 App 失败")
}

async fn app_mock(config: Config, model: MockCompletionModel) -> App {
    app_with(config, model, no_graph_tools()).await
}

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

async fn call_ok(app: &App, tool: &str, value: Value) -> Value {
    ops::call(app, tool, &args(value))
        .await
        .unwrap_or_else(|error| panic!("调用失败（{}）：{error}", error.code()))
}

async fn call_err(app: &App, tool: &str, value: Value) -> OpError {
    ops::call(app, tool, &args(value))
        .await
        .expect_err("应当失败")
}

async fn wait_for<T, F, Fut>(label: &str, mut attempt: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(value) = attempt().await {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("等待超时：{label}"))
}

async fn wait_node_status(app: &App, graph: &str, node: &str, status: NodeStatus) {
    let label = format!("图 {graph} 的节点 {node} 变成 {}", status.as_str());
    wait_for(&label, || async {
        let view = app.snapshot(graph).await.ok()?;
        view.graph
            .node(node)
            .is_some_and(|node| node.status == status)
            .then_some(())
    })
    .await;
}

async fn wait_quiescent(app: &App, graph: &str) -> GraphView {
    let label = format!("图 {graph} 静止");
    wait_for(&label, || async {
        let view = app.snapshot(graph).await.ok()?;
        (view.in_flight == 0 && !view.running).then_some(view)
    })
    .await
}

async fn setup_graph(app: &App, id: &str) -> u64 {
    let created = call_ok(
        app,
        "graphs",
        json!({
            "op": "create",
            "args": { "id": id, "goal": format!("目标 {id}"), "criteria": "验收通过" }
        }),
    )
    .await;
    let rev = created["rev"].as_u64().unwrap();
    let value = call_ok(
        app,
        "graph",
        json!({
            "op": "supersede",
            "args": { "graph": id, "rev": rev, "node": "goal", "note": "测试不跑 goal" }
        }),
    )
    .await;
    value["rev"].as_u64().unwrap()
}

async fn add_node_op(app: &App, graph: &str, rev: u64, id: &str, needs: &[&str]) -> u64 {
    let value = call_ok(
        app,
        "graph",
        json!({
            "op": "add_node",
            "args": {
                "graph": graph,
                "rev": rev,
                "id": id,
                "title": format!("节点 {id}"),
                "agent": "planner",
                "payload": format!("做 {id}"),
                "needs": needs,
            }
        }),
    )
    .await;
    value["rev"].as_u64().unwrap()
}

fn waiting_tool(started: Arc<Notify>, release: Arc<Notify>) -> DynamicTool {
    DynamicTool::new(
        ToolName::new("wait").unwrap(),
        "等测试放行",
        json!({"type": "object"}),
        move |_arguments: Value| -> WasmBoxedFuture<
            'static,
            Result<ToolOutput, ToolExecutionError>,
        > {
            let started = started.clone();
            let release = release.clone();
            Box::pin(async move {
                started.notify_one();
                release.notified().await;
                Ok(ToolOutput::text("已放行"))
            })
        },
    )
}

fn waiting_tools(started: Arc<Notify>, release: Arc<Notify>) -> GraphToolsFactory {
    Arc::new(move |_context: &NodeToolsContext| {
        let started = started.clone();
        let release = release.clone();
        let factory: ToolsFactory =
            Arc::new(move |_agent: &Agent| vec![waiting_tool(started.clone(), release.clone())]);
        factory
    })
}

fn guarded_waiting_tools(
    started: Arc<Notify>,
    release: Arc<Notify>,
    dropped: Arc<AtomicUsize>,
) -> GraphToolsFactory {
    Arc::new(move |_context: &NodeToolsContext| {
        let started = started.clone();
        let release = release.clone();
        let dropped = dropped.clone();
        let factory: ToolsFactory = Arc::new(move |_agent: &Agent| {
            vec![guarded_waiting_tool(
                started.clone(),
                release.clone(),
                dropped.clone(),
            )]
        });
        factory
    })
}

/// 被 drop 时递增计数的守卫，用来验证节点任务真的退出了。
struct DropCounter(Arc<AtomicUsize>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn guarded_waiting_tool(
    started: Arc<Notify>,
    release: Arc<Notify>,
    dropped: Arc<AtomicUsize>,
) -> DynamicTool {
    DynamicTool::new(
        ToolName::new("wait").unwrap(),
        "等测试放行并记录 drop",
        json!({"type": "object"}),
        move |_arguments: Value| -> WasmBoxedFuture<
            'static,
            Result<ToolOutput, ToolExecutionError>,
        > {
            let started = started.clone();
            let release = release.clone();
            let dropped = dropped.clone();
            Box::pin(async move {
                let _guard = DropCounter(dropped);
                started.notify_one();
                release.notified().await;
                Ok(ToolOutput::text("已放行"))
            })
        },
    )
}

/// 目录下的子目录名，按字典序。
fn graph_dir_names(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            entry
                .file_type()
                .ok()?
                .is_dir()
                .then(|| entry.file_name().to_string_lossy().into_owned())
        })
        .collect();
    names.sort();
    names
}

/// 目录下残留的临时文件名。
fn tmp_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            name.contains(".tmp").then_some(name)
        })
        .collect();
    names.sort();
    names
}

fn per_graph_waiting_tools(entries: Vec<(String, Arc<Notify>, Arc<Notify>)>) -> GraphToolsFactory {
    let map: HashMap<String, (Arc<Notify>, Arc<Notify>)> = entries
        .into_iter()
        .map(|(id, started, release)| (id, (started, release)))
        .collect();
    let map = Arc::new(map);
    Arc::new(move |context: &NodeToolsContext| {
        let pair = map.get(&context.graph_id).cloned();
        let factory: ToolsFactory = Arc::new(move |_agent: &Agent| match &pair {
            Some((started, release)) => vec![waiting_tool(started.clone(), release.clone())],
            None => Vec::new(),
        });
        factory
    })
}

fn barrier_tool(barrier: Arc<Barrier>) -> DynamicTool {
    DynamicTool::new(
        ToolName::new("barrier").unwrap(),
        "等两个图会合",
        json!({"type": "object"}),
        move |_arguments: Value| -> WasmBoxedFuture<
            'static,
            Result<ToolOutput, ToolExecutionError>,
        > {
            let barrier = barrier.clone();
            Box::pin(async move {
                barrier.wait().await;
                Ok(ToolOutput::text("会合"))
            })
        },
    )
}

fn barrier_tools(barrier: Arc<Barrier>) -> GraphToolsFactory {
    Arc::new(move |_context: &NodeToolsContext| {
        let barrier = barrier.clone();
        let factory: ToolsFactory =
            Arc::new(move |_agent: &Agent| vec![barrier_tool(barrier.clone())]);
        factory
    })
}

fn writer_tool(handle: GraphHandle, graph_id: String) -> DynamicTool {
    DynamicTool::new(
        ToolName::new("writer").unwrap(),
        "通过消息通道写图",
        json!({"type": "object"}),
        move |_arguments: Value| -> WasmBoxedFuture<
            'static,
            Result<ToolOutput, ToolExecutionError>,
        > {
            let handle = handle.clone();
            let graph_id = graph_id.clone();
            Box::pin(async move {
                let view = handle
                    .snapshot()
                    .await
                    .map_err(|error| ToolExecutionError::other(error.to_string()))?;
                let rev = view.graph.rev;
                let entry = Entry::new("tool-ctx", "a", "note", "工具写入的上下文");
                handle
                    .write(
                        &Actor::system(),
                        rev,
                        WriteOp::AddContext { entry },
                    )
                    .await
                    .map_err(|error| ToolExecutionError::other(error.to_string()))?;
                Ok(ToolOutput::text(format!("已写入 {graph_id}")))
            })
        },
    )
}

fn writer_tools() -> GraphToolsFactory {
    Arc::new(|context: &NodeToolsContext| {
        let handle = context.graph.clone();
        let graph_id = context.graph_id.clone();
        let factory: ToolsFactory =
            Arc::new(move |_agent: &Agent| vec![writer_tool(handle.clone(), graph_id.clone())]);
        factory
    })
}

#[tokio::test]
async fn graphs_与_graph_读写操作与错误码() {
    let dir = TempDir::new("ops");
    let app = app_mock(
        temp_config(&dir.0),
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;

    let list = call_ok(&app, "graphs", json!({"op": "list"})).await;
    assert_eq!(list["graphs"].as_array().unwrap().len(), 0);

    for bad in ["", "../x", "a/b", ".", "..", "a b", "a\\b"] {
        let error = call_err(
            &app,
            "graphs",
            json!({"op": "create", "args": {"id": bad, "goal": "目标"}}),
        )
        .await;
        assert_eq!(error.code(), "bad_graph_id", "实际：{error}");
    }
    let long_id = "a".repeat(65);
    let error = call_err(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": long_id, "goal": "目标"}}),
    )
    .await;
    assert_eq!(error.code(), "bad_graph_id");

    let created = call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "完成计划", "criteria": "测试通过"}}),
    )
    .await;
    assert_eq!(created["id"], "g1");
    assert_eq!(created["rev"], 2);

    let error = call_err(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "又一张"}}),
    )
    .await;
    assert_eq!(error.code(), "graph_exists");

    let graph = call_ok(&app, "graphs", json!({"op": "get", "args": {"id": "g1"}})).await;
    assert_eq!(graph["id"], "g1");
    assert_eq!(graph["rev"], 2);
    assert_eq!(graph["goal"], "完成计划");
    assert_eq!(graph["nodes"][0]["id"], "goal");
    assert_eq!(graph["nodes"][0]["agent"], "planner");
    assert_eq!(graph["nodes"][0]["status"], "pending");
    assert_eq!(graph["agents"][0]["id"], "planner");
    assert_eq!(graph["agents"][0]["role"], "planner");

    let error = call_err(&app, "graphs", json!({"op": "get", "args": {"id": "nope"}})).await;
    assert_eq!(error.code(), "graph_not_found");
    let error = call_err(&app, "graphs", json!({"op": "nope"})).await;
    assert_eq!(error.code(), "unknown_op");
    let error = ops::call(&app, "nope", &args(json!({"op": "list"})))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "unknown_tool");
    let error = ops::call(&app, "graphs", &args(json!({})))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "bad_args");
    let error = ops::call(&app, "graphs", &args(json!({"op": "list", "args": 1})))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "bad_args");

    // rev 冲突：带当前 rev。
    let error = call_err(
        &app,
        "graph",
        json!({"op": "add_node", "args": {"graph": "g1", "rev": 0, "id": "t1", "agent": "planner"}}),
    )
    .await;
    assert_eq!(error.code(), "rev_conflict");
    assert_eq!(error.current_rev(), Some(2));
    assert!(error.to_string().contains("版本冲突"), "实际：{error}");
    let json_error = error.to_json();
    assert_eq!(json_error["error"], "rev_conflict");
    assert_eq!(json_error["rev"], 2);

    // 缺 rev 参数。
    let error = call_err(
        &app,
        "graph",
        json!({"op": "add_node", "args": {"graph": "g1", "id": "t1", "agent": "planner"}}),
    )
    .await;
    assert_eq!(error.code(), "bad_args");

    // 加节点、连边、环检查、重复边。
    let mut rev = add_node_op(&app, "g1", 2, "t1", &[]).await;
    assert_eq!(rev, 3);
    rev = add_node_op(&app, "g1", rev, "t2", &[]).await;
    assert_eq!(rev, 4);
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "link", "args": {"graph": "g1", "rev": rev, "from": "goal", "to": "t1", "kind": "needs"}}),
    )
    .await;
    rev = value["rev"].as_u64().unwrap();
    assert_eq!(rev, 5);
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "link", "args": {"graph": "g1", "rev": rev, "from": "t1", "to": "t2", "kind": "needs"}}),
    )
    .await;
    rev = value["rev"].as_u64().unwrap();
    assert_eq!(rev, 6);
    let error = call_err(
        &app,
        "graph",
        json!({"op": "link", "args": {"graph": "g1", "rev": rev, "from": "t2", "to": "goal", "kind": "joins"}}),
    )
    .await;
    assert_eq!(error.code(), "cycle");
    let error = call_err(
        &app,
        "graph",
        json!({"op": "link", "args": {"graph": "g1", "rev": rev, "from": "goal", "to": "t1", "kind": "needs"}}),
    )
    .await;
    assert_eq!(error.code(), "duplicate_edge");
    let error = call_err(
        &app,
        "graph",
        json!({"op": "link", "args": {"graph": "g1", "rev": rev, "from": "goal", "to": "t1", "kind": "weird"}}),
    )
    .await;
    assert_eq!(error.code(), "bad_args");

    // 上下文：新建、同文去重、读取。
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "add_context", "args": {"graph": "g1", "rev": rev, "id": "e1", "owner": "t1", "kind": "note", "text": "上下文一"}}),
    )
    .await;
    assert_eq!(value["id"], "e1");
    rev = value["rev"].as_u64().unwrap();
    assert_eq!(rev, 7);
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "add_context", "args": {"graph": "g1", "rev": rev, "id": "e2", "owner": "t2", "kind": "note", "text": "上下文一"}}),
    )
    .await;
    assert_eq!(value["id"], "e1", "同文复用已有条目");
    rev = value["rev"].as_u64().unwrap();
    assert_eq!(rev, 8);

    let node = call_ok(
        &app,
        "graph",
        json!({"op": "node", "args": {"graph": "g1", "node": "t1"}}),
    )
    .await;
    assert_eq!(node["id"], "t1");
    assert_eq!(node["status"], "pending");
    assert_eq!(node["needs"][0], "goal");
    let error = call_err(
        &app,
        "graph",
        json!({"op": "node", "args": {"graph": "g1", "node": "nope"}}),
    )
    .await;
    assert_eq!(error.code(), "unknown_node");

    let context = call_ok(
        &app,
        "graph",
        json!({"op": "context", "args": {"graph": "g1", "node": "t1"}}),
    )
    .await;
    assert_eq!(context["entries"].as_array().unwrap().len(), 1);
    assert_eq!(context["entries"][0]["text"], "上下文一");
    let context = call_ok(
        &app,
        "graph",
        json!({"op": "context", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(context["entries"].as_array().unwrap().len(), 1);

    let tree = call_ok(
        &app,
        "graph",
        json!({"op": "tree", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(tree["nodes"].as_array().unwrap().len(), 3);
    assert_eq!(tree["edges"].as_array().unwrap().len(), 2);
    assert_eq!(tree["order"][0], "goal");
    let tree_text = tree.to_string();
    assert!(tree_text.contains("\"joins\""));

    let ready = call_ok(
        &app,
        "graph",
        json!({"op": "ready", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(ready["ready"], json!(["goal"]));
    assert_eq!(ready["running"], json!([]));
    assert_eq!(ready["in_flight"], 0);
    assert_eq!(ready["paused"], false);
    assert_eq!(ready["auto"], false);

    let stats = call_ok(
        &app,
        "graph",
        json!({"op": "stats", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(stats["nodes"]["total"], 3);
    assert_eq!(stats["nodes"]["pending"], 3);
    assert_eq!(stats["contexts"], 1);
    assert_eq!(stats["limits"]["nodes"]["max"], MAX_NODES);
    assert_eq!(stats["limits"]["contexts"]["max"], MAX_CONTEXTS);
    assert_eq!(stats["limits"]["log"]["max"], MAX_LOG);

    let log = call_ok(&app, "graph", json!({"op": "log", "args": {"graph": "g1"}})).await;
    assert_eq!(log["seq"], 8);
    assert_eq!(log["log"].as_array().unwrap().len(), 8);
    let log = call_ok(
        &app,
        "graph",
        json!({"op": "log", "args": {"graph": "g1", "since": 6}}),
    )
    .await;
    assert_eq!(log["log"].as_array().unwrap().len(), 2);

    // 领取、提交、失败、取代。
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "claim", "args": {"graph": "g1", "rev": rev, "node": "t1"}}),
    )
    .await;
    rev = value["rev"].as_u64().unwrap();
    let value = call_ok(
        &app,
        "graph",
        json!({
            "op": "submit",
            "args": {
                "graph": "g1",
                "rev": rev,
                "node": "t1",
                "result": "结果一",
                "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}
            }
        }),
    )
    .await;
    rev = value["rev"].as_u64().unwrap();
    let node = call_ok(
        &app,
        "graph",
        json!({"op": "node", "args": {"graph": "g1", "node": "t1"}}),
    )
    .await;
    assert_eq!(node["status"], "done");
    assert_eq!(node["result"], "结果一");
    assert_eq!(node["usage"]["input_tokens"], 10);

    let value = call_ok(
        &app,
        "graph",
        json!({"op": "claim", "args": {"graph": "g1", "rev": rev, "node": "t2"}}),
    )
    .await;
    rev = value["rev"].as_u64().unwrap();
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "fail", "args": {"graph": "g1", "rev": rev, "node": "t2", "note": "出错了"}}),
    )
    .await;
    rev = value["rev"].as_u64().unwrap();
    let node = call_ok(
        &app,
        "graph",
        json!({"op": "node", "args": {"graph": "g1", "node": "t2"}}),
    )
    .await;
    assert_eq!(node["status"], "failed");
    assert_eq!(node["note"], "出错了");
    let value = call_ok(&app, "graph", json!({"op": "supersede", "args": {"graph": "g1", "rev": rev, "node": "t2", "note": "不再需要"}})).await;
    rev = value["rev"].as_u64().unwrap();
    let node = call_ok(
        &app,
        "graph",
        json!({"op": "node", "args": {"graph": "g1", "node": "t2"}}),
    )
    .await;
    assert_eq!(node["status"], "superseded");

    // 修订：旧节点保留并标 superseded，替代节点 pending。
    rev = add_node_op(&app, "g1", rev, "t3", &[]).await;
    let value = call_ok(
        &app,
        "graph",
        json!({
            "op": "revise",
            "args": {
                "graph": "g1",
                "rev": rev,
                "node": "t3",
                "replacement": {"id": "t4", "agent": "planner", "title": "替代节点", "payload": "做 t4"}
            }
        }),
    )
    .await;
    rev = value["rev"].as_u64().unwrap();
    let old = call_ok(
        &app,
        "graph",
        json!({"op": "node", "args": {"graph": "g1", "node": "t3"}}),
    )
    .await;
    assert_eq!(old["status"], "superseded");
    assert!(old["note"].as_str().unwrap().contains("t4"));
    let new = call_ok(
        &app,
        "graph",
        json!({"op": "node", "args": {"graph": "g1", "node": "t4"}}),
    )
    .await;
    assert_eq!(new["status"], "pending");

    // 角色过滤：已知 agent 按图内角色过滤，worker 不能写经验。
    let created = call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "gdeny", "goal": "拒绝测试"}}),
    )
    .await;
    let deny_rev = created["rev"].as_u64().unwrap();
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "add_agent", "args": {"graph": "gdeny", "rev": deny_rev, "id": "worker", "role": "worker"}}),
    )
    .await;
    let deny_rev = value["rev"].as_u64().unwrap();
    let handle = app.handle("gdeny").unwrap();
    let error = handle
        .write(
            &Actor::agent("worker", Role::Worker),
            deny_rev,
            WriteOp::Lesson {
                text: "越权".into(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "denied");

    let value = call_ok(
        &app,
        "graph",
        json!({"op": "lesson", "args": {"graph": "g1", "rev": rev, "text": "先写测试"}}),
    )
    .await;
    rev = value["rev"].as_u64().unwrap();
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "accept", "args": {"graph": "g1", "rev": rev}}),
    )
    .await;
    rev = value["rev"].as_u64().unwrap();
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "finish", "args": {"graph": "g1", "rev": rev}}),
    )
    .await;
    rev = value["rev"].as_u64().unwrap();
    let graph = call_ok(&app, "graph", json!({"op": "get", "args": {"graph": "g1"}})).await;
    assert_eq!(graph["status"], "finished");
    assert_eq!(graph["criteria"]["passed"], true);
    assert!(
        !graph["log"].as_array().unwrap().last().unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("越过")
    );

    let error = call_err(
        &app,
        "graph",
        json!({"op": "lesson", "args": {"graph": "g1", "rev": rev, "text": "太晚了"}}),
    )
    .await;
    assert_eq!(error.code(), "already_finished");
    let error = call_err(
        &app,
        "graph",
        json!({"op": "get", "args": {"graph": "nope"}}),
    )
    .await;
    assert_eq!(error.code(), "graph_not_found");

    // close 保留磁盘文件并移出注册表。
    let closed = call_ok(&app, "graphs", json!({"op": "close", "args": {"id": "g1"}})).await;
    assert_eq!(closed["closed"], true);
    let error = call_err(&app, "graph", json!({"op": "get", "args": {"graph": "g1"}})).await;
    assert_eq!(error.code(), "graph_not_found");
    let dir_g1 = storage::graph_dir(app.graphs_dir(), "g1");
    assert!(dir_g1.join("graph.toml").exists());
    assert!(dir_g1.join("log.jsonl").exists());

    // delete 停掉并删目录。
    call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g2", "goal": "删掉我"}}),
    )
    .await;
    let deleted = call_ok(
        &app,
        "graphs",
        json!({"op": "delete", "args": {"id": "g2"}}),
    )
    .await;
    assert_eq!(deleted["deleted"], true);
    assert!(!storage::graph_dir(app.graphs_dir(), "g2").exists());
    let error = call_err(
        &app,
        "graphs",
        json!({"op": "delete", "args": {"id": "g2"}}),
    )
    .await;
    assert_eq!(error.code(), "graph_not_found");
}

#[tokio::test]
async fn run_立刻返回_轮询到完成_与_step_等一轮() {
    let dir = TempDir::new("run-step");
    let model = MockCompletionModel::from_stream_turns([
        text_turn("规划"),
        text_turn("执行"),
        text_turn("乙"),
        text_turn("丙"),
    ]);
    let app = app_mock(temp_config(&dir.0), model).await;

    // run：立刻返回，轮询到完成。goal 先跑，a 依赖 goal。
    let created = call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "目标一", "criteria": "验收"}}),
    )
    .await;
    let rev = created["rev"].as_u64().unwrap();
    let value = call_ok(
        &app,
        "graph",
        json!({
            "op": "add_node",
            "args": {"graph": "g1", "rev": rev, "id": "a", "agent": "planner", "needs": ["goal"]}
        }),
    )
    .await;
    assert_eq!(value["rev"], 3);

    let started = tokio::time::timeout(
        Duration::from_secs(2),
        call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g1"}})),
    )
    .await
    .expect("run 应当立刻返回");
    assert_eq!(started["running"], true);

    wait_node_status(&app, "g1", "a", NodeStatus::Done).await;
    let view = wait_quiescent(&app, "g1").await;
    assert_eq!(
        view.graph.node("goal").unwrap().result.as_deref(),
        Some("规划")
    );
    assert_eq!(
        view.graph.node("a").unwrap().result.as_deref(),
        Some("执行")
    );
    assert!(view.graph.frontier().is_empty());
    assert!(!view.paused);

    // step：跑一轮并等它们结束。
    let rev = setup_graph(&app, "g2").await;
    let rev = add_node_op(&app, "g2", rev, "b", &[]).await;
    let rev = add_node_op(&app, "g2", rev, "c", &["b"]).await;
    let step = call_ok(
        &app,
        "graph",
        json!({"op": "step", "args": {"graph": "g2"}}),
    )
    .await;
    assert_eq!(step["started"], json!(["b"]));
    assert_eq!(step["done"], json!(["b"]));
    assert_eq!(step["rev"], rev + 2);
    let view = app.snapshot("g2").await.unwrap();
    assert_eq!(view.graph.node("b").unwrap().result.as_deref(), Some("乙"));
    assert_eq!(view.graph.node("c").unwrap().status, NodeStatus::Pending);

    let step = call_ok(
        &app,
        "graph",
        json!({"op": "step", "args": {"graph": "g2"}}),
    )
    .await;
    assert_eq!(step["started"], json!(["c"]));
    assert_eq!(step["done"], json!(["c"]));
    let view = app.snapshot("g2").await.unwrap();
    assert_eq!(view.graph.node("c").unwrap().result.as_deref(), Some("丙"));

    let step = call_ok(
        &app,
        "graph",
        json!({"op": "step", "args": {"graph": "g2"}}),
    )
    .await;
    assert_eq!(step["started"], json!([]));
    assert_eq!(step["done"], json!([]));
}

#[tokio::test]
async fn pause_只停调度_在飞自然结束() {
    let dir = TempDir::new("pause");
    let model = MockCompletionModel::from_stream_turns([
        tool_call_turn("wait"),
        text_turn("A完成"),
        text_turn("B完成"),
    ]);
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut config = temp_config(&dir.0);
    config.daemon.max_parallel_nodes = 1;
    let app = app_with(
        config,
        model,
        waiting_tools(started.clone(), release.clone()),
    )
    .await;
    let rev = setup_graph(&app, "g1").await;
    let rev = add_node_op(&app, "g1", rev, "a", &[]).await;
    let _ = add_node_op(&app, "g1", rev, "b", &["a"]).await;

    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g1"}})).await;
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("节点 a 没有开始");
    let ready = call_ok(
        &app,
        "graph",
        json!({"op": "ready", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(ready["running"], json!(["a"]));
    assert_eq!(ready["in_flight"], 1);

    let paused = call_ok(
        &app,
        "graph",
        json!({"op": "pause", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(paused["paused"], true);
    release.notify_one();
    wait_node_status(&app, "g1", "a", NodeStatus::Done).await;
    let view = wait_quiescent(&app, "g1").await;
    assert!(view.paused);
    assert_eq!(
        view.graph.node("a").unwrap().result.as_deref(),
        Some("A完成")
    );
    assert_eq!(view.graph.node("b").unwrap().status, NodeStatus::Pending);

    // 暂停时 step 被拒。
    let error = call_err(
        &app,
        "graph",
        json!({"op": "step", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(error.code(), "paused");

    // run 恢复调度。
    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g1"}})).await;
    wait_node_status(&app, "g1", "b", NodeStatus::Done).await;
    let view = wait_quiescent(&app, "g1").await;
    assert!(!view.paused);
    assert_eq!(
        view.graph.node("b").unwrap().result.as_deref(),
        Some("B完成")
    );
}

#[tokio::test]
async fn finish_门槛_未静止被拒_system_越过验收记日志() {
    let dir = TempDir::new("finish-gate");
    let model = MockCompletionModel::from_stream_turns([tool_call_turn("wait"), text_turn("完成")]);
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut config = temp_config(&dir.0);
    config.daemon.max_parallel_nodes = 1;
    let app = app_with(
        config,
        model,
        waiting_tools(started.clone(), release.clone()),
    )
    .await;
    let rev = setup_graph(&app, "g1").await;
    let _ = add_node_op(&app, "g1", rev, "a", &[]).await;
    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g1"}})).await;
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("节点 a 没有开始");

    let current = app.snapshot("g1").await.unwrap().graph.rev;
    let error = call_err(
        &app,
        "graph",
        json!({"op": "finish", "args": {"graph": "g1", "rev": current}}),
    )
    .await;
    assert_eq!(error.code(), "not_quiescent");

    call_ok(
        &app,
        "graph",
        json!({"op": "pause", "args": {"graph": "g1"}}),
    )
    .await;
    release.notify_one();
    wait_node_status(&app, "g1", "a", NodeStatus::Done).await;
    let view = wait_quiescent(&app, "g1").await;
    let rev = view.graph.rev;
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "finish", "args": {"graph": "g1", "rev": rev}}),
    )
    .await;
    let rev = value["rev"].as_u64().unwrap();
    let view = app.snapshot("g1").await.unwrap();
    assert_eq!(view.graph.status, GraphStatus::Finished);
    let last = view.graph.log.last().unwrap();
    assert_eq!(last.op, "finish");
    assert!(last.detail.contains("越过验收"), "实际：{}", last.detail);
    assert_eq!(last.rev, rev);
}

#[tokio::test]
async fn accept_通过后正常结束() {
    let dir = TempDir::new("accept");
    let app = app_mock(
        temp_config(&dir.0),
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;
    let created = call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "目标", "criteria": "标准"}}),
    )
    .await;
    let rev = created["rev"].as_u64().unwrap();
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "accept", "args": {"graph": "g1", "rev": rev}}),
    )
    .await;
    let rev = value["rev"].as_u64().unwrap();
    let view = app.snapshot("g1").await.unwrap();
    assert!(view.graph.criteria.passed);

    let value = call_ok(
        &app,
        "graph",
        json!({"op": "finish", "args": {"graph": "g1", "rev": rev}}),
    )
    .await;
    let rev = value["rev"].as_u64().unwrap();
    let view = app.snapshot("g1").await.unwrap();
    assert_eq!(view.graph.status, GraphStatus::Finished);
    let last = view.graph.log.last().unwrap();
    assert_eq!(last.rev, rev);
    assert!(!last.detail.contains("越过"));
    assert!(last.detail.contains("验收通过"));
}

#[tokio::test]
async fn 落盘内容与重启读回() {
    let dir = TempDir::new("storage");
    let config = temp_config(&dir.0);
    let model = MockCompletionModel::from_stream_turns([text_turn("答案")]);
    let app = app_mock(config.clone(), model).await;
    let rev = setup_graph(&app, "g1").await;
    let _ = add_node_op(&app, "g1", rev, "a", &[]).await;
    let step = call_ok(
        &app,
        "graph",
        json!({"op": "step", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(step["done"], json!(["a"]));
    let view = app.snapshot("g1").await.unwrap();
    let graph = view.graph.clone();

    let graph_dir = storage::graph_dir(app.graphs_dir(), "g1");
    let on_disk = Graph::load(storage::graph_path(&graph_dir)).await.unwrap();
    assert_eq!(on_disk, graph);

    let node_store =
        iris_core::store::SessionStore::open(storage::nodes_dir(&graph_dir).join("a.db"))
            .await
            .unwrap();
    let node_messages = node_store.load("context").await.unwrap().into_messages();
    let node_ctx = serde_json::to_string(&node_messages).unwrap();
    assert!(node_ctx.contains("答案"), "实际：{node_ctx}");
    assert!(node_ctx.contains("目标 g1"), "实际：{node_ctx}");

    let log_text = std::fs::read_to_string(storage::log_path(&graph_dir)).unwrap();
    let lines: Vec<&str> = log_text.lines().collect();
    assert_eq!(lines.len(), graph.log.len());
    let entries: Vec<LogEntry> = lines
        .iter()
        .map(|line| serde_json::from_str(line).expect("日志每行一条 JSON"))
        .collect();
    assert_eq!(entries, graph.log);
    assert_eq!(entries[0].seq, 1);
    assert_eq!(entries[0].op, "add_agent");
    assert_eq!(entries.last().unwrap().op, "submit");

    // 重启：丢掉旧 App，重新扫描读回。
    drop(app);
    let restarted = app_mock(
        config,
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;
    let loaded = call_ok(
        &restarted,
        "graph",
        json!({"op": "get", "args": {"graph": "g1"}}),
    )
    .await;
    let loaded_graph: Graph = serde_json::from_value(loaded).unwrap();
    assert_eq!(loaded_graph, graph);
    let node = call_ok(
        &restarted,
        "graph",
        json!({"op": "node", "args": {"graph": "g1", "node": "a"}}),
    )
    .await;
    assert_eq!(node["status"], "done");
    assert_eq!(node["result"], "答案");
}

fn running_graph(id: &str) -> Graph {
    let system = Actor::system();
    let mut graph = Graph::new(id, "恢复目标", "验收");
    let rev = graph.rev;
    graph
        .apply(
            &system,
            rev,
            WriteOp::AddAgent {
                agent: Agent {
                    id: "planner".into(),
                    role: Role::Planner,
                    model: "mock".into(),
                    tools: Vec::new(),
                },
            },
        )
        .unwrap();
    let rev = graph.rev;
    graph
        .apply(
            &system,
            rev,
            WriteOp::AddNode {
                node: Box::new(Node {
                    id: "a".into(),
                    title: "任务".into(),
                    agent: "planner".into(),
                    payload: "做".into(),
                    needs: Vec::new(),
                    context: Vec::new(),
                    status: NodeStatus::Pending,
                    result: None,
                    note: None,
                    usage: Usage::default(),
                }),
            },
        )
        .unwrap();
    let rev = graph.rev;
    graph
        .apply(&system, rev, WriteOp::Claim { node: "a".into() })
        .unwrap();
    graph
}

#[tokio::test]
async fn 启动恢复_interrupted_可重跑或取代() {
    let dir = TempDir::new("recover");
    let config = temp_config(&dir.0);
    let graphs_dir = config.graphs_dir();
    tokio::fs::create_dir_all(&graphs_dir).await.unwrap();

    for id in ["g1", "g2"] {
        let graph = running_graph(id);
        assert_eq!(graph.rev, 3);
        let graph_dir = storage::graph_dir(&graphs_dir, id);
        storage::save_graph(&graph_dir, &graph).await.unwrap();
    }

    // 损坏的图与非法目录名：警告并跳过，不影响启动。
    let bad_dir = storage::graph_dir(&graphs_dir, "bad");
    tokio::fs::create_dir_all(&bad_dir).await.unwrap();
    tokio::fs::write(storage::graph_path(&bad_dir), "这不是 toml [[")
        .await
        .unwrap();
    let invalid_dir = graphs_dir.join("bad name");
    tokio::fs::create_dir_all(&invalid_dir).await.unwrap();
    storage::save_graph(&invalid_dir, &Graph::new("bad name", "目标", "验收"))
        .await
        .unwrap();
    let mismatch_dir = storage::graph_dir(&graphs_dir, "mismatch");
    storage::save_graph(&mismatch_dir, &Graph::new("other", "目标", "验收"))
        .await
        .unwrap();

    let model =
        MockCompletionModel::from_stream_turns([text_turn("重跑完成"), text_turn("替代完成")]);
    let app = app_mock(config, model).await;
    assert_eq!(app.graph_ids(), vec!["g1".to_string(), "g2".to_string()]);

    for id in ["g1", "g2"] {
        let view = app.snapshot(id).await.unwrap();
        let node = view.graph.node("a").unwrap();
        assert_eq!(node.status, NodeStatus::Interrupted);
        let note = node.note.as_deref().unwrap_or_default();
        assert!(note.contains("上次退出时运行被打断"), "实际：{note}");
        assert_eq!(view.graph.rev, 4);
        assert_eq!(view.graph.seq, 4);
        let last = view.graph.log.last().unwrap();
        assert_eq!(last.op, "interrupt");
        assert_eq!(last.role, Role::System);
        assert!(last.detail.contains('a'), "实际：{}", last.detail);
        assert_eq!(last.rev, 4);

        let on_disk = Graph::load(storage::graph_path(&storage::graph_dir(
            app.graphs_dir(),
            id,
        )))
        .await
        .unwrap();
        assert_eq!(on_disk.node("a").unwrap().status, NodeStatus::Interrupted);
        assert_eq!(on_disk.rev, 4);
    }

    let error = call_err(
        &app,
        "graph",
        json!({"op": "get", "args": {"graph": "bad"}}),
    )
    .await;
    assert_eq!(error.code(), "graph_not_found");

    // 重跑：retry 回到 pending，再 step 执行。
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "retry", "args": {"graph": "g1", "rev": 4, "node": "a"}}),
    )
    .await;
    assert_eq!(value["rev"], 5);
    let view = app.snapshot("g1").await.unwrap();
    let node = view.graph.node("a").unwrap();
    assert_eq!(node.status, NodeStatus::Pending);
    assert!(node.note.is_none());
    let error = call_err(
        &app,
        "graph",
        json!({"op": "retry", "args": {"graph": "g1", "rev": 5, "node": "a"}}),
    )
    .await;
    assert_eq!(error.code(), "invalid_transition");
    let step = call_ok(
        &app,
        "graph",
        json!({"op": "step", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(step["started"], json!(["a"]));
    assert_eq!(step["done"], json!(["a"]));
    let view = app.snapshot("g1").await.unwrap();
    assert_eq!(
        view.graph.node("a").unwrap().result.as_deref(),
        Some("重跑完成")
    );

    // 取代：revise 生成替代节点，再 step。
    let value = call_ok(
        &app,
        "graph",
        json!({
            "op": "revise",
            "args": {
                "graph": "g2",
                "rev": 4,
                "node": "a",
                "replacement": {"id": "a2", "agent": "planner", "title": "替代任务"}
            }
        }),
    )
    .await;
    assert_eq!(value["rev"], 5);
    let view = app.snapshot("g2").await.unwrap();
    assert_eq!(view.graph.node("a").unwrap().status, NodeStatus::Superseded);
    assert!(
        view.graph
            .node("a")
            .unwrap()
            .note
            .as_deref()
            .unwrap()
            .contains("a2")
    );
    assert_eq!(view.graph.node("a2").unwrap().status, NodeStatus::Pending);
    let step = call_ok(
        &app,
        "graph",
        json!({"op": "step", "args": {"graph": "g2"}}),
    )
    .await;
    assert_eq!(step["started"], json!(["a2"]));
    assert_eq!(step["done"], json!(["a2"]));
    let view = app.snapshot("g2").await.unwrap();
    assert_eq!(
        view.graph.node("a2").unwrap().result.as_deref(),
        Some("替代完成")
    );
}

fn graph_with_many_nodes(id: &str) -> Graph {
    let mut nodes = Vec::with_capacity(MAX_NODES);
    for i in 0..MAX_NODES {
        nodes.push(Node {
            id: format!("n{i}"),
            title: String::new(),
            agent: "planner".into(),
            payload: String::new(),
            needs: Vec::new(),
            context: Vec::new(),
            status: NodeStatus::Pending,
            result: None,
            note: None,
            usage: Usage::default(),
        });
    }
    Graph {
        id: id.into(),
        goal: "目标".into(),
        status: GraphStatus::Open,
        rev: 0,
        seq: 0,
        criteria: Default::default(),
        agents: vec![Agent {
            id: "planner".into(),
            role: Role::Planner,
            model: "mock".into(),
            tools: Vec::new(),
        }],
        nodes,
        edges: Vec::new(),
        contexts: Vec::new(),
        lessons: Vec::new(),
        log: Vec::new(),
    }
}

fn graph_with_many_contexts(id: &str) -> Graph {
    let contexts = (0..MAX_CONTEXTS)
        .map(|i| Entry::new(format!("e{i}"), "base", "note", format!("条目文本 {i}")))
        .collect();
    Graph {
        id: id.into(),
        goal: "目标".into(),
        status: GraphStatus::Open,
        rev: 0,
        seq: 0,
        criteria: Default::default(),
        agents: vec![Agent {
            id: "planner".into(),
            role: Role::Planner,
            model: "mock".into(),
            tools: Vec::new(),
        }],
        nodes: vec![Node {
            id: "base".into(),
            title: String::new(),
            agent: "planner".into(),
            payload: String::new(),
            needs: Vec::new(),
            context: Vec::new(),
            status: NodeStatus::Pending,
            result: None,
            note: None,
            usage: Usage::default(),
        }],
        edges: Vec::new(),
        contexts,
        lessons: Vec::new(),
        log: Vec::new(),
    }
}

fn graph_with_full_log(id: &str) -> Graph {
    let log = (0..MAX_LOG)
        .map(|i| LogEntry {
            seq: i as u64 + 1,
            rev: i as u64 + 1,
            role: Role::System,
            op: "lesson".into(),
            detail: String::new(),
        })
        .collect();
    Graph {
        id: id.into(),
        goal: "目标".into(),
        status: GraphStatus::Open,
        rev: MAX_LOG as u64,
        seq: MAX_LOG as u64,
        criteria: Default::default(),
        agents: vec![Agent {
            id: "planner".into(),
            role: Role::Planner,
            model: "mock".into(),
            tools: Vec::new(),
        }],
        nodes: vec![Node {
            id: "base".into(),
            title: String::new(),
            agent: "planner".into(),
            payload: String::new(),
            needs: Vec::new(),
            context: Vec::new(),
            status: NodeStatus::Pending,
            result: None,
            note: None,
            usage: Usage::default(),
        }],
        edges: Vec::new(),
        contexts: Vec::new(),
        lessons: Vec::new(),
        log,
    }
}

#[tokio::test]
async fn max_graphs_与单图上限拒绝写() {
    let dir = TempDir::new("limits");
    let mut config = temp_config(&dir.0);
    config.daemon.max_graphs = 3;
    let graphs_dir = config.graphs_dir();
    tokio::fs::create_dir_all(&graphs_dir).await.unwrap();
    for (id, graph) in [
        ("nodesmax", graph_with_many_nodes("nodesmax")),
        ("ctxmax", graph_with_many_contexts("ctxmax")),
        ("logmax", graph_with_full_log("logmax")),
    ] {
        let graph_dir = storage::graph_dir(&graphs_dir, id);
        storage::save_graph(&graph_dir, &graph).await.unwrap();
    }

    let app = app_mock(
        config,
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;
    assert_eq!(
        app.graph_ids().len(),
        3,
        "已有的图全部读回，不受 max_graphs 限制"
    );

    let error = call_err(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "目标"}}),
    )
    .await;
    assert_eq!(error.code(), "limit_exceeded");
    assert!(error.to_string().contains("上限"), "实际：{error}");

    // 单图节点数上限。
    let error = call_err(
        &app,
        "graph",
        json!({"op": "add_node", "args": {"graph": "nodesmax", "rev": 0, "id": "extra", "agent": "planner"}}),
    )
    .await;
    assert_eq!(error.code(), "limit_exceeded");
    assert!(error.to_string().contains("节点数"), "实际：{error}");

    // 单图上下文条目上限；同文去重不新增，不触发上限。
    let error = call_err(
        &app,
        "graph",
        json!({"op": "add_context", "args": {"graph": "ctxmax", "rev": 0, "id": "new", "owner": "base", "text": "新条目"}}),
    )
    .await;
    assert_eq!(error.code(), "limit_exceeded");
    assert!(error.to_string().contains("上下文"), "实际：{error}");
    let dedup = call_ok(
        &app,
        "graph",
        json!({"op": "add_context", "args": {"graph": "ctxmax", "rev": 0, "id": "dup", "owner": "base", "text": "条目文本 0"}}),
    )
    .await;
    assert_eq!(dedup["id"], "e0");
    assert_eq!(dedup["rev"], 1);

    // 单图日志是滚动上限：满后仍可写，丢最旧条目，seq/rev 继续递增。
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "lesson", "args": {"graph": "logmax", "rev": MAX_LOG, "text": "滚一条"}}),
    )
    .await;
    let rev = value["rev"].as_u64().unwrap();
    assert_eq!(rev, MAX_LOG as u64 + 1);
    let view = app.snapshot("logmax").await.unwrap();
    assert_eq!(view.graph.log.len(), MAX_LOG);
    assert_eq!(view.graph.log.first().unwrap().seq, 2, "最旧一条被丢弃");
    assert_eq!(view.graph.log.last().unwrap().seq, rev);
    assert_eq!(view.graph.log.last().unwrap().rev, rev);
    view.graph.validate().unwrap();
    let log = call_ok(
        &app,
        "graph",
        json!({"op": "log", "args": {"graph": "logmax"}}),
    )
    .await;
    assert_eq!(log["seq"], MAX_LOG as u64 + 1);
    assert_eq!(log["log"].as_array().unwrap().len(), MAX_LOG);
    assert_eq!(log["log"][0]["seq"], 2);
    let log = call_ok(
        &app,
        "graph",
        json!({"op": "log", "args": {"graph": "logmax", "since": MAX_LOG}}),
    )
    .await;
    assert_eq!(log["log"].as_array().unwrap().len(), 1);
    assert_eq!(log["log"][0]["seq"], MAX_LOG as u64 + 1);

    // 日志满时 cancel 与 finish 同样正常。
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "cancel", "args": {"graph": "logmax", "rev": rev, "node": "base", "note": "不跑"}}),
    )
    .await;
    let rev = value["rev"].as_u64().unwrap();
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "finish", "args": {"graph": "logmax", "rev": rev}}),
    )
    .await;
    assert_eq!(value["rev"], MAX_LOG as u64 + 3);
    let view = app.snapshot("logmax").await.unwrap();
    assert_eq!(view.graph.status, GraphStatus::Finished);
    assert_eq!(view.graph.log.len(), MAX_LOG);
    assert_eq!(view.graph.log.last().unwrap().op, "finish");
    view.graph.validate().unwrap();

    // close 释放注册表名额后可以新建另一张图。
    call_ok(
        &app,
        "graphs",
        json!({"op": "close", "args": {"id": "logmax"}}),
    )
    .await;
    let created = call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "目标"}}),
    )
    .await;
    assert_eq!(created["id"], "g1");
}

#[tokio::test]
async fn max_graphs_零按一处理() {
    let dir = TempDir::new("max-zero");
    let mut config = temp_config(&dir.0);
    config.daemon.max_graphs = 0;
    let app = app_mock(
        config,
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;
    let created = call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "目标"}}),
    )
    .await;
    assert_eq!(created["id"], "g1");
    let error = call_err(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g2", "goal": "目标"}}),
    )
    .await;
    assert_eq!(error.code(), "limit_exceeded");
}

#[tokio::test]
async fn 两图并发独立运行() {
    let dir = TempDir::new("multi");
    let barrier = Arc::new(Barrier::new(2));
    let mut config = temp_config(&dir.0);
    config.daemon.max_parallel_nodes = 1;
    config.daemon.model_concurrency = 2;
    let model = MockCompletionModel::from_stream_turns([
        tool_call_turn("barrier"),
        tool_call_turn("barrier"),
        text_turn("甲完成"),
        text_turn("乙完成"),
    ]);
    let app = app_with(config, model, barrier_tools(barrier)).await;

    for id in ["g1", "g2"] {
        let rev = setup_graph(&app, id).await;
        let _ = add_node_op(&app, id, rev, "a", &[]).await;
    }
    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g1"}})).await;
    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g2"}})).await;

    let mut results = HashSet::new();
    for id in ["g1", "g2"] {
        wait_node_status(&app, id, "a", NodeStatus::Done).await;
        let view = wait_quiescent(&app, id).await;
        results.insert(view.graph.node("a").unwrap().result.clone().unwrap());
    }
    assert_eq!(results.len(), 2, "两图各自跑了不同的轮次");
    assert!(results.contains("甲完成") && results.contains("乙完成"));
}

#[tokio::test]
async fn 全局模型并发信号量() {
    let dir = TempDir::new("semaphore");
    let s1 = Arc::new(Notify::new());
    let r1 = Arc::new(Notify::new());
    let s2 = Arc::new(Notify::new());
    let r2 = Arc::new(Notify::new());
    let tools = per_graph_waiting_tools(vec![
        ("g1".to_string(), s1.clone(), r1.clone()),
        ("g2".to_string(), s2.clone(), r2.clone()),
    ]);
    let mut config = temp_config(&dir.0);
    config.daemon.max_parallel_nodes = 1;
    config.daemon.model_concurrency = 1;
    let model = MockCompletionModel::from_stream_turns([
        tool_call_turn("wait"),
        text_turn("A完成"),
        tool_call_turn("wait"),
        text_turn("B完成"),
    ]);
    let app = app_with(config, model, tools).await;
    for id in ["g1", "g2"] {
        let rev = setup_graph(&app, id).await;
        let _ = add_node_op(&app, id, rev, "a", &[]).await;
    }
    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g1"}})).await;
    tokio::time::timeout(Duration::from_secs(5), s1.notified())
        .await
        .expect("g1 没有开始模型调用");
    // 等 g1 拿到全局模型许可并停在工具调用里，再启动 g2，避免两张图抢首轮顺序。
    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g2"}})).await;

    // 全局只有一个模型许可：g2 的节点不能进入模型调用，也就不会触发工具。
    assert!(
        tokio::time::timeout(Duration::from_millis(100), s2.notified())
            .await
            .is_err(),
        "全局模型并发为 1 时第二张图不应同时进入模型调用"
    );
    r1.notify_one();
    tokio::time::timeout(Duration::from_secs(5), s2.notified())
        .await
        .expect("g1 结束后 g2 应当开始");
    r2.notify_one();
    for id in ["g1", "g2"] {
        wait_node_status(&app, id, "a", NodeStatus::Done).await;
    }
    let view = app.snapshot("g1").await.unwrap();
    assert_eq!(
        view.graph.node("a").unwrap().result.as_deref(),
        Some("A完成")
    );
    let view = app.snapshot("g2").await.unwrap();
    assert_eq!(
        view.graph.node("a").unwrap().result.as_deref(),
        Some("B完成")
    );
}

#[tokio::test]
async fn 节点在飞时外部写操作即时生效() {
    let dir = TempDir::new("inflight-write");
    let model =
        MockCompletionModel::from_stream_turns([tool_call_turn("wait"), text_turn("A完成")]);
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut config = temp_config(&dir.0);
    config.daemon.max_parallel_nodes = 1;
    let app = app_with(
        config,
        model,
        waiting_tools(started.clone(), release.clone()),
    )
    .await;
    let rev = setup_graph(&app, "g1").await;
    let rev = add_node_op(&app, "g1", rev, "a", &[]).await;
    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g1"}})).await;
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("节点 a 没有开始");

    let view = app.snapshot("g1").await.unwrap();
    assert_eq!(view.graph.node("a").unwrap().status, NodeStatus::Running);
    assert_eq!(view.in_flight, 1);
    let current = view.graph.rev;
    let _ = rev;

    // 外部 add_node 在节点在飞时立刻成功返回。
    let value = tokio::time::timeout(
        Duration::from_secs(2),
        call_ok(
            &app,
            "graph",
            json!({"op": "add_node", "args": {"graph": "g1", "rev": current, "id": "b", "agent": "planner"}}),
        ),
    )
    .await
    .expect("外部写在节点在飞时被阻塞");
    assert_eq!(value["rev"], current + 1);

    // 外部 add_context 也立刻成功；读操作也立刻返回。
    let value = tokio::time::timeout(
        Duration::from_secs(2),
        call_ok(
            &app,
            "graph",
            json!({"op": "add_context", "args": {"graph": "g1", "rev": current + 1, "id": "ext", "owner": "a", "text": "外部上下文"}}),
        ),
    )
    .await
    .expect("外部 add_context 被阻塞");
    assert_eq!(value["rev"], current + 2);
    let ready = tokio::time::timeout(
        Duration::from_secs(2),
        call_ok(
            &app,
            "graph",
            json!({"op": "ready", "args": {"graph": "g1"}}),
        ),
    )
    .await
    .expect("在飞时读操作被阻塞");
    assert_eq!(ready["running"], json!(["a"]));
    assert_eq!(ready["in_flight"], 1);
    let view = app.snapshot("g1").await.unwrap();
    assert_eq!(
        view.graph.node("a").unwrap().status,
        NodeStatus::Running,
        "写完后节点仍在飞"
    );
    assert!(view.graph.node("b").is_some());
    assert!(view.graph.contexts.iter().any(|entry| entry.id == "ext"));

    call_ok(
        &app,
        "graph",
        json!({"op": "pause", "args": {"graph": "g1"}}),
    )
    .await;
    release.notify_one();
    wait_node_status(&app, "g1", "a", NodeStatus::Done).await;
    let view = wait_quiescent(&app, "g1").await;
    assert_eq!(
        view.graph.node("a").unwrap().result.as_deref(),
        Some("A完成")
    );
    assert_eq!(view.graph.node("b").unwrap().status, NodeStatus::Pending);
}

#[tokio::test]
async fn 节点工具经消息通道写图不死锁() {
    let dir = TempDir::new("tool-write");
    let model =
        MockCompletionModel::from_stream_turns([tool_call_turn("writer"), text_turn("完成")]);
    let mut config = temp_config(&dir.0);
    config.daemon.max_parallel_nodes = 1;
    let app = app_with(config, model, writer_tools()).await;
    let rev = setup_graph(&app, "g1").await;
    let _ = add_node_op(&app, "g1", rev, "a", &[]).await;

    let step = tokio::time::timeout(
        Duration::from_secs(5),
        call_ok(
            &app,
            "graph",
            json!({"op": "step", "args": {"graph": "g1"}}),
        ),
    )
    .await
    .expect("节点工具写图死锁");
    assert_eq!(step["started"], json!(["a"]));
    assert_eq!(step["done"], json!(["a"]));
    let view = app.snapshot("g1").await.unwrap();
    assert_eq!(
        view.graph.node("a").unwrap().result.as_deref(),
        Some("完成")
    );
    let entry = view
        .graph
        .contexts
        .iter()
        .find(|entry| entry.id == "tool-ctx")
        .expect("工具写入的条目");
    assert_eq!(entry.text, "工具写入的上下文");
    assert!(
        view.graph
            .node("a")
            .unwrap()
            .context
            .contains(&"tool-ctx".to_string())
    );
}

#[tokio::test]
async fn 模型工厂失败落成节点失败() {
    let dir = TempDir::new("model-fail");
    let config = temp_config(&dir.0);
    let failing: TryModelFactory = Arc::new(|_agent: &Agent| Err("缺少密钥：TEST_KEY".to_string()));
    let app = App::new(config, failing, no_graph_tools()).await.unwrap();
    let rev = setup_graph(&app, "g1").await;
    let _ = add_node_op(&app, "g1", rev, "a", &[]).await;

    let step = call_ok(
        &app,
        "graph",
        json!({"op": "step", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(step["started"], json!(["a"]));
    assert_eq!(step["failed"], json!(["a"]));
    let view = app.snapshot("g1").await.unwrap();
    let node = view.graph.node("a").unwrap();
    assert_eq!(node.status, NodeStatus::Failed);
    let note = node.note.as_deref().unwrap_or_default();
    assert!(note.contains("构造模型失败"), "实际：{note}");
    assert!(note.contains("缺少密钥"), "实际：{note}");

    // 守护进程不崩，后续操作正常。
    let got = call_ok(&app, "graph", json!({"op": "get", "args": {"graph": "g1"}})).await;
    assert_eq!(got["id"], "g1");
}

/// 用 rmcp 客户端经 Unix 套接字连到测试服务端。
async fn connect_client(socket: &Path) -> RunningService<RoleClient, ClientConfig> {
    let stream = UnixStream::connect(socket).await.expect("连接套接字失败");
    let (read, write) = stream.into_split();
    let transport = AsyncRwTransport::<RoleClient, _, _>::new(read, write);
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("the-iris-test", "0.1.0"),
    );
    client.serve(transport).await.expect("握手失败")
}

async fn mcp_call(
    client: &RunningService<RoleClient, ClientConfig>,
    tool: &str,
    value: Value,
) -> CallToolResult {
    client
        .peer()
        .call_tool(
            CallToolRequestParams::new(tool.to_string())
                .with_arguments(value.as_object().unwrap().clone()),
        )
        .await
        .expect("工具调用不应抛协议错误")
}

fn result_text(result: &CallToolResult) -> &str {
    result
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .map(|text| text.text.as_str())
        .unwrap_or_default()
}

#[tokio::test]
async fn mcp_端到端_套接字上调用两个工具() {
    let dir = TempDir::new("mcp-e2e");
    let config = temp_config(&dir.0);
    let socket = dir.0.join("khala.sock");
    let model = MockCompletionModel::from_stream_turns([text_turn("MCP 结果")]);
    let app = app_mock(config, model).await;
    let listener = bind_unix(&socket).await.unwrap();
    let server = tokio::spawn(serve_unix(listener, DaemonHandler::new(Arc::new(app))));
    let client = connect_client(&socket).await;

    let tools = client.peer().list_tools(None).await.unwrap();
    let names: Vec<&str> = tools.tools.iter().map(|tool| tool.name.as_ref()).collect();
    assert_eq!(names, ["graphs", "graph"]);

    let created = mcp_call(
        &client,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "目标", "criteria": "验收"}}),
    )
    .await;
    assert_ne!(
        created.is_error,
        Some(true),
        "实际：{}",
        result_text(&created)
    );
    let created: Value = serde_json::from_str(result_text(&created)).unwrap();
    assert_eq!(created["rev"], 2);

    // 取代 goal 后加节点，step 跑一轮。
    let superseded = mcp_call(
        &client,
        "graph",
        json!({"op": "supersede", "args": {"graph": "g1", "rev": 2, "node": "goal", "note": "不跑目标"}}),
    )
    .await;
    assert_ne!(
        superseded.is_error,
        Some(true),
        "实际：{}",
        result_text(&superseded)
    );
    let added = mcp_call(
        &client,
        "graph",
        json!({"op": "add_node", "args": {"graph": "g1", "rev": 3, "id": "a", "agent": "planner"}}),
    )
    .await;
    assert_ne!(added.is_error, Some(true), "实际：{}", result_text(&added));
    let step = tokio::time::timeout(
        Duration::from_secs(5),
        mcp_call(
            &client,
            "graph",
            json!({"op": "step", "args": {"graph": "g1"}}),
        ),
    )
    .await
    .expect("step 超时");
    assert_ne!(step.is_error, Some(true), "实际：{}", result_text(&step));
    let step: Value = serde_json::from_str(result_text(&step)).unwrap();
    assert_eq!(step["started"], json!(["a"]));
    assert_eq!(step["done"], json!(["a"]));
    assert_eq!(step["rev"], 6);

    let got = mcp_call(
        &client,
        "graph",
        json!({"op": "get", "args": {"graph": "g1"}}),
    )
    .await;
    assert_ne!(got.is_error, Some(true));
    let graph: Value = serde_json::from_str(result_text(&got)).unwrap();
    assert_eq!(graph["nodes"][1]["result"], "MCP 结果");

    // 失败是工具结果里的错误码与文本，不是协议错误。
    let conflict = mcp_call(
        &client,
        "graph",
        json!({"op": "add_node", "args": {"graph": "g1", "rev": 0, "id": "b", "agent": "planner"}}),
    )
    .await;
    assert_eq!(conflict.is_error, Some(true));
    let error: Value = serde_json::from_str(result_text(&conflict)).unwrap();
    assert_eq!(error["error"], "rev_conflict");
    assert_eq!(error["rev"], 6);

    let missing = mcp_call(
        &client,
        "graph",
        json!({"op": "get", "args": {"graph": "nope"}}),
    )
    .await;
    assert_eq!(missing.is_error, Some(true));
    let error: Value = serde_json::from_str(result_text(&missing)).unwrap();
    assert_eq!(error["error"], "graph_not_found");

    let unknown = mcp_call(
        &client,
        "graph",
        json!({"op": "nope", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(unknown.is_error, Some(true));
    let error: Value = serde_json::from_str(result_text(&unknown)).unwrap();
    assert_eq!(error["error"], "unknown_op");

    client.cancel().await.unwrap();
    server.abort();
}

// -- 节点角色图工具与工具白名单 ------------------------------------------------

fn agent_with(id: &str, role: Role, tools: &[&str]) -> Agent {
    Agent {
        id: id.to_string(),
        role,
        model: String::new(),
        tools: tools.iter().map(|name| name.to_string()).collect(),
    }
}

fn node_tools_for(
    factory: &GraphToolsFactory,
    app: &App,
    graph_id: &str,
    agent: &Agent,
) -> Vec<DynamicTool> {
    let context = NodeToolsContext {
        graph_id: graph_id.to_string(),
        graph: app.handle(graph_id).expect("图句柄"),
    };
    factory(&context)(agent)
}

fn graph_tool_of(tools: &[DynamicTool]) -> &DynamicTool {
    tools
        .iter()
        .find(|tool| tool.name().as_str() == "graph")
        .expect("应有 graph 工具")
}

fn tool_names(tools: &[DynamicTool]) -> Vec<&str> {
    tools.iter().map(|tool| tool.name().as_str()).collect()
}

/// 调用节点 `graph` 工具并解析 JSON：成功返回 JSON 值，错误返回错误码与
/// JSON 错误对象（`error` 是错误码、`message` 是文本，冲突时带 `rev`）。
async fn run_graph_tool(
    tool: &DynamicTool,
    arguments: Value,
) -> Result<Value, (Option<String>, Value)> {
    match tool.run(arguments).await {
        Ok(output) => {
            let text = output.as_text().expect("工具输出应为文本");
            Ok(serde_json::from_str(text).expect("成功输出是 JSON"))
        }
        Err(error) => {
            let text = error.model_output().as_text().expect("错误输出应为文本");
            let value: Value = serde_json::from_str(text).expect("错误输出是 JSON");
            Err((error.code().map(str::to_string), value))
        }
    }
}

async fn add_agent_role(app: &App, graph: &str, id: &str, role: &str) -> u64 {
    let current = app.snapshot(graph).await.unwrap().graph.rev;
    let value = call_ok(
        app,
        "graph",
        json!({
            "op": "add_agent",
            "args": { "graph": graph, "rev": current, "id": id, "role": role }
        }),
    )
    .await;
    value["rev"].as_u64().unwrap()
}

async fn add_node_for(app: &App, graph: &str, id: &str, agent: &str, needs: &[&str]) -> u64 {
    let current = app.snapshot(graph).await.unwrap().graph.rev;
    let value = call_ok(
        app,
        "graph",
        json!({
            "op": "add_node",
            "args": {
                "graph": graph,
                "rev": current,
                "id": id,
                "title": format!("节点 {id}"),
                "agent": agent,
                "payload": format!("做 {id}"),
                "needs": needs,
            }
        }),
    )
    .await;
    value["rev"].as_u64().unwrap()
}

fn tool_call_turn_with(name: &str, arguments: Value) -> Vec<MockStreamEvent> {
    turn(
        vec![MockStreamEvent::tool_call("call_1", name, arguments)],
        Usage::default(),
    )
}

fn echo_test_tool(name: &str) -> DynamicTool {
    let tool_name = ToolName::new(name).expect("测试工具名合法");
    DynamicTool::new(
        tool_name,
        format!("测试外部工具 {name}"),
        json!({"type": "object"}),
        move |arguments: Value| -> WasmBoxedFuture<
            'static,
            Result<ToolOutput, ToolExecutionError>,
        > {
            Box::pin(async move {
                let text = arguments
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Ok(ToolOutput::text(format!("回声: {text}")))
            })
        },
    )
}

#[tokio::test]
async fn 节点图工具读操作可用并拒绝未知操作() {
    let dir = TempDir::new("node-read");
    let factory = graph_tools(Vec::new(), false);
    let app = app_with(
        temp_config(&dir.0),
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
        factory.clone(),
    )
    .await;
    let rev = setup_graph(&app, "g1").await;
    let rev = add_node_op(&app, "g1", rev, "a", &[]).await;
    let added = call_ok(
        &app,
        "graph",
        json!({"op": "add_context", "args": {"graph": "g1", "rev": rev, "id": "e1", "owner": "a", "text": "上下文一"}}),
    )
    .await;
    let current = added["rev"].as_u64().unwrap();

    let planner = agent_with("planner", Role::Planner, &[]);
    let tools = node_tools_for(&factory, &app, "g1", &planner);
    let tool = graph_tool_of(&tools);

    // 工具描述写明当前图、op 列表、rev 语义与角色限制。
    let description = tool.definition().description;
    assert!(description.contains("操作当前图 g1"), "实际：{description}");
    assert!(
        description.contains("不需要传 graph"),
        "实际：{description}"
    );
    assert!(description.contains("rev_conflict"), "实际：{description}");
    assert!(description.contains("planner"), "实际：{description}");
    assert!(description.contains("add_node"), "实际：{description}");
    assert!(description.contains("stats"), "实际：{description}");

    let get = run_graph_tool(tool, json!({"op": "get"})).await.unwrap();
    assert_eq!(get["id"], "g1");
    assert_eq!(get["rev"], current);

    let tree = run_graph_tool(tool, json!({"op": "tree"})).await.unwrap();
    assert!(
        tree["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == "a")
    );
    assert!(tree["order"].as_array().unwrap().contains(&json!("a")));

    let node = run_graph_tool(tool, json!({"op": "node", "args": {"node": "a"}}))
        .await
        .unwrap();
    assert_eq!(node["id"], "a");
    assert_eq!(node["status"], "pending");

    let context = run_graph_tool(tool, json!({"op": "context", "args": {"node": "a"}}))
        .await
        .unwrap();
    assert_eq!(context["entries"][0]["text"], "上下文一");

    let ready = run_graph_tool(tool, json!({"op": "ready"})).await.unwrap();
    assert_eq!(ready["graph"], "g1");
    assert_eq!(ready["ready"], json!(["a"]));
    assert_eq!(ready["in_flight"], 0);

    let log = run_graph_tool(tool, json!({"op": "log", "args": {"since": 0}}))
        .await
        .unwrap();
    assert_eq!(log["seq"], current);
    assert!(!log["log"].as_array().unwrap().is_empty());

    let stats = run_graph_tool(tool, json!({"op": "stats"})).await.unwrap();
    assert_eq!(stats["rev"], current);
    assert_eq!(stats["nodes"]["pending"], 1);
    assert_eq!(stats["contexts"], 1);

    // 不开放给节点的操作与未知操作都报 unknown_op。
    for op in ["run", "pause", "step", "add_agent", "nope"] {
        let (code, error) = run_graph_tool(tool, json!({"op": op})).await.unwrap_err();
        assert_eq!(code.as_deref(), Some("unknown_op"), "op={op} 实际：{error}");
        assert_eq!(error["error"], "unknown_op");
    }

    // 参数形状不对报 bad_args，错误里带文本。
    let (code, error) = run_graph_tool(tool, json!({"op": "get", "args": 1}))
        .await
        .unwrap_err();
    assert_eq!(code.as_deref(), Some("bad_args"));
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("args"), "实际：{message}");

    let (code, error) = run_graph_tool(tool, json!({"args": {}})).await.unwrap_err();
    assert_eq!(code.as_deref(), Some("bad_args"));
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("op"), "实际：{message}");
}

#[tokio::test]
async fn 节点图工具按角色过滤写权限与版本() {
    let dir = TempDir::new("node-roles");
    let factory = graph_tools(Vec::new(), false);
    let app = app_with(
        temp_config(&dir.0),
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
        factory.clone(),
    )
    .await;
    call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "目标", "criteria": "验收"}}),
    )
    .await;
    add_agent_role(&app, "g1", "worker", "worker").await;
    add_agent_role(&app, "g1", "deliverer", "deliverer").await;
    add_agent_role(&app, "g1", "scout", "scout").await;
    add_node_for(&app, "g1", "w1", "worker", &[]).await;
    add_node_for(&app, "g1", "wc", "worker", &[]).await;
    add_node_for(&app, "g1", "p2", "planner", &[]).await;
    add_node_for(&app, "g1", "d1", "deliverer", &[]).await;

    let planner = agent_with("planner", Role::Planner, &[]);
    let worker = agent_with("worker", Role::Worker, &[]);
    let deliverer = agent_with("deliverer", Role::Deliverer, &[]);
    let scout = agent_with("scout", Role::Scout, &[]);
    let planner_tools = node_tools_for(&factory, &app, "g1", &planner);
    let worker_tools = node_tools_for(&factory, &app, "g1", &worker);
    let scout_tools = node_tools_for(&factory, &app, "g1", &scout);
    let planner_graph = graph_tool_of(&planner_tools);
    let worker_graph = graph_tool_of(&worker_tools);
    let scout_graph = graph_tool_of(&scout_tools);

    // worker 不能加节点、连边、写经验或重跑；模型在 args 里塞 role 也不起作用。
    for (op, args) in [
        (
            "add_node",
            json!({"id": "wx", "agent": "worker", "role": "system"}),
        ),
        ("link", json!({"from": "goal", "to": "w1", "kind": "needs"})),
        ("lesson", json!({"text": "越权"})),
        ("retry", json!({"node": "w1"})),
    ] {
        let (code, error) = run_graph_tool(worker_graph, json!({"op": op, "args": args}))
            .await
            .unwrap_err();
        assert_eq!(code.as_deref(), Some("denied"), "op={op} 实际：{error}");
        assert_eq!(error["error"], "denied");
        assert!(
            error["message"].as_str().unwrap().contains("权限不足"),
            "op={op} 实际：{error}"
        );
    }

    // worker 能领取并提交绑定到自己的节点；不能碰别的智能体的节点。
    let claimed = run_graph_tool(worker_graph, json!({"op": "claim", "args": {"node": "w1"}}))
        .await
        .unwrap();
    let rev = claimed["rev"].as_u64().unwrap();
    let node = call_ok(
        &app,
        "graph",
        json!({"op": "node", "args": {"graph": "g1", "node": "w1"}}),
    )
    .await;
    assert_eq!(node["status"], "running");
    let submitted = run_graph_tool(
        worker_graph,
        json!({"op": "submit", "args": {"node": "w1", "result": "worker 完成", "rev": rev}}),
    )
    .await
    .unwrap();
    assert_eq!(submitted["rev"], rev + 1);
    let node = call_ok(
        &app,
        "graph",
        json!({"op": "node", "args": {"graph": "g1", "node": "w1"}}),
    )
    .await;
    assert_eq!(node["status"], "done");
    assert_eq!(node["result"], "worker 完成");

    let (code, _) = run_graph_tool(
        worker_graph,
        json!({"op": "fail", "args": {"node": "p2", "note": "越权"}}),
    )
    .await
    .unwrap_err();
    assert_eq!(code.as_deref(), Some("denied"));

    // cancel 同样限绑定到目标节点的智能体。
    let (code, _) = run_graph_tool(
        worker_graph,
        json!({"op": "cancel", "args": {"node": "p2"}}),
    )
    .await
    .unwrap_err();
    assert_eq!(code.as_deref(), Some("denied"));
    let cancelled = run_graph_tool(
        worker_graph,
        json!({"op": "cancel", "args": {"node": "wc", "note": "不做了"}}),
    )
    .await
    .unwrap();
    assert!(cancelled["rev"].as_u64().is_some());
    let wc = call_ok(
        &app,
        "graph",
        json!({"op": "node", "args": {"graph": "g1", "node": "wc"}}),
    )
    .await;
    assert_eq!(wc["status"], "cancelled");
    assert_eq!(wc["note"], "不做了");
    let (code, _) = run_graph_tool(
        worker_graph,
        json!({"op": "fail", "args": {"node": "p2", "note": "越权"}}),
    )
    .await
    .unwrap_err();
    assert_eq!(code.as_deref(), Some("denied"));

    // add_context 限 planner 或绑定到 owner 节点的智能体。
    let (code, _) = run_graph_tool(
        worker_graph,
        json!({"op": "add_context", "args": {"id": "cw", "owner": "d1", "text": "越权上下文"}}),
    )
    .await
    .unwrap_err();
    assert_eq!(code.as_deref(), Some("denied"));
    let added = run_graph_tool(
        worker_graph,
        json!({"op": "add_context", "args": {"id": "cw", "owner": "w1", "text": "自己的上下文"}}),
    )
    .await
    .unwrap();
    assert_eq!(added["id"], "cw");

    // planner 可以加节点、连边；省略 rev 自动取当前版本，成功返回新 rev。
    let added = run_graph_tool(
        planner_graph,
        json!({"op": "add_node", "args": {"id": "p1", "title": "计划", "agent": "planner", "payload": "做"}}),
    )
    .await
    .unwrap();
    let rev = added["rev"].as_u64().unwrap();
    let linked = run_graph_tool(
        planner_graph,
        json!({"op": "link", "args": {"from": "goal", "to": "p1", "kind": "needs", "rev": rev}}),
    )
    .await
    .unwrap();
    assert_eq!(linked["rev"], rev + 1);
    let p1 = call_ok(
        &app,
        "graph",
        json!({"op": "node", "args": {"graph": "g1", "node": "p1"}}),
    )
    .await;
    assert_eq!(p1["needs"], json!(["goal"]));

    // 显式传旧 rev 冲突，错误带当前 rev；拿最新 rev 重试成功。
    let current = app.snapshot("g1").await.unwrap().graph.rev;
    let (code, error) = run_graph_tool(
        planner_graph,
        json!({"op": "add_node", "args": {"id": "stale", "agent": "planner", "rev": 0}}),
    )
    .await
    .unwrap_err();
    assert_eq!(code.as_deref(), Some("rev_conflict"));
    assert_eq!(error["error"], "rev_conflict");
    assert_eq!(error["rev"], current);
    let ok = run_graph_tool(
        planner_graph,
        json!({"op": "add_node", "args": {"id": "stale", "agent": "planner", "rev": current}}),
    )
    .await
    .unwrap();
    assert_eq!(ok["rev"], current + 1);

    // accept 限 planner 或 deliverer；worker 与 scout 都被拒。
    for tool in [worker_graph, scout_graph] {
        let (code, error) = run_graph_tool(tool, json!({"op": "accept"}))
            .await
            .unwrap_err();
        assert_eq!(code.as_deref(), Some("denied"), "实际：{error}");
    }
    let (code, _) = run_graph_tool(worker_graph, json!({"op": "finish"}))
        .await
        .unwrap_err();
    assert_eq!(code.as_deref(), Some("denied"));

    // planner 验收并结束。
    run_graph_tool(planner_graph, json!({"op": "accept"}))
        .await
        .unwrap();
    let view = app.snapshot("g1").await.unwrap();
    assert!(view.graph.criteria.passed);
    assert_eq!(view.graph.criteria.by.as_deref(), Some("planner"));
    let finished = run_graph_tool(planner_graph, json!({"op": "finish"}))
        .await
        .unwrap();
    let rev = finished["rev"].as_u64().unwrap();
    let view = app.snapshot("g1").await.unwrap();
    assert_eq!(view.graph.status, GraphStatus::Finished);
    assert_eq!(view.graph.rev, rev);
    assert!(
        view.graph
            .log
            .iter()
            .all(|entry| !entry.detail.contains("越过"))
    );

    // 第二张图：deliverer 未经验收 finish 报 not_accepted；验收后可以结束。
    call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g2", "goal": "目标二", "criteria": "验收二"}}),
    )
    .await;
    add_agent_role(&app, "g2", "worker", "worker").await;
    add_agent_role(&app, "g2", "deliverer", "deliverer").await;
    let deliverer_tools2 = node_tools_for(&factory, &app, "g2", &deliverer);
    let worker_tools2 = node_tools_for(&factory, &app, "g2", &worker);
    let deliverer_graph2 = graph_tool_of(&deliverer_tools2);
    let worker_graph2 = graph_tool_of(&worker_tools2);
    let (code, error) = run_graph_tool(deliverer_graph2, json!({"op": "finish"}))
        .await
        .unwrap_err();
    assert_eq!(code.as_deref(), Some("not_accepted"));
    assert_eq!(error["error"], "not_accepted");
    assert!(error["message"].as_str().unwrap().contains("验收"));
    let (code, _) = run_graph_tool(worker_graph2, json!({"op": "accept"}))
        .await
        .unwrap_err();
    assert_eq!(code.as_deref(), Some("denied"));
    run_graph_tool(deliverer_graph2, json!({"op": "accept"}))
        .await
        .unwrap();
    run_graph_tool(deliverer_graph2, json!({"op": "finish"}))
        .await
        .unwrap();
    let view = app.snapshot("g2").await.unwrap();
    assert_eq!(view.graph.status, GraphStatus::Finished);
    assert_eq!(view.graph.criteria.by.as_deref(), Some("deliverer"));
}

#[tokio::test]
async fn 节点图工具经消息通道端到端改图并完成() {
    let dir = TempDir::new("node-e2e");
    let model = MockCompletionModel::from_stream_turns([
        tool_call_turn_with(
            "graph",
            json!({"op": "add_node", "args": {"id": "task", "title": "任务", "agent": "planner", "payload": "做 task"}}),
        ),
        text_turn("规划完成"),
    ]);
    let mut config = temp_config(&dir.0);
    config.daemon.max_parallel_nodes = 1;
    let factory = graph_tools(Vec::new(), false);
    let app = app_with(config, model, factory).await;
    let rev = setup_graph(&app, "g1").await;
    let _ = add_node_op(&app, "g1", rev, "plan", &[]).await;

    let step = tokio::time::timeout(
        Duration::from_secs(5),
        call_ok(
            &app,
            "graph",
            json!({"op": "step", "args": {"graph": "g1"}}),
        ),
    )
    .await
    .expect("节点图工具写图死锁");
    assert_eq!(step["started"], json!(["plan"]));
    assert_eq!(step["done"], json!(["plan"]));
    let view = app.snapshot("g1").await.unwrap();
    assert_eq!(
        view.graph.node("plan").unwrap().result.as_deref(),
        Some("规划完成")
    );
    let task = view.graph.node("task").expect("节点工具加上的节点");
    assert_eq!(task.status, NodeStatus::Pending);
    assert_eq!(task.agent, "planner");
    assert!(task.needs.is_empty());
    assert!(
        view.graph
            .log
            .iter()
            .any(|entry| entry.op == "add_node" && entry.role == Role::Planner)
    );
}

#[tokio::test]
async fn 节点工具白名单与重名保护() {
    let dir = TempDir::new("node-tools");
    let external = vec![
        echo_test_tool("echo"),
        echo_test_tool("fs__read"),
        echo_test_tool("graph"),
        echo_test_tool("shell"),
    ];
    let factory = graph_tools(external, true);
    let app = app_with(
        temp_config(&dir.0),
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
        factory.clone(),
    )
    .await;
    call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "目标"}}),
    )
    .await;

    // 默认白名单为空：只有角色 graph 工具，外壳默认关闭。
    let mut planner = agent_with("planner", Role::Planner, &[]);
    let tools = node_tools_for(&factory, &app, "g1", &planner);
    assert_eq!(tool_names(&tools), ["graph"]);

    // 列出的外部工具出现且可调用；未列出的不出现；未知名字忽略。
    planner.tools = vec!["echo".into(), "unknown".into()];
    let tools = node_tools_for(&factory, &app, "g1", &planner);
    assert_eq!(tool_names(&tools), ["graph", "echo"]);
    let echo = tools
        .iter()
        .find(|tool| tool.name().as_str() == "echo")
        .expect("应有 echo 工具");
    let output = echo.run(json!({"text": "喂"})).await.unwrap();
    assert_eq!(output.as_text(), Some("回声: 喂"));

    // 外部工具按名字精确匹配，前缀后的名字要写全。
    planner.tools = vec!["fs".into()];
    let tools = node_tools_for(&factory, &app, "g1", &planner);
    assert_eq!(tool_names(&tools), ["graph"]);
    planner.tools = vec!["fs__read".into()];
    let tools = node_tools_for(&factory, &app, "g1", &planner);
    assert_eq!(tool_names(&tools), ["graph", "fs__read"]);

    // 名叫 graph 的外部工具不能顶掉角色 graph 工具。
    planner.tools = vec!["graph".into()];
    let tools = node_tools_for(&factory, &app, "g1", &planner);
    assert_eq!(tool_names(&tools), ["graph"]);
    let got = run_graph_tool(&tools[0], json!({"op": "get"}))
        .await
        .unwrap();
    assert_eq!(got["id"], "g1");

    // 系统外壳：列出 shell 时出现，且是真正的外壳工具，外部同名工具顶不掉它。
    planner.tools = vec!["shell".into()];
    let tools = node_tools_for(&factory, &app, "g1", &planner);
    assert_eq!(tool_names(&tools), ["graph", "shell"]);
    let shell = tools
        .iter()
        .find(|tool| tool.name().as_str() == "shell")
        .expect("应有 shell 工具");
    let output = shell
        .run(json!({"action": "run", "command": "true"}))
        .await
        .unwrap();
    let text = output.as_text().unwrap_or_default();
    assert!(!text.is_empty());
    assert!(
        !text.contains("回声"),
        "应是系统外壳而不是外部同名工具：{text}"
    );

    // 同时列出外部工具与外壳时，顺序是 graph、外部、shell。
    planner.tools = vec!["shell".into(), "echo".into()];
    let tools = node_tools_for(&factory, &app, "g1", &planner);
    assert_eq!(tool_names(&tools), ["graph", "echo", "shell"]);

    // 构造时不允许外壳：即使 agent.tools 列出 shell 也不出现。
    let no_shell = graph_tools(Vec::new(), false);
    let tools = node_tools_for(&no_shell, &app, "g1", &planner);
    assert_eq!(tool_names(&tools), ["graph"]);
}

#[tokio::test]
async fn 启动时_mcp_连接失败只警告不崩() {
    let dir = TempDir::new("mcp-fail");
    let mut config = temp_config(&dir.0);
    config.mcp.servers.push(iris_core::tool::McpConfig {
        name: "bad".to_string(),
        command: "/nonexistent/khala-test-mcp".to_string(),
        ..Default::default()
    });
    let (tools, warnings) = tokio::time::timeout(
        Duration::from_secs(5),
        connect_mcp_tools(&config.mcp.servers),
    )
    .await
    .expect("连接坏配置超时");
    assert!(tools.is_empty());
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("警告"), "实际：{}", warnings[0]);
    assert!(warnings[0].contains("bad"), "实际：{}", warnings[0]);

    let app = tokio::time::timeout(Duration::from_secs(5), App::from_config(config))
        .await
        .expect("App::from_config 超时")
        .expect("MCP 连不上不应拖垮启动");
    let created = call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "目标"}}),
    )
    .await;
    assert_eq!(created["id"], "g1");
}

#[test]
fn 识别_khala_自身_mcp_条目() {
    let cases = [
        iris_core::tool::McpConfig {
            name: "khala".into(),
            command: "khala".into(),
            args: vec!["mcp".into()],
            ..Default::default()
        },
        iris_core::tool::McpConfig {
            name: "khala".into(),
            command: "/opt/bin/khala".into(),
            args: vec!["mcp".into()],
            ..Default::default()
        },
        iris_core::tool::McpConfig {
            name: "khala".into(),
            command: "khala.exe".into(),
            args: vec!["mcp".into()],
            ..Default::default()
        },
        iris_core::tool::McpConfig {
            name: "khala".into(),
            command: "/usr/bin/env".into(),
            args: vec!["khala".into(), "mcp".into()],
            ..Default::default()
        },
    ];
    for server in cases {
        assert!(is_self_mcp_entry(&server), "应识别为自身条目：{server:?}");
    }
    assert!(!is_self_mcp_entry(&iris_core::tool::McpConfig {
        name: "other".into(),
        command: "npx".into(),
        args: vec!["mcp".into()],
        ..Default::default()
    }));
    assert!(!is_self_mcp_entry(&iris_core::tool::McpConfig {
        name: "khala-test-mcp".into(),
        command: "/nonexistent/khala-test-mcp".into(),
        ..Default::default()
    }));
    // HTTP 条目不需要跳过。
    let mut http = iris_core::tool::McpConfig {
        name: "khala".into(),
        command: "khala".into(),
        url: Some("http://127.0.0.1:8080/mcp".into()),
        ..Default::default()
    };
    http.transport = iris_core::tool::mcp::Transport::Http;
    assert!(!is_self_mcp_entry(&http));
}

#[tokio::test]
async fn 共用配置的_khala_自条目不会拖死启动并能响应_list() {
    let dir = TempDir::new("self-mcp");
    let mut config = temp_config(&dir.0);
    config.mcp.servers.push(iris_core::tool::McpConfig {
        name: "khala".to_string(),
        command: "khala".to_string(),
        args: vec!["mcp".to_string()],
        ..Default::default()
    });
    // 自条目被跳过并给出提示，不会卡在连接上。
    let (tools, warnings) = tokio::time::timeout(
        Duration::from_secs(2),
        connect_mcp_tools(&config.mcp.servers),
    )
    .await
    .expect("连接自条目不应阻塞");
    assert!(tools.is_empty());
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("跳过 khala 自身条目"),
        "实际：{}",
        warnings[0]
    );

    // 启动路径不被卡住，随后监听套接字能响应 graphs list。
    let app = tokio::time::timeout(Duration::from_secs(5), App::from_config(config))
        .await
        .expect("App::from_config 不应被 khala 自条目卡住")
        .expect("启动失败");
    let socket = dir.0.join("khala.sock");
    let listener = bind_unix(&socket).await.unwrap();
    let server = tokio::spawn(serve_unix(listener, DaemonHandler::new(Arc::new(app))));
    let client = connect_client(&socket).await;
    let listed = mcp_call(&client, "graphs", json!({"op": "list", "args": {}})).await;
    assert_ne!(
        listed.is_error,
        Some(true),
        "实际：{}",
        result_text(&listed)
    );
    let listed: Value = serde_json::from_str(result_text(&listed)).unwrap();
    assert_eq!(listed["graphs"].as_array().unwrap().len(), 0);
    client.cancel().await.unwrap();
    server.abort();
}

// -- 并发建图、上限、日志镜像、shutdown 与描述 -----------------------------------

#[tokio::test]
async fn 并发创建同_id_只有一个成功且不留多余目录() {
    let dir = TempDir::new("create-race");
    let app = app_mock(
        temp_config(&dir.0),
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;
    let (first, second) = tokio::join!(
        app.create_graph("same", "目标一", "验收", ""),
        app.create_graph("same", "目标二", "验收", "")
    );
    let mut ok = 0;
    let mut errors = Vec::new();
    for result in [first, second] {
        match result {
            Ok(graph) => {
                assert_eq!(graph.id, "same");
                ok += 1;
            }
            Err(error) => errors.push(error),
        }
    }
    assert_eq!(ok, 1, "只能有一个成功");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code(), "graph_exists", "实际：{}", errors[0]);
    assert_eq!(app.graph_ids(), vec!["same".to_string()]);
    assert_eq!(graph_dir_names(app.graphs_dir()), vec!["same".to_string()]);
}

#[tokio::test]
async fn 并发创建受_max_graphs_上限约束且不留多余目录() {
    let dir = TempDir::new("create-max-race");
    let mut config = temp_config(&dir.0);
    config.daemon.max_graphs = 1;
    let app = app_mock(
        config,
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;
    let (r1, r2, r3) = tokio::join!(
        app.create_graph("a", "目标", "验收", ""),
        app.create_graph("b", "目标", "验收", ""),
        app.create_graph("c", "目标", "验收", ""),
    );
    let mut ok = Vec::new();
    let mut errors = Vec::new();
    for result in [r1, r2, r3] {
        match result {
            Ok(graph) => ok.push(graph.id),
            Err(error) => errors.push(error),
        }
    }
    assert_eq!(ok.len(), 1, "只应创建一张图，实际：{ok:?}");
    assert_eq!(errors.len(), 2);
    for error in &errors {
        assert_eq!(error.code(), "limit_exceeded", "实际：{error}");
    }
    assert_eq!(app.graph_ids(), ok);
    assert_eq!(graph_dir_names(app.graphs_dir()), ok, "失败者不应留下目录");
}

#[tokio::test]
async fn 启动扫描按_graph_toml_修复_log_jsonl_镜像() {
    let dir = TempDir::new("log-mirror");
    let config = temp_config(&dir.0);
    let app = app_mock(
        config.clone(),
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;
    let rev = setup_graph(&app, "g1").await;
    let _ = add_node_op(&app, "g1", rev, "a", &[]).await;
    let graph = app.snapshot("g1").await.unwrap().graph;
    let graph_dir = storage::graph_dir(app.graphs_dir(), "g1");
    let log_path = storage::log_path(&graph_dir);

    // 把镜像改成垃圾，重启后按 graph.toml 的 graph.log 重写。
    std::fs::write(&log_path, "垃圾 not json\n").unwrap();
    drop(app);
    let restarted = app_mock(
        config.clone(),
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;
    let text = std::fs::read_to_string(&log_path).unwrap();
    let entries: Vec<LogEntry> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("日志每行一条 JSON"))
        .collect();
    assert_eq!(entries, graph.log);
    assert_eq!(restarted.snapshot("g1").await.unwrap().graph, graph);

    // 镜像缺失也会重建。
    drop(restarted);
    std::fs::remove_file(&log_path).unwrap();
    let restarted = app_mock(
        config.clone(),
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;
    let text = std::fs::read_to_string(&log_path).unwrap();
    let entries: Vec<LogEntry> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("日志每行一条 JSON"))
        .collect();
    assert_eq!(entries, graph.log);
    assert_eq!(restarted.snapshot("g1").await.unwrap().graph, graph);

    // 非 UTF-8 垃圾也会被重写。
    drop(restarted);
    std::fs::write(&log_path, [0xffu8, 0xfe, 0x00]).unwrap();
    let restarted = app_mock(
        config,
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;
    let text = std::fs::read_to_string(&log_path).unwrap();
    let entries: Vec<LogEntry> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("日志每行一条 JSON"))
        .collect();
    assert_eq!(entries, graph.log);
    assert_eq!(restarted.snapshot("g1").await.unwrap().graph, graph);
}

#[tokio::test]
async fn 保存失败时内存与磁盘不出现半更新() {
    let dir = TempDir::new("save-half");
    let app = app_mock(
        temp_config(&dir.0),
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;
    call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "目标", "criteria": "验收"}}),
    )
    .await;
    let graph_dir = storage::graph_dir(app.graphs_dir(), "g1");
    let before = Graph::load(storage::graph_path(&graph_dir)).await.unwrap();
    let log_path = storage::log_path(&graph_dir);
    // 让写派生的 log.jsonl 失败：把路径换成目录，rename 到目录会报错。
    std::fs::remove_file(&log_path).unwrap();
    std::fs::create_dir(&log_path).unwrap();

    let error = call_err(
        &app,
        "graph",
        json!({"op": "add_node", "args": {"graph": "g1", "rev": 2, "id": "a", "agent": "planner"}}),
    )
    .await;
    assert_eq!(error.code(), "io", "实际：{error}");
    // 内存回滚。
    let view = app.snapshot("g1").await.unwrap();
    assert_eq!(view.graph.rev, 2);
    assert!(view.graph.node("a").is_none());
    // 磁盘真源不变，也没有残留临时文件。
    let on_disk = Graph::load(storage::graph_path(&graph_dir)).await.unwrap();
    assert_eq!(on_disk, before);
    assert!(
        tmp_files(&graph_dir).is_empty(),
        "残留临时文件：{:?}",
        tmp_files(&graph_dir)
    );

    // 修好后写入成功，内存与磁盘一致，镜像同步更新。
    std::fs::remove_dir(&log_path).unwrap();
    let value = call_ok(
        &app,
        "graph",
        json!({"op": "add_node", "args": {"graph": "g1", "rev": 2, "id": "a", "agent": "planner"}}),
    )
    .await;
    assert_eq!(value["rev"], 3);
    let on_disk = Graph::load(storage::graph_path(&graph_dir)).await.unwrap();
    assert_eq!(on_disk.rev, 3);
    assert_eq!(on_disk.node("a").unwrap().status, NodeStatus::Pending);
    let log_text = std::fs::read_to_string(&log_path).unwrap();
    let entries: Vec<LogEntry> = log_text
        .lines()
        .map(|line| serde_json::from_str(line).expect("日志每行一条 JSON"))
        .collect();
    assert_eq!(entries, on_disk.log);
    assert_eq!(entries.len(), 3);
}

#[tokio::test]
async fn 调度错误记录_last_error_并停止自动推进() {
    let dir = TempDir::new("last-error");
    let model = MockCompletionModel::from_stream_turns([text_turn("完成")]);
    let app = app_mock(temp_config(&dir.0), model).await;
    let rev = setup_graph(&app, "g1").await;
    let rev = add_node_op(&app, "g1", rev, "a", &[]).await;
    let graph_dir = storage::graph_dir(app.graphs_dir(), "g1");
    let log_path = storage::log_path(&graph_dir);
    std::fs::remove_file(&log_path).unwrap();
    std::fs::create_dir(&log_path).unwrap();

    // step 启动失败：返回错误并记录 last_error，图回滚、没有在飞。
    let error = call_err(
        &app,
        "graph",
        json!({"op": "step", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(error.code(), "io", "实际：{error}");
    let view = app.snapshot("g1").await.unwrap();
    assert_eq!(view.in_flight, 0);
    assert!(!view.running);
    assert_eq!(view.graph.rev, rev);
    assert_eq!(view.graph.node("a").unwrap().status, NodeStatus::Pending);
    assert!(
        view.last_error
            .as_deref()
            .unwrap_or_default()
            .contains("读写图文件失败"),
        "实际：{:?}",
        view.last_error
    );
    let ready = call_ok(
        &app,
        "graph",
        json!({"op": "ready", "args": {"graph": "g1"}}),
    )
    .await;
    assert!(
        ready["last_error"]
            .as_str()
            .unwrap_or_default()
            .contains("读写图文件失败"),
        "实际：{ready}"
    );
    let stats = call_ok(
        &app,
        "graph",
        json!({"op": "stats", "args": {"graph": "g1"}}),
    )
    .await;
    assert!(
        stats["last_error"]
            .as_str()
            .unwrap_or_default()
            .contains("读写图文件失败"),
        "实际：{stats}"
    );

    // auto 模式遇错停止推进并记录 last_error。
    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g1"}})).await;
    let view = wait_for("last_error 出现且 auto 停止", || async {
        let view = app.snapshot("g1").await.ok()?;
        (view.last_error.is_some() && !view.running).then_some(view)
    })
    .await;
    assert!(
        view.last_error
            .as_deref()
            .unwrap_or_default()
            .contains("读写图文件失败"),
        "实际：{:?}",
        view.last_error
    );
    assert_eq!(view.in_flight, 0);
    assert_eq!(view.graph.node("a").unwrap().status, NodeStatus::Pending);
    assert_eq!(view.graph.rev, rev);
    let ready = call_ok(
        &app,
        "graph",
        json!({"op": "ready", "args": {"graph": "g1"}}),
    )
    .await;
    assert_eq!(ready["auto"], false);
    assert!(ready["last_error"].is_string());

    // 修好后 run 清掉 last_error，节点正常完成。
    std::fs::remove_dir(&log_path).unwrap();
    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g1"}})).await;
    wait_node_status(&app, "g1", "a", NodeStatus::Done).await;
    let view = wait_quiescent(&app, "g1").await;
    assert!(view.last_error.is_none(), "实际：{:?}", view.last_error);
    assert_eq!(
        view.graph.node("a").unwrap().result.as_deref(),
        Some("完成")
    );
}

#[tokio::test]
async fn close_取消在飞节点并等任务退出() {
    let dir = TempDir::new("close-inflight");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    let mut config = temp_config(&dir.0);
    config.daemon.max_parallel_nodes = 1;
    let app = app_with(
        config,
        MockCompletionModel::from_stream_turns([tool_call_turn("wait"), text_turn("不该出现")]),
        guarded_waiting_tools(started.clone(), release.clone(), dropped.clone()),
    )
    .await;
    let rev = setup_graph(&app, "g1").await;
    let _ = add_node_op(&app, "g1", rev, "a", &[]).await;
    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g1"}})).await;
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("节点 a 没有开始");
    let graph_dir = storage::graph_dir(app.graphs_dir(), "g1");
    tokio::time::timeout(Duration::from_secs(5), app.close_graph("g1"))
        .await
        .expect("close 超时")
        .expect("close 失败");
    assert!(!app.registry().contains("g1"));
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        1,
        "在飞任务应被 abort 并 drop"
    );
    let on_disk = Graph::load(storage::graph_path(&graph_dir)).await.unwrap();
    let node = on_disk.node("a").unwrap();
    assert_eq!(node.status, NodeStatus::Cancelled);
    assert!(
        node.note
            .as_deref()
            .unwrap_or_default()
            .contains("图已关闭"),
        "note: {:?}",
        node.note
    );
}

#[tokio::test]
async fn delete_等在飞任务退出后删目录且不被旧任务重建() {
    let dir = TempDir::new("delete-inflight");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    let mut config = temp_config(&dir.0);
    config.daemon.max_parallel_nodes = 1;
    let app = app_with(
        config,
        MockCompletionModel::from_stream_turns([tool_call_turn("wait"), text_turn("不该出现")]),
        guarded_waiting_tools(started.clone(), release.clone(), dropped.clone()),
    )
    .await;
    let rev = setup_graph(&app, "g2").await;
    let _ = add_node_op(&app, "g2", rev, "a", &[]).await;
    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g2"}})).await;
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("节点 a 没有开始");
    let graph_dir = storage::graph_dir(app.graphs_dir(), "g2");
    tokio::time::timeout(Duration::from_secs(5), app.delete_graph("g2"))
        .await
        .expect("delete 超时")
        .expect("delete 失败");
    assert!(!graph_dir.exists(), "delete 应删除目录");
    assert_eq!(dropped.load(Ordering::SeqCst), 1, "旧任务应在删除前退出");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!graph_dir.exists(), "旧 worker 不应重建目录");

    // 同 id 重新创建不被旧 worker 污染。
    let created = call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g2", "goal": "新目标"}}),
    )
    .await;
    assert_eq!(created["id"], "g2");
    assert_eq!(created["rev"], 2);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let view = app.snapshot("g2").await.unwrap();
    assert_eq!(view.graph.goal, "新目标");
    assert_eq!(view.graph.nodes.len(), 1);
    assert_eq!(view.graph.nodes[0].id, "goal");
    assert_eq!(view.graph.rev, 2);
    assert!(
        !storage::nodes_dir(&graph_dir).join("a.db").exists(),
        "旧 worker 不应污染新图"
    );
    let on_disk = Graph::load(storage::graph_path(&graph_dir)).await.unwrap();
    assert_eq!(on_disk.goal, "新目标");
    assert_eq!(on_disk.rev, 2);
}

#[tokio::test]
async fn shutdown_all_取消所有在飞节点() {
    let dir = TempDir::new("shutdown-all");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    let mut config = temp_config(&dir.0);
    config.daemon.max_parallel_nodes = 1;
    let app = app_with(
        config,
        MockCompletionModel::from_stream_turns([tool_call_turn("wait"), text_turn("不该出现")]),
        guarded_waiting_tools(started.clone(), release.clone(), dropped.clone()),
    )
    .await;
    let rev = setup_graph(&app, "g1").await;
    let _ = add_node_op(&app, "g1", rev, "a", &[]).await;
    call_ok(&app, "graph", json!({"op": "run", "args": {"graph": "g1"}})).await;
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("节点 a 没有开始");
    tokio::time::timeout(Duration::from_secs(5), app.shutdown_all())
        .await
        .expect("shutdown_all 超时");
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    let graph_dir = storage::graph_dir(app.graphs_dir(), "g1");
    let on_disk = Graph::load(storage::graph_path(&graph_dir)).await.unwrap();
    let node = on_disk.node("a").unwrap();
    assert_eq!(node.status, NodeStatus::Cancelled);
    assert!(
        node.note
            .as_deref()
            .unwrap_or_default()
            .contains("图已关闭"),
        "note: {:?}",
        node.note
    );
}

#[tokio::test]
async fn 外部与节点_graph_工具描述写清_op_与参数形状() {
    let definitions = tool_definitions();
    let external = definitions
        .iter()
        .find(|tool| tool.name.as_ref() == TOOL_GRAPH)
        .expect("应有 graph 工具");
    let external_desc = external.description.as_deref().unwrap_or_default();
    for needle in [
        "add_agent {id, role, model?, tools?}",
        "add_node {id, agent, title?, payload?, needs?, context?}",
        "link {from, to, kind?}",
        "add_context {id, owner, text, kind?}",
        "claim {node}",
        "submit {node, result, usage?}",
        "fail {node, note?, usage?}",
        "cancel {node, note?, usage?}",
        "supersede {node, note?}",
        "revise {node, replacement{",
        "retry {node}",
        "lesson {text}",
        "accept、finish",
        "node {node 或 id}",
        "context {node? 或 id?}",
        "log {since?}",
        "graph（图 id）",
        "rev_conflict",
    ] {
        assert!(
            external_desc.contains(needle),
            "外部 graph 描述缺少 {needle:?}：{external_desc}"
        );
    }
    assert!(external_desc.contains("rev"));
    let schema = Value::Object((*external.input_schema).clone());
    let enum_ops: Vec<&str> = schema["properties"]["op"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(enum_ops, ops::GRAPH_OPS);

    // 节点工具复用同一套参数形状与 op 子集。
    let factory = graph_tools(Vec::new(), false);
    let dir = TempDir::new("desc");
    let app = app_with(
        temp_config(&dir.0),
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
        factory.clone(),
    )
    .await;
    call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "目标"}}),
    )
    .await;
    let planner = agent_with("planner", Role::Planner, &[]);
    let tools = node_tools_for(&factory, &app, "g1", &planner);
    let node_desc = graph_tool_of(&tools).definition().description;
    assert!(
        node_desc.contains(ops::GRAPH_ARGS_SHAPES),
        "节点描述应复用共享参数形状：{node_desc}"
    );
    assert!(node_desc.contains("不需要传 graph"));
    assert!(!node_desc.contains("add_agent"), "节点工具不支持 add_agent");
    let node_schema = graph_tool_of(&tools).definition().parameters;
    let node_ops: Vec<&str> = node_schema["properties"]["op"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(node_ops, ops::node_tool_ops());

    // graphs 工具也写清各 op 的 args 形状。
    let graphs = definitions
        .iter()
        .find(|tool| tool.name.as_ref() == TOOL_GRAPHS)
        .expect("应有 graphs 工具");
    let graphs_schema = Value::Object((*graphs.input_schema).clone());
    let graphs_args = graphs_schema["properties"]["args"]["description"]
        .as_str()
        .expect("graphs args 描述");
    assert!(
        graphs_args.contains("create {id, goal, criteria?, model?}"),
        "实际：{graphs_args}"
    );
    assert!(
        graphs_args.contains("get、close、delete {id}"),
        "实际：{graphs_args}"
    );
    assert!(graphs_args.contains("list"), "实际：{graphs_args}");
}

#[tokio::test]
async fn add_agent_传_system_被拒() {
    let dir = TempDir::new("add-agent-system");
    let app = app_mock(
        temp_config(&dir.0),
        MockCompletionModel::from_stream_turns([text_turn("未使用")]),
    )
    .await;
    let created = call_ok(
        &app,
        "graphs",
        json!({"op": "create", "args": {"id": "g1", "goal": "目标"}}),
    )
    .await;
    let rev = created["rev"].as_u64().unwrap();
    let error = call_err(
        &app,
        "graph",
        json!({"op": "add_agent", "args": {"graph": "g1", "rev": rev, "id": "root", "role": "system"}}),
    )
    .await;
    assert_eq!(error.code(), "invalid", "实际：{error}");
    assert!(error.to_string().contains("system"), "实际：{error}");
    let view = app.snapshot("g1").await.unwrap();
    assert!(view.graph.agent("root").is_none());
    assert_eq!(view.graph.rev, rev);
}
