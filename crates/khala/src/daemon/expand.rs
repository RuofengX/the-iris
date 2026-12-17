//! 方法模板展开成运行图：把方法图节点契约转换成可执行的运行图节点与依赖。
//!
//! 展开只追加节点、智能体与服务边，不改方法模板，也不删除运行图里已有的节点。
//! 映射规则：
//!
//! - 节点 id、标题、`needs`、`context` 直接落到运行图节点；`context` 引用的
//!   条目必须已在运行图里存在（运行图条目不可变，模板不替它造内容）。
//! - 方法节点的 `does`/`returns`/`check`/`op`/`resolve_when` 拼进节点 `payload`
//!   （运行图节点没有独立契约字段，payload 就是交给 infer 的指令）。
//! - 方法节点 `role` 决定运行图智能体角色；`agent` 为空时用角色名作智能体 id，
//!   像是卡片路径/URL（以 `/` 开头或含 `://`）时作为 `card_url`、角色名仍作 id，
//!   其余作为智能体 id。
//! - 方法边按类型保留：`needs` 由 `AddNode` 自动生成，`joins` 用 `Link` 追加。
//! - 已有且与模板生成内容一致的节点跳过（重复展开幂等）；同 id 但内容不同返回
//!   `duplicate_node`。已有智能体 id 的角色或卡片引用冲突返回 `invalid`。
//! - 展开前先按方法存储的既有拒绝规则重校验模板：节点重名、依赖缺失、边端点
//!   缺失、needs 与边不一致、成环都直接拒绝（`invalid`/`unknown_node`/`cycle`）。

use std::collections::{HashMap, HashSet};

use rig_core::completion::Usage;

use crate::graph::{
    Agent, EdgeKind, Graph, GraphError, Node, NodeStatus, Role, WriteOp, topo_sort,
};
use crate::store::{Method, MethodNode};

use super::error::OpError;

/// 展开计划：按顺序应用的写操作，以及新增/跳过的节点 id。
#[derive(Debug)]
pub(crate) struct ExpansionPlan {
    /// 要依次应用的写操作（智能体 → 节点 → joins 边）。
    pub ops: Vec<WriteOp>,
    /// 本次会新建的节点 id（拓扑序）。
    pub added: Vec<String>,
    /// 已存在且内容一致而跳过的节点 id。
    pub skipped: Vec<String>,
}

/// 校验方法图本身的一致性；错误码沿用运行图既有规则。
pub(crate) fn validate_method(method: &Method) -> Result<(), OpError> {
    let mut ids = HashSet::new();
    for node in &method.nodes {
        if node.id.trim().is_empty() {
            return Err(invalid("方法节点 id 不能为空"));
        }
        if !ids.insert(node.id.as_str()) {
            return Err(invalid(format!("方法节点 id 重复：{}", node.id)));
        }
        if node.role == Role::System {
            return Err(invalid(format!(
                "方法节点 {} 不能使用 system 角色",
                node.id
            )));
        }
    }

    let mut pairs = HashSet::new();
    let mut needs_edges = HashSet::new();
    for edge in &method.edges {
        if !ids.contains(edge.from.as_str()) {
            return Err(OpError::Graph(GraphError::UnknownNode(edge.from.clone())));
        }
        if !ids.contains(edge.to.as_str()) {
            return Err(OpError::Graph(GraphError::UnknownNode(edge.to.clone())));
        }
        if edge.from == edge.to {
            return Err(OpError::Graph(GraphError::Cycle(format!(
                "{} -> {}",
                edge.from, edge.to
            ))));
        }
        if !pairs.insert((edge.from.as_str(), edge.to.as_str())) {
            return Err(OpError::Graph(GraphError::DuplicateEdge {
                from: edge.from.clone(),
                to: edge.to.clone(),
            }));
        }
        if edge.kind == EdgeKind::Needs {
            needs_edges.insert((edge.from.as_str(), edge.to.as_str()));
        }
    }

    for node in &method.nodes {
        let mut needs = HashSet::new();
        for need in &node.needs {
            if need == &node.id {
                return Err(OpError::Graph(GraphError::Cycle(format!(
                    "{} -> {}",
                    node.id, node.id
                ))));
            }
            if !ids.contains(need.as_str()) {
                return Err(OpError::Graph(GraphError::UnknownNode(need.clone())));
            }
            if !needs.insert(need.as_str()) {
                return Err(invalid(format!(
                    "方法节点 {} 的 needs 有重复：{need}",
                    node.id
                )));
            }
            if !needs_edges.contains(&(need.as_str(), node.id.as_str())) {
                return Err(invalid(format!(
                    "方法节点 {} 的 needs 缺少对应边：{need}",
                    node.id
                )));
            }
        }
        for (from, to) in &needs_edges {
            if *to == node.id && !node.needs.iter().any(|need| need == from) {
                return Err(invalid(format!(
                    "方法节点 {} 的 needs 与边不一致：{from}",
                    node.id
                )));
            }
        }
        let mut context = HashSet::new();
        for entry in &node.context {
            if !context.insert(entry.as_str()) {
                return Err(invalid(format!(
                    "方法节点 {} 的 context 有重复：{entry}",
                    node.id
                )));
            }
        }
    }

    let visited = topo_sort(
        method.nodes.iter().map(|node| node.id.as_str()),
        method
            .edges
            .iter()
            .map(|edge| (edge.from.as_str(), edge.to.as_str())),
    );
    if visited.len() != method.nodes.len() {
        return Err(OpError::Graph(GraphError::Cycle(
            "方法图中有环".to_string(),
        )));
    }
    Ok(())
}

