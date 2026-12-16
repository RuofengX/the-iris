//! MCP 工具的操作分发与结果格式：读端点与写端点分开。
//!
//! - 读端点：只查询，不改图/不改库；
//! - 写端点：建图、改图、运行控制、经验与方法写入；凭秘密图 id 开放，不做鉴权；
//! - 节点端点（见 `attempts`）：只 `submit` / `fail` / `cancel`，由 token 定作用域。
//!
//! 所有错误都变成 [`OpError`]，由 MCP 层写进工具结果文本与错误码。

use rig_core::completion::Usage;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::graph::{
    Actor, Agent, EdgeKind, Entry, Graph, GraphError, GraphStatus, Node, NodeStatus, Role, WriteOp,
    add_usage,
};
use crate::store::{
    ExperienceInput, ExperienceQuery, MethodInput, MethodNode, MethodQuery, MethodStatus, Scope,
};

use super::args::{
    arg_str, arg_u64, opt_f64, opt_i64, opt_str, opt_string_list, opt_u64, opt_value_list,
    parse_usage,
};
use super::error::OpError;
use super::registry::App;
use super::session::{GraphHandle, GraphView};

/// 读端点工具名。
pub const TOOL_LIST_GRAPHS: &str = "list_graphs";
/// 读端点工具名。
pub const TOOL_GET_GRAPH: &str = "get_graph";
/// 读端点工具名。
pub const TOOL_GRAPH_TREE: &str = "graph_tree";
/// 读端点工具名。
pub const TOOL_GET_NODE: &str = "get_node";
/// 读端点工具名。
pub const TOOL_GRAPH_CONTEXT: &str = "graph_context";
/// 读端点工具名。
pub const TOOL_GRAPH_READY: &str = "graph_ready";
/// 读端点工具名。
pub const TOOL_GRAPH_LOG: &str = "graph_log";
/// 读端点工具名。
pub const TOOL_GRAPH_STATS: &str = "graph_stats";
/// 读端点工具名。
pub const TOOL_SEARCH_EXPERIENCES: &str = "search_experiences";
/// 读端点工具名。
pub const TOOL_GET_EXPERIENCE: &str = "get_experience";
/// 读端点工具名。
pub const TOOL_RELATED_EXPERIENCES: &str = "related_experiences";
/// 读端点工具名。
pub const TOOL_LIST_METHODS: &str = "list_methods";
/// 读端点工具名。
pub const TOOL_GET_METHOD: &str = "get_method";
/// 读端点工具名。
pub const TOOL_SEARCH_METHODS: &str = "search_methods";

/// 写端点工具名。
pub const TOOL_CREATE_GRAPH: &str = "create_graph";
/// 写端点工具名。
pub const TOOL_DELETE_GRAPH: &str = "delete_graph";
/// 写端点工具名。
pub const TOOL_ADD_AGENT: &str = "add_agent";
/// 写端点工具名。
pub const TOOL_ADD_NODE: &str = "add_node";
/// 写端点工具名。
pub const TOOL_LINK_NODES: &str = "link_nodes";
/// 写端点工具名。
pub const TOOL_WRITE_ENTRY: &str = "write_entry";
/// 写端点工具名。
pub const TOOL_CLAIM_NODE: &str = "claim_node";
/// 写端点工具名。
pub const TOOL_SUBMIT_NODE: &str = "submit_node";
/// 写端点工具名。
pub const TOOL_FAIL_NODE: &str = "fail_node";
/// 写端点工具名。
pub const TOOL_CANCEL_NODE: &str = "cancel_node";
/// 写端点工具名。
pub const TOOL_RETRY_NODE: &str = "retry_node";
/// 写端点工具名。
pub const TOOL_SUPERSEDE_NODE: &str = "supersede_node";
/// 写端点工具名。
pub const TOOL_REVISE_NODE: &str = "revise_node";
/// 写端点工具名。
pub const TOOL_ACCEPT_GRAPH: &str = "accept_graph";
/// 写端点工具名。
pub const TOOL_FINISH_GRAPH: &str = "finish_graph";
/// 写端点工具名。
pub const TOOL_RUN_GRAPH: &str = "run_graph";
/// 写端点工具名。
pub const TOOL_PAUSE_GRAPH: &str = "pause_graph";
/// 写端点工具名。
pub const TOOL_STEP_GRAPH: &str = "step_graph";
/// 写端点工具名。
pub const TOOL_WRITE_EXPERIENCE: &str = "write_experience";
/// 写端点工具名。
pub const TOOL_VERIFY_EXPERIENCE: &str = "verify_experience";
/// 写端点工具名。
pub const TOOL_CREATE_METHOD: &str = "create_method";
/// 写端点工具名。
pub const TOOL_ADD_METHOD_NODE: &str = "add_method_node";
/// 写端点工具名。
pub const TOOL_LINK_METHOD_NODES: &str = "link_method_nodes";
/// 写端点工具名。
pub const TOOL_UPDATE_METHOD_STATUS: &str = "update_method_status";

