//! 单图执行器：算前沿、起节点任务、把节点推理经 A2A 派发出去、把结果写回图。
//!
//! # 结构
//!
//! 执行器持有图，节点任务不直接碰图。任务只拿节点、智能体、拼好的输入材料与
//! 派发器/作用域绑定器；跑完后通过消息通道把结果交回执行器，由执行器统一写图
//! 并落盘。这样节点任务不会重入图锁。daemon 的每图会话任务持有通道接收端，
//! 在 `select!` 里同时处理外部请求与节点结果。
//!
//! # 节点执行与取消
//!
//! 一次节点尝试就是一个 A2A 任务：`NodeDispatcher` 负责拿 AgentCard、发消息、把
//! 流/任务结果映射成 [`DispatchOutcome`]；收到 [`Cancel`] 时显式向远端发
//! `CancelTask`（由生产派发器实现）。执行器不设步数、深度、上下文窗口、token
//! 预算、并发上限或任务超时，只做取消。
//!
//! 每次尝试先由 [`AttemptBinder`] 登记 `(graph, node, attempt)` 作用域与节点 MCP
//! 凭据，结束后撤销；节点作用域凭据只能写回本次尝试自己的节点结果。
//!
//! # 落盘
//!
//! 每次改图后把图快照写进图谱库；保存失败会回滚内存图，不让内存领先存储。
//! 节点结果写回遇 `InvalidTransition`（已被外部取消/取代）或 `AttemptMismatch`
//! 按幂等跳过并记日志。

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::FutureExt;
use rig_core::completion::Usage;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::store::GraphStore;
use crate::util::random_hex;
use core::infer::Cancel;

use super::add_usage;
use super::input;
use super::model::{Actor, Agent, Applied, Graph, GraphError, Node, NodeStatus, Role, WriteOp};

/// 一次节点尝试的 A2A 派发请求。
pub struct NodeTask {
    /// 图 id。
    pub graph_id: String,
    /// 节点。
    pub node: Node,
    /// 节点绑定的智能体。
    pub agent: Agent,
    /// 本次尝试编号（图内递增）。
    pub attempt: u64,
    /// 拼好的节点输入材料（不截断）。
    pub input: String,
    /// 取消句柄；派发器必须在等待期间监听它并发 `CancelTask`。
    pub cancel: Cancel,
    /// 节点作用域 MCP 端点描述（放进 A2A metadata）。
    pub endpoint: serde_json::Value,
    /// 本次尝试的凭据令牌。
    pub token: String,
}

/// 一次尝试的派发结果。
#[derive(Debug, Clone)]
pub enum DispatchOutcome {
    /// 节点完成，带结果文本与用量。
    Done {
        /// 结果文本。
        result: String,
        /// 模型用量（可选，A2A 未提供时为空）。
        usage: Usage,
    },
    /// 被取消。
    Cancelled {
        /// 已知用量。
        usage: Usage,
    },
    /// 已请求取消，但远端没有确认任务已停（"CancelTask" 失败、没回应或返回
    /// 别的状态）。任务可能还在远端跑，节点落 `failed` 并保留说明。
    CancelUnconfirmed {
        /// 未能确认的说明。
        note: String,
        /// 已知用量。
        usage: Usage,
    },
    /// 失败。
    Failed {
        /// 失败说明。
        note: String,
        /// 已知用量。
        usage: Usage,
    },
}

impl DispatchOutcome {
    fn usage(&self) -> Usage {
        match self {
            Self::Done { usage, .. }
            | Self::Cancelled { usage }
            | Self::CancelUnconfirmed { usage, .. }
            | Self::Failed { usage, .. } => *usage,
        }
    }
}

/// 节点派发器：把一次节点尝试交给 infer（A2A）。
///
/// 生产实现用 `a2a-client-lf` 发消息/流、监听取消并显式 `CancelTask`；测试注入
/// 假的派发器，不依赖真实网络。
pub type NodeDispatcher =
    Arc<dyn Fn(NodeTask) -> Pin<Box<dyn Future<Output = DispatchOutcome> + Send>> + Send + Sync>;

