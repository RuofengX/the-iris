//! 图注册表与应用全局状态。
//!
//! [`App`] 持有配置、全局模型并发信号量、模型/工具工厂与图 id 到会话句柄的
//! 注册表。每张图一个独立的会话任务（`session`），独立调度与落盘，
//! 图之间不共享可变状态。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rig_core::completion::Usage;
use tokio::sync::Semaphore;

use crate::graph::{
    Actor, Agent, ExecutorConfig, Graph, GraphError, Node, NodeStatus, Role, TryModelFactory,
    WriteOp,
};
use iris_core::config::Config;

use super::error::{AppError, OpError};
use super::session::{GraphHandle, GraphToolsFactory, GraphView, spawn_session};
use super::storage;
use super::tools::{connect_mcp_tools, graph_tools};

/// 图 id 到会话句柄的注册表。
#[derive(Default)]
pub struct Registry {
    sessions: Mutex<HashMap<String, GraphHandle>>,
}

impl Registry {
    /// 空注册表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 按 id 取句柄。
    pub fn get(&self, id: &str) -> Option<GraphHandle> {
        self.lock().get(id).cloned()
    }

    /// 图是否在注册表里。
    pub fn contains(&self, id: &str) -> bool {
        self.lock().contains_key(id)
    }

    /// 已注册的图数。
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// 注册表是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 已注册的图 id，按字典序。
    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.lock().keys().cloned().collect();
        ids.sort();
        ids
    }

    /// 注册一张图。
    pub fn insert(&self, handle: GraphHandle) {
        self.lock().insert(handle.id().to_string(), handle);
    }

    /// 移出一张图。
    pub fn remove(&self, id: &str) -> Option<GraphHandle> {
        self.lock().remove(id)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, GraphHandle>> {
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        let map = self
            .sessions
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        for handle in map.values() {
            handle.signal_shutdown();
        }
    }
}

/// 守护进程全局状态：配置、全局模型并发、工厂与图注册表。
///
/// 构造时扫描 `graphs_dir`，把已有图读回注册表，并把上次退出时遗留的 `running`
/// 节点标为 `interrupted`。损坏的图会在 stderr 警告后跳过，不会拖垮启动。
///
/// 新建图时持 `create_lock` 把检查（注册表、磁盘目录、`max_graphs`）与建目录、
/// 落盘、注册串行化，避免并发创建同 id 或绕过图数上限。
pub struct App {
    config: Arc<Config>,
    graphs_dir: PathBuf,
    model: TryModelFactory,
    tools: GraphToolsFactory,
    model_slots: Arc<Semaphore>,
    max_graphs: usize,
    registry: Registry,
    create_lock: tokio::sync::Mutex<()>,
}

impl App {
    /// 用配置与注入的工厂构造应用，并扫描恢复已有图。
    ///
    /// - `model`：按图内智能体构造模型；真实入口用 [`App::from_config`]（走
    ///   `Config::build_model`），测试可注入 rig 的 `MockCompletionModel`。
    /// - `tools`：按图构造节点工具集；真实入口用 [`App::from_config`]（连
    ///   `[mcp]` 服务器并调用 [`graph_tools`]），测试可注入
    ///   [`super::no_graph_tools`] 或自定义工厂。
    ///
    /// `config.daemon.max_graphs` 只限制新建图；磁盘上已有的图会全部读回，
    /// 即使数量已经超过配置值。`max_graphs` 按至少 1 处理（0 不启用无图状态）。
    pub async fn new(
        config: Config,
        model: TryModelFactory,
        tools: GraphToolsFactory,
    ) -> Result<Self, AppError> {
        let graphs_dir = config.graphs_dir();
        let slots = config.daemon.model_concurrency.max(1);
        let max_graphs = config.daemon.max_graphs.max(1);
        let app = Self {
            config: Arc::new(config),
            graphs_dir,
            model,
            tools,
            model_slots: Arc::new(Semaphore::new(slots)),
            max_graphs,
            registry: Registry::new(),
            create_lock: tokio::sync::Mutex::new(()),
        };
        app.scan().await?;
        Ok(app)
    }