/// 分发一次读端点工具调用。
pub async fn call_read(app: &App, tool: &str, args: &Map<String, Value>) -> Result<Value, OpError> {
    match tool {
        TOOL_LIST_GRAPHS => {
            let mut graphs = Vec::new();
            for id in app.graph_ids() {
                if let Ok(view) = app.snapshot(&id).await {
                    graphs.push(summary(&view));
                }
            }
            Ok(json!({ "graphs": graphs }))
        }
        TOOL_GET_GRAPH => {
            let graph = arg_str(args, "graph")?;
            let view = app.snapshot(graph).await?;
            to_value(&view.graph)
        }
        TOOL_GRAPH_TREE => {
            let graph = arg_str(args, "graph")?;
            let view = app.snapshot(graph).await?;
            Ok(tree_json(&view.graph))
        }
        TOOL_GET_NODE => {
            let graph = arg_str(args, "graph")?;
            let node_id = arg_str(args, "node")?;
            let view = app.snapshot(graph).await?;
            let node = view
                .graph
                .node(node_id)
                .ok_or_else(|| GraphError::UnknownNode(node_id.to_string()))?;
            to_value(node)
        }
        TOOL_GRAPH_CONTEXT => {
            let graph = arg_str(args, "graph")?;
            let node_id = opt_str(args, "node")?;
            let entry_id = opt_str(args, "entry")?;
            let view = app.snapshot(graph).await?;
            let entries: Vec<Entry> = match (node_id, entry_id) {
                (_, Some(entry_id)) => view
                    .graph
                    .contexts
                    .iter()
                    .filter(|entry| entry.id == entry_id)
                    .cloned()
                    .collect(),
                (Some(node_id), None) => {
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
                (None, None) => view.graph.contexts.clone(),
            };
            let entries = to_value(&entries)?;
            Ok(json!({
                "graph": graph,
                "node": node_id,
                "entry": entry_id,
                "entries": entries,
            }))
        }
        TOOL_GRAPH_READY => {
            let graph = arg_str(args, "graph")?;
            let view = app.snapshot(graph).await?;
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
                "graph": graph,
                "rev": view.graph.rev,
                "ready": ready,
                "running": running,
                "in_flight": view.in_flight,
                "paused": view.paused,
                "auto": view.running,
                "last_error": view.last_error,
            }))
        }
        TOOL_GRAPH_LOG => {
            let graph = arg_str(args, "graph")?;
            let since = opt_u64(args, "since")?;
            let view = app.snapshot(graph).await?;
            let entries: Vec<_> = view
                .graph
                .log
                .iter()
                .filter(|entry| since.is_none_or(|since| entry.seq > since))
                .cloned()
                .collect();
            let log = to_value(&entries)?;
            Ok(json!({
                "graph": graph,
                "seq": view.graph.seq,
                "rev": view.graph.rev,
                "log": log,
            }))
        }
        TOOL_GRAPH_STATS => {
            let graph = arg_str(args, "graph")?;
            let view = app.snapshot(graph).await?;
            let graph_data = &view.graph;
            let mut usage = Usage::default();
            for node in &graph_data.nodes {
                add_usage(&mut usage, node.usage);
            }
            let usage = to_value(&usage)?;
            let criteria = to_value(&graph_data.criteria)?;
            Ok(json!({
                "graph": graph,
                "status": status_str(graph_data.status),
                "rev": graph_data.rev,
                "seq": graph_data.seq,
                "nodes": node_counts(graph_data),
                "agents": graph_data.agents.len(),
                "contexts": graph_data.contexts.len(),
                "criteria": criteria,
                "usage": usage,
                "in_flight": view.in_flight,
                "paused": view.paused,
                "auto": view.running,
                "last_error": view.last_error,
            }))
        }
        TOOL_SEARCH_EXPERIENCES => {
            let query = ExperienceQuery {
                question: opt_str(args, "question")?.unwrap_or("").to_string(),
                tags: opt_string_list(args, "tags")?,
                scope: parse_scope(args.get("scope"))?,
                limit: opt_u64(args, "limit")?.map(|limit| limit as usize),
            };
            let experiences = app.stores().experiences.search(query).await?;
            let experiences = to_value(&experiences)?;
            Ok(json!({ "experiences": experiences }))
        }
        TOOL_GET_EXPERIENCE => {
            let id = arg_str(args, "id")?;
            let experience = app
                .stores()
                .experiences
                .get(id)
                .await?
                .ok_or_else(|| OpError::NotFound(format!("经验 {id}")))?;
            to_value(&experience)
        }
        TOOL_RELATED_EXPERIENCES => {
            let id = arg_str(args, "id")?;
            if app.stores().experiences.get(id).await?.is_none() {
                return Err(OpError::NotFound(format!("经验 {id}")));
            }
            let related = app.stores().experiences.related(id).await?;
            let related: Vec<Value> = related
                .into_iter()
                .map(|(relation, experience)| json!({ "relation": relation, "experience": experience }))
                .collect();
            Ok(json!({ "id": id, "related": related }))
        }
        TOOL_LIST_METHODS => {
            let mut tags = Vec::new();
            if let Some(tag) = opt_str(args, "tag")? {
                if !tag.trim().is_empty() {
                    tags.push(tag.trim().to_string());
                }
            }
            let status = match opt_str(args, "status")? {
                Some(status) => Some(parse_method_status(status)?),
                None => None,
            };
            let methods = app
                .stores()
                .methods
                .search(MethodQuery {
                    tags,
                    status,
                    ..MethodQuery::default()
                })
                .await?;
            let methods: Vec<Value> = methods.iter().map(method_summary).collect();
            Ok(json!({ "methods": methods }))
        }
        TOOL_GET_METHOD => {
            let id = arg_str(args, "id")?;
            let method = app
                .stores()
                .methods
                .get(id)
                .await?
                .ok_or_else(|| OpError::NotFound(format!("方法 {id}")))?;
            to_value(&method)
        }
        TOOL_SEARCH_METHODS => {
            let mut tags = Vec::new();
            if let Some(tag) = opt_str(args, "tag")? {
                if !tag.trim().is_empty() {
                    tags.push(tag.trim().to_string());
                }
            }
            let status = match opt_str(args, "status")? {
                Some(status) => Some(parse_method_status(status)?),
                None => None,
            };
            let methods = app
                .stores()
                .methods
                .search(MethodQuery {
                    query: opt_str(args, "query")?.unwrap_or("").to_string(),
                    tags,
                    op: opt_str(args, "op")?.unwrap_or("").to_string(),
                    status,
                })
                .await?;
            let methods: Vec<Value> = methods.iter().map(method_summary).collect();
            Ok(json!({ "methods": methods }))
        }
        other => Err(OpError::UnknownTool(other.to_string())),
    }
}