/// 节点尝试作用域。
#[derive(Debug, Clone)]
pub struct AttemptScope {
    /// 图 id。
    pub graph_id: String,
    /// 节点 id。
    pub node_id: String,
    /// 智能体 id。
    pub agent_id: String,
    /// 智能体角色。
    pub role: Role,
    /// 尝试编号。
    pub attempt: u64,
    /// 本次尝试的取消句柄；节点作用域工具主动取消时置位。
    pub cancel: Cancel,
}

/// 一次节点尝试的凭据与端点。
#[derive(Debug, Clone)]
pub struct AttemptGrant {
    /// 本次尝试的凭据令牌。
    pub token: String,
    /// 节点作用域 MCP 端点描述，原样放进 A2A metadata 的 `khala.node_mcp`。
    pub endpoint: serde_json::Value,
}

/// 节点尝试作用域绑定器：登记/撤销 `(graph, node, attempt)` 凭据与节点 MCP 端点。
pub trait AttemptBinder: Send + Sync {
    /// 把本次尝试序号与随机会话 id 持久化到图状态（节点写入屏障用）。
    fn record_attempt(
        &self,
        graph_id: String,
        node_id: String,
        attempt: u64,
        context_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;
    /// 该绑定器是否把尝试持久化到图（决定写回是否带 `expected_attempt`）。
    fn persists_attempts(&self) -> bool;
    /// 登记一次尝试并返回凭据与端点。
    fn begin(&self, scope: &AttemptScope) -> Result<AttemptGrant, String>;
    /// 结束一次尝试，撤销令牌并关闭端点。
    fn finish(&self, token: &str);
    /// 兜底撤销一个节点上的全部活动尝试（任务被 abort 时）。
    fn finish_node(&self, graph_id: &str, node_id: &str);
}

/// 一次 `step` 或 `run` 的结果汇总。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    /// 本轮启动过的节点 id，按启动顺序。
    pub started: Vec<String>,
    /// 完成的节点 id，按完成顺序。
    pub done: Vec<String>,
    /// 最终失败的节点 id。
    pub failed: Vec<String>,
    /// 被取消的节点 id。
    pub cancelled: Vec<String>,
    /// 本轮累计用量。
    pub usage: Usage,
}

/// 单图执行器。
pub struct Executor {
    graph: Graph,
    store: GraphStore,
    dispatch: NodeDispatcher,
    retries: usize,
    attempts: Arc<dyn AttemptBinder>,
    /// 在飞节点任务句柄：节点 id 到任务与取消句柄。
    tasks: HashMap<String, TaskHandle>,
    /// 图内递增的尝试编号。
    attempt_counter: Arc<AtomicU64>,
}

struct TaskHandle {
    cancel: Cancel,
    join: JoinHandle<()>,
}

impl Executor {
    /// 用图、图谱库、A2A 派发器、重试次数与作用域绑定器建执行器。
    pub fn new(
        graph: Graph,
        store: GraphStore,
        dispatch: NodeDispatcher,
        retries: usize,
        attempts: Arc<dyn AttemptBinder>,
    ) -> Self {
        // 尝试序号持久化在图里；重启后从已有最大值继续，不重计。
        let attempt_seq = graph.attempt_seq;
        Self {
            graph,
            store,
            dispatch,
            retries,
            attempts,
            tasks: HashMap::new(),
            attempt_counter: Arc::new(AtomicU64::new(attempt_seq)),
        }
    }

    /// 当前图，只读。
    pub fn graph(&self) -> &Graph {
        &self.graph
    }

    /// 取消某个在飞节点（外部 `cancel` 写操作成功后调用）。
    pub fn cancel_node(&mut self, node_id: &str) {
        if let Some(handle) = self.tasks.get(node_id) {
            handle.cancel.cancel();
        }
    }

    /// 对图执行一次外部写操作，带调用方给的 `rev` 做版本检查，并落盘。
    pub async fn write(
        &mut self,
        actor: &Actor,
        rev: u64,
        op: WriteOp,
    ) -> Result<Applied, GraphError> {
        let before = self.graph.clone();
        let applied = self.graph.apply(actor, rev, op)?;
        self.save_or_rollback(before).await?;
        Ok(applied)
    }

