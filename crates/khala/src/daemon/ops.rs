//! `graphs` 与 `graph` 两个 MCP 工具的操作分发与结果格式。
//!
//! 外部 MCP 客户端等同 `Actor::system()`；节点角色 `graph` 工具用节点自己的
//! `Actor` 复用同一套分发（见 [`call_node_graph`]）。读操作返回 JSON 数据；
//! 写操作带 `rev` 做版本检查，返回新的 `rev`（`add_context` 额外返回条目 id）。
//! 所有错误都变成 [`OpError`]，由 MCP 层或节点工具写进结果文本与错误码。

use std::borrow::Cow;

use serde::Serialize;
use serde_json::{Map, Value, json};

use rig_core::completion::Usage;

use crate::graph::{
    Actor, Agent, EdgeKind, Entry, Graph, GraphError, GraphStatus, Node, NodeStatus, Role, WriteOp,
    add_usage,
};

use super::error::OpError;
use super::registry::App;
use super::session::{GraphHandle, GraphView};
use super::storage::{MAX_CONTEXTS, MAX_LOG, MAX_NODES};

/// 拆分后的 `op` 与 `args`。
type ParsedCall<'a> = (&'a str, Cow<'a, Map<String, Value>>);

/// 拆分工具参数里的 `op` 与 `args`；`args` 缺省为空对象。
fn split_arguments(arguments: &Map<String, Value>) -> Result<ParsedCall<'_>, OpError> {
    let op = opt_str(arguments, "op")?
        .ok_or_else(|| OpError::BadArgs("缺少字符串字段 op".to_string()))?;
    let args = match arguments.get("args") {
        None | Some(Value::Null) => Cow::Owned(Map::new()),
        Some(Value::Object(map)) => Cow::Borrowed(map),
        Some(_) => return Err(OpError::BadArgs("args 必须是对象".to_string())),
    };
    Ok((op, args))
}

/// 分发一次工具调用。`arguments` 是工具参数的 JSON 对象，含 `op` 与可选 `args`。
pub async fn call(app: &App, tool: &str, arguments: &Map<String, Value>) -> Result<Value, OpError> {
    let (op, args) = split_arguments(arguments)?;
    match tool {
        "graphs" => call_graphs(app, op, &args).await,
        "graph" => call_graph(app, op, &args).await,
        other => Err(OpError::UnknownTool(other.to_string())),
    }
}

async fn call_graphs(app: &App, op: &str, args: &Map<String, Value>) -> Result<Value, OpError> {
    match op {
        "list" => {
            let mut graphs = Vec::new();
            for id in app.graph_ids() {
                if let Ok(view) = app.snapshot(&id).await {
                    graphs.push(summary(&view));
                }
            }
            Ok(json!({ "graphs": graphs }))
        }
        "create" => {
            let id = arg_str(args, "id")?;
            let goal = arg_str(args, "goal")?;
            let criteria = opt_str(args, "criteria")?.unwrap_or("");
            let model = opt_str(args, "model")?.unwrap_or("");
            let graph = app.create_graph(id, goal, criteria, model).await?;
            Ok(json!({ "id": graph.id, "rev": graph.rev }))
        }
        "get" => {
            let id = arg_str(args, "id")?;
            let view = app.snapshot(id).await?;
            to_value(&view.graph)
        }
        "close" => {
            let id = arg_str(args, "id")?;
            app.close_graph(id).await?;
            Ok(json!({ "id": id, "closed": true }))
        }
        "delete" => {
            let id = arg_str(args, "id")?;
            app.delete_graph(id).await?;
            Ok(json!({ "id": id, "deleted": true }))
        }
        other => Err(OpError::UnknownOp(format!("graphs 不支持操作 {other}"))),
    }
}

async fn call_graph(app: &App, op: &str, args: &Map<String, Value>) -> Result<Value, OpError> {
    let id = arg_str(args, "graph")?;
    let handle = app.handle(id)?;
    match op {
        "run" => {
            handle.run().await?;
            Ok(json!({ "graph": id, "running": true }))
        }
        "pause" => {
            handle.pause().await?;
            Ok(json!({ "graph": id, "paused": true }))
        }
        "step" => {
            let step = handle.step().await?;
            let usage = to_value(&step.usage)?;
            Ok(json!({
                "graph": id,
                "started": step.started,
                "done": step.done,
                "failed": step.failed,
                "cancelled": step.cancelled,
                "usage": usage,
                "rev": step.rev,
            }))
        }
        _ => call_graph_op(&handle, &Actor::system(), op, args).await,
    }
}