/// 分发一次写端点工具调用。
pub async fn call_write(
    app: &App,
    tool: &str,
    args: &Map<String, Value>,
) -> Result<Value, OpError> {
    match tool {
        TOOL_CREATE_GRAPH => {
            let goal = arg_str(args, "goal")?;
            let criteria = opt_str(args, "criteria")?.unwrap_or("");
            let card_url = opt_str(args, "card_url")?.unwrap_or("");
            let method_id = opt_str(args, "method_id")?.unwrap_or("").to_string();
            let mut method_version = opt_str(args, "method_version")?.unwrap_or("").to_string();
            if !method_id.is_empty() {
                let method = app
                    .stores()
                    .methods
                    .get(&method_id)
                    .await?
                    .ok_or_else(|| OpError::NotFound(format!("方法 {method_id}")))?;
                if method_version.is_empty() {
                    method_version = method.version;
                }
            }
            let graph = app
                .create_graph(goal, criteria, card_url, &method_id, &method_version)
                .await?;
            Ok(json!({
                "graph": graph.id,
                "rev": graph.rev,
                "method_id": graph.method_id,
                "method_version": graph.method_version,
            }))
        }
        TOOL_DELETE_GRAPH => {
            let graph = arg_str(args, "graph")?;
            app.delete_graph(graph).await?;
            Ok(json!({ "graph": graph, "deleted": true }))
        }
        TOOL_RUN_GRAPH => {
            let graph = arg_str(args, "graph")?;
            let handle = app.handle(graph)?;
            handle.run().await?;
            Ok(json!({ "graph": graph, "running": true }))
        }
        TOOL_PAUSE_GRAPH => {
            let graph = arg_str(args, "graph")?;
            let handle = app.handle(graph)?;
            handle.pause().await?;
            Ok(json!({ "graph": graph, "paused": true }))
        }
        TOOL_STEP_GRAPH => {
            let graph = arg_str(args, "graph")?;
            let handle = app.handle(graph)?;
            let step = handle.step().await?;
            let usage = to_value(&step.usage)?;
            Ok(json!({
                "graph": graph,
                "started": step.started,
                "done": step.done,
                "failed": step.failed,
                "cancelled": step.cancelled,
                "usage": usage,
                "rev": step.rev,
            }))
        }
        TOOL_WRITE_EXPERIENCE => {
            let links = parse_links(args.get("links"))?;
            let input = ExperienceInput {
                question: arg_str(args, "question")?.to_string(),
                answer: arg_str(args, "answer")?.to_string(),
                evidence: opt_value_list(args, "evidence")?,
                scope: parse_scope(args.get("scope"))?,
                tags: opt_string_list(args, "tags")?,
                confidence: opt_f64(args, "confidence")?,
                ttl_days: opt_i64(args, "ttl_days")?,
                author: opt_str(args, "author")?.unwrap_or("").to_string(),
                links,
            };
            let experience = app.stores().experiences.write(input).await?;
            to_value(&experience)
        }
        TOOL_VERIFY_EXPERIENCE => {
            let id = arg_str(args, "id")?;
            let verdict = arg_str(args, "verdict")?;
            let note = opt_str(args, "note")?.unwrap_or("");
            let experience = app.stores().experiences.verify(id, verdict, note).await?;
            to_value(&experience)
        }
        TOOL_CREATE_METHOD => {
            let input = MethodInput {
                id: opt_str(args, "id")?.unwrap_or("").to_string(),
                name: arg_str(args, "name")?.to_string(),
                intent: opt_str(args, "intent")?.unwrap_or("").to_string(),
                version: opt_str(args, "version")?.unwrap_or("").to_string(),
                criteria: opt_str(args, "criteria")?.unwrap_or("").to_string(),
                tags: opt_string_list(args, "tags")?,
                scope: parse_scope(args.get("scope"))?,
                preconditions: opt_str(args, "preconditions")?.unwrap_or("").to_string(),
                resolve_when: opt_str(args, "resolve_when")?.unwrap_or("").to_string(),
                tools: opt_string_list(args, "tools")?,
                env: opt_string_list(args, "env")?,
                source_runs: opt_string_list(args, "source_runs")?,
            };
            let method = app.stores().methods.create(input).await?;
            to_value(&method)
        }
        TOOL_ADD_METHOD_NODE => {
            let method_id = arg_str(args, "method")?;
            let node = MethodNode {
                id: arg_str(args, "id")?.to_string(),
                title: opt_str(args, "title")?.unwrap_or("").to_string(),
                role: match opt_str(args, "role")? {
                    Some(role) => parse_role(role)?,
                    None => Role::Worker,
                },
                agent: opt_str(args, "agent")?.unwrap_or("").to_string(),
                does: opt_str(args, "does")?.unwrap_or("").to_string(),
                returns: opt_str(args, "returns")?.unwrap_or("").to_string(),
                check: opt_str(args, "check")?.unwrap_or("").to_string(),
                op: opt_str(args, "op")?.unwrap_or("").to_string(),
                resolve_when: opt_str(args, "resolve_when")?.unwrap_or("").to_string(),
                needs: opt_string_list(args, "needs")?,
                context: opt_string_list(args, "context")?,
            };
            let method = app.stores().methods.add_node(method_id, node).await?;
            to_value(&method)
        }
        TOOL_LINK_METHOD_NODES => {
            let method_id = arg_str(args, "method")?;
            let kind = parse_edge_kind(opt_str(args, "kind")?.unwrap_or("needs"))?;
            let method = app
                .stores()
                .methods
                .link(
                    method_id,
                    arg_str(args, "from")?,
                    arg_str(args, "to")?,
                    kind,
                )
                .await?;
            to_value(&method)
        }
        TOOL_UPDATE_METHOD_STATUS => {
            let method_id = arg_str(args, "method")?;
            let status = parse_method_status(arg_str(args, "status")?)?;
            let method = app.stores().methods.set_status(method_id, status).await?;
            to_value(&method)
        }
        _ => call_graph_write(app, tool, args).await,
    }
}

