//! 多沙箱 profile 注册表、惰性探测连接与生命周期（纯连接器，不管理容器）。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use crate::channel::{PersistentChannel, meta_script_argv, run_capture};
use crate::config::{CommandSpec, Config, CopyConfig, SandboxProfileConfig};
use crate::probe::{ProbeCache, infer_dialect_label, normalize_command_argv, probe_target};
use crate::shell::ShellSessions;
use crate::tenant::validate_tenant;

/// 沙箱来源：静态配置、运行期新增或对端模板自动实例化。
pub mod source {
    pub const CONFIG: &str = "config";
    pub const RUNTIME: &str = "runtime";
    pub const PEER_TEMPLATE: &str = "peer_template";
}

/// 对外的沙箱概要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxInfo {
    /// 沙箱名。
    pub name: String,
    /// 兼容旧字段：同 `name`。
    pub tenant: String,
    /// 连接命令行文本。
    pub command: String,
    /// 来源（`config` / `runtime` / `peer_template`）。
    pub source: String,
    /// shell 方言标签（未探测前为推断值）。
    pub dialect: String,
    /// 目标操作系统（探测后填入）。
    pub os: String,
    /// 是否已完成探测连接。
    pub connected: bool,
    /// 后台会话数。
    pub active_sessions: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct InstanceProfile {
    pub name: String,
    pub command: CommandSpec,
    pub cwd: Option<String>,
    pub copy: Option<CopyConfig>,
    pub source: String,
}

/// 单个沙箱的运行时实例（惰性 probe、常驻通道与后台会话表）。
pub struct SandboxInstance {
    pub(crate) profile: InstanceProfile,
    probe_lock: AsyncMutex<()>,
    caps: RwLock<Option<Arc<ProbeCache>>>,
    pub(crate) channel: AsyncMutex<Option<PersistentChannel>>,
    pub(crate) sessions: ShellSessions,
    active_execs: AtomicUsize,
    last_active: Mutex<Instant>,
}

impl SandboxInstance {
    fn new(profile: InstanceProfile) -> Self {
        Self {
            profile,
            probe_lock: AsyncMutex::new(()),
            caps: RwLock::new(None),
            channel: AsyncMutex::new(None),
            sessions: ShellSessions::new(),
            active_execs: AtomicUsize::new(0),
            last_active: Mutex::new(Instant::now()),
        }
    }

    pub fn name(&self) -> &str {
        &self.profile.name
    }

    pub fn active_execs(&self) -> usize {
        self.active_execs.load(Ordering::SeqCst)
    }

    pub fn touch(&self) {
        if let Ok(mut g) = self.last_active.lock() {
            *g = Instant::now();
        }
    }

    pub fn begin_exec(self: &Arc<Self>) -> ActiveExecGuard {
        self.active_execs.fetch_add(1, Ordering::SeqCst);
        self.touch();
        ActiveExecGuard {
            instance: self.clone(),
        }
    }

    pub fn cached_caps(&self) -> Option<Arc<ProbeCache>> {
        self.caps.read().ok().and_then(|g| g.clone())
    }

    pub(crate) fn set_cached_caps(&self, caps: Arc<ProbeCache>) {
        if let Ok(mut g) = self.caps.write() {
            *g = Some(caps);
        }
    }

    pub(crate) async fn caps(&self, config: &Config) -> Result<Arc<ProbeCache>, String> {
        if let Some(c) = self.cached_caps() {
            return Ok(c);
        }
        let _guard = self.probe_lock.lock().await;
        if let Some(c) = self.cached_caps() {
            return Ok(c);
        }
        let probed =
            probe_target(config, &self.profile.command, self.profile.cwd.as_deref()).await?;
        let arc = Arc::new(probed);
        self.set_cached_caps(arc.clone());
        Ok(arc)
    }

