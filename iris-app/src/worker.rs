//! 后台 worker：在专用线程的 tokio 运行时里连后端、跑聊天流与图/沙箱操作。
//!
//! GPUI 界面是同步的，不直接跑异步请求。界面发 [`Command`]，worker 把结果与
//! 流式增量以 [`Event`] 发回（标准库 mpsc），界面用轮询循环收取后 `cx.notify()`。
//! 聊天任务与其它请求各自 `tokio::spawn`，不会互相阻塞。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{RwLock, mpsc as tokio_mpsc};

use crate::backend::{self, Started};
use crate::client::boxes::{BoxesApi, BoxesClient};
use crate::client::chat::{self, TurnResult, Update};
use crate::client::{infer::InferClient, khala::KhalaClient};
use crate::command::{CommandRunner, RealRunner};
use crate::connection::Connection;
use crate::local_shell::{LocalShellConfig, LocalShellServer};
use crate::model::{
    BoxEntry, BoxFile, CardSpec, GraphDetail, GraphSummary, KhalaOp, MethodSummary, SandboxInfo,
};
use crate::settings::Settings;
use crate::wsl_deploy::{self, StepStatus};

/// 界面发给 worker 的命令。
#[derive(Clone, Debug)]
pub enum Command {
    /// 建立连接（拉起本机原生后端，再连 khala/boxes）。
    Connect {
        /// 当前设置。
        settings: Settings,
        /// 用户新输入的 API key（可选；为空保留已有密钥文件）。
        api_key: Option<String>,
    },
    /// 停止并断开本机后端。
    StopBackend,
    /// WSL2 工具：联网部署 WSL2 + AlmaLinux 10 + podman。
    DeployWsl2 {
        /// 当前设置（含工具选项）。
        settings: Settings,
    },
    /// 重新拉卡片列表。
    ReloadCards,
    /// 新建或覆盖卡片。
    SaveCard {
        /// 编辑时的原 id；`None` 为新建。
        original_id: Option<String>,
        /// 卡片内容。
        card: CardSpec,
    },
    /// 删除卡片。
    DeleteCard {
        /// 卡片 id。
        id: String,
    },
    /// 重新拉图摘要。
    ReloadGraphs,
    /// 加载一张图的详情。
    LoadGraph {
        /// 图 id。
        id: String,
    },
    /// 执行一个 khala 操作。
    KhalaOp {
        /// 操作。
        op: KhalaOp,
    },
    /// 搜索经验。
    SearchExperiences {
        /// 问题。
        question: String,
    },
    /// 列方法模板。
    LoadMethods,
    /// 读方法详情。
    LoadMethod {
        /// 方法 id。
        id: String,
    },
    /// 列出当前 boxes 服务上的全部沙箱。
    BoxesListSandboxes,
    /// 切换当前沙箱。
    BoxesSelectSandbox {
        /// 目标沙箱租户 id。
        tenant: String,
    },
    /// 新建沙箱（工作目录 + 容器）并切换过去。
    BoxesCreateSandbox {
        /// 新沙箱租户 id。
        tenant: String,
    },
    /// 删除沙箱（容器与工作目录）。
    BoxesDeleteSandbox {
        /// 要删的沙箱租户 id。
        tenant: String,
    },
    /// 列沙盒目录。
    BoxesList {
        /// 相对路径。
        path: String,
    },
    /// 读沙盒文件。
    BoxesRead {
        /// 相对路径。
        path: String,
    },
    /// 写沙盒文件。
    BoxesWrite {
        /// 相对路径。
        path: String,
        /// 内容。
        content: String,
    },
    /// 建沙盒目录。
    BoxesMkdir {
        /// 相对路径。
        path: String,
    },
    /// 删除沙盒文件/目录。
    BoxesRemove {
        /// 相对路径。
        path: String,
        /// 是否递归。
        recursive: bool,
    },
    /// 在沙盒里跑一条命令（前台）。
    BoxesShell {
        /// 命令。
        command: String,
    },
    /// 发一轮对话。
    ChatSend {
        /// 本地会话 id。
        session_id: String,
        /// 智能体卡片 id。
        agent_id: String,
        /// 用户提问。
        text: String,
        /// 服务端会话上下文 id。
        context_id: Option<String>,
        /// 续接中的任务 id。
        task_id: Option<String>,
    },
    /// 取消本地会话当前这一轮。
    ChatCancel {
        /// 本地会话 id。
        session_id: String,
    },
    /// 检查服务健康状态。
    RefreshHealth,
}