async fn call_graph_write(
    app: &App,
    tool: &str,
    args: &Map<String, Value>,
) -> Result<Value, OpError> {
    let graph = arg_str(args, "graph")?;
    let handle = app.handle(graph)?;
    match tool {
        TOOL_ADD_AGENT => {
            let agent = Agent {
                id: arg_str(args, "id")?.to_string(),
                role: parse_role(arg_str(args, "role")?)?,
                card_url: opt_str(args, "card_url")?.unwrap_or("").to_string(),
            };
            write_op(&handle, args, WriteOp::AddAgent { agent }).await
        }
        TOOL_ADD_NODE => {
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
                attempt: 0,
                attempt_session: String::new(),
                usage: Usage::default(),
            };
            write_op(
                &handle,
                args,
                WriteOp::AddNode {
                    node: Box::new(node),
                },
            )
            .await
        }
        TOOL_LINK_NODES => {
            let kind = parse_edge_kind(opt_str(args, "kind")?.unwrap_or("needs"))?;
            write_op(
                &handle,
                args,
                WriteOp::Link {
                    from: arg_str(args, "from")?.to_string(),
                    to: arg_str(args, "to")?.to_string(),
                    kind,
                },
            )
            .await
        }
        TOOL_WRITE_ENTRY => {
            let entry = Entry::new(
                arg_str(args, "id")?,
                arg_str(args, "owner")?,
                opt_str(args, "kind")?.unwrap_or(""),
                arg_str(args, "text")?,
            );
            write_op(&handle, args, WriteOp::AddContext { entry }).await
        }
        TOOL_CLAIM_NODE => {
            let node = arg_str(args, "node")?.to_string();
            write_op(&handle, args, WriteOp::Claim { node }).await
        }
        TOOL_SUBMIT_NODE => {
            let node = arg_str(args, "node")?.to_string();
            let result = arg_str(args, "result")?.to_string();
            let usage = parse_usage(args.get("usage"))?;
            write_op(
                &handle,
                args,
                WriteOp::Submit {
                    node,
                    result,
                    usage,
                    expected_attempt: None,
                },
            )
            .await
        }
        TOOL_FAIL_NODE => {
            let node = arg_str(args, "node")?.to_string();
            let note = opt_str(args, "note")?.unwrap_or("").to_string();
            let usage = parse_usage(args.get("usage"))?;
            write_op(
                &handle,
                args,
                WriteOp::Fail {
                    node,
                    note,
                    usage,
                    expected_attempt: None,
                },
            )
            .await
        }
        TOOL_CANCEL_NODE => {
            let node = arg_str(args, "node")?.to_string();
            let note = opt_str(args, "note")?.unwrap_or("").to_string();
            let usage = parse_usage(args.get("usage"))?;
            write_op(
                &handle,
                args,
                WriteOp::Cancel {
                    node,
                    note,
                    usage,
                    expected_attempt: None,
                },
            )
            .await
        }
        TOOL_RETRY_NODE => {
            let node = arg_str(args, "node")?.to_string();
            write_op(&handle, args, WriteOp::Retry { node }).await
        }
        TOOL_SUPERSEDE_NODE => {
            let node = arg_str(args, "node")?.to_string();
            let note = opt_str(args, "note")?.unwrap_or("").to_string();
            write_op(&handle, args, WriteOp::Supersede { node, note }).await
        }
        TOOL_REVISE_NODE => {
            let node = arg_str(args, "node")?.to_string();
            let replacement = args
                .get("replacement")
                .ok_or_else(|| OpError::BadArgs("缺少对象字段 replacement".to_string()))?;
            let replacement = node_from_value(replacement)?;
            write_op(
                &handle,
                args,
                WriteOp::Revise {
                    node,
                    replacement: Box::new(replacement),
                },
            )
            .await
        }
        TOOL_ACCEPT_GRAPH => write_op(&handle, args, WriteOp::Accept).await,
        TOOL_FINISH_GRAPH => write_op(&handle, args, WriteOp::Finish).await,
        other => Err(OpError::UnknownTool(other.to_string())),
    }
}

