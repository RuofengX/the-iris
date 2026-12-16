//! 单图执行器：算前沿、起节点任务、把节点推理经 A2A 派发出去、把结果写回图。
//!
//! # 结构
//!
//! 执行器持有图，节点任务不直接碰图。任务只拿节点、智能体、拼好的输入材料与
//! 派发器/作用域绑定器；跑完后通过消息通道把结果交回执行器，由执行器统一写图
//! 并调保存回调。这样节点任务不会重入图锁。daemon 的每图会话任务持有通道接收端，
//! 在 `select!` 里同时处理外部请求与节点结果。
//!
//! # 节点执行与取消
//!
//! 一次节点尝试就是一个 A2A 任务：`NodeDispatcher` 负责拿 AgentCard、发消息、把
//! 流/任务结果映射成 [`DispatchOutcome`]；收到 [`Cancel`] 时显式向远端发
//! `CancelTask`（由生产派发器实现）。执行器不设步数、深度、上下文窗口、token
//! 预算或任务超时，只做取消；并发限制（每图并行数、全局 A2A 请求槽）属于机器
//! 资源管理，不是推理预算。
//!
//! 每次尝试先由 [`AttemptBinder`] 登记 `(graph, node, attempt)` 作用域与节点 MCP
//! 凭据，结束后撤销；节点作用域凭据只能写回本次尝试自己的节点结果。
//!
//! # 落盘
//!
//! 每次改图后把图快照交给 [`SaveFn`] 回调；daemon 的保存回调写 SQLite 图谱库。
//! 保存失败会回滚内存图，不让内存领先存储。节点结果写回遇 `InvalidTransition`
//! （已被外部取消/取代）按幂等跳过并记日志。

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures::FutureExt;
use rig_core::completion::Usage;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;

use core::infer::Cancel;
use crate::util::random_hex;

use super::add_usage;
use super::input::{self, NodeInput};
use super::model::{
    Actor, Agent, Applied, Graph, GraphError, GraphStatus, Node, NodeStatus, Role, WriteOp,
    valid_id,
};

/// 关闭图时等节点取消收尾的最长时间；超时后 abort 剩余节点任务。
///
/// 只限制本地取消收尾的等待，不是节点任务执行超时；A2A 取消本身是尽力而为。
const CANCEL_GRACE: Duration = Duration::from_secs(2);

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
    /// 失败。
    Failed {
        /// 失败说明。
        note: String,
        /// 已知用量。
        usage: Usage,
    },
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
    ///
    /// 默认不做任何事（无节点端点的测试绑定器）；节点作用域绑定器应写入
    /// `BeginAttempt` 并更新节点当前尝试。
    fn record_attempt(
        &self,
        graph_id: String,
        node_id: String,
        attempt: u64,
        context_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        let _ = (graph_id, node_id, attempt, context_id);
        Box::pin(async { Ok(()) })
    }
    /// 该绑定器是否把尝试持久化到图（决定写回是否带 `expected_attempt`）。
    fn persists_attempts(&self) -> bool {
        false
    }
    /// 登记一次尝试并返回凭据与端点。
    fn begin(&self, scope: &AttemptScope) -> Result<AttemptGrant, String>;
    /// 结束一次尝试，撤销令牌并关闭端点。
    fn finish(&self, token: &str);
    /// 兜底撤销一个节点上的全部活动尝试（任务被 abort 时）。
    fn finish_node(&self, graph_id: &str, node_id: &str);
}

/// 不做任何作用域绑定的绑定器。单测与无节点 MCP 的场景用。
pub struct NoopAttemptBinder;

impl AttemptBinder for NoopAttemptBinder {
    fn begin(&self, _scope: &AttemptScope) -> Result<AttemptGrant, String> {
        Ok(AttemptGrant {
            token: String::new(),
            endpoint: serde_json::Value::Null,
        })
    }

    fn finish(&self, _token: &str) {}

    fn finish_node(&self, _graph_id: &str, _node_id: &str) {}
}

/// 空的尝试绑定器。
pub fn no_attempts() -> Arc<dyn AttemptBinder> {
    Arc::new(NoopAttemptBinder)
}

