//! 每图会话任务与会话句柄。
//!
//! 每张图一个 tokio 任务，独占 `Graph` / `Executor`；外部请求、节点工具写图与节点
//! 结果都通过消息通道交给它串行处理。节点在飞时图任务仍能在 `select!` 里响应
//! 外部读写，不会被 `run`/`step` 的长等待阻塞。
//!
//! 外部 MCP 写端点等同 `Actor::system()`；节点作用域工具拿 [`GraphHandle`] 发命令，
//! 走同一套版本检查、权限检查与 SQLite 保存。

use std::sync::Arc;

use rig_core::completion::Usage;
use tokio::sync::{mpsc, oneshot};

use crate::graph::{
    Actor, Applied, AttemptBinder, Executor, ExecutorConfig, Graph, NodeDispatcher, NodeOutcome,
    Report, SaveFn, WriteOp, add_usage,
};

use super::error::OpError;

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
///
/// `make_binder` 在句柄建好后被调用，用来创建绑定到该图的节点作用域绑定器。
pub(crate) fn spawn_session(
    graph: Graph,
    mut config: ExecutorConfig,
    dispatch: NodeDispatcher,
    save: SaveFn,
    make_binder: Box<dyn FnOnce(GraphHandle) -> Arc<dyn AttemptBinder> + Send>,
) -> GraphHandle {
    let (req_tx, req_rx) = mpsc::unbounded_channel::<GraphRequest>();
    let (outcome_tx, outcome_rx) = mpsc::unbounded_channel();
    let handle = GraphHandle {
        id: graph.id.clone(),
        tx: req_tx,
    };
    config.attempts = make_binder(handle.clone());
    let executor = Executor::new(graph, config, dispatch, save);
    tokio::spawn(session_loop(executor, req_rx, outcome_tx, outcome_rx));
    handle
}

/// `step` 等待中的状态。
struct StepState {
    reply: oneshot::Sender<Result<StepReport, OpError>>,
    report: Report,
}

/// 会话循环收到的事件。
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
        if state.auto && !state.paused {
            let slots = executor.max_parallel().saturating_sub(state.in_flight);
            if slots > 0 {
                let (started, error) = executor.start_frontier(slots, &outcome_tx).await;
                state.in_flight += started.len();
                if let Some(error) = error {
                    eprintln!("khala：启动节点失败：{error}");
                    state.last_error = Some(error.to_string());
                    state.auto = false;
                }
            }
            if state.auto && state.in_flight == 0 && executor.graph().frontier().is_empty() {
                state.auto = false;
            }
        }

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
            let cancel_node = match op.as_ref() {
                WriteOp::Cancel { node, .. } => Some(node.clone()),
                _ => None,
            };
            let result = check_and_write(executor, &actor, rev, *op).await;
            if result.is_ok() {
                if is_finish {
                    state.auto = false;
                }
                if let Some(node) = cancel_node {
                    executor.cancel_node(&node);
                }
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
            executor.shutdown(outcomes).await;
            state.in_flight = 0;
            if let Some(reply) = reply {
                let _ = reply.send(());
            }
            true
        }
    }
}

async fn check_and_write(
    executor: &mut Executor,
    actor: &Actor,
    rev: u64,
    op: WriteOp,
) -> Result<Applied, OpError> {
    executor.write(actor, rev, op).await.map_err(OpError::from)
}
