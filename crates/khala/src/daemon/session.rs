//! 每图会话任务与会话句柄。
//!
//! 每张图一个 tokio 任务，独占 `Graph` / `Executor`；外部请求、节点工具写图
//! 与节点结果都通过消息通道交给它串行处理。节点在飞时图任务仍能在 `select!`
//! 里响应外部读写，不会被 `run`/`step` 的长等待阻塞。
//!
//! 外部 MCP 客户端等同 `Actor::system()`；节点工具拿 [`GraphHandle`] 发命令，
//! 走同一套版本检查、权限检查与落盘。

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use rig_core::completion::Usage;
use tokio::sync::{mpsc, oneshot};

use crate::graph::{
    Actor, Applied, Executor, ExecutorConfig, Graph, GraphError, NodeOutcome, Report, SaveFn,
    ToolsFactory, TryModelFactory, WriteOp, add_usage, no_tools,
};

use super::error::OpError;
use super::storage;

/// 会话快照：图本身加上调度状态。
#[derive(Debug, Clone)]
pub struct GraphView {
    /// 图当前状态。
    pub graph: Graph,
    /// 是否处于暂停状态（只停调度）。
    pub paused: bool,
    /// 是否正在自动推进（`run` 在跑）。
    pub running: bool,
    /// 在飞节点数。
    pub in_flight: usize,
    /// 最近一次调度错误（自动推进或 step 启动节点失败），成功后清空。
    pub last_error: Option<String>,
}

/// 一次 `step` 的结果。
#[derive(Debug, Clone, Default)]
pub struct StepReport {
    /// 本轮启动的节点 id。
    pub started: Vec<String>,
    /// 本轮完成的节点 id。
    pub done: Vec<String>,
    /// 本轮最终失败的节点 id。
    pub failed: Vec<String>,
    /// 本轮被取消的节点 id。
    pub cancelled: Vec<String>,
    /// 本轮累计用量。
    pub usage: Usage,
    /// 返回时的图版本。
    pub rev: u64,
}

/// 按图构造节点工具工厂时拿到的上下文。
///
/// [`super::graph_tools`] 在这里按 `graph_id` 与 `graph`（写回通道）构造
/// `ToolsFactory`；返回的工厂按 `Agent` 的角色与 `Agent.tools` 白名单过滤。
/// 工具内部需要写图时用 `context.graph.write(...)`，不要直接碰图锁。
#[derive(Clone)]
pub struct NodeToolsContext {
    /// 图 id。
    pub graph_id: String,
    /// 图会话句柄：发写命令 / 读快照都走消息通道。
    pub graph: GraphHandle,
}

/// 按图构造节点工具集的工厂。
///
/// 空实现是 [`no_graph_tools`]：不给节点任何工具；真实入口用
/// [`super::graph_tools`] 给角色 `graph` 工具并按白名单挂外部工具与外壳。
pub type GraphToolsFactory = Arc<dyn Fn(&NodeToolsContext) -> ToolsFactory + Send + Sync>;

/// 空的按图工具工厂：每张图都不给节点工具。测试与占位用。
pub fn no_graph_tools() -> GraphToolsFactory {
    Arc::new(|_context: &NodeToolsContext| no_tools())
}

/// 发给图会话任务的请求。
enum GraphRequest {
    Write {
        actor: Actor,
        rev: u64,
        op: Box<WriteOp>,
        reply: oneshot::Sender<Result<Applied, OpError>>,
    },
    Snapshot {
        reply: oneshot::Sender<Result<GraphView, OpError>>,
    },
    Run {
        reply: oneshot::Sender<Result<(), OpError>>,
    },
    Pause {
        reply: oneshot::Sender<Result<(), OpError>>,
    },
    Step {
        reply: oneshot::Sender<Result<StepReport, OpError>>,
    },
    Shutdown {
        reply: Option<oneshot::Sender<()>>,
    },
}

/// 图会话句柄：可克隆，发给外部请求处理、注册表与节点工具。
///
/// 所有方法都是发一条消息给图任务并等回复；不会直接持图锁。
#[derive(Clone)]
pub struct GraphHandle {
    id: String,
    tx: mpsc::UnboundedSender<GraphRequest>,
}

impl GraphHandle {
    /// 图 id。
    pub fn id(&self) -> &str {
        &self.id
    }