    /// 顺序执行一批写操作（例如方法模板展开），整批只落盘一次。
    ///
    /// 第一条操作的 `rev` 必须等于图当前版本；后续每条使用上一条返回的
    /// `rev`。任一操作失败时内存图回滚到批次开始前，不带半截展开。
    /// 空批次不产生日志也不推进 `rev`，但仍校验 `rev` 与图状态。
    pub async fn write_batch(
        &mut self,
        actor: &Actor,
        rev: u64,
        ops: Vec<WriteOp>,
    ) -> Result<Applied, GraphError> {
        if rev != self.graph.rev {
            return Err(GraphError::RevConflict {
                expected: rev,
                actual: self.graph.rev,
            });
        }
        if self.graph.status == crate::graph::GraphStatus::Finished {
            return Err(GraphError::AlreadyFinished);
        }
        if ops.is_empty() {
            return Ok(Applied {
                rev: self.graph.rev,
                id: None,
            });
        }
        let before = self.graph.clone();
        let mut current_rev = rev;
        let mut last = Applied { rev, id: None };
        for op in ops {
            match self.graph.apply(actor, current_rev, op) {
                Ok(applied) => {
                    current_rev = applied.rev;
                    last = applied;
                }
                Err(error) => {
                    self.graph = before;
                    return Err(error);
                }
            }
        }
        self.save_or_rollback(before).await?;
        Ok(last)
    }

    /// 非阻塞地启动前沿的整批节点。
    pub(crate) async fn start_frontier(
        &mut self,
        tx: &mpsc::UnboundedSender<NodeOutcome>,
    ) -> (Vec<String>, Option<GraphError>) {
        let ids = self.frontier_ids();
        let mut started = Vec::with_capacity(ids.len());
        for id in ids {
            match self.start_node(&id, tx).await {
                Ok(()) => started.push(id),
                Err(error) => return (started, Some(error)),
            }
        }
        (started, None)
    }

    /// 把一个节点结果写回图并落盘。
    pub(crate) async fn finish_node(
        &mut self,
        outcome: NodeOutcome,
        report: &mut Report,
    ) -> Result<(), GraphError> {
        self.apply_outcome(outcome, report).await
    }

    /// 关闭执行器：先把仍在 `running` 的节点写回 `cancelled`，再 best-effort
    /// 取消在飞任务。
    ///
    /// 关闭不等远端对 `CancelTask` 的回应：先写回图（内存 + SQLite），再给在飞
    /// 任务发取消信号、撤销尝试作用域并 abort 节点任务。远端不回应时进程也能
    /// 退出（`SIGTERM` 不会被卡住）；`CancelTask` 由取消守护在后台尽力发。
    pub(crate) async fn shutdown(&mut self) {
        let running: Vec<String> = self
            .graph
            .nodes
            .iter()
            .filter(|node| node.status == NodeStatus::Running)
            .map(|node| node.id.clone())
            .collect();
        for node in running {
            let rev = self.graph.rev;
            let op = WriteOp::Cancel {
                node,
                note: "图已关闭，在飞节点取消".to_string(),
                usage: Usage::default(),
                expected_attempt: None,
            };
            if let Err(error) = self.write(&Actor::system(), rev, op).await {
                eprintln!("khala：关闭图时取消节点失败：{error}");
            }
        }
        for (node, handle) in self.tasks.drain() {
            handle.cancel.cancel();
            handle.join.abort();
            self.attempts.finish_node(&self.graph.id, &node);
        }
    }

    // -- 内部实现 ----------------------------------------------------------

    fn frontier_ids(&self) -> Vec<String> {
        // `frontier()` 自己看图状态：图已结束就没有前沿。
        self.graph
            .frontier()
            .into_iter()
            .map(|node| node.id.clone())
            .collect()
    }

    async fn write_current(&mut self, actor: &Actor, op: WriteOp) -> Result<(), GraphError> {
        let rev = self.graph.rev;
        self.write(actor, rev, op).await.map(|_| ())
    }

    async fn save_or_rollback(&mut self, before: Graph) -> Result<(), GraphError> {
        if let Err(error) = self.store.save(&self.graph).await {
            self.graph = before;
            return Err(GraphError::Store(error.to_string()));
        }
        Ok(())
    }

