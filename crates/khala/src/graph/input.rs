//! 节点输入材料：把图里的目标、验收、节点指令、自身条目与继承结果拼成一段文本。
//!
//! 不按 token 预算裁剪、不截断：任务要求不设推理/上下文硬上限，完整材料交给
//! infer 侧处理。继承只取直接上游（指向本节点的 `needs` 边）；显式引用（`joins`
//! 边）可以取更远的节点，但不阻塞执行。两者都不做祖先闭包，避免上下文随图增长。

use super::model::{EdgeKind, Graph, GraphError, NodeStatus};

/// 交给节点模型的输入材料。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInput {
    /// 完整文本：目标、验收、节点指令、自身条目与继承结果。
    pub text: String,
}

/// 为节点拼一份输入材料。
///
/// 顺序：目标与验收、节点指令、自身条目、直接上游结果、显式引用结果。
/// 完整保留，不做任何截断。
pub fn build(graph: &Graph, node_id: &str) -> Result<NodeInput, GraphError> {
    let node = graph
        .node(node_id)
        .ok_or_else(|| GraphError::UnknownNode(node_id.to_string()))?;

    let mut sections: Vec<String> = Vec::new();

    let mut header = format!(
        "目标：\n{}\n\n验收标准：\n{}\n\n节点 {}：{}\n",
        graph.goal, graph.criteria.text, node.id, node.title
    );
    if !node.payload.trim().is_empty() {
        header.push('\n');
        header.push_str(&node.payload);
        header.push('\n');
    }
    sections.push(header);

    let mut own = String::new();
    for id in &node.context {
        let Some(entry) = graph.contexts.iter().find(|entry| &entry.id == id) else {
            continue;
        };
        own.push_str(&format!(
            "\n条目 {}（{}）：\n{}\n",
            entry.id, entry.kind, entry.text
        ));
    }
    if !own.is_empty() {
        sections.push(format!("## 自身条目{own}"));
    }

    let direct = collect_inputs(graph, node_id, EdgeKind::Needs);
    if !direct.is_empty() {
        sections.push(format!("## 直接上游结果\n{}", direct.join("\n")));
    }

    let explicit = collect_inputs(graph, node_id, EdgeKind::Joins);
    if !explicit.is_empty() {
        sections.push(format!("## 显式引用结果\n{}", explicit.join("\n")));
    }

    Ok(NodeInput {
        text: sections.join("\n\n"),
    })
}

/// 收集指向本节点的某一类边的上游结果。只取已经 `done` 且有结果的上游。
fn collect_inputs(graph: &Graph, node_id: &str, kind: EdgeKind) -> Vec<String> {
    let mut parts = Vec::new();
    for edge in &graph.edges {
        if edge.to != node_id || edge.kind != kind {
            continue;
        }
        let Some(source) = graph.node(&edge.from) else {
            continue;
        };
        if source.status != NodeStatus::Done {
            continue;
        }
        let Some(result) = &source.result else {
            continue;
        };
        if result.trim().is_empty() {
            continue;
        }
        parts.push(format!("[{}] {}\n{}", source.id, source.title, result));
    }
    parts
}

#[cfg(test)]
mod tests {
    use rig_core::completion::Usage;

    use super::*;
    use crate::graph::model::{Agent, Edge, Node, Role};

    fn done_node(id: &str, result: &str, needs: &[&str]) -> Node {
        Node {
            id: id.into(),
            title: format!("标题{id}"),
            agent: "w".into(),
            payload: format!("指令{id}"),
            needs: needs.iter().map(|need| (*need).to_string()).collect(),
            context: Vec::new(),
            status: NodeStatus::Done,
            result: Some(result.into()),
            note: None,
            attempt: 0,
            attempt_session: String::new(),
            usage: Usage::default(),
        }
    }

    /// A -> B -> C -> D 的 needs 链，另有 A -> C 的 joins 显式引用。
    fn chain_graph() -> Graph {
        Graph {
            id: "g".into(),
            goal: "目标".into(),
            status: Default::default(),
            rev: 0,
            seq: 0,
            attempt_seq: 0,
            criteria: Default::default(),
            agents: vec![Agent {
                id: "w".into(),
                role: Role::Worker,
                card_url: String::new(),
            }],
            nodes: vec![
                done_node("a", "根结果", &[]),
                done_node("b", "中间结果", &["a"]),
                done_node("c", "末端结果", &["b"]),
                done_node("d", "下游结果", &["c"]),
            ],
            edges: vec![
                Edge {
                    from: "a".into(),
                    to: "b".into(),
                    kind: EdgeKind::Needs,
                },
                Edge {
                    from: "b".into(),
                    to: "c".into(),
                    kind: EdgeKind::Needs,
                },
                Edge {
                    from: "a".into(),
                    to: "c".into(),
                    kind: EdgeKind::Joins,
                },
                Edge {
                    from: "c".into(),
                    to: "d".into(),
                    kind: EdgeKind::Needs,
                },
            ],
            contexts: Vec::new(),
            method_id: String::new(),
            method_version: String::new(),
            log: Vec::new(),
        }
    }

    #[test]
    fn 直接上游继承与显式引用() {
        let graph = chain_graph();
        graph.validate().unwrap();

        let b = build(&graph, "b").unwrap();
        assert!(b.text.contains("根结果"));
        assert!(!b.text.contains("末端结果"));

        let c = build(&graph, "c").unwrap();
        assert!(c.text.contains("中间结果"), "直接上游");
        assert!(c.text.contains("根结果"), "显式引用的更远节点");
        assert!(!c.text.contains("下游结果"));

        let d = build(&graph, "d").unwrap();
        assert!(d.text.contains("末端结果"));
        assert!(!d.text.contains("根结果"), "不做全祖先闭包");
        assert!(!d.text.contains("中间结果"), "不做全祖先闭包");
    }

    #[test]
    fn 不截断长材料() {
        let mut graph = chain_graph();
        let entry = crate::graph::model::Entry::new("e1", "c", "note", "短条目内容");
        graph.contexts.push(entry);
        graph.nodes[2].context.push("e1".into());
        let long = format!("{}上游结尾标记", "上游内容".repeat(20_000));
        graph.nodes[1].result = Some(long.clone());
        graph.validate().unwrap();

        let built = build(&graph, "c").unwrap();
        assert!(built.text.starts_with("目标："));
        assert!(built.text.contains("短条目内容"));
        assert!(built.text.contains("上游结尾标记"), "长上游不被截断");
        assert!(built.text.contains(&long));
    }
}