    /// 发一次写操作（带 `rev` 版本检查；单图上限与滚动日志由图核心统一检查）。
    pub async fn write(&self, actor: &Actor, rev: u64, op: WriteOp) -> Result<Applied, OpError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(GraphRequest::Write {
                actor: actor.clone(),
                rev,
                op: Box::new(op),
                reply,
            })
            .map_err(|_| OpError::Closed(self.id.clone()))?;
        rx.await.map_err(|_| OpError::Closed(self.id.clone()))?
    }

    /// 读一张图与调度状态的快照。
    pub async fn snapshot(&self) -> Result<GraphView, OpError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(GraphRequest::Snapshot { reply })
            .map_err(|_| OpError::Closed(self.id.clone()))?;
        rx.await.map_err(|_| OpError::Closed(self.id.clone()))?
    }

    /// 开始自动推进，立刻返回。
    pub async fn run(&self) -> Result<(), OpError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(GraphRequest::Run { reply })
            .map_err(|_| OpError::Closed(self.id.clone()))?;
        rx.await.map_err(|_| OpError::Closed(self.id.clone()))?
    }

    /// 暂停调度，在飞节点自然结束；立刻返回。
    pub async fn pause(&self) -> Result<(), OpError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(GraphRequest::Pause { reply })
            .map_err(|_| OpError::Closed(self.id.clone()))?;
        rx.await.map_err(|_| OpError::Closed(self.id.clone()))?
    }

    /// 跑一轮前沿并等到图静止，再返回本轮结果。
    pub async fn step(&self) -> Result<StepReport, OpError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(GraphRequest::Step { reply })
            .map_err(|_| OpError::Closed(self.id.clone()))?;
        rx.await.map_err(|_| OpError::Closed(self.id.clone()))?
    }

    /// 停掉会话任务并等它收尾。关闭/删除图时用。
    pub(crate) async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(GraphRequest::Shutdown { reply: Some(reply) })
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    /// 不等待回复地请求停掉会话；注册表被丢弃时用。
    pub(crate) fn signal_shutdown(&self) {
        let _ = self.tx.send(GraphRequest::Shutdown { reply: None });
    }
}

/// 启动一张图的会话任务。
pub(crate) fn spawn_session(
    graph: Graph,
    dir: PathBuf,
    config: ExecutorConfig,
    model: TryModelFactory,
    tools_factory: GraphToolsFactory,
) -> GraphHandle {
    let save_dir = dir.clone();
    let save: SaveFn = Arc::new(
        move |graph: Graph| -> Pin<Box<dyn Future<Output = Result<(), GraphError>> + Send>> {
            let dir = save_dir.clone();
            Box::pin(async move { storage::save_graph(&dir, &graph).await })
        },
    );

    let (req_tx, req_rx) = mpsc::unbounded_channel::<GraphRequest>();
    let (outcome_tx, outcome_rx) = mpsc::unbounded_channel();
    let handle = GraphHandle {
        id: graph.id.clone(),
        tx: req_tx,
    };
    let tools = tools_factory(&NodeToolsContext {
        graph_id: graph.id.clone(),
        graph: handle.clone(),
    });
    let executor = Executor::new_fallible(graph, config, model, tools, save);
    tokio::spawn(session_loop(executor, req_rx, outcome_tx, outcome_rx));
    handle
}

/// `step` 等待中的状态。
struct StepState {
    reply: oneshot::Sender<Result<StepReport, OpError>>,
    report: Report,
}

/// 会话循环收到的事件。
///
/// 先在 `select!` 里只产出事件，再在循环体里借用 `executor` 与 `outcomes`，
/// 避免 select 分支的借用冲突（关闭时要读结果通道）。
enum SessionEvent {
    Request(Option<GraphRequest>),
    Outcome(Option<Box<NodeOutcome>>),
}

/// 会话的调度状态。
struct SessionState {
    auto: bool,
    paused: bool,
    in_flight: usize,
    step: Option<StepState>,
    last_error: Option<String>,
}

impl SessionState {
    fn new() -> Self {
        Self {
            auto: false,
            paused: false,
            in_flight: 0,
            step: None,
            last_error: None,
        }
    }
}

/// 每图任务的主循环。
async fn session_loop(
    mut executor: Executor,
    mut requests: mpsc::UnboundedReceiver<GraphRequest>,
    outcome_tx: mpsc::UnboundedSender<NodeOutcome>,
    mut outcomes: mpsc::UnboundedReceiver<NodeOutcome>,
) {
    let mut state = SessionState::new();
    let mut closed = false;
    loop {
        // 自动推进：尽量填满每图并行槽位。
        if state.auto && !state.paused {
            let slots = executor.max_parallel().saturating_sub(state.in_flight);
            if slots > 0 {
                let (started, error) = executor.start_frontier(slots, &outcome_tx).await;
                // 先把已启动节点计入在飞，再处理错误，保证 in_flight 不丢。
                state.in_flight += started.len();
                if let Some(error) = error {
                    eprintln!("khala：启动节点失败：{error}");
                    state.last_error = Some(error.to_string());
                    // 自动推进遇错停止，不再继续起新节点。
                    state.auto = false;
                }
            }
            if state.auto && state.in_flight == 0 && executor.graph().frontier().is_empty() {
                state.auto = false;
            }
        }

        // step 等到图静止再返回。
        if state.in_flight == 0
            && let Some(step) = state.step.take()
        {
            let report = StepReport {
                started: step.report.started,
                done: step.report.done,
                failed: step.report.failed,
                cancelled: step.report.cancelled,
                usage: step.report.usage,
                rev: executor.graph().rev,
            };
            let _ = step.reply.send(Ok(report));
        }

        let event = tokio::select! {
            request = requests.recv() => SessionEvent::Request(request),
            outcome = outcomes.recv() => SessionEvent::Outcome(outcome.map(Box::new)),
        };
        match event {
            SessionEvent::Request(None) => break,
            SessionEvent::Request(Some(request)) => {
                if handle_request(
                    request,
                    &mut executor,
                    &mut state,
                    &outcome_tx,
                    &mut outcomes,
                )
                .await
                {
                    closed = true;
                    break;
                }
            }
            SessionEvent::Outcome(None) => continue,
            SessionEvent::Outcome(Some(outcome)) => {
                state.in_flight = state.in_flight.saturating_sub(1);
                let mut report = Report::default();
                match executor.finish_node(*outcome, &mut report).await {
                    Ok(()) => {
                        if let Some(step) = state.step.as_mut() {
                            step.report.done.extend(report.done);
                            step.report.failed.extend(report.failed);
                            step.report.cancelled.extend(report.cancelled);
                            add_usage(&mut step.report.usage, report.usage);
                        }
                    }
                    Err(error) => {
                        eprintln!("khala：写回节点结果失败：{error}");
                        state.last_error = Some(error.to_string());
                        if let Some(step) = state.step.take() {
                            let _ = step.reply.send(Err(OpError::from(error)));
                        }
                    }
                }
            }
        }
    }
    // 请求通道关闭等未显式 shutdown 的退出路径：取消在飞节点并等任务退出，
    // 避免磁盘上留下 running。显式 Shutdown 已收尾，不再重复。
    if !closed {
        executor.shutdown(&mut outcomes).await;
    }
}

