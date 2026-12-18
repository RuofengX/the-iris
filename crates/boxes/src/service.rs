//! 多租户服务状态：懒创建容器、启动对账、空闲回收。
//!
//! 一个租户对应一个容器和一个宿主工作目录；容器是易失资源，工作目录是
//! 持久数据。租户容器通过标签 `iris.boxes.*` 标识，daemon 重启后按标签
//! 对账：合法且规格一致的容器被接管，其余带管理标签的孤儿容器被删除。

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;

use crate::backend::{ContainerBackend, ContainerInfo, ContainerSpec};
use crate::config::{Config, ConfigError, current_uid_gid};
use crate::shell::ShellSessions;
use crate::tenant::{
    LABEL_MANAGED, LABEL_SPEC, LABEL_TENANT, MANAGED_VALUE, container_name, validate_tenant,
};

/// 容器保活命令。
const KEEPALIVE_CMD: [&str; 2] = ["sleep", "infinity"];

/// 一个沙箱（租户）的概要：对外 HTTP 管理接口与 iris-app 沙箱面板使用。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SandboxInfo {
    /// 租户 id（沙箱名）。
    pub tenant: String,
    /// 容器名 `boxes-<tenant>`。
    pub container: String,
    /// 容器是否在运行。
    pub running: bool,
}

/// 启动对账结果。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileReport {
    /// 接管（保留）的容器数。
    pub adopted: usize,
    /// 删除的孤儿容器数。
    pub removed: usize,
    /// 删除失败、留待下次启动重试的孤儿容器数。
    pub failed: usize,
}

/// 一个租户的运行时状态。
///
/// 后台 shell 会话表放在这里，因此同一租户的多个 MCP 连接共享会话；不同
/// 租户完全隔离。
pub struct TenantState {
    tenant: String,
    workspace: PathBuf,
    container: RwLock<Option<ContainerInfo>>,
    lifecycle: AsyncMutex<()>,
    last_active: Mutex<Instant>,
    active_execs: AtomicUsize,
    pub(crate) sessions: ShellSessions,
}

impl TenantState {
    fn new(
        tenant: String,
        workspace: PathBuf,
        container: Option<ContainerInfo>,
        now: Instant,
    ) -> Self {
        Self {
            tenant,
            workspace,
            container: RwLock::new(container),
            lifecycle: AsyncMutex::new(()),
            last_active: Mutex::new(now),
            active_execs: AtomicUsize::new(0),
            sessions: ShellSessions::new(),
        }
    }

    /// 租户 id。
    pub fn tenant(&self) -> &str {
        &self.tenant
    }

    /// 宿主工作目录（挂载到容器 `/workspace`）。
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// 容器名。
    pub fn container_name(&self) -> String {
        container_name(&self.tenant)
    }

    /// 刷新活跃时间。
    pub fn touch(&self) {
        self.touch_at(Instant::now());
    }

    /// 把活跃时间设为指定时间（测试用）。
    pub fn touch_at(&self, now: Instant) {
        if let Ok(mut guard) = self.last_active.lock() {
            *guard = now;
        }
    }

    /// 最近活跃时间。
    pub fn last_active(&self) -> Instant {
        *self
            .last_active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// 正在执行的 exec 数（前台命令与运行中的后台会话）。
    pub fn active_execs(&self) -> usize {
        self.active_execs.load(Ordering::SeqCst)
    }

    /// 缓存的容器信息。
    pub fn container_info(&self) -> Option<ContainerInfo> {
        self.container
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn set_container(&self, info: Option<ContainerInfo>) {
        if let Ok(mut guard) = self.container.write() {
            *guard = info;
        }
    }

    /// 增加活跃 exec 计数，返回的守卫析构时自动减少。
    pub fn begin_exec(self: &Arc<Self>) -> ActiveExecGuard {
        self.active_execs.fetch_add(1, Ordering::SeqCst);
        ActiveExecGuard {
            state: Arc::clone(self),
        }
    }

    /// 清空会话表（容器回收时调用；进程由容器停止一并清理）。
    pub fn clear_sessions(&self) {
        self.sessions.clear();
    }
}

impl std::fmt::Debug for TenantState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TenantState")
            .field("tenant", &self.tenant)
            .field("workspace", &self.workspace)
            .field("active_execs", &self.active_execs())
            .finish_non_exhaustive()
    }
}

/// 活跃 exec 守卫。
///
/// 守卫存在期间 reaper 不会回收该租户容器；析构时递减计数并刷新活跃时间。
pub struct ActiveExecGuard {
    state: Arc<TenantState>,
}

impl Drop for ActiveExecGuard {
    fn drop(&mut self) {
        self.state.active_execs.fetch_sub(1, Ordering::SeqCst);
        self.state.touch();
    }
}

/// 租户被空闲回收时的回调类型；参数是租户 id。
type ReclaimHook = Arc<dyn Fn(&str) + Send + Sync>;

/// boxes 守护进程共享状态。
#[derive(Clone)]
pub struct Service {
    config: Arc<Config>,
    backend: Arc<dyn ContainerBackend>,
    tenants: Arc<Mutex<HashMap<String, Arc<TenantState>>>>,
    reclaim_hooks: Arc<Mutex<Vec<ReclaimHook>>>,
}