/// 连接状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    /// 连接中。
    Connecting,
    /// 已连接。
    Ready,
    /// 未连接。
    Disconnected,
    /// 连接失败（附原因）。
    Error(String),
}

/// 提示级别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeLevel {
    /// 普通信息。
    Info,
    /// 警告。
    Warn,
    /// 错误。
    Error,
}

/// 一轮对话的流式事件。
#[derive(Clone, Debug)]
pub enum ChatEvent {
    /// 已开始。
    Started,
    /// 回答增量。
    TextDelta(String),
    /// 回答整段替换。
    TextReplace(String),
    /// 思考增量。
    ReasoningDelta(String),
    /// 思考整段替换。
    ReasoningReplace(String),
    /// 工作态进度。
    Progress(String),
    /// 结束（成功或失败）。
    Finished {
        /// 最终回答。
        text: String,
        /// 最终思考。
        reasoning: String,
        /// 终态名。
        state: Option<String>,
        /// 服务端会话上下文 id。
        context_id: Option<String>,
        /// 续接任务 id。
        task_id: Option<String>,
        /// 错误文本。
        error: Option<String>,
    },
}

/// worker 发给界面的事件。
#[derive(Clone, Debug)]
pub enum Event {
    /// 连接状态变化。
    Connection {
        /// 新状态。
        state: ConnectionState,
    },
    /// 提示消息。
    Notice {
        /// 级别。
        level: NoticeLevel,
        /// 文本。
        text: String,
    },
    /// 卡片列表。
    Cards {
        /// 结果。
        result: Result<Vec<CardSpec>, String>,
    },
    /// 卡片已保存。
    CardSaved {
        /// 结果（保存后的卡片）。
        result: Result<CardSpec, String>,
    },
    /// 卡片已删除。
    CardDeleted {
        /// 被删 id 或错误。
        result: Result<String, String>,
    },
    /// 图摘要列表。
    Graphs {
        /// 结果。
        result: Result<Vec<GraphSummary>, String>,
    },
    /// 图详情。
    GraphDetail {
        /// 图 id。
        id: String,
        /// 结果。
        result: Result<GraphDetail, String>,
    },
    /// khala 操作完成。
    KhalaDone {
        /// 操作名。
        label: String,
        /// 结果。
        result: Result<Value, String>,
    },
    /// 经验搜索结果。
    Experiences {
        /// 查询文本。
        question: String,
        /// 结果。
        result: Result<Value, String>,
    },
    /// 方法模板列表。
    Methods {
        /// 结果。
        result: Result<Vec<MethodSummary>, String>,
    },
    /// 方法详情。
    MethodDetail {
        /// 方法 id。
        id: String,
        /// 结果。
        result: Result<Value, String>,
    },
    /// 沙盒目录列表。
    BoxesSandboxes {
        /// 结果。
        result: Result<Vec<SandboxInfo>, String>,
    },
    /// 当前选中的沙箱。
    BoxesSelected {
        /// 租户 id。
        tenant: String,
    },
    /// WSL2 工具的步骤进度。
    DeployProgress {
        /// 步骤下标（对应 wsl_deploy::STEPS）。
        step: usize,
        /// 状态。
        status: StepStatus,
        /// 说明。
        message: String,
    },
    /// WSL2 工具结束；成功时给出装好的发行版与可填进 boxes 引擎的 CLI 命令。
    DeployDone {
        /// 结果。
        result: Result<DeployReport, String>,
    },
    /// 沙盒目录列表。
    BoxesList {
        /// 路径。
        path: String,
        /// 结果。
        result: Result<Vec<BoxEntry>, String>,
    },
    /// 沙盒文件内容。
    BoxesFile {
        /// 路径。
        path: String,
        /// 结果。
        result: Result<BoxFile, String>,
    },
    /// 沙盒写操作完成。
    BoxesDone {
        /// 操作名。
        label: String,
        /// 结果。
        result: Result<(), String>,
    },
    /// 沙盒 shell 结果。
    BoxesShell {
        /// 命令。
        command: String,
        /// 结果。
        result: Result<String, String>,
    },
    /// 对话事件。
    Chat {
        /// 本地会话 id。
        session_id: String,
        /// 事件。
        event: ChatEvent,
    },
    /// 健康状态。
    Health {
        /// infer 是否健康。
        infer: bool,
        /// khala 是否可达。
        khala: bool,
        /// boxes 是否可达。
        boxes: bool,
    },
}

