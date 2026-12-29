//! 浏览器实例管理器：Chrome 子进程、CDP 连接、实例/标签表、锁定状态机、
//! 密码库注入与内嵌画面流。
//!
//! 所有对外变更都经过 [`BrowserManager`] 的方法；MCP 与回环 HTTP 两层都调它。
//! Chrome 进程与 CDP 连接由 `chromiumoxide` 驱动，宿主只编排。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use chromiumoxide::cdp::browser_protocol::page::EventScreencastFrame;
use chromiumoxide::cdp::browser_protocol::target::TargetId;
use chromiumoxide::{Browser, Page};

use super::cdp;
use super::secrets::SecretStore;
use super::{BrowserApprover, BrowserOptions, BrowserScopeResolver, ToolReporter};

pub use super::{FilePickerHook, LaunchConfigPersist};

/// 界面/接口看到的浏览器启动设置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserLaunchSettings {
    /// 手动配置的浏览器绝对路径（空字符串表示自动探测 Chrome/Chromium）。
    pub executable: String,
    /// 启动等待超时秒数。
    pub startup_timeout_secs: u64,
    /// 当前生效的可执行文件绝对路径（探测不到时为 null）。
    pub effective_executable: Option<String>,
}

/// 画面输入锁状态（只存宿主内存，只能由界面 API 切换）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputState {
    /// 锁定（默认）：模型可用，用户键鼠不转发。
    Locked,
    /// 已解锁：用户操作中，模型所有工具立即报错。
    Unlocked,
}

impl InputState {
    /// 给界面与接口看的字符串值。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Locked => "locked",
            Self::Unlocked => "unlocked",
        }
    }
}

/// 显示形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowMode {
    /// 内嵌在 Iris 主窗口（默认）。
    Embedded,
    /// 独立原生 Chrome 窗口。
    Attached,
}

impl WindowMode {
    /// 字符串值。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Embedded => "embedded",
            Self::Attached => "attached",
        }
    }

    /// 解析 `display` 参数；未知值报错。
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "embedded" | "" => Ok(Self::Embedded),
            "attached" => Ok(Self::Attached),
            other => Err(format!("display 只支持 embedded / attached，实得 {other}")),
        }
    }
}

/// 标签摘要（对模型与界面统一返回）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabInfo {
    /// 标签 id：直接使用 CDP `targetId`。
    pub tab_id: String,
    /// 列表序号（1..N，跟标签栏顺序）。
    pub index: usize,
    /// 页面标题。
    pub title: String,
    /// 当前 URL。
    pub url: String,
    /// 是否为当前活跃标签。
    pub active: bool,
}

/// 实例详情（界面接口 / 工具返回共用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceDetail {
    /// 实例 id（`bi_<16hex>`）。
    pub instance_id: String,
    /// 显示形态。
    pub window_mode: String,
    /// 是否 headless 运行。
    pub headless: bool,
    /// 进程是否存活。
    pub running: bool,
    /// 画面输入锁状态：`locked` / `unlocked`。
    pub input_state: String,
    /// 当前活跃标签 id（无标签时为空串）。
    pub active_tab_id: String,
    /// 标签列表（按标签栏顺序）。
    pub tabs: Vec<TabInfo>,
}

/// 列表条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceSummary {
    /// 实例 id。
    pub instance_id: String,
    /// 显示形态。
    pub window_mode: String,
    /// 是否 headless。
    pub headless: bool,
    /// 进程是否存活。
    pub running: bool,
    /// 画面输入锁状态。
    pub input_state: String,
    /// 当前活跃标签 id。
    pub active_tab_id: String,
    /// 标签数。
    pub tab_count: usize,
    /// 创建它的会话是否为当前会话。
    pub created_by_this_session: bool,
    /// 创建者作用域 id。
    pub created_by_scope: String,
    /// 允许访问的作用域 id 列表。
    pub allowed_scopes: Vec<String>,
}

/// 一次性 ticket 与 view_token 绑定。
#[derive(Debug, Clone)]
pub struct Ticket {
    /// 绑定的实例 id。
    pub instance_id: String,
    /// 剩余的消费次数。
    pub remaining: u32,
    /// 过期时间。
    pub expires_at: Instant,
}

/// 一帧 screencast 消息。
#[derive(Debug, Clone)]
pub struct ScreencastFrame {
    /// base64 JPEG 数据。
    pub data: String,
    /// CDP 帧号（ack 时要回传）。
    pub session_id: i64,
}

/// 浏览器实例管理器（`Clone` 的 `Arc` 句柄）。
///
/// 内部状态都在 `Arc<ManagerInner>` 里，克隆只加一份引用。
#[derive(Clone)]
pub struct BrowserManager {
    inner: Arc<ManagerInner>,
}

impl std::ops::Deref for BrowserManager {
    type Target = ManagerInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl std::fmt::Debug for BrowserManager {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BrowserManager")
            .field("data_dir", &self.inner.options.data_dir)
            .finish_non_exhaustive()
    }
}

/// 管理器的共享状态。
pub struct ManagerInner {
    pub(crate) options: BrowserOptions,
    pub(crate) resolver: Arc<dyn BrowserScopeResolver>,
    pub(crate) approver: Option<Arc<dyn BrowserApprover>>,
    pub(crate) tool_reporter: Mutex<Option<ToolReporter>>,
    pub(crate) save_space: Mutex<Option<core::save_space::SaveSpace>>,
    pub(crate) secrets: Arc<SecretStore>,
    instances: Mutex<BTreeMap<String, Arc<Instance>>>,
    last_tabs: Mutex<HashMap<(String, String), String>>,
    tickets: Mutex<HashMap<String, Ticket>>,
    shutdown: AtomicBool,
    next_ticket: AtomicUsize,
    executable_setting: tokio::sync::RwLock<String>,
    startup_timeout: tokio::sync::RwLock<Duration>,
    config_persist: Mutex<Option<Arc<LaunchConfigPersist>>>,
    file_picker: Mutex<Option<Arc<FilePickerHook>>>,
}

/// 一个元素引用映射：宿主保存 `ref` 到 CSS 选择器与元素信息，供 click/type 使用。
#[derive(Debug, Clone)]
pub struct RefTarget {
    /// CSS 选择器（定位该元素）。
    pub selector: String,
    /// 输入框类型（`password` 时绝不回显值）。
    pub input_type: Option<String>,
    /// 标签名。
    pub tag: String,
}

/// 每个实例的 CDP 连接与子进程句柄。
struct CdpHandle {
    browser: Option<Browser>,
    handler_task: Option<tokio::task::JoinHandle<()>>,
    pid: Option<u32>,
    child: Option<tokio::process::Child>,
    job: Option<core::process::TreeJob>,
}

/// screencast 订阅状态。
struct ScreencastState {
    subscribers: usize,
    task: Option<tokio::task::JoinHandle<()>>,
    page: Option<Page>,
    tab_id: Option<String>,
}

/// 界面设定的目标视口：CSS 逻辑尺寸 + 屏幕像素密度（deviceScaleFactor）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ViewportSpec {
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
}