    /// 元数据脚本执行：优先常驻通道 A，失败自动清理并回退一次性子进程。
    pub async fn run_meta_script(
        &self,
        cache: &ProbeCache,
        body: &str,
        persistent_enabled: bool,
    ) -> Result<(String, i32), String> {
        let is_cmd = cache.family == crate::probe::DialectFamily::Cmd;
        if persistent_enabled && !is_cmd {
            let mut slot = self.channel.lock().await;
            let need_new = match slot.as_ref() {
                Some(ch) => ch.idle_secs() > 300,
                None => true,
            };
            if need_new {
                if let Some(old) = slot.take() {
                    old.close().await;
                }
                if let Ok(ch) = PersistentChannel::open(cache).await {
                    *slot = Some(ch)
                }
            }
            if let Some(ch) = slot.as_mut() {
                match ch.run_meta(body, Duration::from_secs(20)).await {
                    Ok(res) => {
                        drop(slot);
                        self.touch();
                        return Ok(res);
                    }
                    Err(_) => {
                        if let Some(bad) = slot.take() {
                            bad.close().await;
                        }
                    }
                }
            }
        }

        // 一次性子进程兜底。
        let argv = meta_script_argv(cache, body);
        let out = run_capture(argv, None, Duration::from_secs(30)).await?;
        self.touch();
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        if out.code != Some(0) && text.trim().is_empty() {
            text = String::from_utf8_lossy(&out.stderr).into_owned();
        }
        Ok((
            text.trim_end_matches(['\r', '\n']).to_string(),
            out.code.unwrap_or(1),
        ))
    }

    pub async fn close(&self) {
        if let Some(ch) = self.channel.lock().await.take() {
            ch.close().await;
        }
        self.sessions.kill_all().await;
    }
}

/// 活跃 exec 守卫（有活跃 exec 时禁止删除沙箱 profile）。
pub struct ActiveExecGuard {
    instance: Arc<SandboxInstance>,
}

impl Drop for ActiveExecGuard {
    fn drop(&mut self) {
        self.instance.active_execs.fetch_sub(1, Ordering::SeqCst);
        self.instance.touch();
    }
}

/// boxes 连接器服务：管理多个沙箱 profile，不碰容器与目标目录。
pub struct Service {
    config: Arc<Config>,
    instances: Mutex<HashMap<String, Arc<SandboxInstance>>>,
    state_file: Option<PathBuf>,
}