/// WSL2 工具完成后的结果（给界面提示用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeployReport {
    /// 部署好的 WSL 发行版名。
    pub distro: String,
    /// 可以直接填进 boxes 引擎命令行的命令。
    pub boxes_cli: String,
}

/// 界面持有的 worker 句柄。
///
/// `Receiver` 用 `try_recv` 轮询（界面不能阻塞）；worker 线程随句柄丢弃而退出。
pub struct WorkerHandle {
    commands: tokio_mpsc::UnboundedSender<Command>,
    events: Receiver<Event>,
}

impl WorkerHandle {
    /// 用真实命令执行器启动 worker。
    pub fn spawn(data_dir: PathBuf) -> Self {
        Self::spawn_with_runner(data_dir, Arc::new(RealRunner))
    }

    /// 用注入的命令执行器启动 worker（测试用）。
    pub fn spawn_with_runner(data_dir: PathBuf, runner: Arc<dyn CommandRunner>) -> Self {
        let (command_tx, command_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            events: event_tx,
            runner,
            data_dir,
            clients: RwLock::new(None),
            services: Mutex::new(None),
            connect_lock: tokio::sync::Mutex::new(()),
            cancels: Mutex::new(HashMap::new()),
        });
        let thread = std::thread::Builder::new()
            .name("iris-app-worker".to_string())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        eprintln!("iris-app: 建 worker runtime 失败：{error}");
                        return;
                    }
                };
                runtime.block_on(run_loop(command_rx, shared));
            });
        if let Err(error) = thread {
            eprintln!("iris-app: 启动 worker 线程失败：{error}");
        }
        Self {
            commands: command_tx,
            events: event_rx,
        }
    }

    /// 发一条命令；worker 已退出时返回 `false`。
    pub fn send(&self, command: Command) -> bool {
        self.commands.send(command).is_ok()
    }

    /// 取一条已完成的事件（没有返回 `None`）。
    pub fn try_recv(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }
}

/// 当前连接的客户端集合。
#[derive(Clone)]
struct Clients {
    infer: InferClient,
    khala: Option<KhalaClient>,
    boxes: Option<Arc<BoxesSessions>>,
    /// 本机 shell MCP（设置开启时启动）。
    local_shell: Option<Arc<LocalShell>>,
    connection: Connection,
}

/// 多沙箱会话：boxes 管理 API、当前沙箱名与各沙箱已握手的 MCP 客户端缓存。
struct BoxesSessions {
    api: BoxesApi,
    current: std::sync::RwLock<String>,
    clients: RwLock<HashMap<String, Arc<BoxesClient>>>,
}

impl BoxesSessions {
    fn new(api: BoxesApi) -> Self {
        let current = std::sync::RwLock::new(api.default_tenant().to_string());
        Self {
            api,
            current,
            clients: RwLock::new(HashMap::new()),
        }
    }

    fn current(&self) -> String {
        self.current
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn set_current(&self, tenant: &str) {
        *self
            .current
            .write()
            .unwrap_or_else(|error| error.into_inner()) = tenant.to_string();
    }

    fn current_endpoint(&self) -> crate::connection::Endpoint {
        self.api.endpoint_for(&self.current())
    }

    async fn client_for(&self, tenant: &str) -> Result<Arc<BoxesClient>, String> {
        if let Some(client) = self.clients.read().await.get(tenant) {
            return Ok(Arc::clone(client));
        }
        let connected = Arc::new(self.api.client_for(tenant).await?);
        let mut guard = self.clients.write().await;
        Ok(Arc::clone(
            guard.entry(tenant.to_string()).or_insert_with(|| connected),
        ))
    }

    async fn current_client(&self) -> Result<Arc<BoxesClient>, String> {
        let tenant = self.current();
        self.client_for(&tenant).await
    }

    async fn drop_client(&self, tenant: &str) {
        self.clients.write().await.remove(tenant);
    }
}

/// 已启动的本机 shell MCP：服务句柄 + 写给 infer 的 `McpConfig`。
struct LocalShell {
    /// 持有服务句柄，`Clients` 存活期间服务不停止。
    _server: LocalShellServer,
    config: core::McpConfig,
}

struct Shared {
    events: Sender<Event>,
    runner: Arc<dyn CommandRunner>,
    data_dir: PathBuf,
    clients: RwLock<Option<Arc<Clients>>>,
    /// 本进程里正在跑的三个服务（infer / boxes / khala）。
    services: Mutex<Option<Started>>,
    connect_lock: tokio::sync::Mutex<()>,
    cancels: Mutex<HashMap<String, core::Cancel>>,
}

impl Shared {
    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn notice(&self, level: NoticeLevel, text: impl Into<String>) {
        self.emit(Event::Notice {
            level,
            text: text.into(),
        });
    }

