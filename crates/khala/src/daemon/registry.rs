//! 图注册表与应用全局状态。
//!
//! [`App`] 持有 khala 自己的配置、三个独立
//! SQLite 库（图谱/经验/方法）、A2A 派发器、节点作用域注册表与图 id 到会话
//! 句柄的注册表。每张图一个独立的会话任务，独立调度与落盘，图之间不共享
//! 可变状态。

use std::collections::HashMap;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::sync::{Arc, Mutex};

use rig_core::completion::Usage;

use crate::config::KhalaConfig;
use crate::graph::{
    Actor, Agent, AttemptBinder, Graph, Node, NodeDispatcher, NodeStatus, Role, WriteOp,
};
use crate::store::{Method, Stores};
use crate::util::secret_graph_id;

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
    khala: Arc<KhalaConfig>,
    stores: Stores,
    registry: Registry,
    attempts: Arc<AttemptRegistry>,
    dispatch: NodeDispatcher,
}

impl App {
    /// 用 khala 配置与注入的 A2A 派发器构造应用，并从 `graphs.db` 恢复已有图。
    ///
    /// 测试可注入假的 [`NodeDispatcher`]；真实入口用 [`App::from_config`]。
    pub async fn new(khala: KhalaConfig, dispatch: NodeDispatcher) -> Result<Self, AppError> {
        let stores = Stores::open(&khala.db_dir()).await?;
        let app = Self {
            khala: Arc::new(khala),
            stores,
            registry: Registry::new(),
            attempts: Arc::new(AttemptRegistry::new()),
            dispatch,
        };
        app.scan().await?;
        Ok(app)
    }

    /// 真实入口：用 `IRIS_KHALA__A2A__*` 构造 A2A 派发器。
    pub async fn from_config(khala: KhalaConfig) -> Result<Self, AppError> {
        let dispatcher = A2aDispatcher::new(khala.a2a.clone());
        let dispatch: NodeDispatcher = Arc::new(move |task| {
            let dispatcher = dispatcher.clone();
            Box::pin(async move { dispatcher.dispatch(task).await })
        });
        Self::new(khala, dispatch).await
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
    /// 只记录方法绑定，不展开模板（展开走 [`App::create_graph_with_method`]）。
    pub async fn create_graph(
        &self,
        goal: &str,
        criteria: &str,
        card_url: &str,
        method_id: &str,
        method_version: &str,
    ) -> Result<Graph, OpError> {
        let mut graph = self.new_base_graph(goal, criteria, card_url).await?;
        graph.method_id = method_id.to_string();
        graph.method_version = method_version.to_string();
        self.persist_new_graph(graph).await
    }

    /// 新建一张图并按方法模板展开成节点与依赖，整张图一次保存。
    pub async fn create_graph_with_method(
        &self,
        goal: &str,
        criteria: &str,
        card_url: &str,
        method: &Method,
    ) -> Result<Graph, OpError> {
        let mut graph = self.new_base_graph(goal, criteria, card_url).await?;
        let system = Actor::system();
        let rev = graph.rev;
        graph
            .apply(
                &system,
                rev,
                WriteOp::SetMethod {
                    method_id: method.id.clone(),
                    method_version: method.version.clone(),
                },
            )
            .map_err(OpError::from)?;
        let plan = super::expand::plan(&graph, method)?;
        for op in plan.ops {
            let rev = graph.rev;
            graph.apply(&system, rev, op).map_err(OpError::from)?;
        }
        self.persist_new_graph(graph).await
    }

    /// 建一张带默认 planner 智能体与 goal 节点的图（尚未落盘）。
    async fn new_base_graph(
        &self,
        goal: &str,
        criteria: &str,
        card_url: &str,
    ) -> Result<Graph, OpError> {
        let mut id = secret_graph_id();
        while self.registry.contains(&id) || self.stores.graphs.load(&id).await?.is_some() {
            id = secret_graph_id();
        }

        let system = Actor::system();
        let mut graph = Graph::new(id.clone(), goal, criteria);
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
        Ok(graph)
    }

    /// 落盘并启动会话。
    async fn persist_new_graph(&self, graph: Graph) -> Result<Graph, OpError> {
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
        cleanup_stale_sockets_in(&self.khala.node_socket_dir());
    }

    fn spawn_for(&self, graph: Graph) -> GraphHandle {
        let attempts = self.attempts.clone();
        let socket_dir = self.khala.node_socket_dir();
        let make_binder = Box::new(move |handle: GraphHandle| -> Arc<dyn AttemptBinder> {
            Arc::new(NodeScoper::with_socket_options(
                handle, attempts, socket_dir, 0o660, None, 0o2710,
            ))
        });
        spawn_session(
            graph,
            self.dispatch.clone(),
            self.stores.graphs.clone(),
            self.khala.retries,
            make_binder,
        )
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

/// 清理 `dir` 里属于当前进程且连不上的残留节点套接字，返回删掉的文件数。
///
/// 只删「是套接字、属主是当前有效用户、连接被拒」的 `*.sock`；别的服务的套接字、
/// 仍可连接的套接字与普通文件都不动。
///
/// 非 Unix 下节点端点走回环 TCP、不产生 `.sock` 文件，没有要清的东西。
#[cfg(unix)]
fn cleanup_stale_sockets_in(dir: &Path) -> usize {
    let me = rustix::process::geteuid().as_raw();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("sock") {
            continue;
        }
        if !is_own_stale_socket(&path, me) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 清理 `dir` 里属于当前进程且连不上的残留节点套接字；非 Unix 不产生套接字文件，
/// 直接返回 0。
#[cfg(not(unix))]
fn cleanup_stale_sockets_in(_dir: &Path) -> usize {
    0
}

/// 是不是「属主为 `euid` 且连不上」的残留套接字。仍能连上的不动。
#[cfg(unix)]
fn is_own_stale_socket(path: &Path, euid: u32) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_socket() || meta.uid() != euid {
        return false;
    }
    std::os::unix::net::UnixStream::connect(path).is_err()
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(format!(
                "/tmp/khala-registry-{}-{label}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn 启动清理只删连不上且属主是自己的套接字() {
        let dir = TempDir::new("cleanup");
        // 监听器已关闭但套接字文件还在：连不上，属于残留。
        let stale = dir.0.join("stale.sock");
        {
            let _listener = UnixListener::bind(&stale).unwrap();
        }
        assert!(stale.exists());
        // 还活着的套接字不能删。
        let live = dir.0.join("live.sock");
        let live_listener = UnixListener::bind(&live).unwrap();
        // 普通文件即使叫 .sock 也不能删。
        let plain = dir.0.join("other.sock");
        std::fs::write(&plain, b"not a socket").unwrap();
        let text = dir.0.join("note.txt");
        std::fs::write(&text, b"x").unwrap();

        let me = rustix::process::geteuid().as_raw();
        assert!(
            !is_own_stale_socket(&stale, me.wrapping_add(1)),
            "属主不是自己不应删"
        );
        assert!(is_own_stale_socket(&stale, me));

        assert_eq!(cleanup_stale_sockets_in(&dir.0), 1);
        assert!(!stale.exists(), "连不上的自己的套接字应被删");
        assert!(live.exists(), "还活着的套接字不能删");
        assert!(plain.exists(), "普通文件不能删");
        assert!(text.exists());
        drop(live_listener);
    }
}