    /// 真实入口：模型用 `Config::build_model`，节点工具连 `[mcp]` 服务器并按
    /// 白名单过滤。
    ///
    /// 模型引用按 `Agent::model` 解析，空串用默认 provider（见
    /// `Config::resolve_model`）；构造失败会落成节点失败，不会 panic。
    /// 外部 MCP 服务器启动时连接一次，连不上只向 stderr 警告并继续。系统
    /// 外壳按 `Agent.tools` 含 `shell` 打开，默认关闭。
    pub async fn from_config(config: Config) -> Result<Self, AppError> {
        let model_config = config.clone();
        let model: TryModelFactory = Arc::new(move |agent: &Agent| {
            model_config
                .build_model(&agent.model)
                .map_err(|error| error.to_string())
        });
        let (external, warnings) = connect_mcp_tools(&config.mcp.servers).await;
        for warning in warnings {
            eprintln!("{warning}");
        }
        let tools = graph_tools(external, true);
        Self::new(config, model, tools).await
    }

    /// 配置。
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// 图目录展开后的路径。
    pub fn graphs_dir(&self) -> &Path {
        &self.graphs_dir
    }

    /// 图注册表。
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// 取一张图的会话句柄。
    pub fn handle(&self, id: &str) -> Result<GraphHandle, OpError> {
        self.registry
            .get(id)
            .ok_or_else(|| OpError::GraphNotFound(id.to_string()))
    }

    /// 已注册的图 id，按字典序。
    pub fn graph_ids(&self) -> Vec<String> {
        self.registry.ids()
    }

    /// 取一张图的快照。
    pub async fn snapshot(&self, id: &str) -> Result<GraphView, OpError> {
        self.handle(id)?.snapshot().await
    }

    /// 新建一张图：只建图、默认 planner 智能体与 goal 节点，再启会话任务。
    ///
    /// 默认结构（按 `graphs create` 只建图与 goal 节点的计划）：
    /// - 智能体 `planner`：角色 planner，模型取参数 `model`（缺省空串，表示用
    ///   默认 provider），工具白名单为空。
    /// - 节点 `goal`：标题「目标」，绑定 `planner`，payload 是目标文本，无依赖，
    ///   状态 pending。
    ///
    /// 计划节点由 planner 或外部客户端后续用写操作添加。超出 `max_graphs`、
    /// id 非法或已存在时拒绝。整个检查、建目录、保存与注册过程持创建互斥，
    /// 并发创建不会重复或绕过上限；保存失败会清掉刚建的目录，不留残骸。
    pub async fn create_graph(
        &self,
        id: &str,
        goal: &str,
        criteria: &str,
        model: &str,
    ) -> Result<Graph, OpError> {
        storage::validate_graph_id(id)?;
        let _guard = self.create_lock.lock().await;
        if self.registry.contains(id) {
            return Err(OpError::GraphExists(id.to_string()));
        }
        let dir = storage::graph_dir(&self.graphs_dir, id);
        if tokio::fs::try_exists(&dir).await.unwrap_or(false) {
            return Err(OpError::GraphExists(id.to_string()));
        }
        if self.registry.len() >= self.max_graphs {
            return Err(OpError::LimitExceeded(format!(
                "图数量已达上限 {}",
                self.max_graphs
            )));
        }

        let system = Actor::system();
        let mut graph = Graph::new(id, goal, criteria);
        let rev = graph.rev;
        graph
            .apply(
                &system,
                rev,
                WriteOp::AddAgent {
                    agent: Agent {
                        id: "planner".to_string(),
                        role: Role::Planner,
                        model: model.to_string(),
                        tools: Vec::new(),
                    },
                },
            )
            .map_err(OpError::from)?;
        let rev = graph.rev;
        graph
            .apply(
                &system,
                rev,
                WriteOp::AddNode {
                    node: Box::new(Node {
                        id: "goal".to_string(),
                        title: "目标".to_string(),
                        agent: "planner".to_string(),
                        payload: goal.to_string(),
                        needs: Vec::new(),
                        context: Vec::new(),
                        status: NodeStatus::Pending,
                        result: None,
                        note: None,
                        usage: Usage::default(),
                    }),
                },
            )
            .map_err(OpError::from)?;

        tokio::fs::create_dir_all(storage::nodes_dir(&dir))
            .await
            .map_err(GraphError::Io)?;
        if let Err(error) = storage::save_graph(&dir, &graph).await {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(OpError::from(error));
        }

        let result = graph.clone();
        let handle = self.spawn_session(graph, dir);
        self.registry.insert(handle);
        Ok(result)
    }