/// 归一化视口参数：宽度与高度贴合面板实际 CSS 尺寸（最小 40 防塌陷，最大 8192 防异常），
/// 像素密度取真实 `devicePixelRatio`（限 0.5..=4.0 并保留三位小数，非有限数回退 1.0）。
pub(crate) fn normalize_viewport(width: u32, height: u32, scale_factor: f64) -> ViewportSpec {
    let raw_scale = if scale_factor.is_finite() {
        scale_factor
    } else {
        1.0
    };
    let scale = ((raw_scale.clamp(0.5, 4.0)) * 1000.0).round() / 1000.0;
    ViewportSpec {
        width: width.clamp(40, 8192),
        height: height.clamp(40, 8192),
        scale_factor: scale,
    }
}

/// 一个浏览器实例（独立 Chrome 进程 + 独立 profile）。
pub struct Instance {
    pub id: String,
    pub profile_dir: PathBuf,
    pub created_by_scope: String,
    pub allowed_scopes: Mutex<BTreeSet<String>>,
    pub headless: AtomicBool,
    pub window_mode: Mutex<WindowMode>,
    pub input_state: AtomicBool,
    pub running: AtomicBool,
    cdp: tokio::sync::Mutex<CdpHandle>,
    tabs: Mutex<Vec<TabInfo>>,
    refs: Mutex<HashMap<(String, String), RefTarget>>,
    frames: tokio::sync::broadcast::Sender<ScreencastFrame>,
    screencast: tokio::sync::Mutex<ScreencastState>,
    /// 界面设定的目标视口（CSS 像素与 deviceScaleFactor）；切换/新建标签后继续保持，保证响应式排版一致。
    desired_viewport: Mutex<Option<ViewportSpec>>,
}

impl Instance {
    /// 当前是否解锁。
    pub fn unlocked(&self) -> bool {
        self.input_state.load(Ordering::SeqCst)
    }

    /// 是否运行中。
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// 标签列表副本。
    pub fn tabs(&self) -> Vec<TabInfo> {
        self.tabs.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 取 Page 句柄。
    pub async fn page(&self, tab_id: &str) -> Result<Page, String> {
        let guard = self.cdp.lock().await;
        let browser = guard
            .browser
            .as_ref()
            .ok_or_else(|| format!("实例 {} 未运行", self.id))?;
        browser
            .get_page(TargetId::new(tab_id.to_string()))
            .await
            .map_err(|error| format!("取标签 {tab_id} 失败：{error}"))
    }

    /// 向浏览器发原始 CDP 命令。
    pub async fn browser_call(&self, method: &str, params: Value) -> Result<Value, String> {
        let guard = self.cdp.lock().await;
        let browser = guard
            .browser
            .as_ref()
            .ok_or_else(|| format!("实例 {} 未运行", self.id))?;
        cdp::browser_call(browser, method, params).await
    }

    /// 刷新标签表（从 CDP 的 target 列表读取，保持标签栏顺序）。
    pub async fn refresh_tabs(&self) -> Result<Vec<TabInfo>, String> {
        let value = self.browser_call("Target.getTargets", json!({})).await?;
        let infos = value
            .get("targetInfos")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let previous = self.tabs();
        let mut tabs: Vec<TabInfo> = Vec::new();
        for info in infos {
            let kind = info.get("type").and_then(Value::as_str).unwrap_or_default();
            if kind != "page" {
                continue;
            }
            let tab_id = info
                .get("targetId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if tab_id.is_empty() {
                continue;
            }
            let title = info
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let url = info
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            // 保持已有序：旧标签按旧顺序，新标签附在后面。
            let active = previous
                .iter()
                .find(|tab| tab.tab_id == tab_id)
                .is_some_and(|tab| tab.active);
            tabs.push(TabInfo {
                tab_id,
                index: 0,
                title,
                url,
                active,
            });
        }
        let mut ordered: Vec<TabInfo> = previous
            .iter()
            .filter_map(|old| tabs.iter().find(|tab| tab.tab_id == old.tab_id).cloned())
            .collect();
        for tab in &tabs {
            if !ordered.iter().any(|item| item.tab_id == tab.tab_id) {
                ordered.push(tab.clone());
            }
        }
        if !ordered.iter().any(|tab| tab.active) && !ordered.is_empty() {
            ordered[0].active = true;
        }
        for (index, tab) in ordered.iter_mut().enumerate() {
            tab.index = index + 1;
        }
        *self.tabs.lock().unwrap_or_else(|e| e.into_inner()) = ordered.clone();
        Ok(ordered)
    }

    /// 标记活跃标签。
    pub fn set_active(&self, tab_id: &str) {
        let mut tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        for tab in tabs.iter_mut() {
            tab.active = tab.tab_id == tab_id;
        }
    }

    /// 当前活跃标签 id。
    pub fn active_tab_id(&self) -> String {
        self.tabs()
            .into_iter()
            .find(|tab| tab.active)
            .map(|tab| tab.tab_id)
            .unwrap_or_default()
    }

    /// 保存某 tab 的元素引用映射。
    pub fn set_refs(&self, tab_id: &str, entries: Vec<(String, RefTarget)>) {
        let mut refs = self.refs.lock().unwrap_or_else(|e| e.into_inner());
        refs.retain(|(tab, _), _| tab != tab_id);
        for (reference, target) in entries {
            refs.insert((tab_id.to_string(), reference), target);
        }
    }

    /// 取元素引用映射。
    pub fn get_ref(&self, tab_id: &str, reference: &str) -> Option<RefTarget> {
        self.refs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(tab_id.to_string(), reference.to_string()))
            .cloned()
    }
}

impl BrowserManager {
    /// 构造管理器。
    pub fn new(
        options: BrowserOptions,
        resolver: Arc<dyn BrowserScopeResolver>,
        approver: Option<Arc<dyn BrowserApprover>>,
    ) -> Self {
        let secrets = Arc::new(SecretStore::open(&options.data_dir));
        let executable_setting = options.executable.clone().unwrap_or_default();
        let startup_timeout = Duration::from_secs(options.startup_timeout_secs.clamp(5, 300));
        Self {
            inner: Arc::new(ManagerInner {
                options,
                resolver,
                approver,
                tool_reporter: Mutex::new(None),
                save_space: Mutex::new(None),
                secrets,
                instances: Mutex::new(BTreeMap::new()),
                last_tabs: Mutex::new(HashMap::new()),
                tickets: Mutex::new(HashMap::new()),
                shutdown: AtomicBool::new(false),
                next_ticket: AtomicUsize::new(1),
                executable_setting: tokio::sync::RwLock::new(executable_setting),
                startup_timeout: tokio::sync::RwLock::new(startup_timeout),
                config_persist: Mutex::new(None),
                file_picker: Mutex::new(None),
            }),
        }
    }

