//! 单图执行器：算前沿、起节点任务、调 `Inference`、把结果写回图。
//!
//! # 结构
//!
//! 执行器持有图，节点任务不直接碰图。任务只拿节点、智能体、拼好的输入材料和
//! 模型/工具工厂；跑完后通过消息通道把结果交回执行器，由执行器统一写图并调
//! 保存回调。这样节点任务不会重入图锁。daemon 的每图会话任务持有通道接收端，
//! 在 `select!` 里同时处理外部请求与节点结果，并通过 `start_frontier` /
//! `finish_node` / `shutdown` 驱动执行器。
//!
//! # 调度
//!
//! - 前沿：`pending` 且 `needs` 全部 `done` 的节点。
//! - 每图最多同时跑 N 个节点（[`ExecutorConfig::max_parallel`]）。
//! - 全局模型并发由共享信号量限制（[`ExecutorConfig::model_slots`]），
//!   多张图传同一个 [`Semaphore`]。
//! - 节点失败重试 k 次，仍失败标 `failed`。
//! - 暂停只停调度，在飞节点自然结束；立刻停用 `Inference` 的 [`Cancel`] 句柄。
//! - 启动节点中途失败时，已经启动的节点仍会收尾写回（`step`/`run` 等结果全
//!   回来再返回错误，`start_frontier` 把已启动列表与错误一起返回给会话）。
//! - 执行器跟踪在飞节点任务句柄；[`Executor::shutdown`] 置位取消、短超时等
//!   结果，超时后 `abort` 并 await 任务 drop，再把剩余 `running` 节点写回
//!   `cancelled` 并落盘。
//!
//! # 落盘
//!
//! 每次改图后把图快照交给 [`SaveFn`] 回调；daemon 的保存回调写 `graph.toml`
//! 与派生的 `log.jsonl`。单图上限与滚动日志在 [`Graph::apply`] 里统一检查，
//! 执行器的外部写与节点写同样受限。保存失败会回滚内存图，不让内存领先磁盘。
//! 节点自己的对话写在 [`ExecutorConfig::context_dir`] 下的 `<节点 id>.db`（SQLite
//! 会话存储）；节点 id 在写图与拼路径前都会做安全校验，防止路径穿越。
//!
//! 节点任务 panic 或结果通道关闭时节点会被标成 `failed`，不会留在 `running`。
//! 节点已被外部取消或取代时，写回遇到 `InvalidTransition` 按幂等跳过并记日志。

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::FutureExt;
use rig_core::DynModel;
use rig_core::completion::{Message, Usage};
use rig_core::operation::Completion;
use rig_core::tool::DynamicTool;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;

use iris_core::infer::{Cancel, End, Inference};
use iris_core::store::SessionStore;

use super::add_usage;
use super::input::{self, NodeInput};
use super::model::{
    Actor, Agent, Applied, Graph, GraphError, GraphStatus, Node, NodeStatus, Role, WriteOp,
    valid_id,
};

/// 关闭图时等节点结果的最长时间；超时后 abort 剩余节点任务。
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// 每个节点数据库里的会话名。
const CONTEXT_SESSION: &str = "context";

/// 按图内智能体构造模型句柄。
///
/// 测试注入 rig 的 `MockCompletionModel`；daemon 用 `Config::build_model` 按
/// `Agent::model` 注入真实模型。
pub type ModelFactory = Arc<dyn Fn(&Agent) -> DynModel<Completion> + Send + Sync>;

/// 可失败的模型工厂：按图内智能体构造模型，失败时返回错误说明。
///
/// 构造失败不 panic，也不拖垮执行器：节点把它当作一次失败尝试，最终以带说明
/// 的 `failed` 节点落盘。`Executor::new` 仍接收不会失败的 [`ModelFactory`]，
/// 用 [`Executor::new_fallible`] 可以注入会失败的工厂。
pub type TryModelFactory =
    Arc<dyn Fn(&Agent) -> Result<DynModel<Completion>, String> + Send + Sync>;

/// 按图内智能体构造工具集合。角色工具白名单由调用方决定。
pub type ToolsFactory = Arc<dyn Fn(&Agent) -> Vec<DynamicTool> + Send + Sync>;

/// 保存回调：执行器每次改图后把一个图快照交给它落盘。
pub type SaveFn = Arc<
    dyn Fn(Graph) -> Pin<Box<dyn Future<Output = Result<(), GraphError>> + Send>> + Send + Sync,
>;

/// 空工具集。
pub fn no_tools() -> ToolsFactory {
    Arc::new(|_agent: &Agent| Vec::new())
}

/// 什么都不做的保存回调，给测试或临时执行用。
pub fn no_save() -> SaveFn {
    Arc::new(
        |_graph: Graph| -> Pin<Box<dyn Future<Output = Result<(), GraphError>> + Send>> {
            Box::pin(async { Ok(()) })
        },
    )
}

/// 把图以 TOML 写到指定路径的保存回调。
pub fn save_to_path(path: impl Into<PathBuf>) -> SaveFn {
    let path = path.into();
    Arc::new(
        move |graph: Graph| -> Pin<Box<dyn Future<Output = Result<(), GraphError>> + Send>> {
            let path = path.clone();
            Box::pin(async move { graph.save(path).await })
        },
    )
}

/// 执行控制句柄：可从另一处暂停、恢复或立刻取消，不影响正在进行的 `run`/`step`。
///
/// 取消是单向的（底层是 `Inference` 的 [`Cancel`]）：置位后在飞推理在下一个
/// 检查点收手，节点标 `cancelled`，之后的 `run`/`step` 不再调度。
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

/// 建共享的模型并发信号量，并发数下限为 1。
///
/// daemon 按配置建全局信号量时用它，避免 `Semaphore::new(0)` 把节点永久挂住。
pub fn model_semaphore(concurrency: usize) -> Arc<Semaphore> {
    Arc::new(Semaphore::new(concurrency.max(1)))
}

/// 执行器配置。
#[derive(Clone)]
pub struct ExecutorConfig {
    /// 每图同时运行的节点数上限 N；0 按 1 处理。
    pub max_parallel: usize,
    /// 全局模型并发信号量；多张图共享同一个。用 [`model_semaphore`] 构造。
    pub model_slots: Arc<Semaphore>,
    /// 节点失败后的重试次数 k；总尝试次数是 k + 1。
    pub retries: usize,
    /// 节点上下文库目录。每节点一个 `<节点 id>.db`。
    pub context_dir: PathBuf,
    /// 节点上下文 token 上限。
    pub max_context_tokens: usize,
}