    async fn write_skip_log(&mut self, actor: &Actor, detail: String) -> Result<(), GraphError> {
        let before = self.graph.clone();
        let rev = before.rev;
        self.graph.record(actor, rev, "skip", detail)?;
        self.save_or_rollback(before).await
    }

    async fn start_node(
        &mut self,
        node_id: &str,
        tx: &mpsc::UnboundedSender<NodeOutcome>,
    ) -> Result<(), GraphError> {
        let node = self
            .graph
            .node(node_id)
            .cloned()
            .ok_or_else(|| GraphError::UnknownNode(node_id.to_string()))?;
        let agent = self
            .graph
            .agent(&node.agent)
            .cloned()
            .ok_or_else(|| GraphError::UnknownAgent(node.agent.clone()))?;
        let actor = Actor::node(agent.id.clone(), agent.role, node_id.to_string());
        let input = input::build(&self.graph, node_id)?;
        self.write_current(
            &actor,
            WriteOp::Claim {
                node: node_id.to_string(),
            },
        )
        .await?;

        let cancel = Cancel::new();
        let worker = NodeWorker {
            graph_id: self.graph.id.clone(),
            cancel: cancel.clone(),
            retries: self.retries,
            attempts: self.attempts.clone(),
            dispatch: self.dispatch.clone(),
            attempt_counter: self.attempt_counter.clone(),
        };
        let tx = tx.clone();
        let key = node.id.clone();
        let attempts = self.attempts.clone();
        let graph_id = self.graph.id.clone();
        let handle = tokio::spawn(async move {
            let id = node.id.clone();
            let outcome = match AssertUnwindSafe(worker.run(node, agent, input))
                .catch_unwind()
                .await
            {
                Ok(outcome) => outcome,
                Err(_) => {
                    attempts.finish_node(&graph_id, &id);
                    NodeOutcome::Failed {
                        node: id,
                        note: "节点任务 panic".to_string(),
                        usage: Usage::default(),
                        attempt: None,
                    }
                }
            };
            let _ = tx.send(outcome);
        });
        self.tasks.insert(
            key,
            TaskHandle {
                cancel,
                join: handle,
            },
        );
        Ok(())
    }

    async fn apply_outcome(
        &mut self,
        outcome: NodeOutcome,
        report: &mut Report,
    ) -> Result<(), GraphError> {
        let node = outcome.node().to_string();
        if let Some(handle) = self.tasks.remove(&node) {
            drop(handle.join);
        }
        self.apply_outcome_no_task(outcome, report).await
    }

    async fn apply_outcome_no_task(
        &mut self,
        outcome: NodeOutcome,
        report: &mut Report,
    ) -> Result<(), GraphError> {
        let node_id = outcome.node().to_string();
        let usage = outcome.usage();
        let agent = {
            let node = self
                .graph
                .node(&node_id)
                .ok_or_else(|| GraphError::UnknownNode(node_id.clone()))?;
            self.graph
                .agent(&node.agent)
                .cloned()
                .ok_or_else(|| GraphError::UnknownAgent(node.agent.clone()))?
        };
        let actor = Actor::node(agent.id, agent.role, node_id.clone());
        let op = outcome.into_op();
        let name = op.name();
        match self.write_current(&actor, op).await {
            Ok(()) => {
                add_usage(&mut report.usage, usage);
                match name {
                    "submit" => report.done.push(node_id),
                    "fail" => report.failed.push(node_id),
                    _ => report.cancelled.push(node_id),
                }
                Ok(())
            }
            Err(GraphError::InvalidTransition { status, .. }) => {
                add_usage(&mut report.usage, usage);
                let detail = format!("跳过节点 {node_id} 的 {name} 写回：节点已是 {status}");
                self.write_skip_log(&actor, detail).await
            }
            Err(GraphError::AttemptMismatch { actual, .. }) => {
                add_usage(&mut report.usage, usage);
                let detail = format!("跳过节点 {node_id} 的 {name} 写回：节点已进入尝试 {actual}");
                self.write_skip_log(&actor, detail).await
            }
            Err(error) => Err(error),
        }
    }
}

/// 节点任务共享的上下文：取消、重试次数、派发器与作用域绑定器。
#[derive(Clone)]
struct NodeWorker {
    graph_id: String,
    cancel: Cancel,
    retries: usize,
    attempts: Arc<dyn AttemptBinder>,
    dispatch: NodeDispatcher,
    attempt_counter: Arc<AtomicU64>,
}