impl Service {
    /// 用配置与后端构造服务；会先校验配置。
    pub fn new(config: Config, backend: Arc<dyn ContainerBackend>) -> Result<Self, ConfigError> {
        config.validate()?;
        Ok(Self {
            config: Arc::new(config),
            backend,
            tenants: Arc::new(Mutex::new(HashMap::new())),
            reclaim_hooks: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// 配置。
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// 后端句柄。
    pub fn backend(&self) -> Arc<dyn ContainerBackend> {
        Arc::clone(&self.backend)
    }

    /// 注册租户被空闲回收后的回调（daemon 用它移除对应租户的 MCP 路由）。
    ///
    /// 回调在租户状态从映射移除之后调用，不在持有租户表锁时执行；回调自身应
    /// 快速完成且不要再做阻塞操作。
    pub fn on_tenant_reaped(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        let mut hooks = self
            .reclaim_hooks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        hooks.push(Arc::new(hook));
    }

    fn notify_tenant_reaped(&self, tenant: &str) {
        let hooks: Vec<ReclaimHook> = {
            let hooks = self
                .reclaim_hooks
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            hooks.clone()
        };
        for hook in hooks {
            hook(tenant);
        }
    }

    /// 租户工作目录。
    pub fn workspace_for(&self, tenant: &str) -> PathBuf {
        self.config.workspace_root().join(tenant)
    }

    /// 列出全部沙箱：工作目录里已有的合法租户与已有管理标签容器的租户，
    /// 合并容器的运行状态。
    ///
    /// 工作目录是持久数据，容器是易失资源：只有目录没有容器的沙箱也会列出
    /// （`running = false`），下次使用时由 `ensure_ready` 懒创建。
    pub async fn list_sandboxes(&self) -> Result<Vec<SandboxInfo>, String> {
        let mut tenants = BTreeSet::new();
        let root = self.config.workspace_root();
        match tokio::fs::read_dir(&root).await {
            Ok(mut entries) => {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    if !entry
                        .file_type()
                        .await
                        .map(|kind| kind.is_dir())
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    if validate_tenant(&name).is_ok() {
                        tenants.insert(name);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("读取工作目录根 {} 失败: {error}", root.display()));
            }
        }
        let managed = self
            .backend
            .list_managed_containers()
            .await
            .map_err(|error| error.to_string())?;
        let mut live: HashMap<String, bool> = HashMap::new();
        for info in managed {
            let Some(tenant) = info.labels.get(LABEL_TENANT).cloned() else {
                continue;
            };
            if validate_tenant(&tenant).is_err() {
                continue;
            }
            live.insert(tenant.clone(), info.running);
            tenants.insert(tenant);
        }
        Ok(tenants
            .into_iter()
            .map(|tenant| SandboxInfo {
                container: container_name(&tenant),
                running: live.get(&tenant).copied().unwrap_or(false),
                tenant,
            })
            .collect())
    }

    /// 新建沙箱：准备工作目录并立即创建（或接管）租户容器。
    pub async fn create_sandbox(&self, tenant: &str) -> Result<SandboxInfo, String> {
        validate_tenant(tenant)?;
        let state = self.ensure_ready(tenant).await?;
        let running = state
            .container_info()
            .map(|info| info.running)
            .unwrap_or(false);
        Ok(SandboxInfo {
            tenant: tenant.to_string(),
            container: container_name(tenant),
            running,
        })
    }

    /// 删除沙箱：停掉并删除容器、移除路由与会话表，再删掉工作目录。
    ///
    /// 还有运行中命令（活跃 exec）的沙箱拒绝删除；工作目录是持久数据，
    /// 删除后无法恢复。
    pub async fn delete_sandbox(&self, tenant: &str) -> Result<(), String> {
        validate_tenant(tenant)?;
        let state = self.tenant_state(tenant)?;
        if state.active_execs() > 0 {
            return Err("沙箱里还有运行中的命令，先结束或等待它结束再删除".to_string());
        }
        {
            let _guard = state.lifecycle.lock().await;
            if state.active_execs() > 0 {
                return Err("沙箱里还有运行中的命令，先结束或等待它结束再删除".to_string());
            }
            state.clear_sessions();
            state.set_container(None);
            let mut map = self
                .tenants
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if map
                .get(tenant)
                .is_some_and(|current| Arc::ptr_eq(current, &state))
            {
                map.remove(tenant);
            }
        }
        let name = container_name(tenant);
        self.backend
            .stop_container(&name)
            .await
            .map_err(|error| error.to_string())?;
        self.backend
            .remove_container(&name)
            .await
            .map_err(|error| error.to_string())?;
        let workspace = self.workspace_for(tenant);
        match tokio::fs::remove_dir_all(&workspace).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "删除工作目录 {} 失败: {error}",
                    workspace.display()
                ));
            }
        }
        self.notify_tenant_reaped(tenant);
        Ok(())
    }

    /// 按配置构造租户容器规格（含标签与规格指纹）。
    pub fn container_spec(&self, tenant: &str) -> Result<ContainerSpec, String> {
        validate_tenant(tenant)?;
        let workspace = self.workspace_for(tenant);
        let (uid, gid) = current_uid_gid();
        let user = format!("{uid}:{gid}");
        let fingerprint = self.spec_fingerprint(tenant, &workspace, &user);
        let name = container_name(tenant);
        let mut labels = HashMap::new();
        labels.insert(LABEL_MANAGED.to_string(), MANAGED_VALUE.to_string());
        labels.insert(LABEL_TENANT.to_string(), tenant.to_string());
        labels.insert(LABEL_SPEC.to_string(), fingerprint.clone());
        Ok(ContainerSpec {
            tenant: tenant.to_string(),
            name,
            image: self.config.image.clone(),
            workspace_host: workspace,
            allow_pull: self.config.allow_image_pull,
            image_archive: self.config.image_archive_path(),
            read_only_root: self.config.read_only_root,
            network_mode: self.config.network_mode.clone(),
            selinux_relabel: self.config.selinux_relabel,
            user,
            keepalive_cmd: KEEPALIVE_CMD.iter().map(|part| part.to_string()).collect(),
            fingerprint,
            labels,
        })
    }

    fn spec_fingerprint(&self, tenant: &str, workspace: &Path, user: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"boxes-spec-v1");
        for part in [
            tenant.to_string(),
            workspace.display().to_string(),
            self.config.image.clone(),
            self.config.read_only_root.to_string(),
            self.config.network_mode.clone(),
            self.config.selinux_relabel.to_string(),
            user.to_string(),
            KEEPALIVE_CMD.join(" "),
        ] {
            hasher.update(part.as_bytes());
            hasher.update([0u8]);
        }
        let digest = hasher.finalize();
        hex::encode(&digest[..16])
    }

    /// 获取或创建租户状态（不创建容器）。
    pub fn tenant_state(&self, tenant: &str) -> Result<Arc<TenantState>, String> {
        validate_tenant(tenant)?;
        let mut map = self
            .tenants
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(state) = map.get(tenant) {
            return Ok(Arc::clone(state));
        }
        let workspace = self.workspace_for(tenant);
        let state = Arc::new(TenantState::new(
            tenant.to_string(),
            workspace,
            None,
            Instant::now(),
        ));
        map.insert(tenant.to_string(), Arc::clone(&state));
        Ok(state)
    }

    /// 确保租户容器已创建并运行；懒创建、复用已有容器。
    ///
    /// 每次工具调用都会刷新租户活跃时间。缓存只用于避开生命周期锁，容器实际
    /// 状态每次都会向后端对账：容器被外部停止或删除后，下一次调用会重新启动
    /// 或重建。
    pub async fn ensure_ready(&self, tenant: &str) -> Result<Arc<TenantState>, String> {
        let state = self.tenant_state(tenant)?;
        state.touch();
        if self.container_running(&state).await? {
            return Ok(state);
        }

        let guard = state.lifecycle.lock().await;
        if self.container_running(&state).await? {
            state.touch();
            drop(guard);
            return Ok(state);
        }

        self.prepare_workspace(&state).await?;
        let spec = self.container_spec(tenant)?;
        let info = self
            .backend
            .ensure_container(&spec)
            .await
            .map_err(|error| error.to_string())?;
        // 走到慢路径说明缓存认为容器不可用（首次、外部停/删或标签不符），
        // ensure_container 会重新启动或重建容器；旧容器里的进程已不在，清掉
        // 旧会话表，避免 action=output/kill 指向已死 exec。
        state.clear_sessions();
        state.set_container(Some(info));
        state.touch();
        // 慢路径跨越了异步等待，期间空闲回收可能已经把这个状态移出映射，
        // 别的请求又建了新状态；返回映射里的那一个，调用方后续创建的会话
        // 才会落在当前状态上。
        let current = self.register_state(&state);
        current.touch();
        drop(guard);
        Ok(current)
    }

    /// 缓存说运行中时再向后端确认一次；容器不在了、已停止或标签不符合当前
    /// 租户/规格（同名非 boxes 容器、旧规格）就清掉缓存。
    async fn container_running(&self, state: &TenantState) -> Result<bool, String> {
        let Some(cached) = state.container_info() else {
            return Ok(false);
        };
        if !cached.running {
            return Ok(false);
        }
        let tenant = state.tenant();
        let fingerprint = self.container_spec(tenant)?.fingerprint;
        let live = self
            .backend
            .inspect_container(&cached.name)
            .await
            .map_err(|error| error.to_string())?;
        match live {
            Some(info)
                if info.running
                    && info.name == cached.name
                    && info.labels.get(LABEL_MANAGED).map(String::as_str)
                        == Some(MANAGED_VALUE)
                    && info.labels.get(LABEL_TENANT).map(String::as_str) == Some(tenant)
                    && info.labels.get(LABEL_SPEC).map(String::as_str)
                        == Some(fingerprint.as_str()) =>
            {
                state.set_container(Some(info));
                Ok(true)
            }
            _ => {
                state.set_container(None);
                Ok(false)
            }
        }
    }

    /// 把刚确认的容器信息登记到租户映射里的当前状态，返回映射里的那个。
    ///
    /// 慢路径期间可能与空闲回收竞争：进入时拿到的状态被回收器移出映射，别的
    /// 请求随后建了新状态。这时容器信息要落到映射里的新状态上，调用方也要
    /// 改用它，否则本次调用后续创建的后台会话记在已脱表的旧状态上，后续
    /// output/kill 找不到。映射里没有时才把传入的状态插回去。
    fn register_state(&self, state: &Arc<TenantState>) -> Arc<TenantState> {
        let existing = {
            let mut map = self
                .tenants
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match map.get(state.tenant()) {
                Some(existing) => Arc::clone(existing),
                None => {
                    map.insert(state.tenant().to_string(), Arc::clone(state));
                    return Arc::clone(state);
                }
            }
        };
        if Arc::ptr_eq(&existing, state) {
            return existing;
        }
        let fresh = state.container_info();
        // 新状态缓存里的容器不是这次确认的那个（没有缓存、已停止或已重建），
        // 它的旧会话表对应已死的进程，要清掉；还是同一个运行中容器则保留。
        let stale = match existing.container_info() {
            None => true,
            Some(cached) => {
                !cached.running
                    || Some(cached.id.as_str()) != fresh.as_ref().map(|info| info.id.as_str())
            }
        };
        existing.set_container(fresh);
        if stale {
            existing.clear_sessions();
        }
        existing
    }

    /// 映射里当前是否还是这个租户状态（同一份 `Arc`）。
    fn is_mapped_state(&self, state: &Arc<TenantState>) -> bool {
        let map = self
            .tenants
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        map.get(state.tenant())
            .is_some_and(|current| Arc::ptr_eq(current, state))
    }

    async fn prepare_workspace(&self, state: &TenantState) -> Result<(), String> {
        tokio::fs::create_dir_all(&state.workspace)
            .await
            .map_err(|error| format!("创建工作目录 {} 失败: {error}", state.workspace.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = std::fs::Permissions::from_mode(0o700);
            tokio::fs::set_permissions(&state.workspace, permissions)
                .await
                .map_err(|error| {
                    format!(
                        "设置工作目录权限 {} 失败: {error}",
                        state.workspace.display()
                    )
                })?;
        }
        Ok(())
    }

    /// 启动对账：接管合法容器，删除孤儿容器。
    ///
    /// 孤儿包括：租户标签非法、容器名与租户不匹配、规格指纹与当前配置不一致。
    /// 只处理带管理标签的容器，不碰宿主上其他容器。
    pub async fn reconcile(&self) -> Result<ReconcileReport, String> {
        let managed = self
            .backend
            .list_managed_containers()
            .await
            .map_err(|error| error.to_string())?;
        let now = Instant::now();
        let mut report = ReconcileReport::default();
        for info in managed {
            let mut adopt: Option<String> = None;
            if info.labels.get(LABEL_MANAGED).map(String::as_str) == Some(MANAGED_VALUE)
                && let Some(tenant) = info.labels.get(LABEL_TENANT)
                && validate_tenant(tenant).is_ok()
                && let Ok(spec) = self.container_spec(tenant)
            {
                let same_name = info.name == spec.name;
                let same_spec = info.labels.get(LABEL_SPEC).map(String::as_str)
                    == Some(spec.fingerprint.as_str());
                if same_name && same_spec {
                    adopt = Some(tenant.clone());
                }
            }
            match adopt {
                Some(tenant) => {
                    let state = self.tenant_state(&tenant)?;
                    state.set_container(Some(info));
                    state.touch_at(now);
                    report.adopted += 1;
                }
                None => match self.backend.remove_container(&info.name).await {
                    Ok(()) => report.removed += 1,
                    Err(error) => {
                        eprintln!(
                            "boxes：清理孤儿容器 {} 失败（继续启动）：{error}",
                            info.name
                        );
                        report.failed += 1;
                    }
                },
            }
        }
        Ok(report)
    }

    /// 回收空闲超过 TTL 的租户容器；保留宿主工作目录。
    ///
    /// 有活跃 exec（前台命令或运行中的后台会话）的租户跳过。
    /// `now` 可注入，方便单测；返回被回收的租户 id。
    pub async fn reap_idle(&self, now: Instant) -> Vec<String> {
        let ttl = self.config.idle_ttl();
        let snapshot: Vec<(String, Arc<TenantState>)> = {
            let map = self
                .tenants
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            map.iter()
                .map(|(tenant, state)| (tenant.clone(), Arc::clone(state)))
                .collect()
        };
        let mut removed = Vec::new();
        for (tenant, state) in snapshot {
            if state.active_execs() > 0 {
                continue;
            }
            if now.saturating_duration_since(state.last_active()) < ttl {
                continue;
            }
            let _guard = state.lifecycle.lock().await;
            if state.active_execs() > 0 {
                continue;
            }
            if now.saturating_duration_since(state.last_active()) < ttl {
                continue;
            }
            // 拿到生命周期锁后确认映射里仍是这个状态：快照之后它可能已被
            // 回收或被别的请求换成了新状态，旧状态记的容器名现在是新状态
            // 正在用的容器，不能按旧状态去停。
            if !self.is_mapped_state(&state) {
                continue;
            }
            if state.container_info().is_some() {
                let name = container_name(&tenant);
                if let Err(error) = self.backend.stop_container(&name).await {
                    // 失败就保留租户状态与缓存，下一个周期再试；不计入 removed。
                    eprintln!("boxes：停止空闲容器 {name} 失败，保留状态待下次重试：{error}");
                    continue;
                }
                if let Err(error) = self.backend.remove_container(&name).await {
                    eprintln!("boxes：删除空闲容器 {name} 失败，保留状态待下次重试：{error}");
                    continue;
                }
            }
            state.clear_sessions();
            state.set_container(None);
            {
                let mut map = self
                    .tenants
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if let Some(existing) = map.get(&tenant)
                    && Arc::ptr_eq(existing, &state)
                {
                    map.remove(&tenant);
                }
            }
            removed.push(tenant);
        }
        // 租户状态已移除后再通知（不在租户表或生命周期锁内回调）。
        for tenant in &removed {
            self.notify_tenant_reaped(tenant);
        }
        removed
    }

    /// 守护进程退出时停止已知租户容器（保留容器与工作目录，下次启动可接管）。
    pub async fn shutdown(&self) {
        let snapshot: Vec<(String, Arc<TenantState>)> = {
            let map = self
                .tenants
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            map.iter()
                .map(|(tenant, state)| (tenant.clone(), Arc::clone(state)))
                .collect()
        };
        for (tenant, state) in snapshot {
            if state.container_info().is_some() {
                let name = container_name(&tenant);
                if let Err(error) = self.backend.stop_container(&name).await {
                    eprintln!("boxes：退出时停止容器 {name} 失败：{error}");
                }
            }
            state.clear_sessions();
            state.set_container(None);
        }
    }
}