/// 保存回调：执行器每次改图后把一个图快照交给它落盘。
pub type SaveFn = Arc<
    dyn Fn(Graph) -> Pin<Box<dyn Future<Output = Result<(), GraphError>> + Send>> + Send + Sync,
>;

/// 什么都不做的保存回调，给测试或临时执行用。
pub fn no_save() -> SaveFn {
    Arc::new(
        |_graph: Graph| -> Pin<Box<dyn Future<Output = Result<(), GraphError>> + Send>> {
            Box::pin(async { Ok(()) })
        },
    )
}

/// 执行控制句柄：可从另一处暂停、恢复或立即取消。
///
/// 取消是单向的（底层是 `Cancel`）：置位后在飞推理在下一个检查点收手，
/// 节点标 `cancelled`，之后的 `run`/`step` 不再调度。
#[derive(Debug, Clone, Default)]
pub struct Control {
    paused: Arc<AtomicBool>,
    cancel: Cancel,
}

impl Control {
    /// 暂停调度。在飞节点自然结束。
    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    /// 恢复调度；下一次 `run`/`step` 重新算前沿。
    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    /// 是否处于暂停状态。
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// 立刻取消在飞节点。
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// 是否已经请求取消。
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// 建共享的全局 A2A 请求并发信号量，并发数下限为 1。
///
/// 这是机器资源并发管理，不是推理预算。
pub fn a2a_semaphore(concurrency: usize) -> Arc<Semaphore> {
    Arc::new(Semaphore::new(concurrency.max(1)))
}

/// 执行器配置。
#[derive(Clone)]
pub struct ExecutorConfig {
    /// 每图同时运行的节点数上限 N；0 按 1 处理（机器资源管理）。
    pub max_parallel: usize,
    /// 全局 A2A 请求并发信号量；多张图共享同一个（机器资源管理）。
    pub a2a_slots: Arc<Semaphore>,
    /// 节点失败后的重试次数 k；总尝试次数是 k + 1。
    pub retries: usize,
    /// 节点尝试作用域绑定器。
    pub attempts: Arc<dyn AttemptBinder>,
}

impl ExecutorConfig {
    /// 默认配置：并行 4、全局 A2A 并发 4、重试 1 次、无作用域绑定。
    pub fn new() -> Self {
        Self {
            max_parallel: 4,
            a2a_slots: a2a_semaphore(4),
            retries: 1,
            attempts: no_attempts(),
        }
    }
}

impl Default for ExecutorConfig {
    fn default() -> Self {
        Self::new()
    }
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
    config: ExecutorConfig,
    dispatch: NodeDispatcher,
    save: SaveFn,
    control: Control,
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
    /// 用图、配置、A2A 派发器与保存回调建执行器。
    pub fn new(
        graph: Graph,
        mut config: ExecutorConfig,
        dispatch: NodeDispatcher,
        save: SaveFn,
    ) -> Self {
        config.max_parallel = config.max_parallel.max(1);
        // 尝试序号持久化在图里；重启后从已有最大值继续，不重计。
        let attempt_seq = graph.attempt_seq;
        Self {
            graph,
            config,
            dispatch,
            save,
            control: Control::default(),
            tasks: HashMap::new(),
            attempt_counter: Arc::new(AtomicU64::new(attempt_seq)),
        }
    }

    /// 当前图，只读。
    pub fn graph(&self) -> &Graph {
        &self.graph
    }

    /// 取出图，结束执行器。
    pub fn into_graph(self) -> Graph {
        self.graph
    }

    /// 控制句柄，可以克隆到别处暂停、恢复或取消。
    pub fn control(&self) -> Control {
        self.control.clone()
    }

    /// 暂停调度。
    pub fn pause(&self) {
        self.control.pause();
    }

    /// 恢复调度。
    pub fn resume(&self) {
        self.control.resume();
    }