/// 对一张图按发起者执行一次读或写操作。
///
/// 外部 MCP（发起者 `Actor::system()`）与节点角色 `graph` 工具共用这套参数
/// 解析与分发；`graph` 字段不在这里读取，图句柄由调用方给出。
pub(crate) async fn call_graph_op(
    handle: &GraphHandle,
    actor: &Actor,
    op: &str,
    args: &Map<String, Value>,
) -> Result<Value, OpError> {
    let id = handle.id();
    match op {
        "get" => {
            let view = handle.snapshot().await?;
            to_value(&view.graph)
        }
        "tree" => {
            let view = handle.snapshot().await?;
            Ok(tree_json(&view.graph))
        }
        "node" => {
            let node_id = node_ref(args)?;
            let view = handle.snapshot().await?;
            let node = view
                .graph
                .node(node_id)
                .ok_or_else(|| GraphError::UnknownNode(node_id.to_string()))?;
            to_value(node)
        }
        "context" => {
            let view = handle.snapshot().await?;
            let node_id = match opt_str(args, "node")? {
                Some(node) => Some(node),
                None => opt_str(args, "id")?,
            };
            let entries: Vec<Entry> = match node_id {
                Some(node_id) => {
                    let node = view
                        .graph
                        .node(node_id)
                        .ok_or_else(|| GraphError::UnknownNode(node_id.to_string()))?;
                    view.graph
                        .contexts
                        .iter()
                        .filter(|entry| node.context.iter().any(|cid| cid == &entry.id))
                        .cloned()
                        .collect()
                }
                None => view.graph.contexts.clone(),
            };
            let entries = to_value(&entries)?;
            Ok(json!({ "graph": id, "node": node_id, "entries": entries }))
        }
        "ready" => {
            let view = handle.snapshot().await?;
            let ready: Vec<&str> = view
                .graph
                .frontier()
                .into_iter()
                .map(|node| node.id.as_str())
                .collect();
            let running: Vec<&str> = view
                .graph
                .nodes
                .iter()
                .filter(|node| node.status == NodeStatus::Running)
                .map(|node| node.id.as_str())
                .collect();
            Ok(json!({
                "graph": id,
                "ready": ready,
                "running": running,
                "in_flight": view.in_flight,
                "paused": view.paused,
                "auto": view.running,
                "last_error": view.last_error,
            }))
        }
        "log" => {
            let since = match args.get("since") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .ok_or_else(|| OpError::BadArgs("since 必须是非负整数".to_string()))?,
                ),
            };
            let view = handle.snapshot().await?;
            // 日志是滚动窗口：只保留最近 MAX_LOG 条，since 按条目 seq 过滤。
            let entries: Vec<_> = view
                .graph
                .log
                .iter()
                .filter(|entry| since.is_none_or(|since| entry.seq > since))
                .cloned()
                .collect();
            let log = to_value(&entries)?;
            Ok(json!({ "graph": id, "seq": view.graph.seq, "log": log }))
        }
        "stats" => {
            let view = handle.snapshot().await?;
            let graph = &view.graph;
            let mut usage = Usage::default();
            for node in &graph.nodes {
                add_usage(&mut usage, node.usage);
            }
            let usage = to_value(&usage)?;
            let criteria = to_value(&graph.criteria)?;
            Ok(json!({
                "graph": id,
                "status": status_str(graph.status),
                "rev": graph.rev,
                "seq": graph.seq,
                "nodes": node_counts(graph),
                "agents": graph.agents.len(),
                "contexts": graph.contexts.len(),
                "lessons": graph.lessons.len(),
                "criteria": criteria,
                "usage": usage,
                "in_flight": view.in_flight,
                "paused": view.paused,
                "auto": view.running,
                "last_error": view.last_error,
                "limits": {
                    "nodes": { "used": graph.nodes.len(), "max": MAX_NODES },
                    "contexts": { "used": graph.contexts.len(), "max": MAX_CONTEXTS },
                    "log": { "used": graph.log.len(), "max": MAX_LOG },
                },
            }))
        }
        "add_agent" => {
            let agent = Agent {
                id: arg_str(args, "id")?.to_string(),
                role: parse_role(arg_str(args, "role")?)?,
                model: opt_str(args, "model")?.unwrap_or("").to_string(),
                tools: opt_string_list(args, "tools")?,
            };
            write_op(handle, actor, args, WriteOp::AddAgent { agent }).await
        }
        "add_node" => {
            let node = Node {
                id: arg_str(args, "id")?.to_string(),
                title: opt_str(args, "title")?.unwrap_or("").to_string(),
                agent: arg_str(args, "agent")?.to_string(),
                payload: opt_str(args, "payload")?.unwrap_or("").to_string(),
                needs: opt_string_list(args, "needs")?,
                context: opt_string_list(args, "context")?,
                status: NodeStatus::Pending,
                result: None,
                note: None,
                usage: Usage::default(),
            };
            write_op(
                handle,
                actor,
                args,
                WriteOp::AddNode {
                    node: Box::new(node),
                },
            )
            .await
        }
        "link" => {
            let kind = parse_edge_kind(opt_str(args, "kind")?.unwrap_or("needs"))?;
            write_op(
                handle,
                actor,
                args,
                WriteOp::Link {
                    from: arg_str(args, "from")?.to_string(),
                    to: arg_str(args, "to")?.to_string(),
                    kind,
                },
            )
            .await
        }
        "add_context" => {
            let entry = Entry::new(
                arg_str(args, "id")?,
                arg_str(args, "owner")?,
                opt_str(args, "kind")?.unwrap_or(""),
                arg_str(args, "text")?,
            );
            write_op(handle, actor, args, WriteOp::AddContext { entry }).await
        }
        "claim" => {
            let node = node_ref(args)?.to_string();
            write_op(handle, actor, args, WriteOp::Claim { node }).await
        }
        "submit" => {
            let node = node_ref(args)?.to_string();
            let result = arg_str(args, "result")?.to_string();
            let usage = parse_usage(args.get("usage"))?;
            write_op(
                handle,
                actor,
                args,
                WriteOp::Submit {
                    node,
                    result,
                    usage,
                },
            )
            .await
        }
        "fail" => {
            let node = node_ref(args)?.to_string();
            let note = opt_str(args, "note")?.unwrap_or("").to_string();
            let usage = parse_usage(args.get("usage"))?;
            write_op(handle, actor, args, WriteOp::Fail { node, note, usage }).await
        }
        "cancel" => {
            let node = node_ref(args)?.to_string();
            let note = opt_str(args, "note")?.unwrap_or("").to_string();
            let usage = parse_usage(args.get("usage"))?;
            write_op(handle, actor, args, WriteOp::Cancel { node, note, usage }).await
        }
        "supersede" => {
            let node = node_ref(args)?.to_string();
            let note = opt_str(args, "note")?.unwrap_or("").to_string();
            write_op(handle, actor, args, WriteOp::Supersede { node, note }).await
        }
        "revise" => {
            let node = node_ref(args)?.to_string();
            let replacement = args
                .get("replacement")
                .ok_or_else(|| OpError::BadArgs("缺少对象字段 replacement".to_string()))?;
            let replacement = node_from_value(replacement)?;
            write_op(
                handle,
                actor,
                args,
                WriteOp::Revise {
                    node,
                    replacement: Box::new(replacement),
                },
            )
            .await
        }
        "retry" => {
            let node = node_ref(args)?.to_string();
            write_op(handle, actor, args, WriteOp::Retry { node }).await
        }
        "lesson" => {
            let text = arg_str(args, "text")?.to_string();
            write_op(handle, actor, args, WriteOp::Lesson { text }).await
        }
        "accept" => write_op(handle, actor, args, WriteOp::Accept).await,
        "finish" => write_op(handle, actor, args, WriteOp::Finish).await,
        other => Err(OpError::UnknownOp(format!("graph 不支持操作 {other}"))),
    }
}