impl std::fmt::Debug for Service {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Service")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::backend::mock::MockBackend;
    use crate::tenant::{LABEL_MANAGED, LABEL_SPEC, LABEL_TENANT, MANAGED_VALUE};
    use crate::test_util::{TempDir, test_config};

    fn make_service(_dir: &TempDir, backend: &Arc<MockBackend>, config: Config) -> Service {
        Service::new(config, backend.clone()).unwrap()
    }

    #[tokio::test]
    async fn 懒创建容器并按租户复用() {
        let dir = TempDir::new("svc-lazy");
        let backend = Arc::new(MockBackend::new());
        let service = make_service(&dir, &backend, test_config(&dir));

        // 构造状态与规格不应创建容器。
        assert!(
            service
                .tenant_state("alice")
                .unwrap()
                .container_info()
                .is_none()
        );
        assert_eq!(backend.creates(), 0);

        let state = service.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.creates(), 1);
        assert!(state.workspace().is_dir());
        assert_eq!(state.container_name(), "boxes-alice");
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);

        // 再次调用复用已有容器。
        let again = service.ensure_ready("alice").await.unwrap();
        assert_eq!(again.tenant(), "alice");
        assert_eq!(backend.creates(), 1);

        // 另一个租户有独立容器与工作目录。
        let bob = service.ensure_ready("bob").await.unwrap();
        assert_eq!(backend.creates(), 2);
        assert_eq!(bob.workspace(), service.workspace_for("bob").as_path());
        assert_ne!(state.workspace(), bob.workspace());
        assert_eq!(backend.container_names(), vec!["boxes-alice", "boxes-bob"]);
    }

    #[tokio::test]
    async fn 并发_ensure_ready_只创建一次容器() {
        let dir = TempDir::new("svc-concurrent");
        let backend = Arc::new(MockBackend::new());
        let service = make_service(&dir, &backend, test_config(&dir));

        let handles: Vec<_> = (0..16)
            .map(|_| {
                let service = service.clone();
                tokio::spawn(async move {
                    service
                        .ensure_ready("alice")
                        .await
                        .expect("并发 ensure_ready 应成功")
                })
            })
            .collect();
        let states = futures::future::join_all(handles)
            .await
            .into_iter()
            .map(|result| result.unwrap())
            .collect::<Vec<_>>();

        assert_eq!(
            backend.creates(),
            1,
            "同一租户并发 ensure_ready 只应创建一次容器"
        );
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);
        let first = &states[0];
        for state in &states {
            assert!(Arc::ptr_eq(first, state), "所有调用应拿到同一个租户状态");
            assert_eq!(state.container_name(), "boxes-alice");
            assert_eq!(
                state.container_info().expect("应缓存容器信息").name,
                "boxes-alice"
            );
        }
    }

    #[tokio::test]
    async fn 空闲回收与新请求并发后_ensure_ready_返回映射里的状态() {
        use crate::shell::{self, ShellAction, ShellArgs, ShellMode};

        let dir = TempDir::new("svc-reap-race");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        config.idle_ttl_secs = 1;
        let service = make_service(&dir, &backend, config);
        backend.add_plan("sleep 99", crate::backend::mock::MockPlan::hang());

        // A：首次调用建容器，状态进入映射。
        let stale = service.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.creates(), 1);

        // 下一次调用先拿到 A，然后卡在快路径的 inspect_container 等待。
        let (entered, release) = backend.hang_next_inspect();
        let service2 = service.clone();
        let task = tokio::spawn(async move { service2.ensure_ready("alice").await });
        entered.acquire().await.unwrap().forget();

        // 回收器趁它卡住时停删容器并把 A 移出映射。
        let removed = service
            .reap_idle(Instant::now() + Duration::from_secs(60))
            .await;
        assert_eq!(removed, vec!["alice"]);
        assert!(backend.container_names().is_empty());

        // 另一个请求新建状态 B。
        let newest = service.tenant_state("alice").unwrap();
        assert!(!Arc::ptr_eq(&newest, &stale));

        // 放行后原调用走慢路径重建容器；返回的必须是映射里的 B。
        release.add_permits(1);
        let current = task.await.unwrap().unwrap();
        assert!(
            Arc::ptr_eq(&current, &newest),
            "ensure_ready 应返回映射里的状态"
        );
        assert!(
            Arc::ptr_eq(&current, &service.tenant_state("alice").unwrap()),
            "ensure_ready 返回的状态必须与映射里的一致"
        );
        assert_eq!(backend.creates(), 2);
        assert_eq!(
            current.container_info().expect("应有容器信息").name,
            "boxes-alice"
        );

        // 用返回值建的会话，后续请求从映射里取到的状态能看到。
        let run = ShellArgs {
            action: ShellAction::Run,
            command: Some("sleep 99".to_string()),
            mode: ShellMode::Background,
            session: Some("s".to_string()),
            timeout_secs: None,
            input: None,
            raw: false,
            lines: None,
        };
        shell::execute(&service, &current, run).await.unwrap();
        let list = ShellArgs {
            action: ShellAction::List,
            command: None,
            mode: ShellMode::Background,
            session: None,
            timeout_secs: None,
            input: None,
            raw: false,
            lines: None,
        };
        let mapped = service.tenant_state("alice").unwrap();
        assert!(
            shell::execute(&service, &mapped, list)
                .await
                .unwrap()
                .contains("s\tbackground")
        );
    }

    #[tokio::test]
    async fn 回收器遇到已换掉的状态时不停新状态容器() {
        let dir = TempDir::new("svc-reap-stale");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        config.idle_ttl_secs = 1;
        let service = make_service(&dir, &backend, config);

        // A：首次调用建容器。让它空闲过期。
        let stale = service.ensure_ready("alice").await.unwrap();
        let info = stale.container_info().expect("应有容器信息");
        stale.touch_at(Instant::now() - Duration::from_secs(3600));

        // 测试自己占住 A 的生命周期锁，把回收器停在“已快照到 A、等锁”的位置。
        let guard = stale.lifecycle.lock().await;
        let expired = Instant::now() + Duration::from_secs(60);
        let mut reap = std::pin::pin!(service.reap_idle(expired));
        assert!(
            futures::poll!(reap.as_mut()).is_pending(),
            "回收器应先卡在旧状态的生命周期锁上"
        );

        // 模拟另一条路径换掉映射：A 被移出映射，新状态 B 接管同一个容器。
        {
            let mut map = service
                .tenants
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            map.remove("alice");
        }
        let current = service.ensure_ready("alice").await.unwrap();
        assert!(!Arc::ptr_eq(&current, &stale));
        assert_eq!(
            current.container_info().expect("应有容器信息").name,
            info.name
        );

        // 放行回收器：它拿到的还是旧状态 A，但映射里已经是 B，必须跳过。
        drop(guard);
        let removed = reap.await;
        assert!(removed.is_empty(), "不应回收已换掉的状态：{removed:?}");
        assert!(backend.stops().is_empty(), "不应停新状态的容器");
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);
        let still = service.tenant_state("alice").unwrap();
        assert!(Arc::ptr_eq(&still, &current), "映射里仍是新状态");
        assert!(still.container_info().is_some());
    }

    #[tokio::test]
    async fn 容器被外部停止或删除后下一次调用自动恢复() {
        let dir = TempDir::new("svc-recover");
        let backend = Arc::new(MockBackend::new());
        let service = make_service(&dir, &backend, test_config(&dir));
        let state = service.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.creates(), 1);

        // 外部停止：缓存还写着运行中，后端已经停了。
        backend.stop_container("boxes-alice").await.unwrap();
        let recovered = service.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.creates(), 1, "同规格容器应重新启动而不是重建");
        assert!(backend.container("boxes-alice").unwrap().running);
        assert!(recovered.container_info().unwrap().running);
        assert!(Arc::ptr_eq(&state, &recovered));

        // 外部删除：容器不在了，要重新创建。
        backend.remove_container("boxes-alice").await.unwrap();
        let recovered = service.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.creates(), 2);
        assert!(recovered.container_info().unwrap().running);
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);
    }

    #[tokio::test]
    async fn 非法租户_id_在服务层被拒绝() {
        let dir = TempDir::new("svc-tenant");
        let backend = Arc::new(MockBackend::new());
        let service = make_service(&dir, &backend, test_config(&dir));
        for bad in ["", "../alice", "alice/bob", "a b", "-bad", "alice.bob"] {
            let error = service.ensure_ready(bad).await.unwrap_err();
            assert!(!error.is_empty(), "租户 {bad:?} 应报错");
        }
        assert_eq!(backend.creates(), 0);
        assert!(service.tenant_state("../alice").is_err());
    }

    #[tokio::test]
    async fn 镜像缺失默认不拉取_配置允许才拉取() {
        let dir = TempDir::new("svc-image");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        config.image = "docker.io/library/missing:1".to_string();
        backend.set_image_missing(&config.image);

        let service = make_service(&dir, &backend, config.clone());
        let error = service.ensure_ready("alice").await.unwrap_err();
        assert!(error.contains("allow_image_pull"), "实际: {error}");
        assert_eq!(backend.pulls(), 0);
        assert_eq!(backend.creates(), 0);

        config.allow_image_pull = true;
        let service = make_service(&dir, &backend, config);
        service.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.pulls(), 1);
        assert_eq!(backend.creates(), 1);
    }

    #[tokio::test]
    async fn 镜像缺失时优先从归档导入且不拉取() {
        let dir = TempDir::new("svc-image-archive");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        config.image = "docker.io/library/missing:1".to_string();
        let archive = dir.0.join("image.tar");
        std::fs::write(&archive, b"fake-docker-archive").unwrap();
        config.image_archive = archive.to_string_lossy().into_owned();
        // 即使允许拉取，有归档时也只导入不拉取。
        config.allow_image_pull = true;
        backend.set_image_missing(&config.image);

        let service = make_service(&dir, &backend, config.clone());
        let state = service.ensure_ready("alice").await.unwrap();
        assert!(state.container_info().unwrap().running);
        let imports = backend.imports();
        assert_eq!(imports.len(), 1, "应只导入一次");
        assert_eq!(imports[0].0, config.image);
        assert!(imports[0].1.ends_with("image.tar"), "实际: {imports:?}");
        assert_eq!(backend.pulls(), 0, "有归档时不应访问网络拉取");
        assert_eq!(backend.creates(), 1);
    }

    #[tokio::test]
    async fn 镜像缺失_归档不存在且不允许拉取时报明确错误() {
        let dir = TempDir::new("svc-image-no-archive");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        config.image = "docker.io/library/missing:1".to_string();
        config.image_archive = dir.0.join("missing.tar").to_string_lossy().into_owned();
        backend.set_image_missing(&config.image);

        let service = make_service(&dir, &backend, config);
        let error = service.ensure_ready("alice").await.unwrap_err();
        assert!(error.contains("podman load"), "实际: {error}");
        assert!(error.contains("IRIS_BOXES__IMAGE_ARCHIVE"), "实际: {error}");
        assert!(error.contains("allow_image_pull"), "实际: {error}");
        assert!(backend.imports().is_empty());
        assert_eq!(backend.pulls(), 0);
        assert_eq!(backend.creates(), 0);
    }

    #[tokio::test]
    async fn 镜像缺失_归档导入失败不静默回退拉取() {
        let dir = TempDir::new("svc-image-import-fail");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        config.image = "docker.io/library/missing:1".to_string();
        let archive = dir.0.join("broken.tar");
        std::fs::write(&archive, b"broken").unwrap();
        config.image_archive = archive.to_string_lossy().into_owned();
        // 即使 allow_image_pull=true 也不回退拉取：配了归档就不访问网络。
        config.allow_image_pull = true;
        backend.set_image_missing(&config.image);
        backend.fail_import();

        let service = make_service(&dir, &backend, config);
        let error = service.ensure_ready("alice").await.unwrap_err();
        assert!(error.contains("broken.tar"), "实际: {error}");
        assert!(error.contains("模拟导入失败"), "实际: {error}");
        assert_eq!(backend.imports().len(), 1);
        assert_eq!(backend.pulls(), 0, "导入失败不应静默回退拉取");
        assert_eq!(backend.creates(), 0);
    }

    #[tokio::test]
    async fn 镜像缺失_归档不存在且允许拉取时回退拉取() {
        let dir = TempDir::new("svc-image-pull-fallback");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        config.image = "docker.io/library/missing:1".to_string();
        config.image_archive = dir.0.join("missing.tar").to_string_lossy().into_owned();
        config.allow_image_pull = true;
        backend.set_image_missing(&config.image);

        let service = make_service(&dir, &backend, config);
        service.ensure_ready("alice").await.unwrap();
        assert!(backend.imports().is_empty());
        assert_eq!(backend.pulls(), 1);
        assert_eq!(backend.creates(), 1);
    }

    #[tokio::test]
    async fn 镜像已在本地时不导入也不拉取() {
        let dir = TempDir::new("svc-image-present");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        let archive = dir.0.join("image.tar");
        std::fs::write(&archive, b"fake").unwrap();
        config.image_archive = archive.to_string_lossy().into_owned();
        config.allow_image_pull = true;

        let service = make_service(&dir, &backend, config);
        service.ensure_ready("alice").await.unwrap();
        assert!(backend.imports().is_empty());
        assert_eq!(backend.pulls(), 0);
        assert_eq!(backend.creates(), 1);
    }

    #[tokio::test]
    async fn 规格变化会重建容器并保留工作目录() {
        let dir = TempDir::new("svc-spec");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        config.image = "docker.io/library/a:1".to_string();
        let service = make_service(&dir, &backend, config.clone());
        let state = service.ensure_ready("alice").await.unwrap();
        let workspace = state.workspace().to_path_buf();
        std::fs::write(workspace.join("keep.txt"), "data").unwrap();
        assert_eq!(backend.creates(), 1);

        config.image = "docker.io/library/a:2".to_string();
        let service2 = make_service(&dir, &backend, config);
        service2.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.creates(), 2);
        assert_eq!(backend.removes(), vec!["boxes-alice"]);
        assert_eq!(
            std::fs::read_to_string(workspace.join("keep.txt")).unwrap(),
            "data"
        );
    }

    #[tokio::test]
    async fn 空闲_ttl_清理容器但保留工作目录() {
        let dir = TempDir::new("svc-ttl");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        config.idle_ttl_secs = 10;
        let service = make_service(&dir, &backend, config);
        let state = service.ensure_ready("alice").await.unwrap();
        let workspace = state.workspace().to_path_buf();
        std::fs::write(workspace.join("data.txt"), "keep").unwrap();

        let now = Instant::now();
        let removed = service.reap_idle(now + Duration::from_secs(5)).await;
        assert!(removed.is_empty());
        assert!(backend.stops().is_empty());
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);

        let removed = service.reap_idle(now + Duration::from_secs(11)).await;
        assert_eq!(removed, vec!["alice"]);
        assert_eq!(backend.stops(), vec!["boxes-alice"]);
        assert_eq!(backend.removes(), vec!["boxes-alice"]);
        assert!(backend.container_names().is_empty());
        assert!(workspace.join("data.txt").exists());
        assert!(
            service
                .tenant_state("alice")
                .unwrap()
                .container_info()
                .is_none()
        );

        // 下次请求重新创建容器，数据还在。
        service.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.creates(), 2);
        assert_eq!(
            std::fs::read_to_string(workspace.join("data.txt")).unwrap(),
            "keep"
        );
    }

    #[tokio::test]
    async fn 有活跃_exec_时不被空闲回收() {
        let dir = TempDir::new("svc-active");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        config.idle_ttl_secs = 1;
        let service = make_service(&dir, &backend, config);
        let state = service.ensure_ready("alice").await.unwrap();
        let guard = state.begin_exec();

        let removed = service
            .reap_idle(Instant::now() + Duration::from_secs(100))
            .await;
        assert!(removed.is_empty());
        assert!(backend.removes().is_empty());

        drop(guard);
        let removed = service
            .reap_idle(Instant::now() + Duration::from_secs(100))
            .await;
        assert_eq!(removed, vec!["alice"]);
        assert_eq!(backend.removes(), vec!["boxes-alice"]);
    }

    #[tokio::test]
    async fn 启动对账接管合法容器并清理孤儿() {
        let dir = TempDir::new("svc-reconcile");
        let backend = Arc::new(MockBackend::new());
        let config = test_config(&dir);

        let probe = make_service(&dir, &backend, config.clone());
        let spec = probe.container_spec("alice").unwrap();
        backend.insert_container("boxes-alice", spec.labels.clone(), true);
        backend.insert_container(
            "boxes-bob",
            MockBackend::labels_for("bob", "old-fingerprint"),
            true,
        );
        let mut bad_labels = HashMap::new();
        bad_labels.insert(LABEL_MANAGED.to_string(), MANAGED_VALUE.to_string());
        bad_labels.insert(LABEL_TENANT.to_string(), "../evil".to_string());
        bad_labels.insert(LABEL_SPEC.to_string(), "fp".to_string());
        backend.insert_container("boxes-evil", bad_labels, true);
        backend.insert_container("wrong-name", MockBackend::labels_for("carol", "fp"), true);

        let service = make_service(&dir, &backend, config);
        let report = service.reconcile().await.unwrap();
        assert_eq!(report.adopted, 1, "实际: {report:?}");
        assert_eq!(report.removed, 3, "实际: {report:?}");
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);
        assert_eq!(backend.creates(), 0);

        let state = service.tenant_state("alice").unwrap();
        assert_eq!(state.container_info().unwrap().name, "boxes-alice");
        service.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.creates(), 0);
    }

    #[tokio::test]
    async fn 对账不碰非管理容器_同名冲突拒绝接管() {
        let dir = TempDir::new("svc-foreign");
        let backend = Arc::new(MockBackend::new());
        backend.insert_container("boxes-alice", HashMap::new(), true);
        let service = make_service(&dir, &backend, test_config(&dir));

        let report = service.reconcile().await.unwrap();
        assert_eq!(report, ReconcileReport::default());
        assert_eq!(backend.container_names(), vec!["boxes-alice"]);

        let error = service.ensure_ready("alice").await.unwrap_err();
        assert!(error.contains("非 boxes"), "实际: {error}");
        assert_eq!(backend.creates(), 0);
        assert!(backend.removes().is_empty());
    }

    #[tokio::test]
    async fn 退出时停止运行中的租户容器() {
        let dir = TempDir::new("svc-shutdown");
        let backend = Arc::new(MockBackend::new());
        let service = make_service(&dir, &backend, test_config(&dir));
        service.ensure_ready("alice").await.unwrap();
        service.ensure_ready("bob").await.unwrap();

        service.shutdown().await;
        let mut stops = backend.stops();
        stops.sort();
        assert_eq!(stops, vec!["boxes-alice", "boxes-bob"]);
        assert!(
            service
                .tenant_state("alice")
                .unwrap()
                .container_info()
                .is_none()
        );
        // 不删容器，下次启动可对账接管。
        assert_eq!(backend.removes().len(), 0);
        assert_eq!(backend.container_names().len(), 2);
    }

    #[test]
    fn 规格指纹随配置与租户变化() {
        let dir = TempDir::new("svc-fp");
        let backend = Arc::new(MockBackend::new());
        let config = test_config(&dir);
        let service = make_service(&dir, &backend, config.clone());
        let alice = service.container_spec("alice").unwrap();
        let bob = service.container_spec("bob").unwrap();
        assert_ne!(alice.fingerprint, bob.fingerprint);
        assert_ne!(alice.name, bob.name);
        assert_eq!(
            alice.labels.get(LABEL_TENANT).map(String::as_str),
            Some("alice")
        );
        assert_eq!(
            alice.labels.get(LABEL_MANAGED).map(String::as_str),
            Some("true")
        );
        assert_eq!(
            alice.labels.get(LABEL_SPEC).map(String::as_str),
            Some(alice.fingerprint.as_str())
        );

        let mut changed = config;
        changed.network_mode = "boxes-net".to_string();
        let service2 = make_service(&dir, &backend, changed);
        let alice2 = service2.container_spec("alice").unwrap();
        assert_ne!(alice.fingerprint, alice2.fingerprint);
    }

    #[tokio::test]
    async fn 快路径校验标签_同名非管理容器不被_exec() {
        let dir = TempDir::new("svc-fast-foreign");
        let backend = Arc::new(MockBackend::new());
        let service = make_service(&dir, &backend, test_config(&dir));
        let state = service.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.creates(), 1);

        // 外部把 ours 删了，换成一个同名但无管理标签的容器。
        backend.remove_container("boxes-alice").await.unwrap();
        backend.insert_container("boxes-alice", HashMap::new(), true);
        let error = service.ensure_ready("alice").await.unwrap_err();
        assert!(error.contains("非 boxes"), "实际: {error}");
        assert_eq!(backend.creates(), 1, "不应接管非管理容器");
        assert!(state.container_info().is_none(), "快路径应清掉旧缓存");

        // 同理：同名但租户标签不符也不能直接 exec（应清缓存并走 ensure_container 重建）。
        backend.remove_container("boxes-alice").await.unwrap();
        backend.insert_container(
            "boxes-alice",
            MockBackend::labels_for("bob", &service.container_spec("bob").unwrap().fingerprint),
            true,
        );
        let recovered = service.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.creates(), 2, "标签不符应重建为 alice 的容器");
        assert_eq!(
            recovered
                .container_info()
                .unwrap()
                .labels
                .get(LABEL_TENANT)
                .map(String::as_str),
            Some("alice")
        );
    }

    #[tokio::test]
    async fn 快路径标签过旧会清缓存并重建容器() {
        let dir = TempDir::new("svc-fast-stale");
        let backend = Arc::new(MockBackend::new());
        let service = make_service(&dir, &backend, test_config(&dir));
        let state = service.ensure_ready("alice").await.unwrap();
        backend.remove_container("boxes-alice").await.unwrap();
        backend.insert_container(
            "boxes-alice",
            MockBackend::labels_for("alice", "old-fp"),
            true,
        );

        let recovered = service.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.creates(), 2, "旧规格容器应重建");
        assert!(Arc::ptr_eq(&state, &recovered));
        assert_eq!(
            recovered
                .container_info()
                .unwrap()
                .labels
                .get(LABEL_SPEC)
                .map(String::as_str),
            Some(
                service
                    .container_spec("alice")
                    .unwrap()
                    .fingerprint
                    .as_str()
            )
        );
    }

    #[tokio::test]
    async fn 空闲回收失败保留状态下周期重试() {
        let dir = TempDir::new("svc-reap-fail");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        config.idle_ttl_secs = 10;
        let service = make_service(&dir, &backend, config);
        let state = service.ensure_ready("alice").await.unwrap();
        backend.fail_next_remove("boxes-alice");

        let now = Instant::now() + Duration::from_secs(100);
        let removed = service.reap_idle(now).await;
        assert!(removed.is_empty(), "删除失败不应计入 removed");
        assert!(Arc::ptr_eq(&service.tenant_state("alice").unwrap(), &state));
        assert!(state.container_info().is_some(), "失败时保留缓存状态");
        assert!(backend.container("boxes-alice").is_some());

        // 下一个周期重试成功才真正计入 removed。
        let removed = service.reap_idle(now).await;
        assert_eq!(removed, vec!["alice"]);
        assert_eq!(backend.removes(), vec!["boxes-alice"]);
        assert!(backend.container_names().is_empty());
    }

    #[tokio::test]
    async fn 对账删除单个孤儿失败时继续启动() {
        let dir = TempDir::new("svc-reconcile-fail");
        let backend = Arc::new(MockBackend::new());
        backend.insert_container(
            "boxes-bob",
            MockBackend::labels_for("bob", "old-fingerprint"),
            true,
        );
        backend.insert_container(
            "boxes-carol",
            MockBackend::labels_for("carol", "old-fingerprint"),
            true,
        );
        backend.fail_next_remove("boxes-bob");
        let service = make_service(&dir, &backend, test_config(&dir));

        let report = service.reconcile().await.unwrap();
        assert_eq!(report.adopted, 0);
        assert_eq!(report.removed, 1, "实际: {report:?}");
        assert_eq!(report.failed, 1, "实际: {report:?}");
        assert!(backend.container("boxes-bob").is_some());
        assert!(backend.container("boxes-carol").is_none());
    }

    #[tokio::test]
    async fn 重建或外部删除容器后清空旧会话表() {
        use crate::shell::{self, ShellAction, ShellArgs, ShellMode};

        let dir = TempDir::new("svc-clear-sessions");
        let backend = Arc::new(MockBackend::new());
        let service = make_service(&dir, &backend, test_config(&dir));
        backend.add_plan("sleep 99", crate::backend::mock::MockPlan::hang());
        let state = service.ensure_ready("alice").await.unwrap();
        let args = ShellArgs {
            action: ShellAction::Run,
            command: Some("sleep 99".to_string()),
            mode: ShellMode::Background,
            session: Some("s".to_string()),
            timeout_secs: None,
            input: None,
            raw: false,
            lines: None,
        };
        shell::execute(&service, &state, args).await.unwrap();
        let list = ShellArgs {
            action: ShellAction::List,
            command: None,
            mode: ShellMode::Background,
            session: None,
            timeout_secs: None,
            input: None,
            raw: false,
            lines: None,
        };
        assert!(
            shell::execute(&service, &state, list.clone())
                .await
                .unwrap()
                .contains("s\tbackground")
        );

        // 外部删除容器：ensure_ready 重建后旧会话表必须清空。
        backend.remove_container("boxes-alice").await.unwrap();
        let recovered = service.ensure_ready("alice").await.unwrap();
        let listed = shell::execute(&service, &recovered, list).await.unwrap();
        assert_eq!(listed, "没有会话");
        assert_eq!(backend.creates(), 2);
    }

    #[tokio::test]
    async fn 规格变化拉镜像失败时不删旧容器() {
        let dir = TempDir::new("svc-image-rebuild");
        let backend = Arc::new(MockBackend::new());
        let mut config = test_config(&dir);
        config.image = "docker.io/library/a:1".to_string();
        let service = make_service(&dir, &backend, config.clone());
        service.ensure_ready("alice").await.unwrap();
        assert_eq!(backend.creates(), 1);

        config.image = "docker.io/library/a:2".to_string();
        backend.set_image_missing(&config.image);
        let service2 = make_service(&dir, &backend, config);
        let error = service2.ensure_ready("alice").await.unwrap_err();
        assert!(error.contains("allow_image_pull"), "实际: {error}");
        assert!(
            backend.container("boxes-alice").is_some(),
            "先 ensure_image 再删旧容器：镜像不可用时旧容器应还在"
        );
        assert!(backend.removes().is_empty());
        assert_eq!(backend.creates(), 1);
    }

    #[tokio::test]
    async fn 容器内工作目录权限是_0700() {
        let dir = TempDir::new("svc-perm");
        let backend = Arc::new(MockBackend::new());
        let service = make_service(&dir, &backend, test_config(&dir));
        let state = service.ensure_ready("alice").await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(state.workspace())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
        assert_eq!(state.workspace().file_name().unwrap(), "alice");
        let expected = service.config.workspace_root().join("alice");
        assert_eq!(state.workspace(), expected.as_path());
    }
}