impl NodeWorker {
    async fn run(&self, node: Node, agent: Agent, input: String) -> NodeOutcome {
        let mut usage = Usage::default();
        // 上一次执行失败的说明；非空说明已经发出过尝试并失败。
        let mut last_note: Option<String> = None;
        let mut last_attempt = None;
        for _ in 0..self.retries + 1 {
            if self.cancel.is_cancelled() {
                return match last_note {
                    // 已请求取消，之前那次尝试又没得到取消确认：保留原因，落 failed。
                    Some(note) => NodeOutcome::Failed {
                        node: node.id,
                        note,
                        usage,
                        attempt: last_attempt,
                    },
                    // 还没发出过尝试就取消了：没有远端任务需要确认。
                    None => NodeOutcome::Cancelled {
                        node: node.id,
                        note: "已取消".to_string(),
                        usage,
                        attempt: last_attempt,
                    },
                };
            }
            let (outcome, attempt) = match self.attempt(&node, &agent, &input).await {
                AttemptEnd::PrepareFailed { note, attempt } => {
                    // 准备阶段失败（登记尝试、节点作用域类）不重试，也不掩盖原因。
                    return NodeOutcome::Failed {
                        node: node.id,
                        note,
                        usage,
                        attempt: attempt.or(last_attempt),
                    };
                }
                AttemptEnd::Dispatched { outcome, attempt } => (*outcome, attempt),
            };
            last_attempt = attempt.or(last_attempt);
            add_usage(&mut usage, outcome.usage());
            // 先按派发结果判定：远端已经给出结果（Done）就是 Done，即使之前请求
            // 过取消；只有取消被远端确认（`DispatchOutcome::Cancelled`）才落 cancelled。
            match outcome {
                DispatchOutcome::Done { result, .. } => {
                    return NodeOutcome::Done {
                        node: node.id,
                        result,
                        usage,
                        attempt: last_attempt,
                    };
                }
                DispatchOutcome::Cancelled { .. } => {
                    return NodeOutcome::Cancelled {
                        node: node.id,
                        note: "已取消".to_string(),
                        usage,
                        attempt: last_attempt,
                    };
                }
                DispatchOutcome::CancelUnconfirmed { note: reason, .. } => {
                    return NodeOutcome::Failed {
                        node: node.id,
                        note: reason,
                        usage,
                        attempt: last_attempt,
                    };
                }
                DispatchOutcome::Failed { note: reason, .. } => {
                    if self.cancel.is_cancelled() {
                        // 已经请求取消但远端没确认：不再重试，保留失败原因。
                        return NodeOutcome::Failed {
                            node: node.id,
                            note: reason,
                            usage,
                            attempt: last_attempt,
                        };
                    }
                    last_note = Some(reason);
                }
            }
        }
        NodeOutcome::Failed {
            node: node.id,
            note: last_note.unwrap_or_default(),
            usage,
            attempt: last_attempt,
        }
    }

    async fn attempt(&self, node: &Node, agent: &Agent, input: &str) -> AttemptEnd {
        let attempt = self.attempt_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let context_id = random_hex(16);
        if let Err(error) = self
            .attempts
            .record_attempt(
                self.graph_id.clone(),
                node.id.clone(),
                attempt,
                context_id.clone(),
            )
            .await
        {
            return AttemptEnd::PrepareFailed {
                note: format!("记录节点尝试失败：{error}"),
                attempt: None,
            };
        }
        let expected_attempt = self.attempts.persists_attempts().then_some(attempt);
        let mut task_node = node.clone();
        task_node.attempt = attempt;
        task_node.attempt_session = context_id;
        let scope = AttemptScope {
            graph_id: self.graph_id.clone(),
            node_id: node.id.clone(),
            agent_id: agent.id.clone(),
            role: agent.role,
            attempt,
            cancel: self.cancel.clone(),
        };
        let grant = match self.attempts.begin(&scope) {
            Ok(grant) => grant,
            Err(error) => {
                eprintln!("khala：节点 {} 作用域启动失败：{error}", node.id);
                return AttemptEnd::PrepareFailed {
                    note: format!("准备节点作用域 MCP 端点失败：{error}"),
                    attempt: expected_attempt,
                };
            }
        };
        let task = NodeTask {
            graph_id: self.graph_id.clone(),
            node: task_node,
            agent: agent.clone(),
            attempt,
            input: input.to_string(),
            cancel: self.cancel.clone(),
            endpoint: grant.endpoint.clone(),
            token: grant.token.clone(),
        };
        let outcome = (self.dispatch)(task).await;
        self.attempts.finish(&grant.token);
        AttemptEnd::Dispatched {
            outcome: Box::new(outcome),
            attempt: expected_attempt,
        }
    }
}