impl Service {
    pub fn new(config: Config) -> Result<Self, String> {
        config.validate()?;
        let state_file = config.state_dir.as_ref().map(|d| d.join("sandboxes.json"));
        let mut map: HashMap<String, Arc<SandboxInstance>> = HashMap::new();

        for (name, cfg) in &config.sandboxes {
            map.insert(
                name.clone(),
                Arc::new(SandboxInstance::new(InstanceProfile {
                    name: name.clone(),
                    command: cfg.command.clone(),
                    cwd: cfg.cwd.clone(),
                    copy: cfg.copy.clone(),
                    source: source::CONFIG.to_string(),
                })),
            );
        }

        if let Some(file) = &state_file
            && let Ok(raw) = std::fs::read_to_string(file)
            && let Ok(saved) = serde_json::from_str::<HashMap<String, SandboxProfileConfig>>(&raw)
        {
            for (name, cfg) in saved {
                if map.contains_key(&name) || validate_tenant(&name).is_err() {
                    continue;
                }
                map.insert(
                    name.clone(),
                    Arc::new(SandboxInstance::new(InstanceProfile {
                        name,
                        command: cfg.command,
                        cwd: cfg.cwd,
                        copy: cfg.copy,
                        source: source::RUNTIME.to_string(),
                    })),
                );
            }
        }

        if !map.contains_key("default") {
            let default_cmd = default_local_command();
            map.insert(
                "default".to_string(),
                Arc::new(SandboxInstance::new(InstanceProfile {
                    name: "default".to_string(),
                    command: default_cmd,
                    cwd: None,
                    copy: None,
                    source: source::CONFIG.to_string(),
                })),
            );
        }

        Ok(Self {
            config: Arc::new(config),
            instances: Mutex::new(map),
            state_file,
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn local_root(&self) -> PathBuf {
        self.config
            .local_root
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    fn persist_runtime(&self) -> Result<(), String> {
        let Some(file) = &self.state_file else {
            return Ok(());
        };
        let map = self.instances.lock().map_err(|e| e.to_string())?;
        let mut saved: HashMap<String, SandboxProfileConfig> = HashMap::new();
        for (name, inst) in map.iter() {
            if inst.profile.source == source::RUNTIME {
                saved.insert(
                    name.clone(),
                    SandboxProfileConfig {
                        command: inst.profile.command.clone(),
                        cwd: inst.profile.cwd.clone(),
                        copy: inst.profile.copy.clone(),
                    },
                );
            }
        }
        drop(map);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建沙箱状态目录失败：{e}"))?;
        }
        let bytes = serde_json::to_vec_pretty(&saved).map_err(|e| e.to_string())?;
        let tmp = file.with_extension("json.tmp");
        std::fs::write(&tmp, &bytes).map_err(|e| format!("写入沙箱状态文件失败：{e}"))?;
        std::fs::rename(&tmp, file).map_err(|e| format!("替换沙箱状态文件失败：{e}"))?;
        Ok(())
    }

    pub async fn create_sandbox(
        &self,
        name: &str,
        command: CommandSpec,
    ) -> Result<SandboxInfo, String> {
        self.create_sandbox_config(
            name,
            SandboxProfileConfig {
                command,
                cwd: None,
                copy: None,
            },
        )
        .await
    }

    pub async fn create_sandbox_config(
        &self,
        name: &str,
        cfg: SandboxProfileConfig,
    ) -> Result<SandboxInfo, String> {
        validate_tenant(name)?;
        let raw_argv = cfg.command.to_argv()?;
        normalize_command_argv(raw_argv)?;
        let inst = {
            let mut map = self.instances.lock().map_err(|e| e.to_string())?;
            if map.contains_key(name) {
                return Err(format!("沙箱 `{name}` 已存在，请换一个名字"));
            }
            let arc = Arc::new(SandboxInstance::new(InstanceProfile {
                name: name.to_string(),
                command: cfg.command,
                cwd: cfg.cwd,
                copy: cfg.copy,
                source: source::RUNTIME.to_string(),
            }));
            map.insert(name.to_string(), arc.clone());
            arc
        };
        if let Err(e) = self.persist_runtime() {
            self.instances.lock().ok().map(|mut m| m.remove(name));
            return Err(e);
        }
        Ok(self.info_of(&inst))
    }

    pub async fn delete_sandbox(&self, name: &str) -> Result<(), String> {
        if name.is_empty() || name == "default" {
            return Err("default 沙箱不能删除".to_string());
        }
        let inst = {
            let map = self.instances.lock().map_err(|e| e.to_string())?;
            map.get(name)
                .cloned()
                .ok_or_else(|| format!("沙箱 `{name}` 不存在"))?
        };
        if inst.profile.source != source::RUNTIME {
            return Err("静态配置或系统预置的沙箱不能通过 sandbox_delete 删除".to_string());
        }
        {
            let _guard = self.lock_lifecycle(&inst).await;
            if inst.active_execs() > 0 {
                return Err("沙箱里还有运行中的命令，先结束或等待它结束再删除".to_string());
            }
            let mut map = self.instances.lock().map_err(|e| e.to_string())?;
            if inst.active_execs() > 0 {
                return Err("沙箱里还有运行中的命令，先结束或等待它结束再删除".to_string());
            }
            map.remove(name);
        }
        self.persist_runtime()?;
        inst.close().await;
        Ok(())
    }

    async fn lock_lifecycle(
        &self,
        _inst: &Arc<SandboxInstance>,
    ) -> tokio::sync::MutexGuard<'static, ()> {
        // 删除期间用一个进程级轻量互斥避免与自身并发重复删除；实例 close 各自独立。
        static DEL_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        DEL_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await
    }

    fn info_of(&self, inst: &Arc<SandboxInstance>) -> SandboxInfo {
        let cached = inst.cached_caps();
        let raw_argv = inst.profile.command.to_argv().unwrap_or_default();
        let (_, inferred_label) = infer_dialect_label(&raw_argv);
        SandboxInfo {
            name: inst.profile.name.clone(),
            tenant: inst.profile.name.clone(),
            command: inst.profile.command.display(),
            source: inst.profile.source.clone(),
            dialect: cached
                .as_ref()
                .map(|c| c.dialect_label.clone())
                .unwrap_or(inferred_label),
            os: cached.as_ref().map(|c| c.os.clone()).unwrap_or_default(),
            connected: cached.is_some(),
            active_sessions: inst.sessions.count(),
        }
    }

    pub async fn list_sandboxes(&self) -> Result<Vec<SandboxInfo>, String> {
        let list: Vec<Arc<SandboxInstance>> = {
            let map = self.instances.lock().map_err(|e| e.to_string())?;
            map.values().cloned().collect()
        };
        let mut out: Vec<SandboxInfo> = list.iter().map(|i| self.info_of(i)).collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// 找到沙箱实例；对 `peer-` 前缀沙箱若配了全局模板且尚未实例化则自动建模板实例（不落盘）。
    pub fn get_or_materialize(&self, name: &str) -> Result<Arc<SandboxInstance>, String> {
        {
            let map = self.instances.lock().map_err(|e| e.to_string())?;
            if let Some(inst) = map.get(name) {
                return Ok(inst.clone());
            }
        }
        if name.starts_with("peer-")
            && let Some(tpl) = &self.config.peer_command_template
        {
            let command = substitute_name_template(tpl, name)?;
            validate_tenant(name)?;
            let mut map = self.instances.lock().map_err(|e| e.to_string())?;
            let entry = map.entry(name.to_string()).or_insert_with(|| {
                Arc::new(SandboxInstance::new(InstanceProfile {
                    name: name.to_string(),
                    command,
                    cwd: None,
                    copy: None,
                    source: source::PEER_TEMPLATE.to_string(),
                }))
            });
            return Ok(entry.clone());
        }
        Err(format!(
            "沙箱 `{name}` 不存在（未配置 command 连接），请先用 sandbox_create(name, command) 注册"
        ))
    }

    pub async fn ensure_ready(&self, name: &str) -> Result<Arc<SandboxInstance>, String> {
        let inst = self.get_or_materialize(name)?;
        inst.caps(&self.config).await?;
        inst.touch();
        Ok(inst)
    }

    /// 供本层工具描述查询某沙箱方言（未探测则静态推断）。
    pub fn sandbox_dialect_info(&self, name: &str) -> (crate::probe::DialectFamily, String) {
        let map = self.instances.lock().ok();
        if let Some(inst) = map.as_ref().and_then(|m| m.get(name)) {
            if let Some(c) = inst.cached_caps() {
                return (c.family, c.dialect_label.clone());
            }
            if let Ok(argv) = inst.profile.command.to_argv() {
                return infer_dialect_label(&argv);
            }
        }
        (crate::probe::DialectFamily::Posix, "POSIX sh".to_string())
    }

    /// 供宿主聚合层生成工具描述：返回（沙箱名、shell 方言标签）列表。
    pub fn sandbox_prompt_summaries(&self) -> Vec<(String, String)> {
        let map = match self.instances.lock() {
            Ok(m) => m,
            Err(e) => return vec![("default".to_string(), format!("读取失败: {e}"))],
        };
        let mut list: Vec<(String, String)> = map
            .values()
            .map(|inst| {
                let label = inst
                    .cached_caps()
                    .map(|c| c.dialect_label.clone())
                    .unwrap_or_else(|| {
                        let argv = inst.profile.command.to_argv().unwrap_or_default();
                        infer_dialect_label(&argv).1
                    });
                (inst.profile.name.clone(), label)
            })
            .collect();
        list.sort_by(|a, b| a.0.cmp(&b.0));
        list
    }

    pub async fn shutdown(&self) {
        let list: Vec<Arc<SandboxInstance>> = self
            .instances
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        for inst in list {
            inst.close().await;
        }
    }

    pub async fn write_sandbox_bytes(
        &self,
        name: &str,
        rel: &Path,
        bytes: &[u8],
    ) -> Result<(String, String), String> {
        for comp in rel.components() {
            if matches!(
                comp,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) {
                return Err("保存相对路径不能越界".to_string());
            }
        }
        let inst = self.ensure_ready(name).await?;
        let caps = inst.cached_caps().unwrap();
        let target_abs = crate::fs_tools::join_work_root(&caps.work_root, rel, caps.family);
        let method = crate::copy::push_bytes_to_target(
            &self.config,
            &caps,
            inst.profile.copy.as_ref(),
            &target_abs,
            bytes,
            true,
        )
        .await?;
        Ok((target_abs, method))
    }
}

#[async_trait::async_trait]
impl core::save_space::SandboxWriter for Service {
    async fn write_sandbox_file(
        &self,
        name: &str,
        rel: &Path,
        bytes: &[u8],
    ) -> Result<String, String> {
        let (target_path, _method) = self.write_sandbox_bytes(name, rel, bytes).await?;
        Ok(target_path)
    }
}

/// 把模板里的 `{name}` 替换为沙箱名（支持字符串或数组规格）。
pub fn substitute_name_template(tpl: &CommandSpec, name: &str) -> Result<CommandSpec, String> {
    match tpl {
        CommandSpec::Str(s) => Ok(CommandSpec::Str(s.replace("{name}", name))),
        CommandSpec::Argv(v) => Ok(CommandSpec::Argv(
            v.iter().map(|s| s.replace("{name}", name)).collect(),
        )),
    }
}

fn default_local_command() -> CommandSpec {
    #[cfg(windows)]
    {
        return CommandSpec::Str("powershell -NoProfile".to_string());
    }
    #[cfg(not(windows))]
    {
        let has_bash = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).any(|dir| dir.join("bash").is_file()))
            .unwrap_or(false);
        if has_bash {
            CommandSpec::Str("bash".to_string())
        } else {
            CommandSpec::Str("sh".to_string())
        }
    }
}