    async fn clients(&self) -> Option<Arc<Clients>> {
        self.clients.read().await.clone()
    }
}

async fn run_loop(mut commands: tokio_mpsc::UnboundedReceiver<Command>, shared: Arc<Shared>) {
    while let Some(command) = commands.recv().await {
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            dispatch(command, shared).await;
        });
    }
}

async fn dispatch(command: Command, shared: Arc<Shared>) {
    match command {
        Command::Connect { settings, api_key } => connect(settings, api_key, shared).await,
        Command::StopBackend => stop_backend(shared).await,
        Command::DeployWsl2 { settings } => deploy_wsl2(settings, shared).await,
        Command::ReloadCards => {
            let Some(clients) = shared.clients().await else {
                shared.emit(Event::Cards {
                    result: Err("尚未连接后端".to_string()),
                });
                return;
            };
            let result = clients.infer.list_cards().await;
            shared.emit(Event::Cards { result });
        }
        Command::SaveCard { original_id, card } => {
            let Some(clients) = shared.clients().await else {
                shared.emit(Event::CardSaved {
                    result: Err("尚未连接后端".to_string()),
                });
                return;
            };
            let result = match &original_id {
                Some(id) => clients.infer.update_card(id, &card).await,
                None => clients.infer.create_card(&card).await,
            };
            let ok = result.is_ok();
            shared.emit(Event::CardSaved { result });
            if ok {
                reload_cards(&shared, &clients).await;
            }
        }
        Command::DeleteCard { id } => {
            let Some(clients) = shared.clients().await else {
                shared.emit(Event::CardDeleted {
                    result: Err("尚未连接后端".to_string()),
                });
                return;
            };
            let result = clients.infer.delete_card(&id).await.map(|()| id.clone());
            let ok = result.is_ok();
            shared.emit(Event::CardDeleted { result });
            if ok {
                reload_cards(&shared, &clients).await;
            }
        }
        Command::ReloadGraphs => {
            let Some(clients) = shared.clients().await else {
                shared.emit(Event::Graphs {
                    result: Err("尚未连接后端".to_string()),
                });
                return;
            };
            reload_graphs(&shared, &clients).await;
        }
        Command::LoadGraph { id } => {
            let Some(clients) = shared.clients().await else {
                shared.emit(Event::GraphDetail {
                    id,
                    result: Err("尚未连接后端".to_string()),
                });
                return;
            };
            let Some(khala) = &clients.khala else {
                shared.emit(Event::GraphDetail {
                    id,
                    result: Err("尚未连接 khala".to_string()),
                });
                return;
            };
            let result = khala.load_graph(&id).await;
            shared.emit(Event::GraphDetail { id, result });
        }
        Command::KhalaOp { op } => {
            let label = op.label().to_string();
            let graph_id = op.graph_id().map(str::to_string);
            let Some(clients) = shared.clients().await else {
                shared.emit(Event::KhalaDone {
                    label,
                    result: Err("尚未连接后端".to_string()),
                });
                return;
            };
            let Some(khala) = &clients.khala else {
                shared.emit(Event::KhalaDone {
                    label,
                    result: Err("尚未连接 khala".to_string()),
                });
                return;
            };
            let result = khala.exec(&op).await;
            let ok = result.is_ok();
            shared.emit(Event::KhalaDone { label, result });
            if ok {
                reload_graphs(&shared, &clients).await;
                if let Some(id) = graph_id {
                    let result = khala.load_graph(&id).await;
                    shared.emit(Event::GraphDetail { id, result });
                }
            }
        }
        Command::SearchExperiences { question } => {
            let result = match shared.clients().await {
                Some(clients) => match &clients.khala {
                    Some(khala) => khala.search_experiences(&question).await,
                    None => Err("尚未连接 khala".to_string()),
                },
                None => Err("尚未连接后端".to_string()),
            };
            shared.emit(Event::Experiences { question, result });
        }
        Command::LoadMethods => {
            let result = match shared.clients().await {
                Some(clients) => match &clients.khala {
                    Some(khala) => khala.list_methods().await,
                    None => Err("尚未连接 khala".to_string()),
                },
                None => Err("尚未连接后端".to_string()),
            };
            shared.emit(Event::Methods { result });
        }
        Command::LoadMethod { id } => {
            let result = match shared.clients().await {
                Some(clients) => match &clients.khala {
                    Some(khala) => khala.get_method(&id).await,
                    None => Err("尚未连接 khala".to_string()),
                },
                None => Err("尚未连接后端".to_string()),
            };
            shared.emit(Event::MethodDetail { id, result });
        }
        Command::BoxesListSandboxes => {
            let result = match boxes_sessions_of(&shared).await {
                Ok(sessions) => sessions.api.list_sandboxes().await,
                Err(error) => Err(error),
            };
            shared.emit(Event::BoxesSandboxes { result });
        }
        Command::BoxesSelectSandbox { tenant } => {
            let sessions = match boxes_sessions_of(&shared).await {
                Ok(sessions) => sessions,
                Err(error) => {
                    shared.notice(NoticeLevel::Error, format!("切换沙箱失败：{error}"));
                    return;
                }
            };
            match sessions.client_for(&tenant).await {
                Ok(client) => {
                    sessions.set_current(&tenant);
                    shared.emit(Event::BoxesSelected {
                        tenant: tenant.clone(),
                    });
                    let path = ".".to_string();
                    let result = client.list(&path).await;
                    shared.emit(Event::BoxesList { path, result });
                }
                Err(error) => {
                    shared.notice(NoticeLevel::Error, format!("切换沙箱失败：{error}"));
                }
            }
        }
        Command::BoxesCreateSandbox { tenant } => {
            let label = format!("新建沙箱 {tenant}");
            let sessions = match boxes_sessions_of(&shared).await {
                Ok(sessions) => sessions,
                Err(error) => {
                    shared.emit(Event::BoxesDone {
                        label,
                        result: Err(error),
                    });
                    return;
                }
            };
            match sessions.api.create_sandbox(&tenant).await {
                Ok(_) => {
                    sessions.set_current(&tenant);
                    shared.emit(Event::BoxesDone {
                        label,
                        result: Ok(()),
                    });
                    let list = sessions.api.list_sandboxes().await;
                    shared.emit(Event::BoxesSandboxes { result: list });
                    shared.emit(Event::BoxesSelected {
                        tenant: tenant.clone(),
                    });
                    let path = ".".to_string();
                    let result = match sessions.client_for(&tenant).await {
                        Ok(client) => client.list(&path).await,
                        Err(error) => Err(error),
                    };
                    shared.emit(Event::BoxesList { path, result });
                }
                Err(error) => {
                    shared.emit(Event::BoxesDone {
                        label,
                        result: Err(error),
                    });
                }
            }
        }
        Command::BoxesDeleteSandbox { tenant } => {
            let label = format!("删除沙箱 {tenant}");
            let sessions = match boxes_sessions_of(&shared).await {
                Ok(sessions) => sessions,
                Err(error) => {
                    shared.emit(Event::BoxesDone {
                        label,
                        result: Err(error),
                    });
                    return;
                }
            };
            match sessions.api.delete_sandbox(&tenant).await {
                Ok(()) => {
                    sessions.drop_client(&tenant).await;
                    let list = sessions.api.list_sandboxes().await;
                    let was_current = sessions.current() == tenant;
                    if was_current {
                        let next = list
                            .as_ref()
                            .ok()
                            .and_then(|items| items.first().map(|item| item.tenant.clone()))
                            .unwrap_or_else(|| sessions.api.default_tenant().to_string());
                        sessions.set_current(&next);
                    }
                    shared.emit(Event::BoxesSandboxes { result: list });
                    if was_current {
                        let current = sessions.current();
                        shared.emit(Event::BoxesSelected {
                            tenant: current.clone(),
                        });
                        let path = ".".to_string();
                        let result = match sessions.client_for(&current).await {
                            Ok(client) => client.list(&path).await,
                            Err(error) => Err(error),
                        };
                        shared.emit(Event::BoxesList { path, result });
                    }
                    shared.emit(Event::BoxesDone {
                        label,
                        result: Ok(()),
                    });
                }
                Err(error) => {
                    shared.emit(Event::BoxesDone {
                        label,
                        result: Err(error),
                    });
                }
            }
        }
        Command::BoxesList { path } => {
            let result = match boxes_of(&shared).await {
                Ok(boxes) => boxes.list(&path).await,
                Err(error) => Err(error),
            };
            shared.emit(Event::BoxesList { path, result });
        }
        Command::BoxesRead { path } => {
            let result = match boxes_of(&shared).await {
                Ok(boxes) => boxes.read(&path).await,
                Err(error) => Err(error),
            };
            shared.emit(Event::BoxesFile { path, result });
        }
        Command::BoxesWrite { path, content } => {
            let label = format!("写入 {path}");
            let result = match boxes_of(&shared).await {
                Ok(boxes) => boxes.write(&path, &content).await,
                Err(error) => Err(error),
            };
            shared.emit(Event::BoxesDone { label, result });
        }
        Command::BoxesMkdir { path } => {
            let label = format!("新建目录 {path}");
            let result = match boxes_of(&shared).await {
                Ok(boxes) => boxes.mkdir(&path).await,
                Err(error) => Err(error),
            };
            shared.emit(Event::BoxesDone { label, result });
        }
        Command::BoxesRemove { path, recursive } => {
            let label = format!("删除 {path}");
            let result = match boxes_of(&shared).await {
                Ok(boxes) => boxes.remove(&path, recursive).await,
                Err(error) => Err(error),
            };
            shared.emit(Event::BoxesDone { label, result });
        }
        Command::BoxesShell { command } => {
            let result = match boxes_of(&shared).await {
                Ok(boxes) => boxes.shell(&command).await,
                Err(error) => Err(error),
            };
            shared.emit(Event::BoxesShell { command, result });
        }
        Command::ChatSend {
            session_id,
            agent_id,
            text,
            context_id,
            task_id,
        } => send_chat(session_id, agent_id, text, context_id, task_id, shared).await,
        Command::ChatCancel { session_id } => {
            let token = shared
                .cancels
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&session_id)
                .cloned();
            match token {
                Some(token) => {
                    token.cancel();
                    shared.notice(NoticeLevel::Info, "已请求取消这一轮对话");
                }
                None => shared.notice(NoticeLevel::Info, "当前没有运行中的对话"),
            }
        }
        Command::RefreshHealth => {
            let Some(clients) = shared.clients().await else {
                shared.emit(Event::Health {
                    infer: false,
                    khala: false,
                    boxes: false,
                });
                return;
            };
            let infer = clients.infer.health().await;
            let khala = match &clients.connection.khala_read {
                Some(endpoint) => tcp_reachable(&endpoint.url).await,
                None => false,
            };
            let boxes = match &clients.connection.boxes {
                Some(endpoint) => tcp_reachable(&endpoint.url).await,
                None => false,
            };
            shared.emit(Event::Health {
                infer,
                khala,
                boxes,
            });
        }
    }
}