/// 把方法模板展开到运行图上的计划。
///
/// 只读 `graph`，不修改它；调用方按顺序应用返回的写操作。
pub(crate) fn plan(graph: &Graph, method: &Method) -> Result<ExpansionPlan, OpError> {
    validate_method(method)?;

    let mut desired_agents: Vec<(String, Role, String)> = Vec::new();
    let mut agent_index: HashMap<String, usize> = HashMap::new();
    let mut desired_nodes: HashMap<String, Node> = HashMap::new();

    for node in &method.nodes {
        for entry in &node.context {
            if !graph.contexts.iter().any(|existing| &existing.id == entry) {
                return Err(OpError::Graph(GraphError::UnknownEntry(entry.clone())));
            }
        }

        let (agent_id, card_url) = desired_agent(node);
        if let Some(&index) = agent_index.get(&agent_id) {
            let (_, role, existing_card) = &desired_agents[index];
            if *role != node.role {
                return Err(invalid(format!(
                    "方法节点 {} 与同一智能体 {agent_id} 的角色不一致",
                    node.id
                )));
            }
            if existing_card != &card_url {
                return Err(invalid(format!(
                    "方法节点 {} 与同一智能体 {agent_id} 的卡片引用不一致",
                    node.id
                )));
            }
        } else {
            if let Some(existing) = graph.agent(&agent_id) {
                if existing.role != node.role {
                    return Err(invalid(format!(
                        "运行图智能体 {agent_id} 的角色 {} 与方法节点 {} 的角色 {} 不一致",
                        existing.role, node.id, node.role
                    )));
                }
                if !card_url.is_empty() && existing.card_url != card_url {
                    return Err(invalid(format!(
                        "运行图智能体 {agent_id} 的卡片地址与方法节点 {} 不一致",
                        node.id
                    )));
                }
            }
            agent_index.insert(agent_id.clone(), desired_agents.len());
            desired_agents.push((agent_id.clone(), node.role, card_url));
        }

        let desired = Node {
            id: node.id.clone(),
            title: node.title.clone(),
            agent: agent_id,
            payload: node_payload(node),
            needs: node.needs.clone(),
            context: node.context.clone(),
            status: NodeStatus::Pending,
            result: None,
            note: None,
            attempt: 0,
            attempt_session: String::new(),
            usage: Usage::default(),
        };
        desired_nodes.insert(node.id.clone(), desired);
    }

    let mut ops = Vec::new();
    for (id, role, card_url) in desired_agents {
        if graph.agent(&id).is_none() {
            ops.push(WriteOp::AddAgent {
                agent: Agent { id, role, card_url },
            });
        }
    }

    let visited = topo_sort(
        method.nodes.iter().map(|node| node.id.as_str()),
        method
            .edges
            .iter()
            .map(|edge| (edge.from.as_str(), edge.to.as_str())),
    );
    let mut added = Vec::new();
    let mut skipped = Vec::new();
    for index in visited {
        let method_node = &method.nodes[index];
        let desired = desired_nodes
            .get(&method_node.id)
            .expect("方法节点应当已映射");
        if let Some(existing) = graph.node(&desired.id) {
            if !node_matches(existing, desired) {
                return Err(OpError::Graph(GraphError::DuplicateNode(
                    desired.id.clone(),
                )));
            }
            skipped.push(desired.id.clone());
        } else {
            added.push(desired.id.clone());
            ops.push(WriteOp::AddNode {
                node: Box::new(desired.clone()),
            });
        }
    }

    for edge in &method.edges {
        if edge.kind != EdgeKind::Joins {
            continue;
        }
        match graph
            .edges
            .iter()
            .find(|existing| existing.from == edge.from && existing.to == edge.to)
        {
            Some(existing) if existing.kind == edge.kind => {}
            Some(_) => {
                return Err(OpError::Graph(GraphError::DuplicateEdge {
                    from: edge.from.clone(),
                    to: edge.to.clone(),
                }));
            }
            None => ops.push(WriteOp::Link {
                from: edge.from.clone(),
                to: edge.to.clone(),
                kind: edge.kind,
            }),
        }
    }

    Ok(ExpansionPlan {
        ops,
        added,
        skipped,
    })
}