/// 所有 `graph` 读操作（外部与节点共用，不改图）。
pub(crate) const READ_OPS: &[&str] = &["get", "tree", "node", "context", "ready", "log", "stats"];

/// 节点角色 `graph` 工具支持的写操作。
///
/// `cancel` 按图核心权限开放给绑定到目标节点的智能体；`add_agent` 与
/// `run`、`pause`、`step` 不开放给节点。
pub(crate) const NODE_WRITE_OPS: &[&str] = &[
    "add_node",
    "link",
    "add_context",
    "claim",
    "submit",
    "fail",
    "cancel",
    "supersede",
    "revise",
    "retry",
    "lesson",
    "accept",
    "finish",
];

/// 外部 `graph` 工具支持的全部操作（读写、节点管理、运行控制与结束）。
pub(crate) const GRAPH_OPS: &[&str] = &[
    "get",
    "tree",
    "node",
    "context",
    "ready",
    "log",
    "stats",
    "add_agent",
    "add_node",
    "link",
    "add_context",
    "claim",
    "submit",
    "fail",
    "cancel",
    "supersede",
    "revise",
    "retry",
    "lesson",
    "accept",
    "run",
    "pause",
    "step",
    "finish",
];

/// 外部与节点 `graph` 工具共用的参数形状说明（不含仅外部可用的 `add_agent`）。
pub(crate) const GRAPH_ARGS_SHAPES: &str = "参数形状：add_node {id, agent, title?, payload?, needs?, context?}；link {from, to, kind?}（kind 取 needs 默认或 joins）；add_context {id, owner, text, kind?}（同文会复用已有条目）；claim {node}；submit {node, result, usage?}；fail {node, note?, usage?}；cancel {node, note?, usage?}；supersede {node, note?}；revise {node, replacement{id, agent, title?, payload?, needs?, context?}}；retry {node}；lesson {text}；accept、finish 不需要额外字段；读操作：get、tree、ready、stats 不需要额外字段，node {node 或 id}，context {node? 或 id?}，log {since?}。";