impl ExecutorConfig {
    /// 默认配置，只指定上下文目录。
    ///
    /// 默认并行 4、全局模型并发 4、重试 1 次、上下文上限 32000 token。
    pub fn new(context_dir: impl Into<PathBuf>) -> Self {
        Self {
            max_parallel: 4,
            model_slots: model_semaphore(4),
            retries: 1,
            context_dir: context_dir.into(),
            max_context_tokens: 32_000,
        }
    }

    /// 用给定的全局模型并发数建配置；并发数低于 1 按 1 处理。
    pub fn with_model_concurrency(context_dir: impl Into<PathBuf>, concurrency: usize) -> Self {
        let mut config = Self::new(context_dir);
        config.model_slots = model_semaphore(concurrency);
        config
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
    /// 本轮累计用量（各节点各次尝试之和）。
    pub usage: Usage,
}

/// 单图执行器。
///
/// 执行器持有图，节点任务通过消息通道交回结果。调用方先建好并校验图，再构造
/// 执行器，用 [`Executor::step`] 推一轮或用 [`Executor::run`] 跑到没有前沿。
pub struct Executor {
    graph: Graph,
    config: ExecutorConfig,
    model: TryModelFactory,
    tools: ToolsFactory,
    save: SaveFn,
    control: Control,
    /// 在飞节点任务句柄：节点 id 到 tokio 任务。结果写回时清理，关闭时 abort。
    tasks: HashMap<String, JoinHandle<()>>,
}

impl Executor {
    /// 用图、配置、模型/工具工厂与保存回调建执行器。
    ///
    /// `max_parallel` 为 0 时按 1 处理，避免节点永远不被调度。
    /// `model` 不会失败；需要把模型构造失败落成节点失败时用
    /// [`Executor::new_fallible`]。
    pub fn new(
        graph: Graph,
        config: ExecutorConfig,
        model: ModelFactory,
        tools: ToolsFactory,
        save: SaveFn,
    ) -> Self {
        let model: TryModelFactory = Arc::new(move |agent: &Agent| Ok(model(agent)));
        Self::new_fallible(graph, config, model, tools, save)
    }