/// 方法节点的智能体引用映射成运行图智能体的 `(id, card_url)`。
fn desired_agent(node: &MethodNode) -> (String, String) {
    let reference = node.agent.trim();
    if reference.is_empty() {
        (node.role.as_str().to_string(), String::new())
    } else if reference.starts_with('/') || reference.contains("://") {
        (node.role.as_str().to_string(), reference.to_string())
    } else {
        (reference.to_string(), String::new())
    }
}

/// 把方法节点契约拼成运行图节点指令（`payload`）。
fn node_payload(node: &MethodNode) -> String {
    let mut parts = Vec::new();
    let mut push = |label: &str, value: &str| {
        let value = value.trim();
        if !value.is_empty() {
            parts.push(format!("{label}：\n{value}"));
        }
    };
    push("做什么", &node.does);
    push("返回", &node.returns);
    push("检查", &node.check);
    push("操作", &node.op);
    push("未决时何时解决", &node.resolve_when);
    parts.join("\n\n")
}

/// 已有节点是不是由同一方法节点展开而来（忽略执行进度字段）。
fn node_matches(existing: &Node, desired: &Node) -> bool {
    existing.title == desired.title
        && existing.agent == desired.agent
        && existing.payload == desired.payload
        && existing.needs == desired.needs
        && existing.context == desired.context
}