async fn write_op(
    handle: &GraphHandle,
    args: &Map<String, Value>,
    op: WriteOp,
) -> Result<Value, OpError> {
    let rev = arg_u64(args, "rev")?;
    let applied = handle.write(&Actor::system(), rev, op).await?;
    let mut value = json!({ "graph": handle.id(), "rev": applied.rev });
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
        "paused": view.paused,
        "running": view.running,
        "in_flight": view.in_flight,
        "last_error": view.last_error,
    })
}

fn method_summary(method: &crate::store::Method) -> Value {
    json!({
        "id": method.id,
        "name": method.name,
        "intent": method.intent,
        "version": method.version,
        "status": method.status.as_str(),
        "tags": method.tags,
        "signature": method.signature,
        "nodes": method.nodes.len(),
        "edges": method.edges.len(),
        "uses": method.uses,
        "success_rate": method.success_rate,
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
        attempt: 0,
        attempt_session: String::new(),
        usage: Usage::default(),
    })
}

fn parse_role(value: &str) -> Result<Role, OpError> {
    match value {
        "planner" => Ok(Role::Planner),
        "scout" => Ok(Role::Scout),
        "worker" => Ok(Role::Worker),
        "deliverer" => Ok(Role::Deliverer),
        "system" => Err(OpError::BadArgs(
            "图内智能体不能使用 system 角色".to_string(),
        )),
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

fn parse_method_status(value: &str) -> Result<MethodStatus, OpError> {
    MethodStatus::parse(value).ok_or_else(|| OpError::BadArgs(format!("未知方法状态：{value}")))
}

fn parse_scope(value: Option<&Value>) -> Result<Scope, OpError> {
    match value {
        None | Some(Value::Null) => Ok(Scope::default()),
        Some(Value::Object(map)) => {
            let field = |key: &str| -> Result<String, OpError> {
                match map.get(key) {
                    None | Some(Value::Null) => Ok(String::new()),
                    Some(Value::String(value)) => Ok(value.trim().to_string()),
                    Some(_) => Err(OpError::BadArgs(format!("scope.{key} 必须是字符串"))),
                }
            };
            Ok(Scope {
                os: field("os")?,
                runtime: field("runtime")?,
                tool: field("tool")?,
                version: field("version")?,
                note: field("note")?,
            })
        }
        Some(_) => Err(OpError::BadArgs("scope 必须是对象".to_string())),
    }
}

fn parse_links(value: Option<&Value>) -> Result<Vec<(String, String)>, OpError> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(values)) => {
            let mut links = Vec::new();
            for value in values {
                let map = value
                    .as_object()
                    .ok_or_else(|| OpError::BadArgs("links 的元素必须是对象".to_string()))?;
                let to = arg_str(map, "to")?.to_string();
                let relation = opt_str(map, "relation")?.unwrap_or("related").to_string();
                links.push((to, relation));
            }
            Ok(links)
        }
        Some(_) => Err(OpError::BadArgs("links 必须是对象数组".to_string())),
    }
}

fn to_value<T: Serialize>(value: &T) -> Result<Value, OpError> {
    serde_json::to_value(value)
        .map_err(|error| OpError::Graph(GraphError::Invalid(format!("序列化失败：{error}"))))
}