/// 一次尝试的结局：真正派发出去了，还是准备阶段就失败了。
///
/// 只有执行阶段的 `DispatchOutcome::Failed` 才值得重试；准备失败（登记尝试、
/// 节点作用域类）重试只会重复同一个环境问题，并掩盖真实原因。
enum AttemptEnd {
    /// 已经完成一次 A2A 派发。
    Dispatched {
        /// 派发结果（`DispatchOutcome` 带用量字符串，装箱避免枚举过大）。
        outcome: Box<DispatchOutcome>,
        /// 节点作用域写回要带的尝试序号。
        attempt: Option<u64>,
    },
    /// 准备阶段失败，未发出任何 A2A 任务。
    PrepareFailed {
        /// 失败说明。
        note: String,
        /// 已登记的尝试序号（登记失败则为 `None`）。
        attempt: Option<u64>,
    },
}

/// 节点任务的最终结果。
pub(crate) enum NodeOutcome {
    Done {
        node: String,
        result: String,
        usage: Usage,
        attempt: Option<u64>,
    },
    Failed {
        node: String,
        note: String,
        usage: Usage,
        attempt: Option<u64>,
    },
    Cancelled {
        node: String,
        note: String,
        usage: Usage,
        attempt: Option<u64>,
    },
}

impl NodeOutcome {
    /// 节点 id。
    pub(crate) fn node(&self) -> &str {
        match self {
            Self::Done { node, .. } | Self::Failed { node, .. } | Self::Cancelled { node, .. } => {
                node
            }
        }
    }

    /// 本次结果的用量。
    fn usage(&self) -> Usage {
        match self {
            Self::Done { usage, .. }
            | Self::Failed { usage, .. }
            | Self::Cancelled { usage, .. } => *usage,
        }
    }