/// 处理一条请求；返回 `true` 表示退出会话任务。
async fn handle_request(
    request: GraphRequest,
    executor: &mut Executor,
    state: &mut SessionState,
    outcome_tx: &mpsc::UnboundedSender<NodeOutcome>,
    outcomes: &mut mpsc::UnboundedReceiver<NodeOutcome>,
) -> bool {
    match request {
        GraphRequest::Write {
            actor,
            rev,
            op,
            reply,
        } => {
            let is_finish = matches!(op.as_ref(), WriteOp::Finish);
            let result = check_and_write(executor, &actor, rev, *op).await;
            if result.is_ok() && is_finish {
                state.auto = false;
            }
            let _ = reply.send(result);
            false
        }
        GraphRequest::Snapshot { reply } => {
            let view = GraphView {
                graph: executor.graph().clone(),
                paused: state.paused,
                running: state.auto,
                in_flight: state.in_flight,
                last_error: state.last_error.clone(),
            };
            let _ = reply.send(Ok(view));
            false
        }
        GraphRequest::Run { reply } => {
            if state.step.is_some() {
                let _ = reply.send(Err(OpError::Busy("step 正在进行，稍后再 run".to_string())));
            } else {
                state.paused = false;
                state.auto = true;
                state.last_error = None;
                executor.resume();
                let _ = reply.send(Ok(()));
            }
            false
        }
        GraphRequest::Pause { reply } => {
            state.paused = true;
            state.auto = false;
            let _ = reply.send(Ok(()));
            false
        }
        GraphRequest::Step { reply } => {
            if state.auto {
                let _ = reply.send(Err(OpError::Busy(
                    "图正在 run，先 pause 再 step".to_string(),
                )));
                return false;
            }
            if state.step.is_some() {
                let _ = reply.send(Err(OpError::Busy("已有 step 在进行".to_string())));
                return false;
            }
            if state.paused {
                let _ = reply.send(Err(OpError::Paused(
                    "图已暂停，先 run 恢复调度".to_string(),
                )));
                return false;
            }
            let slots = executor.max_parallel().saturating_sub(state.in_flight);
            state.last_error = None;
            let (started, error) = executor.start_frontier(slots, outcome_tx).await;
            // 先把已启动节点计入在飞，再处理错误。
            state.in_flight += started.len();
            if let Some(error) = error {
                state.last_error = Some(error.to_string());
                let _ = reply.send(Err(OpError::from(error)));
                return false;
            }
            let report = Report {
                started,
                ..Report::default()
            };
            if state.in_flight == 0 {
                let result = StepReport {
                    started: report.started,
                    done: report.done,
                    failed: report.failed,
                    cancelled: report.cancelled,
                    usage: report.usage,
                    rev: executor.graph().rev,
                };
                let _ = reply.send(Ok(result));
            } else {
                state.step = Some(StepState { reply, report });
            }
            false
        }
        GraphRequest::Shutdown { reply } => {
            state.auto = false;
            // 先在飞节点取消/等结果或 abort 并落盘，完成后再回复，
            // 保证 close/delete 返回时不会再有后台任务写文件。
            executor.shutdown(outcomes).await;
            state.in_flight = 0;
            if let Some(reply) = reply {
                let _ = reply.send(());
            }
            true
        }
    }
}

/// 把写操作交给执行器：版本、结束状态、单图上限与落盘都在图核心/执行器统一处理。
async fn check_and_write(
    executor: &mut Executor,
    actor: &Actor,
    rev: u64,
    op: WriteOp,
) -> Result<Applied, OpError> {
    executor.write(actor, rev, op).await.map_err(OpError::from)
}