    /// 注入配置落盘回调（由宿主接 `HostState::save_config`）。
    pub fn set_config_persist(&self, cb: Arc<LaunchConfigPersist>) {
        *self.config_persist.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    /// 注入原生文件选择回调（桌面壳用 Tauri 官方 dialog 插件注入；无头模式不注入）。
    pub fn set_file_picker(&self, picker: Arc<FilePickerHook>) {
        *self.file_picker.lock().unwrap_or_else(|e| e.into_inner()) = Some(picker);
    }

    /// 读当前浏览器启动设置（含当前探测到的可执行文件路径）。
    pub async fn launch_settings(&self) -> BrowserLaunchSettings {
        let executable = self.executable_setting.read().await.clone();
        let startup_timeout_secs = self.startup_timeout.read().await.as_secs();
        let resolved = cdp::resolve_executable(if executable.trim().is_empty() {
            None
        } else {
            Some(executable.as_str())
        })
        .ok()
        .map(|p| p.display().to_string());
        BrowserLaunchSettings {
            executable,
            startup_timeout_secs,
            effective_executable: resolved,
        }
    }

    /// 保存浏览器启动设置：校验路径与超时 → 先落盘 `config.json` → 更新内存，立即对后续新实例生效。
    pub async fn update_launch_settings(
        &self,
        executable: Option<String>,
        startup_timeout_secs: Option<u64>,
    ) -> Result<BrowserLaunchSettings, String> {
        let next_exe = match executable {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    String::new()
                } else {
                    let expanded = core::config::expand_home(trimmed);
                    let text = expanded.display().to_string();
                    cdp::resolve_executable(Some(&text))?;
                    text
                }
            }
            None => self.executable_setting.read().await.clone(),
        };
        let next_timeout = match startup_timeout_secs {
            Some(secs) => {
                if !(5..=300).contains(&secs) {
                    return Err("启动等待超时必须在 5 到 300 秒之间".to_string());
                }
                secs
            }
            None => self.startup_timeout.read().await.as_secs(),
        };
        {
            let persist = self.config_persist.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(cb) = persist {
                cb(&next_exe, next_timeout)?;
            }
        }
        *self.executable_setting.write().await = next_exe;
        *self.startup_timeout.write().await = Duration::from_secs(next_timeout);
        Ok(self.launch_settings().await)
    }

    /// 弹出原生文件选择框挑浏览器 exe；不自动保存，返回路径供前端回填输入框。
    pub async fn pick_executable(&self) -> Result<Option<String>, String> {
        let picker = self.file_picker.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(picker) = picker else {
            return Err("当前环境不支持原生文件选择，请直接在输入框填写可执行文件绝对路径".to_string());
        };
        Ok(picker().await)
    }

    /// 注册浏览器工具调用事件上报器（宿主用于把浏览器调用显示为会话内工具卡）。
    pub fn set_tool_reporter(&self, reporter: ToolReporter) {
        *self.tool_reporter.lock().unwrap_or_else(|e| e.into_inner()) = Some(reporter);
    }

    pub(crate) fn tool_reporter(&self) -> Option<ToolReporter> {
        self.tool_reporter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 设置浏览器文件保存的统一目录空间（含根目录与 local/sandbox 权限开关）。
    pub fn set_save_space(&self, space: core::save_space::SaveSpace) {
        *self.save_space.lock().unwrap_or_else(|e| e.into_inner()) = Some(space);
    }

    /// 取统一目录空间；未显式设置时按 `options.data_dir` 推导默认目录并放开权限。
    pub fn save_space(&self) -> core::save_space::SaveSpace {
        if let Some(space) = self
            .save_space
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return space;
        }
        core::save_space::SaveSpace::new(self.options.data_dir.join("workspace"))
    }

    /// 所有实例的快照（按实例 id 排序）。
    pub fn instances(&self) -> Vec<Arc<Instance>> {
        self.instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// 按 id 取实例。
    pub fn instance(&self, id: &str) -> Option<Arc<Instance>> {
        self.instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    /// 当前作用域是否在实例授权里。
    pub fn can_access(instance: &Instance, scope_id: &str) -> bool {
        instance
            .allowed_scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(scope_id)
    }

    /// 校验当前会话对实例的访问权：不存在或无权都报错。
    pub fn authorize(&self, scope_id: &str, instance_id: &str) -> Result<Arc<Instance>, String> {
        let instance = self
            .instance(instance_id)
            .ok_or_else(|| format!("没有这个浏览器实例：{instance_id}"))?;
        if !Self::can_access(&instance, scope_id) {
            return Err(format!(
                "无权访问浏览器实例 {instance_id}：实例不在当前会话的作用域内"
            ));
        }
        Ok(instance)
    }

    /// 当前会话可见的实例中是否有解锁的。
    pub fn any_unlocked_for(&self, scope_id: &str) -> bool {
        self.instances()
            .iter()
            .any(|instance| Self::can_access(instance, scope_id) && instance.unlocked())
    }

    /// 把一个实例授权给另一个作用域。
    pub fn share(&self, instance_id: &str, scope_id: &str) -> Result<InstanceDetail, String> {
        let instance = self
            .instance(instance_id)
            .ok_or_else(|| format!("没有这个浏览器实例：{instance_id}"))?;
        instance
            .allowed_scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(scope_id.to_string());
        self.detail(&instance)
    }

    /// 切换输入锁状态（只供回环界面 API）。
    pub fn control(&self, instance_id: &str, action: &str) -> Result<InstanceDetail, String> {
        let instance = self
            .instance(instance_id)
            .ok_or_else(|| format!("没有这个浏览器实例：{instance_id}"))?;
        match action {
            "unlock" => instance.input_state.store(true, Ordering::SeqCst),
            "lock" => instance.input_state.store(false, Ordering::SeqCst),
            other => return Err(format!("action 只支持 unlock / lock，实得 {other}")),
        }
        self.detail(&instance)
    }

    /// 实例详情快照（不触碰 CDP，用内存里最新的标签表）。
    pub fn detail(&self, instance: &Instance) -> Result<InstanceDetail, String> {
        let tabs = instance.tabs();
        let active_tab_id = tabs
            .iter()
            .find(|tab| tab.active)
            .map(|tab| tab.tab_id.clone())
            .unwrap_or_default();
        let window_mode = *instance
            .window_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let running = instance.is_running();
        Ok(InstanceDetail {
            instance_id: instance.id.clone(),
            window_mode: window_mode.as_str().to_string(),
            headless: instance.headless.load(Ordering::SeqCst),
            running,
            input_state: if instance.unlocked() {
                "unlocked"
            } else {
                "locked"
            }
            .to_string(),
            active_tab_id,
            tabs,
        })
    }

    /// 新建或复用实例并返回详情。
    ///
    /// `headless` 为 `None` 时用 `options.default_headless`。新实例自动授权给 `scope_id`；
    /// 传入 `instance_id` 时只复用当前作用域可见的实例。
    pub async fn open(
        &self,
        scope_id: &str,
        url: Option<&str>,
        headless: Option<bool>,
        display: Option<WindowMode>,
        instance_id: Option<&str>,
    ) -> Result<InstanceDetail, String> {
        let url = cdp::validate_url(url.unwrap_or("about:blank"))?;
        if let Some(id) = instance_id {
            let instance = self.authorize(scope_id, id)?;
            if display.is_some() {
                let mode = display.unwrap_or(WindowMode::Embedded);
                *instance
                    .window_mode
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = mode;
                self.ensure_window_mode(&instance).await?;
            }
            if !instance.is_running() {
                self.start_process(&instance, url.clone()).await?;
            } else if url != "about:blank" {
                let tab = self.ensure_active_tab(&instance).await?;
                self.goto(&instance, &tab, &url).await?;
            }
            return self.detail(&instance);
        }
        let id = new_instance_id();
        let profile_dir = self.options.data_dir.join("browser-profiles").join(&id);
        make_private_dir(&profile_dir)?;
        let mode = display.unwrap_or(WindowMode::Embedded);
        // 内嵌浏览器在应用内部无窗口运行（--headless=new），画面通过 CDP 投送到当前窗口面板，
        // 绝不弹出外部 Chrome 窗口；只有显式 attached 模式才用可见原生窗口。
        let headless_value = if mode == WindowMode::Embedded {
            true
        } else {
            headless.unwrap_or(self.options.default_headless)
        };
        let instance = Arc::new(Instance {
            id: id.clone(),
            profile_dir,
            created_by_scope: scope_id.to_string(),
            allowed_scopes: Mutex::new(BTreeSet::from([scope_id.to_string()])),
            headless: AtomicBool::new(headless_value),
            window_mode: Mutex::new(mode),
            input_state: AtomicBool::new(false),
            running: AtomicBool::new(false),
            cdp: tokio::sync::Mutex::new(CdpHandle {
                browser: None,
                handler_task: None,
                pid: None,
                child: None,
                job: None,
            }),
            tabs: Mutex::new(Vec::new()),
            refs: Mutex::new(HashMap::new()),
            frames: tokio::sync::broadcast::channel(64).0,
            screencast: tokio::sync::Mutex::new(ScreencastState {
                subscribers: 0,
                task: None,
                page: None,
                tab_id: None,
            }),
            desired_viewport: Mutex::new(None),
        });
        self.instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, Arc::clone(&instance));
        if let Err(error) = self.start_process(&instance, url).await {
            self.instances
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&instance.id);
            return Err(error);
        }
        self.detail(&instance)
    }

    /// 启动实例的 Chrome 子进程并建立 CDP 连接。
    pub(crate) async fn start_process(
        &self,
        instance: &Arc<Instance>,
        url: String,
    ) -> Result<(), String> {
        let executable = {
            let setting = self.executable_setting.read().await;
            let trimmed = setting.trim();
            cdp::resolve_executable(if trimmed.is_empty() { None } else { Some(trimmed) })?
        };
        let startup_timeout = *self.startup_timeout.read().await;
        make_private_dir(&instance.profile_dir)?;
        cdp::register_pkcs11(&instance.profile_dir, &self.options.pkcs11_modules).await;
        // 清理上次遗留的 DevToolsActivePort，避免读到旧端口。
        let _ = tokio::fs::remove_file(instance.profile_dir.join("DevToolsActivePort")).await;
        let mode = *instance
            .window_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let headless = instance.headless.load(Ordering::SeqCst) || mode == WindowMode::Embedded;
        // 先收掉可能残留的上一代子进程（如 CDP 断开但进程未退）。
        let (old_child, old_job) = {
            let mut guard = instance.cdp.lock().await;
            (guard.child.take(), guard.job.take())
        };
        if let Some(mut old_child) = old_child {
            core::process::kill_tree(&mut old_child, old_job.as_ref()).await;
        }
        drop(old_job);

        let mut child = cdp::spawn_chrome(&executable, &instance.profile_dir, headless, &url)?;
        let job = core::process::TreeJob::attach(&child);
        let pid = child.id();
        let port = match cdp::wait_devtools_port(&instance.profile_dir, startup_timeout).await {
            Ok(port) => port,
            Err(error) => {
                core::process::kill_tree(&mut child, job.as_ref()).await;
                return Err(error);
            }
        };
        let ws_url = match cdp::fetch_ws_url(port).await {
            Ok(ws_url) => ws_url,
            Err(error) => {
                core::process::kill_tree(&mut child, job.as_ref()).await;
                return Err(error);
            }
        };
        let (browser, mut handler) = match Browser::connect(ws_url).await {
            Ok(pair) => pair,
            Err(error) => {
                core::process::kill_tree(&mut child, job.as_ref()).await;
                return Err(format!("连 CDP 失败：{error}"));
            }
        };
        // 存活以 CDP 连接断开为准：兼容「启动器拉起真实浏览器子进程后自己先退出」的浏览器外壳，
        // 不再用 child.wait() 判定 running=false（避免误判已退出又重拉新进程）。
        let weak_for_exit = Arc::downgrade(instance);
        let handler_task = tokio::spawn(async move {
            use futures::StreamExt;
            while let Some(_event) = handler.next().await {}
            if let Some(inst) = weak_for_exit.upgrade() {
                inst.running.store(false, Ordering::SeqCst);
            }
        });
        // 确保发现所有 target。
        let _ = cdp::browser_call(
            &browser,
            "Target.setDiscoverTargets",
            json!({"discover": true}),
        )
        .await;
        {
            let mut guard = instance.cdp.lock().await;
            guard.browser = Some(browser);
            guard.handler_task = Some(handler_task);
            guard.pid = pid;
            guard.child = Some(child);
            guard.job = job;
        }
        instance.running.store(true, Ordering::SeqCst);
        instance.refresh_tabs().await?;
        let tabs = instance.tabs();
        if let Some(first) = tabs.first() {
            instance.set_active(&first.tab_id);
        }
        Ok(())
    }
}