    /// 把结果变成写回图的写操作（带 `expected_attempt`）。
    fn into_op(self) -> WriteOp {
        match self {
            Self::Done {
                node,
                result,
                usage,
                attempt,
            } => WriteOp::Submit {
                node,
                result,
                usage,
                expected_attempt: attempt,
            },
            Self::Failed {
                node,
                note,
                usage,
                attempt,
            } => WriteOp::Fail {
                node,
                note,
                usage,
                expected_attempt: attempt,
            },
            Self::Cancelled {
                node,
                note,
                usage,
                attempt,
            } => WriteOp::Cancel {
                node,
                note,
                usage,
                expected_attempt: attempt,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize as TestAtomicUsize;

    use tokio::sync::Notify;

    use super::*;
    use crate::store::GraphStore;

    /// 假的节点尝试绑定器：可注入 begin 失败，记录调用次数。
    struct FakeBinder {
        begin_fails: bool,
        recorded: TestAtomicUsize,
        ended: TestAtomicUsize,
    }

    impl FakeBinder {
        fn ok() -> Self {
            Self {
                begin_fails: false,
                recorded: TestAtomicUsize::new(0),
                ended: TestAtomicUsize::new(0),
            }
        }

        fn begin_failing() -> Self {
            Self {
                begin_fails: true,
                ..Self::ok()
            }
        }
    }

    impl AttemptBinder for FakeBinder {
        fn record_attempt(
            &self,
            _graph_id: String,
            _node_id: String,
            _attempt: u64,
            _context_id: String,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
            self.recorded.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }

        fn persists_attempts(&self) -> bool {
            true
        }

        fn begin(&self, scope: &AttemptScope) -> Result<AttemptGrant, String> {
            if self.begin_fails {
                return Err("节点套接字目录不可写".to_string());
            }
            Ok(AttemptGrant {
                token: format!("token-{}", scope.attempt),
                endpoint: serde_json::json!({}),
            })
        }

        fn finish(&self, _token: &str) {
            self.ended.fetch_add(1, Ordering::SeqCst);
        }

        fn finish_node(&self, _graph_id: &str, _node_id: &str) {}
    }

    fn sample_node() -> Node {
        Node {
            id: "n1".to_string(),
            title: String::new(),
            agent: "w".to_string(),
            payload: String::new(),
            needs: Vec::new(),
            context: Vec::new(),
            status: NodeStatus::Running,
            result: None,
            note: None,
            attempt: 0,
            attempt_session: String::new(),
            usage: Usage::default(),
        }
    }

    fn sample_agent() -> Agent {
        Agent {
            id: "w".to_string(),
            role: Role::Worker,
            card_url: String::new(),
        }
    }

    fn new_worker(
        retries: usize,
        attempts: Arc<dyn AttemptBinder>,
        dispatch: NodeDispatcher,
    ) -> (NodeWorker, Cancel) {
        let cancel = Cancel::new();
        let worker = NodeWorker {
            graph_id: "g1".to_string(),
            cancel: cancel.clone(),
            retries,
            attempts,
            dispatch,
            attempt_counter: Arc::new(AtomicU64::new(0)),
        };
        (worker, cancel)
    }

    #[tokio::test]
    async fn 取消未确认保留说明并落失败_不重试() {
        let calls = Arc::new(TestAtomicUsize::new(0));
        let dispatch: NodeDispatcher = {
            let calls = calls.clone();
            Arc::new(move |task| {
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    // 取消已发出，但远端终态无法确认。
                    task.cancel.cancel();
                    DispatchOutcome::CancelUnconfirmed {
                        note: "取消没能确认，任务可能还在跑：CancelTask 请求失败".to_string(),
                        usage: Usage::default(),
                    }
                })
            })
        };
        let (worker, _cancel) = new_worker(2, Arc::new(FakeBinder::ok()), dispatch);
        let outcome = worker
            .run(sample_node(), sample_agent(), "做任务".to_string())
            .await;
        match outcome {
            NodeOutcome::Failed { note, .. } => {
                assert!(note.contains("取消没能确认"), "应保留原因：{note}");
                assert!(note.contains("CancelTask"), "应保留细节：{note}");
            }
            other => panic!("取消未确认应落 failed，实际 {}", describe(&other)),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "取消未确认不应重试");
    }

    fn describe(outcome: &NodeOutcome) -> &'static str {
        match outcome {
            NodeOutcome::Done { .. } => "done",
            NodeOutcome::Failed { .. } => "failed",
            NodeOutcome::Cancelled { .. } => "cancelled",
        }
    }

