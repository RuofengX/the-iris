//! 图核心与单图执行器（khala 里程碑 1、2）。
//!
//! - `model`：图的数据类型、校验、改图操作、单图上限与滚动日志、结束门槛与
//!   TOML 往返。
//! - `input`：节点输入材料（自身条目、直接上游与显式引用），按 token 上限裁剪。
//! - `executor`：单图执行器，算前沿、起节点任务、调 `Inference`、写回图，
//!   跟踪在飞任务并在关闭时取消收尾。
//!
//! 入口：
//!
//! - 建图与改图：[`Graph::new`]、[`Graph::apply`]（带 [`Actor`]、`rev` 与
//!   [`WriteOp`]），[`Graph::validate`]、[`Graph::to_toml`] / [`Graph::from_toml`]、
//!   [`Graph::load`] / [`Graph::save`]。所有写入（外部、节点工具、执行器）都
//!   经过 [`Graph::apply`]，单图上限与滚动日志也由它统一处理。
//! - 驱动执行：[`Executor::new`]、[`Executor::step`]、[`Executor::run`]、
//!   [`Executor::control`]（暂停、恢复、取消）。daemon 会话任务用
//!   `start_frontier` 与 `shutdown` 在消息循环里调度节点、关闭时取消在飞节点。
//! - daemon 改图走 [`Executor::write`]（带 `rev` 版本检查、单图上限与落盘）。

mod executor;
mod input;
mod model;

pub(crate) use executor::NodeOutcome;
pub use executor::{
    Control, Executor, ExecutorConfig, ModelFactory, Report, SaveFn, ToolsFactory, TryModelFactory,
    model_semaphore, no_save, no_tools, save_to_path,
};
pub use input::{NodeInput, build as build_node_input, estimate_tokens};
pub use model::{
    Actor, Agent, Applied, Criteria, Edge, EdgeKind, Entry, Graph, GraphError, GraphStatus,
    LogEntry, MAX_CONTEXTS, MAX_ID_LEN, MAX_LOG, MAX_NODES, Node, NodeStatus, Role, WriteOp,
    valid_id,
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