async fn connect(settings: Settings, api_key: Option<String>, shared: Arc<Shared>) {
    let _guard = shared.connect_lock.lock().await;
    shared.emit(Event::Connection {
        state: ConnectionState::Connecting,
    });
    *shared.clients.write().await = None;
    shared
        .cancels
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();

    // 先把上一次性实例停掉（同一进程内只跑一套服务）。
    {
        let previous = shared
            .services
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(previous) = previous {
            previous.stop().await;
        }
    }

    // 在同一个进程里直接启动 infer / boxes / khala（都是库，不是子进程）。
    let started = match backend::start(&settings, api_key.as_deref(), &shared.data_dir).await {
        Ok(started) => started,
        Err(error) => {
            shared.notice(NoticeLevel::Error, error.clone());
            shared.emit(Event::Connection {
                state: ConnectionState::Error(error),
            });
            return;
        }
    };
    let connection = started.connection.clone();
    let mut warnings = started.warnings.clone();
    *shared
        .services
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(started);
    let mut boxes_sandboxes: Option<Result<Vec<SandboxInfo>, String>> = None;
    let infer = InferClient::new(&connection.infer_url, connection.infer_token.clone());
    let cards = match infer.list_cards().await {
        Ok(cards) => cards,
        Err(error) => {
            let message = format!("连接 infer 失败：{error}");
            shared.notice(NoticeLevel::Error, message.clone());
            shared.emit(Event::Connection {
                state: ConnectionState::Error(message),
            });
            return;
        }
    };

    let khala = match KhalaClient::connect(&connection).await {
        Ok(khala) => khala,
        Err(error) => {
            warnings.push(format!("khala 连接失败：{error}"));
            None
        }
    };
    let boxes = match &connection.boxes {
        Some(_) => match BoxesApi::new(&connection) {
            Ok(api) => {
                let sessions = Arc::new(BoxesSessions::new(api));
                match sessions.api.list_sandboxes().await {
                    Ok(list) => boxes_sandboxes = Some(Ok(list)),
                    Err(error) => {
                        warnings.push(format!("读取沙箱列表失败：{error}"));
                        boxes_sandboxes = Some(Err(error));
                    }
                }
                Some(sessions)
            }
            Err(error) => {
                warnings.push(format!("boxes 管理客户端不可用：{error}"));
                None
            }
        },
        None => None,
    };

    let local_shell = if settings.local_shell {
        // infer 与桌面前端在同一台机器上，本机 shell MCP 直接绑回环地址就行。
        match LocalShellServer::start(
            "127.0.0.1:0".parse().expect("本机 shell MCP 监听地址"),
            LocalShellConfig::default(),
        )
        .await
        {
            Ok(server) => {
                let config = server.mcp_config("127.0.0.1");
                Some(Arc::new(LocalShell {
                    _server: server,
                    config,
                }))
            }
            Err(error) => {
                warnings.push(format!("本机 shell MCP 启动失败：{error}"));
                None
            }
        }
    } else {
        None
    };

    let clients = Arc::new(Clients {
        infer,
        khala,
        boxes,
        local_shell,
        connection,
    });
    *shared.clients.write().await = Some(Arc::clone(&clients));
    shared.emit(Event::Cards { result: Ok(cards) });
    for warning in warnings {
        shared.notice(NoticeLevel::Warn, warning);
    }
    shared.emit(Event::Connection {
        state: ConnectionState::Ready,
    });

    reload_graphs(&shared, &clients).await;
    if let Some(result) = boxes_sandboxes {
        shared.emit(Event::BoxesSandboxes { result });
    }
    if let Some(boxes) = &clients.boxes {
        shared.emit(Event::BoxesSelected {
            tenant: boxes.current(),
        });
        let path = ".".to_string();
        let result = match boxes.current_client().await {
            Ok(client) => client.list(&path).await,
            Err(error) => Err(error),
        };
        shared.emit(Event::BoxesList { path, result });
    }
    shared.notice(
        NoticeLevel::Info,
        format!("已连接后端：{}", clients.connection.infer_url),
    );
}