/// 仅外部 `graph` 工具可用的 `add_agent` 参数形状。
pub(crate) const ADD_AGENT_SHAPE: &str =
    "add_agent {id, role, model?, tools?}（role 取 planner/scout/worker/deliverer，不能是 system）";

/// 外部与节点 `graph` 工具共用的 `rev` 语义说明。
pub(crate) const REV_GUIDE: &str = "写操作带 rev（图版本号）。写成功返回新的 rev；版本不符返回错误码 rev_conflict 与当前 rev，拿到最新 rev 后重试。";

/// 外部 `graph` 工具的描述：op 列表、参数形状、rev 语义与 system 权限说明。
pub(crate) fn graph_tool_description() -> String {
    format!(
        "单图读写与运行。输入形如 {{\"op\": \"操作名\", \"args\": {{...}}}}；所有操作在 args 里需要 graph（图 id），写操作另需 rev（图版本号）。\n操作：{}。\n{GRAPH_ARGS_SHAPES}\n外部专有操作：{ADD_AGENT_SHAPE}；run、pause、step 是运行控制，不需要 rev。\nrev 语义：{REV_GUIDE}\n外部 MCP 客户端等同 system 角色，可以读写任意图并越过验收结束图。",
        GRAPH_OPS.join("、"),
    )
}

/// 节点 `graph` 工具的参数结构（复用共享读/写操作列表）。
pub(crate) fn node_tool_ops() -> Vec<&'static str> {
    let mut ops: Vec<&'static str> = Vec::with_capacity(READ_OPS.len() + NODE_WRITE_OPS.len());
    ops.extend_from_slice(READ_OPS);
    ops.extend_from_slice(NODE_WRITE_OPS);
    ops
}