fn invalid(message: impl Into<String>) -> OpError {
    OpError::Graph(GraphError::Invalid(message.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{Entry, Graph};
    use crate::store::{MethodEdge, MethodNode};

    fn method_with(nodes: Vec<MethodNode>, edges: Vec<MethodEdge>) -> Method {
        Method {
            id: "m1".to_string(),
            name: "调查".to_string(),
            version: "1".to_string(),
            status: crate::store::MethodStatus::Active,
            nodes,
            edges,
            ..Method::default()
        }
    }

    fn node(id: &str, role: Role, needs: &[&str]) -> MethodNode {
        MethodNode {
            id: id.to_string(),
            role,
            needs: needs.iter().map(|need| (*need).to_string()).collect(),
            ..MethodNode::default()
        }
    }

    #[test]
    fn 展开把契约落到运行图节点与边() {
        let mut a = node("a", Role::Worker, &[]);
        a.title = "收集".to_string();
        a.does = "看日志".to_string();
        a.returns = "问题清单".to_string();
        a.check = "日志已读完".to_string();
        a.op = "generate".to_string();
        a.resolve_when = "拿到日志".to_string();
        let mut b = node("b", Role::Scout, &["a"]);
        b.agent = "/agents/scout".to_string();
        let method = method_with(
            vec![a, b],
            vec![MethodEdge {
                from: "a".to_string(),
                to: "b".to_string(),
                kind: EdgeKind::Needs,
            }],
        );
        let graph = Graph::new("g", "目标", "验收");
        let planned = plan(&graph, &method).unwrap();
        assert_eq!(planned.added, vec!["a".to_string(), "b".to_string()]);
        assert!(planned.skipped.is_empty());
        assert!(matches!(&planned.ops[0], WriteOp::AddAgent { .. }));
        let added_nodes: Vec<&Node> = planned
            .ops
            .iter()
            .filter_map(|op| match op {
                WriteOp::AddNode { node } => Some(node.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(added_nodes.len(), 2);
        let a_node = added_nodes[0];
        assert_eq!(a_node.title, "收集");
        assert_eq!(a_node.agent, "worker");
        for text in ["看日志", "问题清单", "日志已读完", "generate", "拿到日志"] {
            assert!(a_node.payload.contains(text), "payload 缺少 {text}");
        }
        let b_node = added_nodes[1];
        assert_eq!(b_node.needs, vec!["a".to_string()]);
        assert_eq!(b_node.agent, "scout");
        let agents: Vec<&Agent> = planned
            .ops
            .iter()
            .filter_map(|op| match op {
                WriteOp::AddAgent { agent } => Some(agent),
                _ => None,
            })
            .collect();
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0].id, "worker");
        assert_eq!(agents[0].card_url, "");
        assert_eq!(agents[1].id, "scout");
        assert_eq!(agents[1].card_url, "/agents/scout");
    }

    #[test]
    fn 展开拒绝成环与依赖缺失() {
        let cycle = method_with(
            vec![
                node("a", Role::Worker, &["b"]),
                node("b", Role::Worker, &["a"]),
            ],
            vec![
                MethodEdge {
                    from: "a".to_string(),
                    to: "b".to_string(),
                    kind: EdgeKind::Needs,
                },
                MethodEdge {
                    from: "b".to_string(),
                    to: "a".to_string(),
                    kind: EdgeKind::Needs,
                },
            ],
        );
        let error = plan(&Graph::new("g", "", ""), &cycle).unwrap_err();
        assert_eq!(error.code(), "cycle");

        let missing = method_with(vec![node("a", Role::Worker, &["ghost"])], vec![]);
        let error = plan(&Graph::new("g", "", ""), &missing).unwrap_err();
        assert_eq!(error.code(), "unknown_node");

        // 边端点缺失。
        let missing_edge = method_with(
            vec![node("a", Role::Worker, &[])],
            vec![MethodEdge {
                from: "a".to_string(),
                to: "ghost".to_string(),
                kind: EdgeKind::Needs,
            }],
        );
        let error = plan(&Graph::new("g", "", ""), &missing_edge).unwrap_err();
        assert_eq!(error.code(), "unknown_node");

        // needs 与边不一致。
        let mismatch = method_with(vec![node("a", Role::Worker, &[])], vec![]);
        let mut mismatch = mismatch;
        mismatch.nodes[0].needs = vec!["a".to_string()];
        let error = plan(&Graph::new("g", "", ""), &mismatch).unwrap_err();
        assert_eq!(error.code(), "cycle");
    }

    #[test]
    fn 展开拒绝缺失上下文与冲突节点并幂等跳过() {
        let mut a = node("a", Role::Worker, &[]);
        a.context = vec!["e1".to_string()];
        let method = method_with(vec![a], vec![]);
        let error = plan(&Graph::new("g", "", ""), &method).unwrap_err();
        assert_eq!(error.code(), "unknown_entry");

        let mut graph = Graph::new("g", "", "");
        graph
            .contexts
            .push(Entry::new("e1", "goal", "note", "材料"));
        let first = plan(&graph, &method).unwrap();
        assert_eq!(first.added, vec!["a".to_string()]);

        // 把第一次计划的结果手工应用到一个图上，再展开一次：应全部跳过。
        let mut applied = graph.clone();
        for op in first.ops {
            let rev = applied.rev;
            applied
                .apply(&crate::graph::Actor::system(), rev, op)
                .unwrap();
        }
        let second = plan(&applied, &method).unwrap();
        assert!(second.ops.is_empty());
        assert_eq!(second.skipped, vec!["a".to_string()]);
        assert!(second.added.is_empty());

        // 同 id 但内容不同：拒绝 duplicate_node。
        let mut changed = method.clone();
        changed.nodes[0].does = "换了一个任务".to_string();
        let error = plan(&applied, &changed).unwrap_err();
        assert_eq!(error.code(), "duplicate_node");
    }

    #[test]
    fn 展开跳过已有智能体并拒绝角色冲突() {
        let method = method_with(vec![node("a", Role::Planner, &[])], vec![]);
        let mut graph = Graph::new("g", "", "");
        let rev = graph.rev;
        graph
            .apply(
                &crate::graph::Actor::system(),
                rev,
                WriteOp::AddAgent {
                    agent: Agent {
                        id: "planner".to_string(),
                        role: Role::Planner,
                        card_url: "/agents/planner".to_string(),
                    },
                },
            )
            .unwrap();
        let planned = plan(&graph, &method).unwrap();
        assert!(
            planned
                .ops
                .iter()
                .all(|op| !matches!(op, WriteOp::AddAgent { .. })),
            "已有智能体不应重复添加"
        );

        let conflict = method_with(vec![node("a", Role::Worker, &[])], vec![]);
        let mut graph = Graph::new("g", "", "");
        let rev = graph.rev;
        graph
            .apply(
                &crate::graph::Actor::system(),
                rev,
                WriteOp::AddAgent {
                    agent: Agent {
                        id: "worker".to_string(),
                        role: Role::Scout,
                        card_url: String::new(),
                    },
                },
            )
            .unwrap();
        let error = plan(&graph, &conflict).unwrap_err();
        assert_eq!(error.code(), "invalid");
    }
}