/// WSL2 工具：联网部署 WSL2 + AlmaLinux 10 + podman（与 boxes 无关的独立小工具）。
async fn deploy_wsl2(settings: Settings, shared: Arc<Shared>) {
    let data_dir = shared.data_dir.clone();
    let config = settings.wsl_deploy.clone();
    let runner = Arc::clone(&shared.runner);
    let events = shared.events.clone();
    let result = wsl_deploy::deploy(runner, data_dir, config, move |progress| {
        let _ = events.send(Event::DeployProgress {
            step: progress.step,
            status: progress.status,
            message: progress.message,
        });
    })
    .await;
    let result = match result {
        Ok(outcome) => Ok(DeployReport {
            distro: outcome.distro,
            boxes_cli: outcome.boxes_cli,
        }),
        Err(error) => Err(error),
    };
    shared.emit(Event::DeployDone { result });
}

async fn stop_backend(shared: Arc<Shared>) {
    let _guard = shared.connect_lock.lock().await;
    *shared.clients.write().await = None;
    shared
        .cancels
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
    let started = shared
        .services
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    if let Some(started) = started {
        started.stop().await;
    }
    shared.notice(NoticeLevel::Info, "已停止");
    shared.emit(Event::Connection {
        state: ConnectionState::Disconnected,
    });
}