fn new_instance_id() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("生成实例 id 失败");
    format!("bi_{}", hex::encode(bytes))
}

fn make_private_dir(dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| format!("创建 profile 目录失败：{error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

impl BrowserManager {
    /// 解析目标 tab：显式传了就用它；否则先用该作用域的 `last_tab_id`，失效则退回 active。
    pub async fn resolve_tab(
        &self,
        instance: &Arc<Instance>,
        scope_id: &str,
        tab_id: Option<&str>,
    ) -> Result<String, String> {
        let tabs = instance
            .refresh_tabs()
            .await
            .unwrap_or_else(|_| instance.tabs());
        if let Some(tab_id) = tab_id {
            if !tabs.iter().any(|tab| tab.tab_id == tab_id) {
                return Err(format!("实例 {} 没有标签 {tab_id}", instance.id));
            }
            self.remember_tab(scope_id, &instance.id, tab_id);
            return Ok(tab_id.to_string());
        }
        let remembered = self
            .last_tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(scope_id.to_string(), instance.id.clone()))
            .cloned();
        if let Some(tab_id) = remembered
            && tabs.iter().any(|tab| tab.tab_id == tab_id)
        {
            return Ok(tab_id);
        }
        tabs.iter()
            .find(|tab| tab.active)
            .or_else(|| tabs.first())
            .map(|tab| tab.tab_id.clone())
            .ok_or_else(|| format!("实例 {} 没有可用标签", instance.id))
    }

    fn remember_tab(&self, scope_id: &str, instance_id: &str, tab_id: &str) {
        self.last_tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                (scope_id.to_string(), instance_id.to_string()),
                tab_id.to_string(),
            );
    }

    /// 供 MCP 层在切/开标签后更新 last_tab_id。
    pub fn remember_tab_for(&self, scope_id: &str, instance_id: &str, tab_id: &str) {
        self.remember_tab(scope_id, instance_id, tab_id);
    }

    /// 确保 active 标签存在（无标签时补 `about:blank`）。
    pub async fn ensure_active_tab(&self, instance: &Arc<Instance>) -> Result<String, String> {
        let tabs = instance.refresh_tabs().await?;
        if let Some(tab) = tabs.iter().find(|tab| tab.active) {
            return Ok(tab.tab_id.clone());
        }
        if let Some(tab) = tabs.first() {
            self.activate_tab(instance, &tab.tab_id).await?;
            return Ok(tab.tab_id.clone());
        }
        let created = self.create_tab(instance, "about:blank", true).await?;
        Ok(created.tab_id)
    }

    /// 新建标签。
    pub async fn create_tab(
        &self,
        instance: &Arc<Instance>,
        url: &str,
        active: bool,
    ) -> Result<TabInfo, String> {
        let url = cdp::validate_url(url)?;
        let value = instance
            .browser_call("Target.createTarget", json!({"url": url}))
            .await?;
        let tab_id = value
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| "Target.createTarget 未返回 targetId".to_string())?
            .to_string();
        let tabs = instance.refresh_tabs().await?;
        if active {
            self.activate_tab(instance, &tab_id).await?;
        }
        let tabs = instance.refresh_tabs().await.unwrap_or(tabs);
        tabs.into_iter()
            .find(|tab| tab.tab_id == tab_id)
            .ok_or_else(|| format!("新建的标签 {tab_id} 不在标签表里"))
    }

    /// 切标签（`Target.activateTarget`）。
    pub async fn activate_tab(&self, instance: &Arc<Instance>, tab_id: &str) -> Result<(), String> {
        instance
            .browser_call("Target.activateTarget", json!({"targetId": tab_id}))
            .await?;
        instance.refresh_tabs().await?;
        instance.set_active(tab_id);
        let desired_viewport = *instance
            .desired_viewport
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(spec) = desired_viewport {
            let _ = self.apply_viewport_to_tab(instance, tab_id, spec).await;
        }
        Ok(())
    }

    /// 调整浏览器真实视口（CSS 像素 + deviceScaleFactor），让网页按面板真实像素分辨率渲染。
    pub async fn resize_viewport(
        &self,
        instance: &Arc<Instance>,
        width: u32,
        height: u32,
        scale_factor: f64,
    ) -> Result<(), String> {
        let spec = normalize_viewport(width, height, scale_factor);
        {
            let mut guard = instance
                .desired_viewport
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = Some(spec);
        }
        let tab_id = self.ensure_active_tab(instance).await?;
        self.apply_viewport_to_tab(instance, &tab_id, spec).await
    }

    async fn apply_viewport_to_tab(
        &self,
        instance: &Instance,
        tab_id: &str,
        spec: ViewportSpec,
    ) -> Result<(), String> {
        let page = instance.page(tab_id).await?;
        cdp::page_call(
            &page,
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": spec.width,
                "height": spec.height,
                "deviceScaleFactor": spec.scale_factor,
                "mobile": false,
            }),
        )
        .await?;
        Ok(())
    }

    /// 关标签；最后一个关掉后自动补 `about:blank`。
    pub async fn close_tab(
        &self,
        instance: &Arc<Instance>,
        tab_id: &str,
    ) -> Result<Vec<TabInfo>, String> {
        let tabs = instance.refresh_tabs().await?;
        if !tabs.iter().any(|tab| tab.tab_id == tab_id) {
            return Err(format!("实例 {} 没有标签 {tab_id}", instance.id));
        }
        let _ = instance
            .browser_call("Target.closeTarget", json!({"targetId": tab_id}))
            .await;
        let remaining = instance.refresh_tabs().await?;
        if remaining.is_empty() {
            let created = self.create_tab(instance, "about:blank", true).await?;
            self.activate_tab(instance, &created.tab_id).await?;
        } else if !remaining.iter().any(|tab| tab.active) {
            let next = remaining[0].tab_id.clone();
            self.activate_tab(instance, &next).await?;
        }
        instance.refresh_tabs().await
    }

    /// 导航到 url（调用方已做白名单校验）。
    pub async fn goto(
        &self,
        instance: &Arc<Instance>,
        tab_id: &str,
        url: &str,
    ) -> Result<TabInfo, String> {
        let url = cdp::validate_url(url)?;
        let page = instance.page(tab_id).await?;
        cdp::navigate(&page, &url, Duration::from_secs(30)).await?;
        let tabs = instance
            .refresh_tabs()
            .await
            .unwrap_or_else(|_| instance.tabs());
        tabs.into_iter()
            .find(|tab| tab.tab_id == tab_id)
            .ok_or_else(|| format!("导航后标签 {tab_id} 不在标签表里"))
    }

    /// 取 tab 的当前 url 与 title。
    pub async fn tab_summary(
        &self,
        instance: &Arc<Instance>,
        tab_id: &str,
    ) -> Result<(String, String), String> {
        let page = instance.page(tab_id).await?;
        let url = page.url().await.ok().flatten().unwrap_or_default();
        let title = page.get_title().await.ok().flatten().unwrap_or_default();
        Ok((url, title))
    }

    /// 读页面正文与可交互元素；password 字段不含 value，其他 input value 截断 200 字。
    pub async fn read(
        &self,
        instance: &Arc<Instance>,
        tab_id: &str,
        max_chars: usize,
    ) -> Result<Value, String> {
        let page = instance.page(tab_id).await?;
        let raw = cdp::evaluate(&page, cdp::READ_JS).await?;
        let parsed: Value =
            serde_json::from_str(&raw).map_err(|error| format!("解析页面读取结果失败：{error}"))?;
        let url = parsed
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let title = parsed
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let text: String = parsed
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .chars()
            .take(max_chars)
            .collect();
        let mut elements = Vec::new();
        let mut refs = Vec::new();
        if let Some(list) = parsed.get("elements").and_then(Value::as_array) {
            for item in list {
                let reference = item
                    .get("ref")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if reference.is_empty() {
                    continue;
                }
                let tag = item
                    .get("tag")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let input_type = item
                    .get("input_type")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let text = item
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let mut entry = serde_json::Map::new();
                entry.insert("ref".into(), json!(reference));
                entry.insert("tag".into(), json!(tag));
                entry.insert("text".into(), json!(text));
                if let Some(role) = item.get("role").and_then(Value::as_str) {
                    entry.insert("role".into(), json!(role));
                }
                if let Some(kind) = &input_type {
                    entry.insert("input_type".into(), json!(kind));
                    if kind == "password" {
                        // password 字段绝不返回 value。
                        entry.insert("value".into(), json!(""));
                    } else if let Some(value) = item.get("value").and_then(Value::as_str) {
                        let truncated: String = value.chars().take(200).collect();
                        entry.insert("value".into(), json!(truncated));
                    }
                } else if let Some(value) = item.get("value").and_then(Value::as_str) {
                    let truncated: String = value.chars().take(200).collect();
                    entry.insert("value".into(), json!(truncated));
                }
                elements.push(Value::Object(entry));
                refs.push((
                    reference.clone(),
                    RefTarget {
                        selector: format!("[data-iris-ref=\"{reference}\"]"),
                        input_type,
                        tag,
                    },
                ));
            }
        }
        instance.set_refs(tab_id, refs);
        Ok(json!({
            "url": url,
            "title": title,
            "text": text,
            "elements": elements,
        }))
    }

    /// 按 ref 或坐标点击（二选一，由调用方校验）。
    pub async fn click(
        &self,
        instance: &Arc<Instance>,
        tab_id: &str,
        reference: Option<&str>,
        point: Option<(f64, f64)>,
    ) -> Result<Value, String> {
        let page = instance.page(tab_id).await?;
        let (x, y) = match (reference, point) {
            (Some(reference), None) => {
                let target = instance.get_ref(tab_id, reference).ok_or_else(|| {
                    format!("元素引用 {reference} 已失效：请先调 browser_read 重新生成 ref")
                })?;
                let rect = cdp::evaluate_arg(&page, cdp::REF_RECT_JS, &target.selector).await?;
                let parsed: Value = serde_json::from_str(&rect)
                    .map_err(|error| format!("解析元素坐标失败：{error}"))?;
                if !parsed
                    .get("found")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    return Err(format!("元素引用 {reference} 已失效：请先调 browser_read"));
                }
                (
                    parsed.get("x").and_then(Value::as_f64).unwrap_or(0.0),
                    parsed.get("y").and_then(Value::as_f64).unwrap_or(0.0),
                )
            }
            (None, Some((x, y))) => (x, y),
            _ => return Err("ref 与 (x, y) 必须且只能给一种".into()),
        };
        cdp::click_at(&page, x, y).await?;
        Ok(json!({"clicked": true, "x": x, "y": y}))
    }

    /// 输入文本：可选聚焦 ref 元素并清空，再用 `Input.insertText`。
    pub async fn type_text(
        &self,
        instance: &Arc<Instance>,
        tab_id: &str,
        reference: Option<&str>,
        text: &str,
        clear: bool,
    ) -> Result<Value, String> {
        let page = instance.page(tab_id).await?;
        let mut password = false;
        if let Some(reference) = reference {
            let target = instance
                .get_ref(tab_id, reference)
                .ok_or_else(|| format!("元素引用 {reference} 已失效：请先调 browser_read"))?;
            password = target.input_type.as_deref() == Some("password");
            cdp::evaluate_arg(&page, cdp::REF_FOCUS_JS, &target.selector).await?;
            if clear {
                // Ctrl+A 再删除，清空输入框。
                cdp::press_keys(&page, &["CTRL".to_string(), "A".to_string()]).await?;
                cdp::press_keys(&page, &["BACKSPACE".to_string()]).await?;
            }
        } else if clear {
            cdp::press_keys(&page, &["CTRL".to_string(), "A".to_string()]).await?;
            cdp::press_keys(&page, &["BACKSPACE".to_string()]).await?;
        }
        cdp::insert_text(&page, text).await?;
        if password {
            Ok(json!({"typed": true}))
        } else {
            Ok(json!({"typed": true, "text": text}))
        }
    }

    /// 按键。
    pub async fn press(
        &self,
        instance: &Arc<Instance>,
        tab_id: &str,
        keys: &[String],
    ) -> Result<Value, String> {
        let page = instance.page(tab_id).await?;
        cdp::press_keys(&page, keys).await?;
        Ok(json!({"pressed": keys}))
    }

    /// 截图（PNG），只含网页区。
    pub async fn screenshot(
        &self,
        instance: &Arc<Instance>,
        tab_id: &str,
        full_page: bool,
    ) -> Result<Vec<u8>, String> {
        let page = instance.page(tab_id).await?;
        let mut params = json!({"format": "png"});
        if full_page {
            params["captureBeyondViewport"] = json!(true);
        }
        let value = cdp::page_call(&page, "Page.captureScreenshot", params).await?;
        let data = value
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "Page.captureScreenshot 未返回 data".to_string())?;
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|error| format!("截图 base64 解码失败：{error}"))
    }

    /// 按 CSS 选择器抓取元素字节：`<img>` 优先取原图字节；跨域无 CORS 或非图片元素回退区域 PNG 截图。
    /// 返回 `(PNG/原图字节, 来源)`，来源为 `"original"` 或 `"element_screenshot"`。
    pub async fn capture_element(
        &self,
        instance: &Arc<Instance>,
        tab_id: &str,
        selector: &str,
    ) -> Result<(Vec<u8>, &'static str), String> {
        if selector.trim().is_empty() {
            return Err("selector 不能为空".to_string());
        }
        let page = instance.page(tab_id).await?;
        // 宿主内部直接求值，不走对外 browser_cdp 黑名单；fetch 原图失败（如跨域无 CORS）时回退 rect 截图。
        let js = r#"(async (sel) => {
  let el = null;
  try { el = document.querySelector(sel); } catch (e) { return JSON.stringify({ok:false, error:'选择器语法错误：' + e.message}); }
  if (!el) return JSON.stringify({ok:false, error:'未找到匹配 selector 的元素：' + sel});
  el.scrollIntoView({block:'center', inline:'center', behavior:'instant'});
  const toB64 = (buf) => {
    const bytes = new Uint8Array(buf);
    let bin = '';
    const CHUNK = 0x8000;
    for (let i = 0; i < bytes.length; i += CHUNK) {
      bin += String.fromCharCode.apply(null, bytes.subarray(i, i + CHUNK));
    }
    return btoa(bin);
  };
  if (el instanceof HTMLImageElement) {
    const src = el.currentSrc || el.src;
    if (src) {
      try {
        const ctrl = new AbortController();
        const timer = setTimeout(() => ctrl.abort(), 15000);
        const resp = await fetch(src, {credentials: 'include', signal: ctrl.signal});
        clearTimeout(timer);
        if (resp.ok) {
          const buf = await resp.arrayBuffer();
          if (buf.byteLength > 0 && buf.byteLength <= 25 * 1024 * 1024) {
            return JSON.stringify({ok:true, kind:'original', b64: toB64(buf)});
          }
        }
      } catch (_) { /* 跨域无 CORS 或网络失败：回退区域截图 */ }
    }
  }
  const r = el.getBoundingClientRect();
  if (r.width <= 0 || r.height <= 0) {
    return JSON.stringify({ok:false, error:'元素尺寸为 0 或当前不可见，无法区域截图：' + sel});
  }
  return JSON.stringify({
    ok: true,
    kind: 'rect',
    x: r.left + (window.scrollX || 0),
    y: r.top + (window.scrollY || 0),
    width: r.width,
    height: r.height,
  });
})"#;
        let raw = cdp::evaluate_arg(&page, js, selector).await?;
        let value: Value = serde_json::from_str(&raw)
            .map_err(|error| format!("解析元素抓取结果失败：{error}（{raw}）"))?;
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            let msg = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("抓取元素失败")
                .to_string();
            return Err(msg);
        }
        match value.get("kind").and_then(Value::as_str) {
            Some("original") => {
                use base64::Engine;
                let b64 = value
                    .get("b64")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "原图结果缺少 b64 字段".to_string())?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|error| format!("原图 base64 解码失败：{error}"))?;
                Ok((bytes, "original"))
            }
            _ => {
                let x = value
                    .get("x")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    .max(0.0);
                let y = value
                    .get("y")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    .max(0.0);
                let width = value.get("width").and_then(Value::as_f64).unwrap_or(1.0);
                let height = value.get("height").and_then(Value::as_f64).unwrap_or(1.0);
                let shot = cdp::page_call(
                    &page,
                    "Page.captureScreenshot",
                    json!({
                        "format": "png",
                        "captureBeyondViewport": true,
                        "clip": {"x": x, "y": y, "width": width, "height": height, "scale": 1.0},
                    }),
                )
                .await?;
                let data = shot
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Page.captureScreenshot 未返回 data".to_string())?;
                use base64::Engine;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|error| format!("区域截图 base64 解码失败：{error}"))?;
                Ok((bytes, "element_screenshot"))
            }
        }
    }

    /// 把实例交给用户操作：切 `unlocked` 并（headless 时）以同一 profile 重开 headed。
    ///
    ///
    /// 立即返回不挂起。
    pub async fn handoff(&self, instance: &Arc<Instance>) -> Result<InstanceDetail, String> {
        instance.input_state.store(true, Ordering::SeqCst);
        if instance.headless.load(Ordering::SeqCst) {
            // 记下各 tab URL → 关旧进程 → 用同一 profile 以 headed 重开（instance_id 不变）。
            let _ = instance.refresh_tabs().await;
            let urls: Vec<String> = instance
                .tabs()
                .into_iter()
                .map(|tab| tab.url)
                .filter(|url| cdp::validate_url(url).is_ok())
                .collect();
            self.stop_process(instance).await;
            instance.headless.store(false, Ordering::SeqCst);
            instance.set_active("");
            let first = urls
                .first()
                .cloned()
                .unwrap_or_else(|| "about:blank".into());
            self.start_process(instance, first).await?;
            // 重建其余标签。
            for url in urls.iter().skip(1) {
                let _ = self.create_tab(instance, url, false).await;
            }
            let tabs = instance.refresh_tabs().await.unwrap_or_default();
            if let Some(tab) = tabs.first() {
                let _ = self.activate_tab(instance, &tab.tab_id).await;
            }
        }
        self.bring_forward(instance).await;
        self.detail(instance)
    }

    /// 聚焦：`embedded` 标记展示；`attached` 激活原生窗口。
    pub async fn focus(&self, instance: &Arc<Instance>) -> Result<InstanceDetail, String> {
        self.bring_forward(instance).await;
        self.detail(instance)
    }

    /// 把原生窗口提到前台（headless 无窗口时忽略）。
    async fn bring_forward(&self, instance: &Arc<Instance>) {
        if instance.headless.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(tab_id) = self.ensure_active_tab(instance).await {
            let _ = instance
                .browser_call("Target.activateTarget", json!({"targetId": tab_id}))
                .await;
            let window = instance
                .browser_call("Browser.getWindowForTarget", json!({"targetId": tab_id}))
                .await;
            if let Ok(value) = window
                && let Some(window_id) = value.get("windowId").and_then(Value::as_i64)
            {
                let _ = instance
                    .browser_call(
                        "Browser.setWindowBounds",
                        json!({"windowId": window_id, "bounds": {"windowState": "normal"}}),
                    )
                    .await;
            }
        }
    }

    /// 切换窗口模式并同步 Chrome 窗口位置。
    pub(crate) async fn ensure_window_mode(&self, instance: &Arc<Instance>) -> Result<(), String> {
        let mode = *instance
            .window_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if instance.headless.load(Ordering::SeqCst) {
            return Ok(());
        }
        if mode == WindowMode::Attached {
            self.bring_forward(instance).await;
        }
        Ok(())
    }

    /// 用密码库注入密码：origin 完全相等才填，不返回明文。
    pub async fn fill_password(
        &self,
        instance: &Arc<Instance>,
        tab_id: &str,
        reference: Option<&str>,
        origin: Option<&str>,
    ) -> Result<Value, String> {
        let page = instance.page(tab_id).await?;
        let origin = match origin {
            Some(origin) => super::secrets::normalize_origin(origin).map_err(|error| error.0)?,
            None => {
                // 优先用标签表里的 url，取不到再读页面 location.href。
                let tab_url = instance
                    .refresh_tabs()
                    .await
                    .ok()
                    .and_then(|tabs| tabs.into_iter().find(|tab| tab.tab_id == tab_id))
                    .map(|tab| tab.url)
                    .unwrap_or_default();
                let url = if cdp::origin_of(&tab_url).is_some() {
                    tab_url
                } else {
                    cdp::evaluate(&page, "location.href")
                        .await
                        .unwrap_or_default()
                };
                cdp::origin_of(&url)
                    .ok_or_else(|| format!("当前页面不是 http/https，无法确定 origin：{url}"))?
            }
        };
        let matches = self.secrets.match_origin(&origin);
        match matches.len() {
            0 => Err(format!(
                "密码库里没有 origin 为 {origin} 的条目（不会跨 origin 自动匹配）"
            )),
            1 => {
                let entry = &matches[0];
                self.inject_password(instance, tab_id, reference, &entry.password)
                    .await?;
                Ok(json!({"filled": true, "label": entry.label, "origin": origin}))
            }
            _ => {
                let labels: Vec<String> = matches
                    .iter()
                    .map(|entry| format!("{}({})", entry.label, entry.username))
                    .collect();
                Err(format!(
                    "origin {origin} 有多条密码记录，请用户在界面选择：{}",
                    labels.join("、")
                ))
            }
        }
    }

    /// 直接经 CDP 把密码写进指定输入框（绝不日志、绝不回显）。
    async fn inject_password(
        &self,
        instance: &Arc<Instance>,
        tab_id: &str,
        reference: Option<&str>,
        password: &str,
    ) -> Result<(), String> {
        let page = instance.page(tab_id).await?;
        let selector = if let Some(reference) = reference {
            instance
                .get_ref(tab_id, reference)
                .ok_or_else(|| format!("元素引用 {reference} 已失效：请先调 browser_read"))?
                .selector
        } else {
            // 未指定 ref 时找页面上的 password 输入框；刚打开的页面可能还在加载，短暂重试。
            let find = "((() => { const el = document.querySelector('input[type=password]'); return el ? (el.setAttribute('data-iris-pwd','1'), 'input[data-iris-pwd=\"1\"]') : ''; })())";
            let mut found = String::new();
            for attempt in 0..5 {
                found = cdp::evaluate(&page, find).await?;
                if !found.is_empty() {
                    break;
                }
                if attempt < 4 {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
            if found.is_empty() {
                return Err("页面上没有 password 输入框".into());
            }
            found
        };
        // 聚焦 + 清空 + insertText。
        let focus_expr = format!(
            "((() => {{ const el = document.querySelector({}); if (!el) return 'no'; el.focus(); el.value = ''; return 'ok'; }})())",
            serde_json::to_string(&selector).unwrap_or_else(|_| "\"\"".into())
        );
        let focused = cdp::evaluate(&page, &focus_expr).await?;
        if focused != "ok" {
            return Err("找不到要填密码的输入框".into());
        }
        cdp::insert_text(&page, password).await?;
        Ok(())
    }

    /// 关闭实例：先 CDP `Browser.close`，超时则杀子进程；不删 profile 目录。
    pub async fn close(&self, instance_id: &str) -> Result<(), String> {
        let instance = self
            .instance(instance_id)
            .ok_or_else(|| format!("没有这个浏览器实例：{instance_id}"))?;
        self.stop_process(&instance).await;
        self.instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(instance_id);
        Ok(())
    }

    /// 停进程：先 CDP `Browser.close`，再超时 kill。
    pub(crate) async fn stop_process(&self, instance: &Arc<Instance>) {
        instance.running.store(false, Ordering::SeqCst);
        let (child, job) = {
            let mut guard = instance.cdp.lock().await;
            if let Some(browser) = guard.browser.as_mut() {
                let _ = tokio::time::timeout(Duration::from_secs(3), browser.close()).await;
            }
            if let Some(task) = guard.handler_task.take() {
                task.abort();
            }
            guard.browser = None;
            guard.pid = None;
            (guard.child.take(), guard.job.take())
        };
        if let Some(mut child) = child {
            core::process::kill_tree(&mut child, job.as_ref()).await;
        }
        drop(job);
        if let Some(task) = instance.screencast.lock().await.task.take() {
            task.abort();
        }
    }

    /// 优雅关闭全部实例（宿主退出时调）。
    pub async fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let instances = self.instances();
        for instance in instances {
            self.stop_process(&instance).await;
        }
        self.instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// 关闭全部实例的别名。
    pub async fn close_all(&self) {
        self.shutdown().await;
    }

    /// 签发一次性 ticket 与 view_token（绑定实例，短时效）。
    pub fn issue_ticket(&self, instance_id: &str) -> Result<(String, String, u64), String> {
        let instance = self
            .instance(instance_id)
            .ok_or_else(|| format!("没有这个浏览器实例：{instance_id}"))?;
        let _ = instance;
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|error| format!("生成 ticket 失败：{error}"))?;
        let ticket = hex::encode(bytes);
        let mut view = [0u8; 16];
        getrandom::fill(&mut view).map_err(|error| format!("生成 view_token 失败：{error}"))?;
        let view_token = hex::encode(view);
        let expires_in_secs = 60u64;
        self.tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                ticket.clone(),
                Ticket {
                    instance_id: instance_id.to_string(),
                    remaining: 2,
                    expires_at: Instant::now() + Duration::from_secs(expires_in_secs),
                },
            );
        self.tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                format!("view:{view_token}"),
                Ticket {
                    instance_id: instance_id.to_string(),
                    remaining: 1000,
                    expires_at: Instant::now() + Duration::from_secs(3600),
                },
            );
        let _ = self.next_ticket.fetch_add(1, Ordering::SeqCst);
        Ok((ticket, view_token, expires_in_secs))
    }

    /// 消费一次性 ticket，返回绑定实例 id。
    pub fn consume_ticket(&self, ticket: &str) -> Option<String> {
        let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        tickets.retain(|_, entry| entry.expires_at > now);
        let entry = tickets.get_mut(ticket)?;
        if entry.remaining == 0 {
            return None;
        }
        entry.remaining -= 1;
        let instance_id = entry.instance_id.clone();
        if entry.remaining == 0 {
            tickets.remove(ticket);
        }
        Some(instance_id)
    }

    /// 校验 view_token（输入接口），返回绑定实例 id。
    pub fn check_view_token(&self, view_token: &str) -> Option<String> {
        let key = format!("view:{view_token}");
        let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        tickets.retain(|_, entry| entry.expires_at > now);
        tickets.get(&key).map(|entry| entry.instance_id.clone())
    }

    /// 订阅实例当前 active tab 的 screencast 帧。
    ///
    /// 无人订阅时不开 screencast；订阅者全部结束后停止推帧。
    pub async fn subscribe_frames(
        &self,
        instance: &Arc<Instance>,
    ) -> Result<tokio::sync::broadcast::Receiver<ScreencastFrame>, String> {
        let tab_id = self.ensure_active_tab(instance).await?;
        let page = instance.page(&tab_id).await?;
        let desired_viewport = *instance
            .desired_viewport
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(spec) = desired_viewport {
            let _ = cdp::page_call(
                &page,
                "Emulation.setDeviceMetricsOverride",
                json!({"width": spec.width, "height": spec.height, "deviceScaleFactor": spec.scale_factor, "mobile": false}),
            )
            .await;
        }
        let mut state = instance.screencast.lock().await;
        state.subscribers += 1;
        let need_start = state.task.is_none() || state.tab_id.as_deref() != Some(tab_id.as_str());
        state.page = Some(page.clone());
        state.tab_id = Some(tab_id.clone());
        if need_start {
            if let Some(task) = state.task.take() {
                task.abort();
            }
            let sender = instance.frames.clone();
            let page_for_task = page.clone();
            let task = tokio::spawn(async move {
                let mut stream = match page_for_task.event_listener::<EventScreencastFrame>().await
                {
                    Ok(stream) => stream,
                    Err(_) => return,
                };
                let _ = cdp::page_call(
                    &page_for_task,
                    "Page.startScreencast",
                    json!({"format": "jpeg", "quality": 80, "everyNthFrame": 1}),
                )
                .await;
                use futures::StreamExt;
                while let Some(event) = stream.next().await {
                    let frame = ScreencastFrame {
                        data: Into::<String>::into(event.data.clone()),
                        session_id: event.session_id,
                    };
                    let _ = sender.send(frame);
                }
            });
            state.task = Some(task);
        }
        Ok(instance.frames.subscribe())
    }

    /// 退订：最后一个订阅者离开时停止 screencast。
    pub async fn unsubscribe_frames(&self, instance: &Arc<Instance>) {
        let mut state = instance.screencast.lock().await;
        state.subscribers = state.subscribers.saturating_sub(1);
        if state.subscribers == 0 {
            if let Some(task) = state.task.take() {
                task.abort();
            }
            if let Some(page) = state.page.take() {
                let _ = cdp::page_call(&page, "Page.stopScreencast", json!({})).await;
            }
            state.tab_id = None;
        }
    }

    /// 确认 screencast 帧（转发 `Page.screencastFrameAck`）。
    pub async fn ack_frame(&self, instance: &Arc<Instance>, session_id: i64) {
        let state = instance.screencast.lock().await;
        if let Some(page) = state.page.as_ref() {
            let _ = cdp::page_call(
                page,
                "Page.screencastFrameAck",
                json!({"sessionId": session_id}),
            )
            .await;
        }
    }
}