    #[tokio::test]
    async fn 远端已给出结果时_done_优先于取消() {
        let calls = Arc::new(TestAtomicUsize::new(0));
        let dispatch: NodeDispatcher = {
            let calls = calls.clone();
            Arc::new(move |task| {
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    // 期间收到取消请求，但远端已经交出了结果。
                    task.cancel.cancel();
                    DispatchOutcome::Done {
                        result: "答案".to_string(),
                        usage: Usage::default(),
                    }
                })
            })
        };
        let (worker, _cancel) = new_worker(2, Arc::new(FakeBinder::ok()), dispatch);
        let outcome = worker
            .run(sample_node(), sample_agent(), "做任务".to_string())
            .await;
        match outcome {
            NodeOutcome::Done { result, .. } => assert_eq!(result, "答案"),
            other => panic!("Done 应优先于取消，实际 {}", describe(&other)),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn 取消被远端确认才落_cancelled() {
        let dispatch: NodeDispatcher = Arc::new(|task| {
            Box::pin(async move {
                task.cancel.cancel();
                DispatchOutcome::Cancelled {
                    usage: Usage::default(),
                }
            })
        });
        let (worker, _cancel) = new_worker(2, Arc::new(FakeBinder::ok()), dispatch);
        let outcome = worker
            .run(sample_node(), sample_agent(), "做任务".to_string())
            .await;
        assert!(
            matches!(outcome, NodeOutcome::Cancelled { .. }),
            "取消被确认应落 cancelled，实际 {}",
            describe(&outcome)
        );
    }

    #[tokio::test]
    async fn 执行失败会重试_准备失败不重试且保留原因() {
        // 执行阶段的 Failed 可以重试。
        let calls = Arc::new(TestAtomicUsize::new(0));
        let dispatch: NodeDispatcher = {
            let calls = calls.clone();
            Arc::new(move |_task| {
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    DispatchOutcome::Failed {
                        note: "远端报错".to_string(),
                        usage: Usage::default(),
                    }
                })
            })
        };
        let binder: Arc<dyn AttemptBinder> = Arc::new(FakeBinder::ok());
        let (worker, _cancel) = new_worker(1, binder, dispatch);
        let outcome = worker
            .run(sample_node(), sample_agent(), "做任务".to_string())
            .await;
        match outcome {
            NodeOutcome::Failed { note, .. } => assert_eq!(note, "远端报错"),
            other => panic!("应为 failed，实际 {}", describe(&other)),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2, "执行失败应重试");

        // 准备阶段失败不重试，也不把原因换成下一次的失败。
        let calls = Arc::new(TestAtomicUsize::new(0));
        let dispatch: NodeDispatcher = {
            let calls = calls.clone();
            Arc::new(move |_task| {
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    DispatchOutcome::Done {
                        result: String::new(),
                        usage: Usage::default(),
                    }
                })
            })
        };
        let binder = Arc::new(FakeBinder::begin_failing());
        let (worker, _cancel) = new_worker(2, binder.clone(), dispatch);
        let outcome = worker
            .run(sample_node(), sample_agent(), "做任务".to_string())
            .await;
        match outcome {
            NodeOutcome::Failed { note, .. } => {
                assert!(note.contains("准备节点作用域"), "实际：{note}");
                assert!(note.contains("节点套接字目录不可写"), "实际：{note}");
            }
            other => panic!("准备失败应落 failed，实际 {}", describe(&other)),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0, "准备失败不应派发");
        assert_eq!(
            binder.recorded.load(Ordering::SeqCst),
            1,
            "准备失败只尝试一次"
        );
    }

    #[tokio::test]
    async fn 关闭不等待远端取消回应() {
        let mut graph = Graph::new("g1", "目标", "验收");
        let system = Actor::system();
        let rev = graph.rev;
        graph
            .apply(
                &system,
                rev,
                WriteOp::AddAgent {
                    agent: sample_agent(),
                },
            )
            .unwrap();
        let rev = graph.rev;
        let mut pending = sample_node();
        pending.status = NodeStatus::Pending;
        graph
            .apply(
                &system,
                rev,
                WriteOp::AddNode {
                    node: Box::new(pending),
                },
            )
            .unwrap();

        let db = std::env::temp_dir().join(format!(
            "khala-executor-shutdown-{}-{}.db",
            std::process::id(),
            graph.rev
        ));
        let _ = std::fs::remove_file(&db);
        let store = GraphStore::open(&db).await.unwrap();

        // 模拟远端不回应任何取消：派发 future 永远挂着。
        let started = Arc::new(Notify::new());
        let dispatch: NodeDispatcher = {
            let started = started.clone();
            Arc::new(move |_task| {
                let started = started.clone();
                Box::pin(async move {
                    started.notify_one();
                    std::future::pending::<()>().await;
                    unreachable!()
                })
            })
        };
        let mut executor = Executor::new(graph, store, dispatch, 0, Arc::new(FakeBinder::ok()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let (started_nodes, error) = executor.start_frontier(&tx).await;
        assert!(error.is_none(), "启动前沿不应出错");
        assert_eq!(started_nodes, ["n1"]);
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .expect("节点任务应已派发");

        tokio::time::timeout(std::time::Duration::from_secs(5), executor.shutdown())
            .await
            .expect("关闭不应等待远端的 CancelTask 回应");

        let node = executor.graph().node("n1").unwrap();
        assert_eq!(node.status, NodeStatus::Cancelled);
        assert_eq!(node.note.as_deref(), Some("图已关闭，在飞节点取消"));
        let _ = std::fs::remove_file(&db);
    }
}