async fn reload_cards(shared: &Shared, clients: &Clients) {
    let result = clients.infer.list_cards().await;
    shared.emit(Event::Cards { result });
}

async fn reload_graphs(shared: &Shared, clients: &Clients) {
    let result = match &clients.khala {
        Some(khala) => khala.list_graphs().await,
        None => Err("尚未连接 khala".to_string()),
    };
    shared.emit(Event::Graphs { result });
}

async fn boxes_of(shared: &Shared) -> Result<Arc<BoxesClient>, String> {
    let Some(clients) = shared.clients().await else {
        return Err("尚未连接后端".to_string());
    };
    let sessions = clients
        .boxes
        .as_ref()
        .ok_or_else(|| "尚未连接 boxes：先在设置里保存并连接".to_string())?;
    sessions.current_client().await
}

async fn boxes_sessions_of(shared: &Shared) -> Result<Arc<BoxesSessions>, String> {
    let Some(clients) = shared.clients().await else {
        return Err("尚未连接后端".to_string());
    };
    clients
        .boxes
        .clone()
        .ok_or_else(|| "尚未连接 boxes：先在设置里保存并连接".to_string())
}

async fn send_chat(
    session_id: String,
    agent_id: String,
    text: String,
    context_id: Option<String>,
    task_id: Option<String>,
    shared: Arc<Shared>,
) {
    let Some(clients) = shared.clients().await else {
        shared.emit(Event::Chat {
            session_id,
            event: ChatEvent::Finished {
                text: String::new(),
                reasoning: String::new(),
                state: None,
                context_id: None,
                task_id: None,
                error: Some("尚未连接后端".to_string()),
            },
        });
        return;
    };
    let shared_clone = Arc::clone(&shared);
    tokio::spawn(async move {
        let events = shared_clone.events.clone();
        let fail = |session_id: &str, error: String| {
            let _ = events.send(Event::Chat {
                session_id: session_id.to_string(),
                event: ChatEvent::Finished {
                    text: String::new(),
                    reasoning: String::new(),
                    state: None,
                    context_id: None,
                    task_id: None,
                    error: Some(error),
                },
            });
        };
        let card = match clients.infer.agent_card(&agent_id).await {
            Ok(card) => card,
            Err(error) => {
                fail(&session_id, error);
                return;
            }
        };
        let streaming = card.capabilities.streaming == Some(true);
        let client = match clients.infer.client_for(&card).await {
            Ok(client) => client,
            Err(error) => {
                fail(&session_id, error);
                return;
            }
        };
        let cancel = core::Cancel::new();
        shared_clone
            .cancels
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(session_id.clone(), cancel.clone());
        let _ = events.send(Event::Chat {
            session_id: session_id.clone(),
            event: ChatEvent::Started,
        });
        let events_for_update = events.clone();
        let session_for_update = session_id.clone();
        let mut mcp = Vec::new();
        if let Some(local_shell) = &clients.local_shell {
            mcp.push(local_shell.config.clone());
            // infer 对外 HTTP 入口只在请求没有 `iris.mcp` 时才自动注入 boxes；
            // 自带本机 shell MCP 时必须把 boxes 一起带上。
            if let Some(boxes) = boxes_mcp_config(clients.boxes.as_deref()) {
                mcp.push(boxes);
            }
        }
        let result: Result<TurnResult, String> = chat::run_turn(
            client,
            streaming,
            text,
            context_id,
            task_id,
            mcp,
            cancel,
            move |update| {
                let event = match update {
                    Update::Text(delta) => ChatEvent::TextDelta(delta),
                    Update::Replace(text) => ChatEvent::TextReplace(text),
                    Update::Reasoning(delta) => ChatEvent::ReasoningDelta(delta),
                    Update::ReplaceReasoning(text) => ChatEvent::ReasoningReplace(text),
                    Update::Progress(text) => ChatEvent::Progress(text),
                };
                let _ = events_for_update.send(Event::Chat {
                    session_id: session_for_update.clone(),
                    event,
                });
            },
        )
        .await;
        shared_clone
            .cancels
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&session_id);
        let event = match result {
            Ok(turn) => ChatEvent::Finished {
                text: turn.text,
                reasoning: turn.reasoning,
                state: Some(chat::state_name(&turn.state)),
                context_id: turn.context_id,
                task_id: turn.task_id,
                error: None,
            },
            Err(error) => ChatEvent::Finished {
                text: String::new(),
                reasoning: String::new(),
                state: None,
                context_id: None,
                task_id: None,
                error: Some(error),
            },
        };
        let _ = events.send(Event::Chat { session_id, event });
    });
}

/// 当前沙箱的端点转成 infer 的 `McpConfig`（带 Bearer）。
fn boxes_mcp_config(boxes: Option<&BoxesSessions>) -> Option<core::McpConfig> {
    let endpoint = boxes?.current_endpoint();
    Some(core::McpConfig {
        name: "boxes".to_string(),
        url: Some(endpoint.url.clone()),
        authorization: endpoint.authorization(),
        ..core::McpConfig::default()
    })
}

async fn tcp_reachable(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let Some(port) = parsed.port_or_known_default() else {
        return false;
    };
    let host = host.to_string();
    matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect((host.as_str(), port)),
        )
        .await,
        Ok(Ok(_))
    )
}
