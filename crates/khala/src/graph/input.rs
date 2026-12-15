//! 节点输入材料：把图里的目标、指令、自身条目与继承结果拼成一段文本，
//! 并按 token 上限裁剪。纯函数，不碰模型与文件。
//!
//! 继承只取直接上游（指向本节点的 `needs` 边）；显式引用（`joins` 边）
//! 可以取更远的节点，但不阻塞执行。两者都不做祖先闭包，避免上下文随图增长。

use super::model::{EdgeKind, Graph, GraphError, NodeStatus};

/// 估算一段文本的 token 数。
///
/// 简单估算：按 UTF-8 字节数除以 4 向上取整。英文约 4 字节一个 token；
/// 中文按 3 字节一个字算约 0.75 token 一个字。只用于预算裁剪，不追求准确。
pub fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

/// 交给节点模型的输入材料。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInput {
    /// 完整文本：目标、验收、节点指令、自身条目与继承结果，已按上限裁剪。
    pub text: String,
    /// 估算 token 数，保证不超过上限。
    pub tokens: usize,
    /// 是否有内容因上限被截断或丢弃。
    pub truncated: bool,
}

/// 为节点拼一份输入材料。
///
/// 优先级从高到低：目标与节点指令、自身条目、直接上游结果、显式引用结果。
/// 超出上限时保留前面的部分，截断当前段，丢弃后续段。
pub fn build(graph: &Graph, node_id: &str, max_tokens: usize) -> Result<NodeInput, GraphError> {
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

    let mut text = String::new();
    let mut truncated = false;
    for section in sections {
        let candidate = if text.is_empty() {
            section.clone()
        } else {
            format!("{text}\n\n{section}")
        };
        if estimate_tokens(&candidate) <= max_tokens {
            text = candidate;
            continue;
        }

        truncated = true;
        let separator = usize::from(!text.is_empty()) * 2;
        let max_bytes = max_tokens.saturating_mul(4);
        let remaining = max_bytes.saturating_sub(text.len() + separator);
        let cut = section.floor_char_boundary(remaining.min(section.len()));
        let piece = &section[..cut];
        if !piece.is_empty() {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(piece);
        }
        break;
    }

    Ok(NodeInput {
        tokens: estimate_tokens(&text),
        text,
        truncated,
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
            criteria: Default::default(),
            agents: vec![Agent {
                id: "w".into(),
                role: Role::Worker,
                model: "mock".into(),
                tools: Vec::new(),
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
            lessons: Vec::new(),
            log: Vec::new(),
        }
    }

    #[test]
    fn 直接上游继承与显式引用() {
        let graph = chain_graph();
        graph.validate().unwrap();

        // B 只继承直接上游 A。
        let b = build(&graph, "b", 10_000).unwrap();
        assert!(b.text.contains("根结果"));
        assert!(!b.text.contains("末端结果"));

        // C 继承直接上游 B，并通过 joins 显式引用更远的 A。
        let c = build(&graph, "c", 10_000).unwrap();
        assert!(c.text.contains("中间结果"), "直接上游");
        assert!(c.text.contains("根结果"), "显式引用的更远节点");
        assert!(!c.text.contains("下游结果"));

        // D 只继承直接上游 C，不取全祖先闭包（A 与 B 不出现）。
        let d = build(&graph, "d", 10_000).unwrap();
        assert!(d.text.contains("末端结果"));
        assert!(!d.text.contains("根结果"), "不做全祖先闭包");
        assert!(!d.text.contains("中间结果"), "不做全祖先闭包");
        assert!(!d.truncated);
    }

    #[test]
    fn token_上限裁剪() {
        let mut graph = chain_graph();
        // 给 C 加一条短的自有条目，把 B 的结果换成长文本。
        let entry = crate::graph::model::Entry::new("e1", "c", "note", "短条目内容");
        graph.contexts.push(entry);
        graph.nodes[2].context.push("e1".into());
        let long = format!("{}上游结尾标记", "上游内容".repeat(200));
        graph.nodes[1].result = Some(long);
        graph.validate().unwrap();

        let capped = build(&graph, "c", 120).unwrap();
        assert!(capped.tokens <= 120, "实得 {}", capped.tokens);
        assert_eq!(capped.tokens, estimate_tokens(&capped.text));
        assert!(capped.truncated);
        assert!(capped.text.starts_with("目标："), "高优先级头部保留");
        assert!(capped.text.contains("短条目内容"), "自身条目保留");
        assert!(!capped.text.contains("上游结尾标记"), "超限部分截掉");

        // 上限为 0 时什么都不留。
        let empty = build(&graph, "c", 0).unwrap();
        assert_eq!(empty.tokens, 0);
        assert!(empty.text.is_empty());
        assert!(empty.truncated);
    }
}