    /// 用可失败的模型工厂建执行器。
    ///
    /// 工厂返回 `Err` 时节点尝试失败，说明原样写进节点的 `note`；重试次数与其他
    /// 失败一样受 `ExecutorConfig::retries` 控制。
    pub fn new_fallible(
        graph: Graph,
        mut config: ExecutorConfig,
        model: TryModelFactory,
        tools: ToolsFactory,
        save: SaveFn,
    ) -> Self {
        config.max_parallel = config.max_parallel.max(1);
        Self {
            graph,
            config,
            model,
            tools,
            save,
            control: Control::default(),
            tasks: HashMap::new(),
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

    /// 对图执行一次外部写操作，带调用方给的 `rev` 做版本检查，并落盘。
    ///
    /// 单图上限与滚动日志由 [`Graph::apply`] 统一检查。daemon 在两步执行之间
    /// 改图可以用它；执行器正在 `run` 时不能并发调用，并发访问走 daemon 会话的
    /// 消息通道。保存失败会回滚内存图并返回错误。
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
    ///
    /// 不连锁：这一轮新解锁的节点留到下一轮。暂停或已取消时不启动新节点。
    /// 启动节点中途出错时不丢已启动节点：先等它们结果写回，再返回错误；
    /// 节点任务 panic 或结果通道关闭时，剩余节点标 `failed`，不会留在 `running`。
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
    ///
    /// 暂停时只停调度：在飞节点结束后本轮返回；恢复后再次调用会重新算前沿。
    /// 启动/写回中途出错时先等已启动节点结果写回（或标 `failed`）再返回错误，
    /// 不会把在飞节点丢在 `running`。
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
    ///
    /// 总是返回已经启动成功的节点 id 列表与可能出现的第一个错误，调用方先
    /// 把已启动数量计入在飞，再处理错误，不会因为中途失败丢掉已启动节点。
    ///
    /// 给 daemon 的每图会话任务用：会话任务在 `select!` 里同时处理外部请求与
    /// 节点结果，不被 `step`/`run` 的长等待阻塞。节点结果通过 `tx` 交回，调用方
    /// 再交给 [`Executor::finish_node`] 写回图。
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
    ///
    /// 步骤：
    /// 1. 置位取消，让推理在下一个检查点收手；
    /// 2. 最多等 [`SHUTDOWN_TIMEOUT`] 收节点结果并写回；
    /// 3. 仍未结束的任务 `abort()` 并 await，确保任务与节点上下文存储
    ///    真正退出；
    /// 4. 写出收尾期间已到通道里的结果，再把仍为 `running` 的节点写回
    ///    `cancelled`（说明「图已关闭，在飞节点取消」）并落盘。
    ///
    /// 由 daemon 会话在关闭/删除图与进程退出时调用。
    pub(crate) async fn shutdown(&mut self, outcomes: &mut mpsc::UnboundedReceiver<NodeOutcome>) {
        self.control.cancel();
        let deadline = tokio::time::Instant::now() + SHUTDOWN_TIMEOUT;
        while !self.tasks.is_empty() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, outcomes.recv()).await {
                Ok(Some(outcome)) => {
                    let outcome = outcome_for_shutdown(outcome);
                    if let Some(handle) = self.tasks.remove(&outcome.node) {
                        let _ = handle.await;
                    }
                    let mut report = Report::default();
                    if let Err(error) = self.apply_outcome(outcome, &mut report).await {
                        eprintln!("khala：关闭图时写回节点结果失败：{error}");
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
        // 超时或提前结束：abort 剩余任务并等它们退出。
        let handles: Vec<(String, JoinHandle<()>)> = self.tasks.drain().collect();
        for (_, handle) in &handles {
            handle.abort();
        }
        for (_, handle) in handles {
            let _ = handle.await;
        }
        // 收尾期间可能还有已发到通道里的结果，先写回。
        let mut report = Report::default();
        while let Ok(outcome) = outcomes.try_recv() {
            let outcome = outcome_for_shutdown(outcome);
            if let Err(error) = self.apply_outcome(outcome, &mut report).await {
                eprintln!("khala：关闭图时写回节点结果失败：{error}");
            }
        }
        // 仍未结束的 running 节点写回 cancelled 并落盘。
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
            };
            if let Err(error) = self.write(&Actor::system(), rev, op).await {
                eprintln!("khala：关闭图时取消节点失败：{error}");
            }
        }
    }

    // -- 内部实现 ----------------------------------------------------------

    /// 等待并写回待收节点结果，把第一个写回错误记到 `first_error`。
    ///
    /// 结果通道关闭时把剩余节点标 `failed`，不把它们留在 `running`。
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

    /// 可以启动的节点 id。暂停、取消或图已结束时返回空。
    ///
    /// 拼上下文路径前先在这里校验 id，非法 id 直接报错，不启动任何节点。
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

    /// 写图并把快照交给保存回调；保存失败回滚内存图，避免内存领先磁盘。
    async fn write_current(&mut self, actor: &Actor, op: WriteOp) -> Result<(), GraphError> {
        let before = self.graph.clone();
        let rev = before.rev;
        self.graph.apply(actor, rev, op)?;
        self.save_or_rollback(before).await
    }

    /// 把当前图交给保存回调；失败时恢复成 `before` 并上抛错误。
    async fn save_or_rollback(&mut self, before: Graph) -> Result<(), GraphError> {
        let save = self.save.clone();
        if let Err(error) = save(self.graph.clone()).await {
            self.graph = before;
            return Err(error);
        }
        Ok(())
    }

    /// 追加一条跳过日志并落盘；保存失败回滚。
    async fn write_skip_log(&mut self, actor: &Actor, detail: String) -> Result<(), GraphError> {
        let before = self.graph.clone();
        let rev = before.rev;
        self.graph.record(actor, rev, "skip", detail)?;
        self.save_or_rollback(before).await
    }

    /// 领取节点并起一个节点任务。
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
        // 防御性检查：即使图未经过 validate，拼上下文文件路径前也不允许不安全 id。
        if !valid_id(&node.id) {
            return Err(GraphError::InvalidId(format!("节点 id {:?}", node.id)));
        }
        let agent = self
            .graph
            .agent(&node.agent)
            .cloned()
            .ok_or_else(|| GraphError::UnknownAgent(node.agent.clone()))?;
        let actor = Actor::agent(agent.id.clone(), agent.role);
        let input = input::build(&self.graph, node_id, self.config.max_context_tokens)?;
        self.write_current(
            &actor,
            WriteOp::Claim {
                node: node_id.to_string(),
            },
        )
        .await?;

        let worker = NodeWorker {
            context_dir: self.config.context_dir.clone(),
            cancel: self.control.cancel.clone(),
            slots: self.config.model_slots.clone(),
            retries: self.config.retries,
            model: self.model.clone(),
            tools: self.tools.clone(),
        };
        let tx = tx.clone();
        let key = node.id.clone();
        let handle = tokio::spawn(async move {
            let id = node.id.clone();
            let outcome = match AssertUnwindSafe(worker.run(node, agent, input))
                .catch_unwind()
                .await
            {
                Ok(outcome) => outcome,
                Err(_) => NodeOutcome::failed(id, "节点任务 panic".to_string(), Usage::default()),
            };
            let _ = tx.send(outcome);
        });
        self.tasks.insert(key, handle);
        Ok(())
    }

    /// 把节点任务的结果写回图并落盘。
    ///
    /// 节点已被外部取消或取代时，写回遇到 `InvalidTransition` 按幂等跳过，
    /// 记一条日志后继续，不影响本轮其他结果。
    async fn apply_outcome(
        &mut self,
        outcome: NodeOutcome,
        report: &mut Report,
    ) -> Result<(), GraphError> {
        // 节点任务已交回结果，清理句柄。
        self.tasks.remove(&outcome.node);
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
        let actor = Actor::agent(agent.id, agent.role);
        let kind = outcome.kind;
        let node_id = outcome.node.clone();
        let usage = outcome.usage;
        let op = match kind {
            OutcomeKind::Done => WriteOp::Submit {
                node: outcome.node,
                result: outcome.result.unwrap_or_default(),
                usage,
            },
            OutcomeKind::Failed => WriteOp::Fail {
                node: outcome.node,
                note: outcome.note,
                usage,
            },
            OutcomeKind::Cancelled => WriteOp::Cancel {
                node: outcome.node,
                note: outcome.note,
                usage,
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
            Err(error) => Err(error),
        }
    }
}

/// 节点任务共享的上下文：目录、取消标记、并发信号量、重试次数与工厂。
#[derive(Clone)]
struct NodeWorker {
    context_dir: PathBuf,
    cancel: Cancel,
    slots: Arc<Semaphore>,
    retries: usize,
    model: TryModelFactory,
    tools: ToolsFactory,
}

impl NodeWorker {
    /// 跑一个节点（含重试），返回最终结果。
    async fn run(&self, node: Node, agent: Agent, input: NodeInput) -> NodeOutcome {
        // 防御性检查：节点 id 只允许安全字符，避免拼路径时穿越目录。
        if !valid_id(&node.id) {
            return NodeOutcome::failed(
                node.id.clone(),
                "节点 id 不合法，拒绝建上下文文件".to_string(),
                Usage::default(),
            );
        }
        let path = self.context_dir.join(format!("{}.db", node.id));
        let mut usage = Usage::default();
        let mut note = String::new();
        for _ in 0..self.retries + 1 {
            if self.cancel.is_cancelled() {
                return NodeOutcome::cancelled(node.id.clone(), usage, "已取消".to_string());
            }
            match self.attempt(&agent, &input, &path).await {
                Attempt::Done { text, usage: used } => {
                    add_usage(&mut usage, used);
                    return NodeOutcome::done(node.id.clone(), text, usage);
                }
                Attempt::Cancelled { usage: used } => {
                    add_usage(&mut usage, used);
                    return NodeOutcome::cancelled(node.id.clone(), usage, "已取消".to_string());
                }
                Attempt::Failed {
                    note: reason,
                    usage: used,
                } => {
                    add_usage(&mut usage, used);
                    note = reason;
                }
            }
        }
        NodeOutcome::failed(node.id.clone(), note, usage)
    }

    /// 一次尝试：重建节点上下文库，写系统提示与指令，调一次推理。
    async fn attempt(&self, agent: &Agent, input: &NodeInput, path: &Path) -> Attempt {
        if let Some(parent) = path.parent()
            && let Err(error) = tokio::fs::create_dir_all(parent).await
        {
            return Attempt::Failed {
                note: format!("建节点上下文目录失败：{error}"),
                usage: Usage::default(),
            };
        }
        // 每轮重试重建数据库，避免把上一轮失败的消息带进新上下文。
        let _ = tokio::fs::remove_file(path).await;
        let store = match SessionStore::open(path).await {
            Ok(store) => store,
            Err(error) => {
                return Attempt::Failed {
                    note: format!("打开节点上下文失败：{error}"),
                    usage: Usage::default(),
                };
            }
        };

        let tools = (self.tools)(agent);
        let system = node_prompt(agent, &tools);
        let model = match (self.model)(agent) {
            Ok(model) => model,
            Err(note) => {
                return Attempt::Failed {
                    note: format!("构造模型失败：{note}"),
                    usage: Usage::default(),
                };
            }
        };
        let mut context = match store.load(CONTEXT_SESSION).await {
            Ok(context) => context,
            Err(error) => {
                return Attempt::Failed {
                    note: format!("打开节点上下文失败：{error}"),
                    usage: Usage::default(),
                };
            }
        };
        context.push(Message::system(system)).await;
        context.push(Message::user(input.text.clone())).await;
        if let Err(error) = store.save(CONTEXT_SESSION, &context).await {
            return Attempt::Failed {
                note: format!("保存节点上下文失败：{error}"),
                usage: Usage::default(),
            };
        }

        let mut inference = Inference::new(model, context)
            .with_tools(tools)
            .with_cancel(self.cancel.clone());

        // 全局模型并发上限：整次推理（含工具循环）持有一个许可。
        let permit = match self.slots.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => {
                return Attempt::Failed {
                    note: "模型并发信号量已关闭".to_string(),
                    usage: Usage::default(),
                };
            }
        };
        let result = inference.run().await;
        drop(permit);

        // 把节点上下文落盘。保存失败只警告，不推翻这轮推理结果。
        let context = inference.into_context();
        if let Err(error) = store.save(CONTEXT_SESSION, &context).await {
            eprintln!("khala：保存节点上下文失败：{error}");
        }
        drop(context);

        match result {
            Ok(run) => {
                let text = run.text();
                let used = run.usage;
                match run.end {
                    End::Answer => Attempt::Done { text, usage: used },
                    End::Cancelled => Attempt::Cancelled { usage: used },
                    other => Attempt::Failed {
                        note: format!("推理没有正常结束：{other:?}"),
                        usage: used,
                    },
                }
            }
            Err(error) => Attempt::Failed {
                note: error.to_string(),
                usage: Usage::default(),
            },
        }
    }
}

/// 按图内角色生成节点系统提示。
///
/// 节点不是通用编码助手：提示词写明当前角色职责、实际可用的工具与图操作规则。
/// 工具清单不写死，工具增减后提示自动跟着变。
fn node_prompt(agent: &Agent, tools: &[DynamicTool]) -> String {
    let duty = match agent.role {
        Role::Planner => {
            "角色 planner：把目标拆成节点并连边，必要时修订或取代节点，验收结果并结束图。"
        }
        Role::Scout => "角色 scout：查清事实与资料，把结论写进回答，需要留存时加到图上下文。",
        Role::Worker => "角色 worker：完成分配的具体任务，把结果写进回答。",
        Role::Deliverer => "角色 deliverer：整理交付物，通过验收并结束图。",
        Role::System => "角色 system：图外的系统角色。",
    };
    let mut text = format!(
        "你是运行在 iris 图里的智能体 {}（{}）。\n{duty}\n",
        agent.id, agent.role
    );

    if tools.is_empty() {
        text.push_str("\n这次没有可用工具。依据已有信息直接回答，需要工具时说明缺什么。\n");
    } else {
        text.push_str("\n可用工具：\n");
        for tool in tools {
            let definition = tool.definition();
            let summary = definition
                .description
                .lines()
                .next()
                .unwrap_or_default()
                .trim();
            text.push_str(&format!("- {}: {summary}\n", definition.name));
        }
    }

    text.push_str(
        "\n规则：\n\
         - 回答保持简短，直接给出这个节点的结果。\n\
         - 一次工具调用只做一件事，读清结果再决定下一步。\n",
    );
    if tools.iter().any(|tool| tool.name().as_str() == "graph") {
        text.push_str("- 需要查看或修改当前图时用 graph 工具；写操作受图内角色与领取人限制。\n");
    }
    if tools.iter().any(|tool| tool.name().as_str() == "shell") {
        text.push_str(
            "- shell 工具必须带 action：action = \"run\" 默认在后台启动并立刻返回，需要等它结束时显式给 mode = \"foreground\"；之后用 action = \"output\" 读输出、action = \"send\" 写输入、action = \"kill\" 结束会话，action = \"list\" 列出会话。\n",
        );
    }
    text
}

/// 节点任务的最终结果。
///
/// 只在本 crate 内由执行器与 daemon 会话任务传递；外部只通过 [`Report`] 看结果。
pub(crate) struct NodeOutcome {
    node: String,
    kind: OutcomeKind,
    result: Option<String>,
    usage: Usage,
    note: String,
}

impl NodeOutcome {
    fn done(node: String, result: String, usage: Usage) -> Self {
        Self {
            node,
            kind: OutcomeKind::Done,
            result: Some(result),
            usage,
            note: String::new(),
        }
    }