/// 解析节点 `graph` 工具的参数并执行。
///
/// 只接受 [`READ_OPS`] 与 [`NODE_WRITE_OPS`] 里的操作。写操作省略 `rev`
/// 时先发快照取当前版本，再走正常版本检查；显式给出的 `rev` 原样用于检查，
/// 冲突返回带当前 `rev` 的 `rev_conflict`。角色与领取人检查由 `Graph::apply`
/// 按 `actor` 执行。
pub(crate) async fn call_node_graph(
    handle: &GraphHandle,
    actor: &Actor,
    arguments: &Map<String, Value>,
) -> Result<Value, OpError> {
    let (op, args) = split_arguments(arguments)?;
    let is_write = NODE_WRITE_OPS.contains(&op);
    if !is_write && !READ_OPS.contains(&op) {
        return Err(OpError::UnknownOp(format!(
            "节点 graph 工具不支持操作 {op}"
        )));
    }
    if is_write && matches!(args.get("rev"), None | Some(Value::Null)) {
        let view = handle.snapshot().await?;
        let mut args = args.into_owned();
        args.insert("rev".to_string(), json!(view.graph.rev));
        return call_graph_op(handle, actor, op, &args).await;
    }
    call_graph_op(handle, actor, op, &args).await
}

async fn write_op(
    handle: &GraphHandle,
    actor: &Actor,
    args: &Map<String, Value>,
    op: WriteOp,
) -> Result<Value, OpError> {
    let rev = arg_u64(args, "rev")?;
    let applied = handle.write(actor, rev, op).await?;
    let mut value = json!({ "rev": applied.rev });
    if let Some(id) = applied.id {
        value["id"] = json!(id);
    }
    Ok(value)
}

fn summary(view: &GraphView) -> Value {
    let graph = &view.graph;
    json!({
        "id": graph.id,
        "goal": graph.goal,
        "status": status_str(graph.status),
        "rev": graph.rev,
        "seq": graph.seq,
        "criteria_passed": graph.criteria.passed,
        "nodes": node_counts(graph),
        "contexts": graph.contexts.len(),
        "lessons": graph.lessons.len(),
        "paused": view.paused,
        "running": view.running,
        "in_flight": view.in_flight,
        "last_error": view.last_error.clone(),
    })
}

fn status_str(status: GraphStatus) -> &'static str {
    match status {
        GraphStatus::Open => "open",
        GraphStatus::Finished => "finished",
    }
}

fn node_counts(graph: &Graph) -> Value {
    let mut pending = 0usize;
    let mut running = 0usize;
    let mut done = 0usize;
    let mut failed = 0usize;
    let mut cancelled = 0usize;
    let mut superseded = 0usize;
    let mut interrupted = 0usize;
    for node in &graph.nodes {
        match node.status {
            NodeStatus::Pending => pending += 1,
            NodeStatus::Running => running += 1,
            NodeStatus::Done => done += 1,
            NodeStatus::Failed => failed += 1,
            NodeStatus::Cancelled => cancelled += 1,
            NodeStatus::Superseded => superseded += 1,
            NodeStatus::Interrupted => interrupted += 1,
        }
    }
    json!({
        "total": graph.nodes.len(),
        "pending": pending,
        "running": running,
        "done": done,
        "failed": failed,
        "cancelled": cancelled,
        "superseded": superseded,
        "interrupted": interrupted,
    })
}

fn tree_json(graph: &Graph) -> Value {
    let nodes: Vec<Value> = graph
        .nodes
        .iter()
        .map(|node| {
            let joins: Vec<&str> = graph
                .edges
                .iter()
                .filter(|edge| edge.to == node.id && edge.kind == EdgeKind::Joins)
                .map(|edge| edge.from.as_str())
                .collect();
            json!({
                "id": node.id,
                "title": node.title,
                "agent": node.agent,
                "status": node.status,
                "needs": node.needs,
                "joins": joins,
                "context": node.context,
            })
        })
        .collect();
    let edges: Vec<Value> = graph
        .edges
        .iter()
        .map(|edge| json!({ "from": edge.from, "to": edge.to, "kind": edge.kind }))
        .collect();
    json!({
        "graph": graph.id,
        "nodes": nodes,
        "edges": edges,
        "order": topo_order(graph),
    })
}

