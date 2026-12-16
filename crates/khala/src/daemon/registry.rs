//! 图注册表与应用全局状态。
//!
//! [`App`] 持有两份配置（`core` 的通用配置与 `[khala]` 段）、三个独立
//! SQLite 库（图谱/经验/方法）、A2A 派发器、节点作用域注册表与图 id 到会话
//! 句柄的注册表。每张图一个独立的会话任务，独立调度与落盘，图之间不共享
//! 可变状态。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rig_core::completion::Usage;
use tokio::sync::Semaphore;

use crate::config::KhalaConfig;
use crate::graph::{
    Actor, Agent, AttemptBinder, ExecutorConfig, Graph, GraphError, Node, NodeDispatcher,
    NodeStatus, Role, SaveFn, WriteOp, a2a_semaphore,
};
use crate::store::Stores;
use crate::util::secret_graph_id;
use core::config::Config;

use super::a2a::A2aDispatcher;
use super::attempts::{AttemptRegistry, NodeScoper};
use super::error::{AppError, OpError};
use super::session::{GraphHandle, GraphView, spawn_session};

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

/// 守护进程全局状态。
pub struct App {
    config: Arc<Config>,
    khala: Arc<KhalaConfig>,
    stores: Stores,
    registry: Registry,
    attempts: Arc<AttemptRegistry>,
    dispatch: NodeDispatcher,
    a2a_slots: Arc<Semaphore>,
    max_graphs: usize,
    create_lock: tokio::sync::Mutex<()>,
    node_socket_group: Option<u32>,
}

impl App {
    /// 用配置、khala 配置与注入的 A2A 派发器构造应用，并从 `graphs.db` 恢复已有图。
    ///
    /// 测试可注入假的 [`NodeDispatcher`]；真实入口用 [`App::from_config`]。
    pub async fn new(
        config: Config,
        khala: KhalaConfig,
        dispatch: NodeDispatcher,
    ) -> Result<Self, AppError> {
        let stores = Stores::open(&khala.db_dir()).await?;
        let slots = config.daemon.model_concurrency.max(1);
        let max_graphs = config.daemon.max_graphs.max(1);
        let node_socket_group = if khala.node_socket_group.trim().is_empty() {
            None
        } else {
            Some(
                crate::config::resolve_group(&khala.node_socket_group)
                    .map_err(|error| AppError::InvalidGraph(error.to_string()))?,
            )
        };
        let app = Self {
            config: Arc::new(config),
            khala: Arc::new(khala),
            stores,
            registry: Registry::new(),
            attempts: Arc::new(AttemptRegistry::new()),
            dispatch,
            a2a_slots: a2a_semaphore(slots),
            max_graphs,
            create_lock: tokio::sync::Mutex::new(()),
            node_socket_group,
        };
        app.scan().await?;
        Ok(app)
    }

    /// 真实入口：用 `[khala.a2a]` 构造 A2A 派发器。
    pub async fn from_config(config: Config, khala: KhalaConfig) -> Result<Self, AppError> {
        let dispatcher = A2aDispatcher::new(khala.a2a.clone());
        let dispatch: NodeDispatcher = Arc::new(move |task| {
            let dispatcher = dispatcher.clone();
            Box::pin(async move { dispatcher.dispatch(task).await })
        });
        Self::new(config, khala, dispatch).await
    }

    /// 通用配置。
    pub fn config(&self) -> &Arc<Config> {
        &self.config
    }

    /// khala 自己的配置。
    pub fn khala_config(&self) -> &Arc<KhalaConfig> {
        &self.khala
    }

    /// 三个模块的独立存储。
    pub fn stores(&self) -> &Stores {
        &self.stores
    }