    /// 立刻取消在飞节点。
    pub fn cancel(&self) {
        self.control.cancel();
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

    /// 跑一轮前沿：最多起 N 个节点，等它们全部结束再返回。
    pub async fn step(&mut self) -> Result<Report, GraphError> {
        let mut report = Report::default();
        let (tx, mut rx) = mpsc::unbounded_channel::<NodeOutcome>();
        let ids: Vec<String> = self
            .frontier_ids()?
            .into_iter()
            .take(self.config.max_parallel)
            .collect();
        let mut start_error: Option<GraphError> = None;
        for id in ids {
            match self.start_node(&id, &tx).await {
                Ok(()) => report.started.push(id),
                Err(error) => {
                    start_error = Some(error);
                    break;
                }
            }
        }
        drop(tx);
        let mut pending: Vec<String> = report.started.clone();
        let mut apply_error: Option<GraphError> = None;
        self.drain_outcomes(&mut rx, &mut pending, &mut report, &mut apply_error)
            .await;
        if let Some(error) = start_error.or(apply_error) {
            return Err(error);
        }
        Ok(report)
    }

    /// 跑到没有前沿且在飞为空。
    pub async fn run(&mut self) -> Result<Report, GraphError> {
        let mut report = Report::default();
        let (tx, mut rx) = mpsc::unbounded_channel::<NodeOutcome>();
        let mut in_flight: Vec<String> = Vec::new();
        let mut first_error: Option<GraphError> = None;
        loop {
            while in_flight.len() < self.config.max_parallel {
                let next = match self.frontier_ids() {
                    Ok(ids) => ids.into_iter().next(),
                    Err(error) => {
                        first_error.get_or_insert(error);
                        break;
                    }
                };
                let Some(id) = next else {
                    break;
                };
                match self.start_node(&id, &tx).await {
                    Ok(()) => {
                        report.started.push(id.clone());
                        in_flight.push(id);
                    }
                    Err(error) => {
                        first_error.get_or_insert(error);
                        break;
                    }
                }
            }
            if first_error.is_some() || in_flight.is_empty() {
                break;
            }
            let Some(outcome) = rx.recv().await else {
                for id in std::mem::take(&mut in_flight) {
                    let outcome = NodeOutcome::failed(
                        id,
                        "节点任务异常退出（结果通道关闭）".to_string(),
                        Usage::default(),
                        None,
                    );
                    if let Err(error) = self.apply_outcome(outcome, &mut report).await {
                        first_error.get_or_insert(error);
                    }
                }
                break;
            };
            if let Some(index) = in_flight.iter().position(|id| id == &outcome.node) {
                in_flight.remove(index);
            }
            if let Err(error) = self.apply_outcome(outcome, &mut report).await {
                first_error.get_or_insert(error);
                break;
            }
        }
        drop(tx);
        let mut pending = std::mem::take(&mut in_flight);
        let mut apply_error: Option<GraphError> = None;
        self.drain_outcomes(&mut rx, &mut pending, &mut report, &mut apply_error)
            .await;
        if let Some(error) = first_error.or(apply_error) {
            return Err(error);
        }
        Ok(report)
    }

    /// 非阻塞地启动前沿节点，最多 `slots` 个。
    pub(crate) async fn start_frontier(
        &mut self,
        slots: usize,
        tx: &mpsc::UnboundedSender<NodeOutcome>,
    ) -> (Vec<String>, Option<GraphError>) {
        let ids = match self.frontier_ids() {
            Ok(ids) => ids,
            Err(error) => return (Vec::new(), Some(error)),
        };
        let mut started = Vec::with_capacity(ids.len().min(slots));
        for id in ids.into_iter().take(slots) {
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

    /// 每图并行节点数上限。
    pub(crate) fn max_parallel(&self) -> usize {
        self.config.max_parallel
    }

    /// 关闭执行器：取消在飞节点、等结果或超时后 abort 并收尾。
    pub(crate) async fn shutdown(&mut self, outcomes: &mut mpsc::UnboundedReceiver<NodeOutcome>) {
        self.control.cancel();
        for handle in self.tasks.values() {
            handle.cancel.cancel();
        }
        let deadline = tokio::time::Instant::now() + CANCEL_GRACE;
        while !self.tasks.is_empty() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, outcomes.recv()).await {
                Ok(Some(outcome)) => {
                    let outcome = outcome_for_shutdown(outcome);
                    if let Some(handle) = self.tasks.remove(&outcome.node) {
                        let _ = handle.join.await;
                    }
                    self.config
                        .attempts
                        .finish_node(&self.graph.id, &outcome.node);
                    let mut report = Report::default();
                    if let Err(error) = self.apply_outcome_no_task(outcome, &mut report).await {
                        eprintln!("khala：关闭图时写回节点结果失败：{error}");
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
        let handles: Vec<(String, TaskHandle)> = self.tasks.drain().collect();
        for (_node, handle) in &handles {
            handle.join.abort();
        }
        for (node, handle) in handles {
            let _ = handle.join.await;
            self.config.attempts.finish_node(&self.graph.id, &node);
        }
        let mut report = Report::default();
        while let Ok(outcome) = outcomes.try_recv() {
            let outcome = outcome_for_shutdown(outcome);
            if let Err(error) = self.apply_outcome_no_task(outcome, &mut report).await {
                eprintln!("khala：关闭图时写回节点结果失败：{error}");
            }
        }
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
    }

    // -- 内部实现 ----------------------------------------------------------

    async fn drain_outcomes(
        &mut self,
        outcomes: &mut mpsc::UnboundedReceiver<NodeOutcome>,
        pending: &mut Vec<String>,
        report: &mut Report,
        first_error: &mut Option<GraphError>,
    ) {
        while !pending.is_empty() {
            match outcomes.recv().await {
                Some(outcome) => {
                    if let Some(index) = pending.iter().position(|id| id == &outcome.node) {
                        pending.remove(index);
                    }
                    if let Err(error) = self.apply_outcome(outcome, report).await {
                        first_error.get_or_insert(error);
                    }
                }
                None => {
                    for id in std::mem::take(pending) {
                        let outcome = NodeOutcome::failed(
                            id,
                            "节点任务异常退出（结果通道关闭）".to_string(),
                            Usage::default(),
                            None,
                        );
                        if let Err(error) = self.apply_outcome(outcome, report).await {
                            first_error.get_or_insert(error);
                        }
                    }
                    break;
                }
            }
        }
    }

    fn frontier_ids(&self) -> Result<Vec<String>, GraphError> {
        if self.control.is_paused()
            || self.control.is_cancelled()
            || self.graph.status != GraphStatus::Open
        {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for node in self.graph.frontier() {
            if !valid_id(&node.id) {
                return Err(GraphError::InvalidId(format!("节点 id {:?}", node.id)));
            }
            ids.push(node.id.clone());
        }
        Ok(ids)
    }

    async fn write_current(&mut self, actor: &Actor, op: WriteOp) -> Result<(), GraphError> {
        let before = self.graph.clone();
        let rev = before.rev;
        self.graph.apply(actor, rev, op)?;
        self.save_or_rollback(before).await
    }

    async fn save_or_rollback(&mut self, before: Graph) -> Result<(), GraphError> {
        let save = self.save.clone();
        if let Err(error) = save(self.graph.clone()).await {
            self.graph = before;
            return Err(error);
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
        if !valid_id(&node.id) {
            return Err(GraphError::InvalidId(format!("节点 id {:?}", node.id)));
        }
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
            slots: self.config.a2a_slots.clone(),
            retries: self.config.retries,
            attempts: self.config.attempts.clone(),
            dispatch: self.dispatch.clone(),
            attempt_counter: self.attempt_counter.clone(),
        };
        let tx = tx.clone();
        let key = node.id.clone();
        let attempts = self.config.attempts.clone();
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
                    NodeOutcome::failed(
                        id,
                        "节点任务 panic".to_string(),
                        Usage::default(),
                        None,
                    )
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
        if let Some(handle) = self.tasks.remove(&outcome.node) {
            drop(handle.join);
        }
        self.apply_outcome_no_task(outcome, report).await
    }

    async fn apply_outcome_no_task(
        &mut self,
        outcome: NodeOutcome,
        report: &mut Report,
    ) -> Result<(), GraphError> {
        let agent = {
            let node = self
                .graph
                .node(&outcome.node)
                .ok_or_else(|| GraphError::UnknownNode(outcome.node.clone()))?;
            self.graph
                .agent(&node.agent)
                .cloned()
                .ok_or_else(|| GraphError::UnknownAgent(node.agent.clone()))?
        };
        let actor = Actor::node(agent.id, agent.role, outcome.node.clone());
        let kind = outcome.kind;
        let node_id = outcome.node.clone();
        let usage = outcome.usage;
        let op = match kind {
            OutcomeKind::Done => WriteOp::Submit {
                node: outcome.node,
                result: outcome.result.unwrap_or_default(),
                usage,
                expected_attempt: outcome.attempt,
            },
            OutcomeKind::Failed => WriteOp::Fail {
                node: outcome.node,
                note: outcome.note,
                usage,
                expected_attempt: outcome.attempt,
            },
            OutcomeKind::Cancelled => WriteOp::Cancel {
                node: outcome.node,
                note: outcome.note,
                usage,
                expected_attempt: outcome.attempt,
            },
        };
        match self.write_current(&actor, op).await {
            Ok(()) => {
                add_usage(&mut report.usage, usage);
                match kind {
                    OutcomeKind::Done => report.done.push(node_id),
                    OutcomeKind::Failed => report.failed.push(node_id),
                    OutcomeKind::Cancelled => report.cancelled.push(node_id),
                }
                Ok(())
            }
            Err(GraphError::InvalidTransition { status, .. }) => {
                add_usage(&mut report.usage, usage);
                let detail = format!(
                    "跳过节点 {node_id} 的 {} 写回：节点已是 {status}",
                    kind.as_str()
                );
                self.write_skip_log(&actor, detail).await
            }
            Err(GraphError::AttemptMismatch { actual, .. }) => {
                add_usage(&mut report.usage, usage);
                let detail = format!(
                    "跳过节点 {node_id} 的 {} 写回：节点已进入尝试 {actual}",
                    kind.as_str()
                );
                self.write_skip_log(&actor, detail).await
            }
            Err(error) => Err(error),
        }
    }
}

/// 节点任务共享的上下文：取消、资源并发、重试次数、派发器与作用域绑定器。
#[derive(Clone)]
struct NodeWorker {
    graph_id: String,
    cancel: Cancel,
    slots: Arc<Semaphore>,
    retries: usize,
    attempts: Arc<dyn AttemptBinder>,
    dispatch: NodeDispatcher,
    attempt_counter: Arc<AtomicU64>,
}

impl NodeWorker {
    async fn run(&self, node: Node, agent: Agent, input: NodeInput) -> NodeOutcome {
        if !valid_id(&node.id) {
            return NodeOutcome::failed(
                node.id.clone(),
                "节点 id 不合法".to_string(),
                Usage::default(),
                None,
            );
        }
        let mut usage = Usage::default();
        let mut note = String::new();
        let mut last_attempt = None;
        for _ in 0..self.retries + 1 {
            if self.cancel.is_cancelled() {
                return NodeOutcome::cancelled(
                    node.id.clone(),
                    usage,
                    "已取消".to_string(),
                    last_attempt,
                );
            }
            match self.attempt(&node, &agent, &input).await {
                Attempt::Done {
                    text,
                    usage: used,
                    attempt,
                } => {
                    add_usage(&mut usage, used);
                    return NodeOutcome::done(node.id.clone(), text, usage, attempt);
                }
                Attempt::Cancelled {
                    usage: used,
                    attempt,
                } => {
                    add_usage(&mut usage, used);
                    return NodeOutcome::cancelled(
                        node.id.clone(),
                        usage,
                        "已取消".to_string(),
                        attempt,
                    );
                }
                Attempt::Failed {
                    note: reason,
                    usage: used,
                    attempt,
                } => {
                    add_usage(&mut usage, used);
                    note = reason;
                    last_attempt = attempt.or(last_attempt);
                }
            }
        }
        NodeOutcome::failed(node.id.clone(), note, usage, last_attempt)
    }

    async fn attempt(&self, node: &Node, agent: &Agent, input: &NodeInput) -> Attempt {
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
            return Attempt::Failed {
                note: format!("记录节点尝试失败：{error}"),
                usage: Usage::default(),
                attempt: None,
            };
        }
        let expected_attempt = if self.attempts.persists_attempts() {
            Some(attempt)
        } else {
            None
        };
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
                return Attempt::Failed {
                    note: format!("准备节点作用域 MCP 端点失败：{error}"),
                    usage: Usage::default(),
                    attempt: expected_attempt,
                };
            }
        };
        // 全局 A2A 请求并发（机器资源）；等待期间响应取消。
        let permit = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {
                self.attempts.finish(&grant.token);
                return Attempt::Cancelled {
                    usage: Usage::default(),
                    attempt: expected_attempt,
                };
            }
            permit = self.slots.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => {
                    self.attempts.finish(&grant.token);
                    return Attempt::Failed {
                        note: "A2A 并发信号量已关闭".to_string(),
                        usage: Usage::default(),
                        attempt: expected_attempt,
                    };
                }
            },
        };
        let task = NodeTask {
            graph_id: self.graph_id.clone(),
            node: task_node,
            agent: agent.clone(),
            attempt,
            input: input.text.clone(),
            cancel: self.cancel.clone(),
            endpoint: grant.endpoint.clone(),
            token: grant.token.clone(),
        };
        let outcome = (self.dispatch)(task).await;
        drop(permit);
        self.attempts.finish(&grant.token);
        if self.cancel.is_cancelled() {
            return Attempt::Cancelled {
                usage: outcome_usage(&outcome),
                attempt: expected_attempt,
            };
        }
        match outcome {
            DispatchOutcome::Done { result, usage } => Attempt::Done {
                text: result,
                usage,
                attempt: expected_attempt,
            },
            DispatchOutcome::Cancelled { usage } => Attempt::Cancelled {
                usage,
                attempt: expected_attempt,
            },
            DispatchOutcome::Failed { note, usage } => Attempt::Failed {
                note,
                usage,
                attempt: expected_attempt,
            },
        }
    }
}

fn outcome_usage(outcome: &DispatchOutcome) -> Usage {
    match outcome {
        DispatchOutcome::Done { usage, .. }
        | DispatchOutcome::Cancelled { usage }
        | DispatchOutcome::Failed { usage, .. } => *usage,
    }
}

/// 节点任务的最终结果。
pub(crate) struct NodeOutcome {
    node: String,
    kind: OutcomeKind,
    result: Option<String>,
    usage: Usage,
    note: String,
    /// 产生该结果的尝试序号；节点作用域绑定时用于写屏障校验。
    attempt: Option<u64>,
}

impl NodeOutcome {
    fn done(node: String, result: String, usage: Usage, attempt: Option<u64>) -> Self {
        Self {
            node,
            kind: OutcomeKind::Done,
            result: Some(result),
            usage,
            note: String::new(),
            attempt,
        }
    }

    fn failed(node: String, note: String, usage: Usage, attempt: Option<u64>) -> Self {
        Self {
            node,
            kind: OutcomeKind::Failed,
            result: None,
            usage,
            note,
            attempt,
        }
    }

    fn cancelled(node: String, usage: Usage, note: String, attempt: Option<u64>) -> Self {
        Self {
            node,
            kind: OutcomeKind::Cancelled,
            result: None,
            usage,
            note,
            attempt,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutcomeKind {
    Done,
    Failed,
    Cancelled,
}

fn outcome_for_shutdown(mut outcome: NodeOutcome) -> NodeOutcome {
    if outcome.kind == OutcomeKind::Cancelled {
        outcome.note = "图已关闭，在飞节点取消".to_string();
    }
    outcome
}

impl OutcomeKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 一次尝试的结果。
#[derive(Debug, Clone, PartialEq)]
enum Attempt {
    Done {
        text: String,
        usage: Usage,
        attempt: Option<u64>,
    },
    Cancelled {
        usage: Usage,
        attempt: Option<u64>,
    },
    Failed {
        note: String,
        usage: Usage,
        attempt: Option<u64>,
    },
}