    fn failed(node: String, note: String, usage: Usage) -> Self {
        Self {
            node,
            kind: OutcomeKind::Failed,
            result: None,
            usage,
            note,
        }
    }

    fn cancelled(node: String, usage: Usage, note: String) -> Self {
        Self {
            node,
            kind: OutcomeKind::Cancelled,
            result: None,
            usage,
            note,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutcomeKind {
    Done,
    Failed,
    Cancelled,
}

/// 关闭图时收到的取消结果也统一用关闭说明：工具执行期间取消现在会很快返回，
/// 不能让它绕过“图已关闭”的备注。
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
    Done { text: String, usage: Usage },
    Cancelled { usage: Usage },
    Failed { note: String, usage: Usage },
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use rig_core::completion::message::ToolName;
    use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
    use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};
    use rig_core::wasm_compat::WasmBoxedFuture;
    use serde_json::json;
    use tokio::sync::Notify;

    use super::*;
    use crate::graph::MAX_NODES;
    use crate::graph::model::{EdgeKind, Entry, NodeStatus, Role};
    use iris_core::tool::ShellTool;

    /// 一轮流式回复：给定事件后面补一个结束帧。
    fn turn(mut events: Vec<MockStreamEvent>, usage: Usage) -> Vec<MockStreamEvent> {
        events.push(MockStreamEvent::final_response(usage));
        events
    }

    fn text_turn(text: &str) -> Vec<MockStreamEvent> {
        turn(vec![MockStreamEvent::text(text)], Usage::default())
    }

    fn error_turn(message: &str) -> Vec<MockStreamEvent> {
        vec![MockStreamEvent::error(message)]
    }

    fn tool_call_turn(name: &str) -> Vec<MockStreamEvent> {
        turn(
            vec![MockStreamEvent::tool_call("call_1", name, json!({}))],
            Usage::default(),
        )
    }

    /// 测试用工具：通知测试已开始，等测试放行后返回。
    fn waiting_tool(started: Arc<Notify>, release: Arc<Notify>) -> DynamicTool {
        DynamicTool::new(
            ToolName::new("wait").unwrap(),
            "等测试放行",
            json!({"type": "object"}),
            move |_arguments: serde_json::Value| -> WasmBoxedFuture<
                'static,
                Result<ToolOutput, ToolExecutionError>,
            > {
                let started = started.clone();
                let release = release.clone();
                Box::pin(async move {
                    started.notify_one();
                    release.notified().await;
                    Ok(ToolOutput::text("好了"))
                })
            },
        )
    }

    fn model_factory(model: MockCompletionModel) -> ModelFactory {
        Arc::new(move |_agent: &Agent| model.clone().erase())
    }

    /// 第 `fail_call` 次保存失败的保存回调（从 1 计数）。
    fn failing_on_call(fail_call: usize) -> SaveFn {
        let calls = Arc::new(AtomicUsize::new(0));
        Arc::new(
            move |_graph: Graph| -> Pin<Box<dyn Future<Output = Result<(), GraphError>> + Send>> {
                let calls = calls.clone();
                Box::pin(async move {
                    let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if call == fail_call {
                        Err(GraphError::Invalid(format!("注入保存失败 #{call}")))
                    } else {
                        Ok(())
                    }
                })
            },
        )
    }

    fn temp_dir(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("the-iris-graph-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn base_graph() -> Graph {
        let mut graph = Graph::new("g", "目标", "验收标准");
        let rev = graph.rev;
        graph
            .apply(
                &Actor::system(),
                rev,
                WriteOp::AddAgent {
                    agent: Agent {
                        id: "w".into(),
                        role: Role::Worker,
                        model: "mock".into(),
                        tools: Vec::new(),
                    },
                },
            )
            .unwrap();
        graph
    }

    fn pending(id: &str, needs: &[&str]) -> Node {
        Node {
            id: id.into(),
            title: format!("节点{id}"),
            agent: "w".into(),
            payload: format!("做{id}"),
            needs: needs.iter().map(|need| (*need).to_string()).collect(),
            context: Vec::new(),
            status: NodeStatus::Pending,
            result: None,
            note: None,
            usage: Usage::default(),
        }
    }

    fn add_node(graph: &mut Graph, node: Node) {
        let rev = graph.rev;
        graph
            .apply(
                &Actor::system(),
                rev,
                WriteOp::AddNode {
                    node: Box::new(node),
                },
            )
            .unwrap();
    }

    fn link(graph: &mut Graph, from: &str, to: &str, kind: EdgeKind) {
        let rev = graph.rev;
        graph
            .apply(
                &Actor::system(),
                rev,
                WriteOp::Link {
                    from: from.into(),
                    to: to.into(),
                    kind,
                },
            )
            .unwrap();
    }

    fn config(dir: &Path) -> ExecutorConfig {
        ExecutorConfig {
            max_parallel: 1,
            model_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            retries: 0,
            context_dir: dir.to_path_buf(),
            max_context_tokens: 4_000,
        }
    }

    fn ids(values: &[String]) -> Vec<&str> {
        values.iter().map(String::as_str).collect()
    }

    #[tokio::test]
    async fn 用量记录() {
        let dir = temp_dir("usage");
        let usage = Usage::new()
            .input_tokens(10)
            .output_tokens(5)
            .total_tokens(15);
        let model = MockCompletionModel::from_stream_turns([turn(
            vec![MockStreamEvent::text("答")],
            usage,
        )]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        let mut executor = Executor::new(
            graph,
            config(&dir),
            model_factory(model),
            no_tools(),
            no_save(),
        );

        let report = executor.step().await.unwrap();
        assert_eq!(ids(&report.started), ["a"]);
        assert_eq!(ids(&report.done), ["a"]);
        assert_eq!(report.usage, usage);

        let node = executor.graph().node("a").unwrap();
        assert_eq!(node.status, NodeStatus::Done);
        assert_eq!(node.result.as_deref(), Some("答"));
        assert_eq!(node.usage, usage, "用量直接复用 rig 的 Usage");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 重试后成功() {
        let dir = temp_dir("retry-ok");
        let model = MockCompletionModel::from_stream_turns([
            error_turn("厂商拒绝了"),
            error_turn("厂商又拒绝了"),
            text_turn("终于好了"),
        ]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        let mut cfg = config(&dir);
        cfg.retries = 2;
        let mut executor = Executor::new(
            graph,
            cfg,
            model_factory(model.clone()),
            no_tools(),
            no_save(),
        );

        let report = executor.step().await.unwrap();
        assert_eq!(ids(&report.done), ["a"]);
        assert!(report.failed.is_empty());
        let node = executor.graph().node("a").unwrap();
        assert_eq!(node.status, NodeStatus::Done);
        assert_eq!(node.result.as_deref(), Some("终于好了"));
        assert_eq!(model.requests().len(), 3, "两次失败加一次成功");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 重试耗尽标失败() {
        let dir = temp_dir("retry-fail");
        let model = MockCompletionModel::from_stream_turns([
            error_turn("第一次失败"),
            error_turn("第二次失败"),
        ]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        let mut cfg = config(&dir);
        cfg.retries = 1;
        let mut executor = Executor::new(
            graph,
            cfg,
            model_factory(model.clone()),
            no_tools(),
            no_save(),
        );

        let report = executor.step().await.unwrap();
        assert_eq!(ids(&report.failed), ["a"]);
        assert!(report.done.is_empty());
        let node = executor.graph().node("a").unwrap();
        assert_eq!(node.status, NodeStatus::Failed);
        assert!(node.result.is_none());
        assert!(
            node.note
                .as_deref()
                .unwrap_or_default()
                .contains("第二次失败"),
            "实得 {:?}",
            node.note
        );
        assert_eq!(model.requests().len(), 2);
        assert!(executor.graph().is_quiescent());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 节点上下文文件含自身条目与上游结果() {
        let dir = temp_dir("context-file");
        let model = MockCompletionModel::from_stream_turns([text_turn("节点回答")]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        add_node(&mut graph, pending("b", &["a"]));
        let rev = graph.rev;
        graph
            .apply(&Actor::system(), rev, WriteOp::Claim { node: "a".into() })
            .unwrap();
        let rev = graph.rev;
        graph
            .apply(
                &Actor::system(),
                rev,
                WriteOp::Submit {
                    node: "a".into(),
                    result: "上游结果甲".into(),
                    usage: Usage::default(),
                },
            )
            .unwrap();
        let rev = graph.rev;
        graph
            .apply(
                &Actor::system(),
                rev,
                WriteOp::AddContext {
                    entry: Entry::new("e1", "b", "note", "自身条目内容"),
                },
            )
            .unwrap();

        let mut executor = Executor::new(
            graph,
            config(&dir),
            model_factory(model),
            no_tools(),
            no_save(),
        );
        let report = executor.step().await.unwrap();
        assert_eq!(ids(&report.started), ["b"], "a 已完成，只剩 b");
        assert_eq!(
            executor.graph().node("b").unwrap().result.as_deref(),
            Some("节点回答")
        );

        let path = dir.join("b.db");
        let store = SessionStore::open(&path).await.unwrap();
        let context = store.load(CONTEXT_SESSION).await.unwrap();
        assert_eq!(context.len(), 3, "系统提示、用户指令、助手回答");
        let text = serde_json::to_string(context.messages()).unwrap();
        assert!(text.contains("上游结果甲"), "直接上游继承");
        assert!(text.contains("自身条目内容"), "自身条目");
        assert!(text.contains("节点回答"));
        assert!(text.contains("iris"), "节点提示词包含 iris");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 暂停只停调度在飞自然结束() {
        let dir = temp_dir("pause");
        let model = MockCompletionModel::from_stream_turns([
            tool_call_turn("wait"),
            text_turn("A完成"),
            text_turn("B完成"),
        ]);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let tools: ToolsFactory = {
            let started = started.clone();
            let release = release.clone();
            Arc::new(move |_agent: &Agent| vec![waiting_tool(started.clone(), release.clone())])
        };
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        add_node(&mut graph, pending("b", &[]));
        link(&mut graph, "a", "b", EdgeKind::Needs);
        let mut executor =
            Executor::new(graph, config(&dir), model_factory(model), tools, no_save());
        let control = executor.control();

        let report = {
            let run_fut = executor.run();
            tokio::pin!(run_fut);
            let started_wait = started.clone();
            tokio::select! {
                _ = started_wait.notified() => {}
                result = &mut run_fut => panic!("run 提前结束：{result:?}"),
            }
            // a 还在工具里等；暂停只停调度，不打断在飞。
            control.pause();
            release.notify_one();
            run_fut.await.unwrap()
        };

        assert_eq!(ids(&report.started), ["a"], "暂停后不再起 b");
        assert_eq!(ids(&report.done), ["a"], "a 自然结束");
        assert_eq!(executor.graph().node("a").unwrap().status, NodeStatus::Done);
        assert_eq!(
            executor.graph().node("a").unwrap().result.as_deref(),
            Some("A完成")
        );
        assert_eq!(
            executor.graph().node("b").unwrap().status,
            NodeStatus::Pending
        );
        assert!(executor.graph().is_quiescent());

        // 恢复后重新算前沿。
        control.resume();
        let report = executor.run().await.unwrap();
        assert_eq!(ids(&report.started), ["b"]);
        assert_eq!(ids(&report.done), ["b"]);
        assert_eq!(
            executor.graph().node("b").unwrap().result.as_deref(),
            Some("B完成")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 取消在飞节点() {
        let dir = temp_dir("cancel");
        let model =
            MockCompletionModel::from_stream_turns([tool_call_turn("wait"), text_turn("不该出现")]);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let tools: ToolsFactory = {
            let started = started.clone();
            let release = release.clone();
            Arc::new(move |_agent: &Agent| vec![waiting_tool(started.clone(), release.clone())])
        };
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        let mut executor = Executor::new(
            graph,
            config(&dir),
            model_factory(model.clone()),
            tools,
            no_save(),
        );
        let control = executor.control();

        let report = {
            let run_fut = executor.run();
            tokio::pin!(run_fut);
            let started_wait = started.clone();
            tokio::select! {
                _ = started_wait.notified() => {}
                result = &mut run_fut => panic!("run 提前结束：{result:?}"),
            }
            // 立刻停：用 Inference 的 Cancel 句柄，工具返回后在步界收手。
            control.cancel();
            release.notify_one();
            run_fut.await.unwrap()
        };

        assert_eq!(ids(&report.started), ["a"]);
        assert_eq!(ids(&report.cancelled), ["a"]);
        assert!(report.done.is_empty());
        let node = executor.graph().node("a").unwrap();
        assert_eq!(node.status, NodeStatus::Cancelled);
        assert!(node.result.is_none());
        assert!(
            node.note.as_deref().unwrap_or_default().contains("取消"),
            "实得 {:?}",
            node.note
        );
        assert!(executor.graph().is_quiescent());
        assert_eq!(model.requests().len(), 1, "取消后不该进入下一轮");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn step_每轮最多起并行上限个() {
        let dir = temp_dir("step-limit");
        let model = MockCompletionModel::from_stream_turns([text_turn("一"), text_turn("二")]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        add_node(&mut graph, pending("b", &[]));
        let mut cfg = config(&dir);
        cfg.max_parallel = 1;
        let mut executor = Executor::new(graph, cfg, model_factory(model), no_tools(), no_save());

        let first = executor.step().await.unwrap();
        assert_eq!(ids(&first.started), ["a"]);
        assert_eq!(ids(&first.done), ["a"]);
        assert_eq!(
            executor.graph().node("b").unwrap().status,
            NodeStatus::Pending
        );

        let second = executor.step().await.unwrap();
        assert_eq!(ids(&second.started), ["b"]);
        assert_eq!(ids(&second.done), ["b"]);
        assert_eq!(
            executor.graph().node("b").unwrap().result.as_deref(),
            Some("二")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn step_跑一轮前沿不连锁() {
        let dir = temp_dir("step-chain");
        let model = MockCompletionModel::from_stream_turns([text_turn("甲"), text_turn("乙")]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        add_node(&mut graph, pending("b", &["a"]));
        let mut cfg = config(&dir);
        cfg.max_parallel = 2;
        let mut executor = Executor::new(graph, cfg, model_factory(model), no_tools(), no_save());

        let first = executor.step().await.unwrap();
        assert_eq!(ids(&first.started), ["a"]);
        assert_eq!(ids(&first.done), ["a"]);
        assert_eq!(
            executor.graph().node("b").unwrap().status,
            NodeStatus::Pending,
            "新解锁的 b 留到下一轮"
        );

        let second = executor.step().await.unwrap();
        assert_eq!(ids(&second.started), ["b"]);
        assert_eq!(ids(&second.done), ["b"]);

        let third = executor.step().await.unwrap();
        assert!(third.started.is_empty());
        assert!(third.done.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_跑到没有前沿且无在飞() {
        let dir = temp_dir("run-chain");
        let model = MockCompletionModel::from_stream_turns([
            text_turn("一"),
            text_turn("二"),
            text_turn("三"),
        ]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        add_node(&mut graph, pending("b", &["a"]));
        add_node(&mut graph, pending("c", &["b"]));
        let mut executor = Executor::new(
            graph,
            config(&dir),
            model_factory(model),
            no_tools(),
            no_save(),
        );

        let report = executor.run().await.unwrap();
        assert_eq!(ids(&report.started), ["a", "b", "c"]);
        assert_eq!(ids(&report.done), ["a", "b", "c"]);
        for (id, expected) in [("a", "一"), ("b", "二"), ("c", "三")] {
            assert_eq!(
                executor.graph().node(id).unwrap().result.as_deref(),
                Some(expected)
            );
        }
        assert!(executor.graph().frontier().is_empty());
        assert!(executor.graph().is_quiescent());
        executor.graph().validate().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 非法节点_id_不会拼出目录外路径() {
        let dir = temp_dir("bad-id");
        let outside = dir.parent().unwrap().join("evil.db");
        let _ = std::fs::remove_file(&outside);
        let model = MockCompletionModel::from_stream_turns([text_turn("不该跑")]);
        let mut graph = base_graph();
        // 绕过写操作直接塞进非法 id，测试执行器的防御性检查。
        graph.nodes.push(pending("../evil", &[]));
        let mut executor = Executor::new(
            graph,
            config(&dir),
            model_factory(model),
            no_tools(),
            no_save(),
        );
        let error = executor.step().await.unwrap_err();
        assert!(matches!(error, GraphError::InvalidId(_)), "实得 {error:?}");
        assert!(!outside.exists(), "不能在图目录外建文件");
        assert_eq!(
            executor.graph().node("../evil").unwrap().status,
            NodeStatus::Pending
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 保存失败回滚内存图() {
        let dir = temp_dir("save-rollback");
        let save: SaveFn = Arc::new(
            |_graph: Graph| -> Pin<Box<dyn Future<Output = Result<(), GraphError>> + Send>> {
                Box::pin(async { Err(GraphError::Invalid("保存失败".into())) })
            },
        );
        let model = MockCompletionModel::from_stream_turns([text_turn("不该出现")]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        let mut executor =
            Executor::new(graph, config(&dir), model_factory(model), no_tools(), save);
        let before_rev = executor.graph().rev;
        let before_nodes = executor.graph().nodes.clone();

        let error = executor
            .write(
                &Actor::system(),
                before_rev,
                WriteOp::AddNode {
                    node: Box::new(pending("b", &[])),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");
        assert_eq!(executor.graph().rev, before_rev);
        assert_eq!(executor.graph().nodes, before_nodes);

        // 节点调度时的领取写入也要回滚，不能内存领先磁盘。
        let error = executor.step().await.unwrap_err();
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");
        assert_eq!(executor.graph().rev, before_rev);
        assert_eq!(
            executor.graph().node("a").unwrap().status,
            NodeStatus::Pending
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 节点任务_panic_标失败() {
        let dir = temp_dir("panic");
        let tools: ToolsFactory = Arc::new(|_agent: &Agent| -> Vec<DynamicTool> {
            panic!("测试 panic");
        });
        let model = MockCompletionModel::from_stream_turns([text_turn("不该出现")]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        let mut executor =
            Executor::new(graph, config(&dir), model_factory(model), tools, no_save());

        let report = executor.step().await.unwrap();
        assert_eq!(ids(&report.failed), ["a"]);
        let node = executor.graph().node("a").unwrap();
        assert_eq!(node.status, NodeStatus::Failed);
        assert!(
            node.note.as_deref().unwrap_or_default().contains("panic"),
            "实得 {:?}",
            node.note
        );
        assert!(executor.graph().is_quiescent());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 写回被外部取消时幂等跳过并记日志() {
        let dir = temp_dir("skip-outcome");
        let model = MockCompletionModel::from_stream_turns([text_turn("不用跑")]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        let mut executor = Executor::new(
            graph,
            config(&dir),
            model_factory(model),
            no_tools(),
            no_save(),
        );

        // 模拟外部路径把节点取消。
        let rev = executor.graph.rev;
        executor
            .graph
            .apply(&Actor::system(), rev, WriteOp::Claim { node: "a".into() })
            .unwrap();
        let rev = executor.graph.rev;
        executor
            .graph
            .apply(
                &Actor::system(),
                rev,
                WriteOp::Cancel {
                    node: "a".into(),
                    note: "外部取消".into(),
                    usage: Usage::default(),
                },
            )
            .unwrap();

        let rev_before = executor.graph.rev;
        let mut report = Report::default();
        let outcome = NodeOutcome::done("a".into(), "结果".into(), Usage::new().input_tokens(3));
        executor.apply_outcome(outcome, &mut report).await.unwrap();
        assert!(report.done.is_empty(), "跳过的结果不算完成");
        assert!(report.failed.is_empty());
        assert_eq!(report.usage.input_tokens, Some(3));
        let node = executor.graph().node("a").unwrap();
        assert_eq!(node.status, NodeStatus::Cancelled);
        assert!(node.result.is_none());
        assert_eq!(executor.graph().rev, rev_before + 1, "跳过日志写一次");
        let last = executor.graph().log.last().unwrap();
        assert_eq!(last.op, "skip");
        assert!(last.detail.contains("跳过"), "实得 {}", last.detail);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 修订后执行器继续跑下游() {
        let dir = temp_dir("revise-run");
        let model =
            MockCompletionModel::from_stream_turns([text_turn("A2完成"), text_turn("B完成")]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        add_node(&mut graph, pending("b", &["a"]));
        // A 失败后修订为 A2。
        let rev = graph.rev;
        graph
            .apply(&Actor::system(), rev, WriteOp::Claim { node: "a".into() })
            .unwrap();
        let rev = graph.rev;
        graph
            .apply(
                &Actor::system(),
                rev,
                WriteOp::Fail {
                    node: "a".into(),
                    note: "失败".into(),
                    usage: Usage::default(),
                },
            )
            .unwrap();
        let rev = graph.rev;
        graph
            .apply(
                &Actor::system(),
                rev,
                WriteOp::Revise {
                    node: "a".into(),
                    replacement: Box::new(pending("a2", &[])),
                },
            )
            .unwrap();

        let mut executor = Executor::new(
            graph,
            config(&dir),
            model_factory(model),
            no_tools(),
            no_save(),
        );
        let report = executor.run().await.unwrap();
        assert_eq!(ids(&report.started), ["a2", "b"]);
        assert_eq!(ids(&report.done), ["a2", "b"]);
        assert_eq!(
            executor.graph().node("a").unwrap().status,
            NodeStatus::Superseded
        );
        assert_eq!(
            executor.graph().node("a2").unwrap().result.as_deref(),
            Some("A2完成")
        );
        assert_eq!(
            executor.graph().node("b").unwrap().result.as_deref(),
            Some("B完成")
        );
        executor.graph().validate().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 并行上限为_0_按_1_处理() {
        assert_eq!(model_semaphore(0).available_permits(), 1);
        let dir = temp_dir("zero-parallel");
        let model = MockCompletionModel::from_stream_turns([text_turn("跑")]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        let mut cfg = config(&dir);
        cfg.max_parallel = 0;
        let mut executor = Executor::new(graph, cfg, model_factory(model), no_tools(), no_save());
        let report = executor.step().await.unwrap();
        assert_eq!(ids(&report.started), ["a"]);
        assert_eq!(ids(&report.done), ["a"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn start_frontier_部分失败返回已启动节点并可收尾() {
        let dir = temp_dir("frontier-partial");
        let model = MockCompletionModel::from_stream_turns([text_turn("A完成")]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        add_node(&mut graph, pending("b", &[]));
        let mut cfg = config(&dir);
        cfg.max_parallel = 2;
        let mut executor = Executor::new(
            graph,
            cfg,
            model_factory(model),
            no_tools(),
            failing_on_call(2),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<NodeOutcome>();
        let (started, error) = executor.start_frontier(2, &tx).await;
        assert_eq!(ids(&started), ["a"], "只启动了第一个节点");
        let error = error.expect("第二个节点启动应失败");
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");
        assert_eq!(executor.tasks.len(), 1, "已启动节点被跟踪");
        drop(tx);
        let outcome = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("等节点结果超时")
            .expect("结果通道关闭");
        let mut report = Report::default();
        executor.finish_node(outcome, &mut report).await.unwrap();
        assert_eq!(ids(&report.done), ["a"]);
        assert!(executor.tasks.is_empty(), "结果写回后清理任务句柄");
        assert_eq!(executor.graph().node("a").unwrap().status, NodeStatus::Done);
        assert_eq!(
            executor.graph().node("b").unwrap().status,
            NodeStatus::Pending
        );
        assert!(executor.graph().is_quiescent());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn step_启动中途失败先收尾已启动节点再返回错误() {
        let dir = temp_dir("step-partial");
        let model = MockCompletionModel::from_stream_turns([text_turn("A完成")]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        add_node(&mut graph, pending("b", &[]));
        let mut cfg = config(&dir);
        cfg.max_parallel = 2;
        let mut executor = Executor::new(
            graph,
            cfg,
            model_factory(model),
            no_tools(),
            failing_on_call(2),
        );
        let error = executor.step().await.unwrap_err();
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");
        let node_a = executor.graph().node("a").unwrap();
        assert_eq!(node_a.status, NodeStatus::Done);
        assert_eq!(node_a.result.as_deref(), Some("A完成"));
        assert_eq!(
            executor.graph().node("b").unwrap().status,
            NodeStatus::Pending
        );
        assert!(executor.graph().is_quiescent());
        assert!(executor.tasks.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_启动中途失败先收尾已启动节点再返回错误() {
        let dir = temp_dir("run-partial");
        let model = MockCompletionModel::from_stream_turns([text_turn("A完成")]);
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        add_node(&mut graph, pending("b", &[]));
        let mut cfg = config(&dir);
        cfg.max_parallel = 2;
        let mut executor = Executor::new(
            graph,
            cfg,
            model_factory(model),
            no_tools(),
            failing_on_call(2),
        );
        let error = executor.run().await.unwrap_err();
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");
        let node_a = executor.graph().node("a").unwrap();
        assert_eq!(node_a.status, NodeStatus::Done);
        assert_eq!(node_a.result.as_deref(), Some("A完成"));
        assert_eq!(
            executor.graph().node("b").unwrap().status,
            NodeStatus::Pending
        );
        assert!(executor.graph().is_quiescent());
        assert!(executor.tasks.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn shutdown_取消在飞节点并清理任务() {
        let dir = temp_dir("shutdown");
        let model =
            MockCompletionModel::from_stream_turns([tool_call_turn("wait"), text_turn("不该出现")]);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let tools: ToolsFactory = {
            let started = started.clone();
            let release = release.clone();
            Arc::new(move |_agent: &Agent| vec![waiting_tool(started.clone(), release.clone())])
        };
        let mut graph = base_graph();
        add_node(&mut graph, pending("a", &[]));
        let mut executor =
            Executor::new(graph, config(&dir), model_factory(model), tools, no_save());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<NodeOutcome>();
        let (started_ids, error) = executor.start_frontier(1, &tx).await;
        assert!(error.is_none(), "启动失败：{error:?}");
        assert_eq!(ids(&started_ids), ["a"]);
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("节点 a 没有开始");
        drop(tx);
        tokio::time::timeout(Duration::from_secs(5), executor.shutdown(&mut rx))
            .await
            .expect("shutdown 超时");
        let node = executor.graph().node("a").unwrap();
        assert_eq!(node.status, NodeStatus::Cancelled);
        assert!(
            node.note
                .as_deref()
                .unwrap_or_default()
                .contains("图已关闭"),
            "note: {:?}",
            node.note
        );
        assert!(executor.tasks.is_empty());
        assert!(executor.graph().is_quiescent());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 执行器写路径受单图上限约束且内部写正常() {
        let dir = temp_dir("exec-limit");
        let model = MockCompletionModel::from_stream_turns([text_turn("跑")]);
        let mut graph = base_graph();
        for i in 0..MAX_NODES {
            add_node(&mut graph, pending(&format!("n{i}"), &[]));
        }
        assert_eq!(graph.nodes.len(), MAX_NODES);
        let mut executor = Executor::new(
            graph,
            config(&dir),
            model_factory(model),
            no_tools(),
            no_save(),
        );
        let rev = executor.graph.rev;
        let error = executor
            .write(
                &Actor::system(),
                rev,
                WriteOp::AddNode {
                    node: Box::new(pending("extra", &[])),
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, GraphError::LimitExceeded(_)),
            "实得 {error:?}"
        );
        // 节点数满时执行器内部的领取/提交仍然正常。
        let report = executor.step().await.unwrap();
        assert_eq!(ids(&report.started), ["n0"]);
        assert_eq!(ids(&report.done), ["n0"]);
        assert_eq!(
            executor.graph().node("n0").unwrap().status,
            NodeStatus::Done
        );
        assert_eq!(executor.graph().nodes.len(), MAX_NODES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 节点提示词外壳说明与_schema_对齐() {
        let shell = ShellTool::new().tool();
        let definition = shell.definition();
        let schema = definition.parameters.to_string();
        assert!(schema.contains("\"action\""), "schema: {schema}");
        assert!(schema.contains("\"required\""), "schema: {schema}");

        let agent = Agent {
            id: "w".into(),
            role: Role::Worker,
            model: "mock".into(),
            tools: vec!["shell".into()],
        };
        let prompt = node_prompt(&agent, std::slice::from_ref(&shell));
        assert!(prompt.contains("action = \"run\""), "prompt: {prompt}");
        assert!(prompt.contains("mode = \"foreground\""), "prompt: {prompt}");
        assert!(prompt.contains("action = \"output\""), "prompt: {prompt}");
        assert!(prompt.contains("action = \"send\""), "prompt: {prompt}");
        assert!(prompt.contains("action = \"kill\""), "prompt: {prompt}");
    }
}