    /// 关闭一张图：停止会话任务（在飞节点收尾并落盘）并移出注册表，磁盘文件保留。
    ///
    /// 在飞节点被取消并写回 `cancelled`，图文件与日志保留在磁盘上；`shutdown`
    /// 返回后会话任务已退出，不会再有后台写入。
    pub async fn close_graph(&self, id: &str) -> Result<(), OpError> {
        let handle = self
            .registry
            .remove(id)
            .ok_or_else(|| OpError::GraphNotFound(id.to_string()))?;
        handle.shutdown().await;
        Ok(())
    }

    /// 删除一张图：先等会话任务 shutdown 完成（在飞节点取消并退出、后台任务
    /// 全部 drop），再移出注册表并删除磁盘目录。
    ///
    /// 因为 shutdown 等到所有节点任务退出后才返回，删除后不会有旧 worker 重建
    /// 目录或污染同 id 的新图。
    pub async fn delete_graph(&self, id: &str) -> Result<(), OpError> {
        let handle = self
            .registry
            .remove(id)
            .ok_or_else(|| OpError::GraphNotFound(id.to_string()))?;
        handle.shutdown().await;
        let dir = storage::graph_dir(&self.graphs_dir, id);
        match tokio::fs::remove_dir_all(&dir).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(OpError::Graph(GraphError::Io(error))),
        }
        Ok(())
    }

    /// 停掉所有图会话并等它们收尾（在飞节点取消并落盘）。
    ///
    /// 守护进程收到退出信号时调用；图保留在注册表里，进程随后退出。
    pub async fn shutdown_all(&self) {
        let handles: Vec<GraphHandle> = self
            .registry
            .ids()
            .into_iter()
            .filter_map(|id| self.registry.get(&id))
            .collect();
        for handle in handles {
            handle.shutdown().await;
        }
    }

    /// 起一张图的会话任务。
    fn spawn_session(&self, graph: Graph, dir: PathBuf) -> GraphHandle {
        let mut config = ExecutorConfig::new(storage::nodes_dir(&dir));
        config.max_parallel = self.config.daemon.max_parallel_nodes.max(1);
        config.model_slots = self.model_slots.clone();
        config.retries = self.config.agent.retries;
        spawn_session(graph, dir, config, self.model.clone(), self.tools.clone())
    }

    /// 扫描图目录：读回所有图，把 `running` 节点恢复成 `interrupted`。
    async fn scan(&self) -> Result<(), AppError> {
        tokio::fs::create_dir_all(&self.graphs_dir).await?;
        let mut entries = tokio::fs::read_dir(&self.graphs_dir).await?;
        let mut dirs = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if entry.file_type().await?.is_dir() {
                dirs.push(entry.path());
            }
        }
        dirs.sort();

        for dir in dirs {
            let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if let Err(error) = storage::validate_graph_id(name) {
                eprintln!("khala：跳过非法图目录 {name}：{error}");
                continue;
            }
            let graph_path = storage::graph_path(&dir);
            if !tokio::fs::try_exists(&graph_path).await.unwrap_or(false) {
                continue;
            }
            let mut graph = match Graph::load(&graph_path).await {
                Ok(graph) => graph,
                Err(error) => {
                    eprintln!("khala：跳过损坏的图 {name}：{error}");
                    continue;
                }
            };
            if graph.id != name {
                eprintln!("khala：跳过图目录 {name}：文件里的 id 是 {}", graph.id);
                continue;
            }
            let recovered = graph.recover_interrupted("上次退出时运行被打断");
            if recovered > 0 {
                eprintln!("khala：图 {name} 有 {recovered} 个 running 节点标为 interrupted");
                if let Err(error) = storage::save_graph(&dir, &graph).await {
                    eprintln!("khala：保存恢复后的图 {name} 失败：{error}");
                }
            }
            // log.jsonl 是派生的镜像：以 graph.toml 读回的 graph.log 为准，
            // 缺失或被改坏时重写。
            if let Err(error) = storage::sync_log_mirror(&dir, &graph).await {
                eprintln!("khala：修复图 {name} 的日志镜像失败：{error}");
            }
            let handle = self.spawn_session(graph, dir);
            self.registry.insert(handle);
        }
        Ok(())
    }
}
