//! 图核心与单图执行器。
//!
//! - `model`：图的数据类型、校验、改图操作与写规则。
//! - `input`：节点输入材料（目标、验收、指令、自身条目、直接上游与显式引用），
//!   不截断。
//! - `executor`：单图执行器，算前沿、按每次尝试登记节点作用域并派发 A2A 任务、
//!   把结果写回图，跟踪在飞任务并在取消时发 `CancelTask` 后收尾。
//!
//! 入口：
//!
//! - 建图与改图：[`Graph::new`]、[`Graph::apply`]（带 [`Actor`]、`rev` 与
//!   [`WriteOp`]）、[`Graph::validate`]。所有写入（外部、节点工具、执行器）都
//!   经过 [`Graph::apply`]。
//! - 驱动执行：[`Executor::new`]、[`Executor::start_frontier`]、
//!   [`Executor::finish_node`]、[`Executor::shutdown`]（daemon 会话任务在消息
//!   循环里调度节点、关闭时取消在飞节点）。
//! - daemon 改图走 [`Executor::write`]（带 `rev` 版本检查与落盘）。

mod executor;
mod input;
mod model;

pub(crate) use executor::NodeOutcome;
pub use executor::{
    AttemptBinder, AttemptGrant, AttemptScope, DispatchOutcome, Executor, NodeDispatcher, NodeTask,
    Report,
};
pub use input::build as build_node_input;
pub use model::{
    Actor, Agent, Applied, Criteria, Edge, EdgeKind, Entry, Graph, GraphError, GraphStatus,
    LogEntry, Node, NodeStatus, Role, WriteOp,
};

/// 累加用量。
///
/// rig 0.47 的 `Usage +=` 会把未报告用量的一轮标成 `incomplete`（rig 0.46 没有这个
/// 语义）。为保持 khala 原有累计行为，未报告用量的轮次不改变累计值。
pub(crate) fn add_usage(
    total: &mut rig_core::completion::Usage,
    usage: rig_core::completion::Usage,
) {
    if usage.is_reported() {
        *total += usage;
    }
}

/// Kahn 拓扑排序：返回访问到的节点下标序列；有环时环上的节点不出现。
///
/// 图与图谱都只按 id 索引节点，所以入参就是节点 id 序列与边序列。
pub(crate) fn topo_sort<'a>(
    node_ids: impl Iterator<Item = &'a str>,
    edges: impl Iterator<Item = (&'a str, &'a str)>,
) -> Vec<usize> {
    use std::collections::{HashMap, VecDeque};

    let ids: Vec<&str> = node_ids.collect();
    let index: HashMap<&str, usize> = ids
        .iter()
        .enumerate()
        .map(|(position, id)| (*id, position))
        .collect();
    let mut indegree = vec![0usize; ids.len()];
    let mut out: Vec<Vec<usize>> = vec![Vec::new(); ids.len()];
    for (from, to) in edges {
        if let (Some(&from), Some(&to)) = (index.get(from), index.get(to)) {
            out[from].push(to);
            indegree[to] += 1;
        }
    }
    let mut queue: VecDeque<usize> = (0..ids.len())
        .filter(|&position| indegree[position] == 0)
        .collect();
    let mut order = Vec::with_capacity(ids.len());
    while let Some(position) = queue.pop_front() {
        order.push(position);
        for &next in &out[position] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                queue.push_back(next);
            }
        }
    }
    order
}