/// 拓扑序：按声明顺序稳定地做 Kahn；有环时把剩余节点按声明顺序补在末尾。
fn topo_order(graph: &Graph) -> Vec<String> {
    use std::collections::{HashMap, VecDeque};

    let index: HashMap<&str, usize> = graph
        .nodes
        .iter()
        .enumerate()
        .map(|(position, node)| (node.id.as_str(), position))
        .collect();
    let mut indegree = vec![0usize; graph.nodes.len()];
    let mut out: Vec<Vec<usize>> = vec![Vec::new(); graph.nodes.len()];
    for edge in &graph.edges {
        if let (Some(&from), Some(&to)) =
            (index.get(edge.from.as_str()), index.get(edge.to.as_str()))
        {
            out[from].push(to);
            indegree[to] += 1;
        }
    }
    let mut queue: VecDeque<usize> = (0..graph.nodes.len())
        .filter(|&position| indegree[position] == 0)
        .collect();
    let mut seen = vec![false; graph.nodes.len()];
    let mut order = Vec::new();
    while let Some(position) = queue.pop_front() {
        seen[position] = true;
        order.push(graph.nodes[position].id.clone());
        for &next in &out[position] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                queue.push_back(next);
            }
        }
    }
    for (position, node) in graph.nodes.iter().enumerate() {
        if !seen[position] {
            order.push(node.id.clone());
        }
    }
    order
}

fn node_from_value(value: &Value) -> Result<Node, OpError> {
    let map = value
        .as_object()
        .ok_or_else(|| OpError::BadArgs("replacement 必须是对象".to_string()))?;
    let node_id = match opt_str(map, "id")? {
        Some(id) => id,
        None => arg_str(map, "node")?,
    };
    Ok(Node {
        id: node_id.to_string(),
        title: opt_str(map, "title")?.unwrap_or("").to_string(),
        agent: arg_str(map, "agent")?.to_string(),
        payload: opt_str(map, "payload")?.unwrap_or("").to_string(),
        needs: opt_string_list(map, "needs")?,
        context: opt_string_list(map, "context")?,
        status: NodeStatus::Pending,
        result: None,
        note: None,
        usage: Usage::default(),
    })
}

fn parse_role(value: &str) -> Result<Role, OpError> {
    match value {
        "planner" => Ok(Role::Planner),
        "scout" => Ok(Role::Scout),
        "worker" => Ok(Role::Worker),
        "deliverer" => Ok(Role::Deliverer),
        "system" => Ok(Role::System),
        other => Err(OpError::BadArgs(format!("未知角色：{other}"))),
    }
}

fn parse_edge_kind(value: &str) -> Result<EdgeKind, OpError> {
    match value {
        "needs" => Ok(EdgeKind::Needs),
        "joins" => Ok(EdgeKind::Joins),
        other => Err(OpError::BadArgs(format!("未知边类型：{other}"))),
    }
}

fn parse_usage(value: Option<&Value>) -> Result<Usage, OpError> {
    match value {
        None | Some(Value::Null) => Ok(Usage::default()),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|error| OpError::BadArgs(format!("usage 不合法：{error}"))),
    }
}

fn to_value<T: Serialize>(value: &T) -> Result<Value, OpError> {
    serde_json::to_value(value)
        .map_err(|error| OpError::Graph(GraphError::Invalid(format!("序列化失败：{error}"))))
}

fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, OpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(OpError::BadArgs(format!("{key} 必须是字符串"))),
    }
}

fn arg_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, OpError> {
    opt_str(args, key)?.ok_or_else(|| OpError::BadArgs(format!("缺少字符串字段 {key}")))
}

fn arg_u64(args: &Map<String, Value>, key: &str) -> Result<u64, OpError> {
    args.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| OpError::BadArgs(format!("缺少非负整数字段 {key}")))
}

fn opt_string_list(args: &Map<String, Value>, key: &str) -> Result<Vec<String>, OpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| OpError::BadArgs(format!("{key} 必须是字符串数组")))
            })
            .collect(),
        Some(_) => Err(OpError::BadArgs(format!("{key} 必须是字符串数组"))),
    }
}

/// 节点引用参数：`node` 优先，兼容 `id`。
fn node_ref(args: &Map<String, Value>) -> Result<&str, OpError> {
    match opt_str(args, "node")? {
        Some(node) => Ok(node),
        None => arg_str(args, "id"),
    }
}