    /// 图注册表。
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// 节点作用域注册表。
    pub fn attempts(&self) -> &Arc<AttemptRegistry> {
        &self.attempts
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

    /// 新建一张图：生成秘密图 id、默认 planner 智能体与 goal 节点，落 SQLite 并启会话。
    ///
    /// 图 id 由 OS 随机数生成，不由调用方指定，不可枚举；凭图 id 即能通过写端点编辑。
    pub async fn create_graph(
        &self,
        goal: &str,
        criteria: &str,
        card_url: &str,
        method_id: &str,
        method_version: &str,
    ) -> Result<Graph, OpError> {
        let _guard = self.create_lock.lock().await;
        if self.registry.len() >= self.max_graphs {
            return Err(OpError::LimitExceeded(format!(
                "图数量已达上限 {}",
                self.max_graphs
            )));
        }
        let mut id = secret_graph_id();
        for _ in 0..8 {
            if !self.registry.contains(&id) && self.stores.graphs.load(&id).await?.is_none() {
                break;
            }
            id = secret_graph_id();
        }

        let system = Actor::system();
        let mut graph = Graph::new(id.clone(), goal, criteria);
        graph.method_id = method_id.to_string();
        graph.method_version = method_version.to_string();
        let rev = graph.rev;
        graph
            .apply(
                &system,
                rev,
                WriteOp::AddAgent {
                    agent: Agent {
                        id: "planner".to_string(),
                        role: Role::Planner,
                        card_url: card_url.to_string(),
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
                        attempt: 0,
                        attempt_session: String::new(),
                        usage: Usage::default(),
                    }),
                },
            )
            .map_err(OpError::from)?;

        self.stores
            .graphs
            .save(&graph)
            .await
            .map_err(OpError::from)?;
        let result = graph.clone();
        let handle = self.spawn_for(graph);
        self.registry.insert(handle);
        Ok(result)
    }

    /// 关闭一张图：停止会话任务并移出注册表，数据保留在 SQLite 中。
    pub async fn close_graph(&self, id: &str) -> Result<(), OpError> {
        let handle = self
            .registry
            .remove(id)
            .ok_or_else(|| OpError::GraphNotFound(id.to_string()))?;
        handle.shutdown().await;
        self.attempts.finish_graph(id);
        Ok(())
    }

    /// 删除一张图：先等会话 shutdown 完成，再删 SQLite 里的图数据。
    pub async fn delete_graph(&self, id: &str) -> Result<(), OpError> {
        let handle = self
            .registry
            .remove(id)
            .ok_or_else(|| OpError::GraphNotFound(id.to_string()))?;
        handle.shutdown().await;
        self.attempts.finish_graph(id);
        self.stores.graphs.delete(id).await.map_err(OpError::from)?;
        Ok(())
    }

    /// 停掉所有图会话并等它们收尾。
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
        for id in self.registry.ids() {
            self.attempts.finish_graph(&id);
        }
    }

    /// 启动时清掉上次进程遗留的节点套接字文件（此时没有任何活动尝试）。
    fn cleanup_stale_node_sockets(&self) {
        let dir = self.khala.node_socket_dir();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("sock") {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn spawn_for(&self, graph: Graph) -> GraphHandle {
        let mut config = ExecutorConfig::new();
        config.max_parallel = self.config.daemon.max_parallel_nodes.max(1);
        config.a2a_slots = self.a2a_slots.clone();
        config.retries = self.config.agent.retries;
        let save: SaveFn = {
            let store = self.stores.graphs.clone();
            Arc::new(move |graph: Graph| {
                let store = store.clone();
                Box::pin(async move {
                    store
                        .save(&graph)
                        .await
                        .map_err(|error| GraphError::Store(error.to_string()))
                })
            })
        };
        let attempts = self.attempts.clone();
        let socket_dir = self.khala.node_socket_dir();
        let socket_mode = self.khala.node_socket_mode_bits();
        let dir_mode = self.khala.node_socket_dir_mode_bits();
        let socket_group = self.node_socket_group;
        let make_binder = Box::new(move |handle: GraphHandle| -> Arc<dyn AttemptBinder> {
            Arc::new(NodeScoper::with_socket_options(
                handle,
                attempts,
                socket_dir,
                socket_mode,
                socket_group,
                dir_mode,
            ))
        });
        spawn_session(graph, config, self.dispatch.clone(), save, make_binder)
    }

    async fn scan(&self) -> Result<(), AppError> {
        self.cleanup_stale_node_sockets();
        let graphs = self.stores.graphs.load_all().await?;
        for mut graph in graphs {
            if let Err(error) = graph.validate() {
                eprintln!("khala：跳过损坏的图 {}：{error}", graph.id);
                continue;
            }
            let recovered = graph.recover_interrupted("上次退出时运行被打断");
            if recovered > 0 {
                eprintln!(
                    "khala：图 {} 有 {recovered} 个 running 节点标为 interrupted",
                    graph.id
                );
                if let Err(error) = self.stores.graphs.save(&graph).await {
                    eprintln!("khala：保存恢复后的图 {} 失败：{error}", graph.id);
                }
            }
            let handle = self.spawn_for(graph);
            self.registry.insert(handle);
        }
        Ok(())
    }
}
