//! 主机原生浏览器模块（实现契约见 `docs/prd/browser.md`）。
//!
//! 分层：
//! - [`manager`]：Chrome 子进程、CDP 连接、实例/标签表、锁定状态机、密码库注入；
//! - [`mcp`]：`/api/browser/mcp` 的 18 个 `browser_*` 工具（rmcp Streamable HTTP）；
//! - [`http`]：`/api/browser/*` 回环管理 API（含 CSRF/Host 校验）与 screencast WS；
//! - [`secrets`]：`<数据目录>/browser/secrets.json` 密码库（0600）。
//!
//! 本模块对外只暴露 [`BrowserManager`] 与 [`BrowserScopeResolver`] 两个入口，
//! 主线程集成时把它挂到总路由 `.nest("/api/browser", manager.router())`，
//! 并把宿主会话作用域接进 resolver 即可。

pub(crate) mod cdp;
pub mod http;
pub mod manager;
pub mod mcp;
pub mod secrets;

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;

pub use manager::{BrowserLaunchSettings, BrowserManager};

/// 18 个 `browser_*` 工具的规范顺序（与 PRD 5 节工具表一致）。
pub const BROWSER_TOOL_NAMES: [&str; 18] = [
    "browser_open",
    "browser_list",
    "browser_close",
    "browser_focus",
    "browser_tabs",
    "browser_open_tab",
    "browser_switch_tab",
    "browser_close_tab",
    "browser_goto",
    "browser_read",
    "browser_click",
    "browser_type",
    "browser_press",
    "browser_screenshot",
    "browser_save",
    "browser_handoff",
    "browser_fill_password",
    "browser_cdp",
];

/// 锁定态下所有工具调用的固定错误文本（PRD 6.4 精确原文）。
pub const USER_BUSY_MESSAGE: &str = "目前用户正在操作，请稍等";

/// 构造器参数。
///
/// 可执行文件解析由 [`BrowserManager`] 完成：`executable` 非空时优先用它，否则
/// 交给 `chromiumoxide` 探测；找不到时工具返回明确错误。
#[derive(Debug, Clone)]
pub struct BrowserOptions {
    /// 数据目录；profile 在 `<data_dir>/browser-profiles/<instance_id>/`，
    /// 密码库在 `<data_dir>/browser/secrets.json`。
    pub data_dir: PathBuf,
    /// 指定的 Chromium/Chrome 可执行文件绝对路径。
    pub executable: Option<String>,
    /// 等待 DevTools 端口就绪的默认超时秒数（设置里可改并即时生效）。
    pub startup_timeout_secs: u64,
    /// `browser_open` 未显式传 `headless` 时的默认值。
    pub default_headless: bool,
    /// 要用 `modutil` 注册进实例 NSS DB 的 PKCS#11 模块路径。
    pub pkcs11_modules: Vec<String>,
}

impl BrowserOptions {
    /// 用数据目录构造默认参数。
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            executable: None,
            startup_timeout_secs: 60,
            default_headless: false,
            pkcs11_modules: Vec::new(),
        }
    }
}

/// 持久化浏览器可执行文件路径与启动超时（写 `config.json`）。
pub type LaunchConfigPersist = dyn Fn(&str, u64) -> Result<(), String> + Send + Sync;

/// 打开原生文件选择框挑浏览器可执行文件；返回 None 表示用户取消或不可用。
pub type FilePickerHook = dyn Fn() -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<String>> + Send>,
    > + Send
    + Sync;

/// 一个会话作用域在宿主眼里的样子（由 [`BrowserScopeResolver`] 提供）。
///
/// `policy_for` 是宿主当前策略集对该工具的取值；`off` 的工具在 `tools/list`
/// 与 `call_tool` 双侧都不给（与聚合 MCP 同一规则）。
#[derive(Clone)]
pub struct BrowserScopeInfo {
    /// 会话作用域 id（`created_by_scope` / `allowed_scopes` 里的字符串）。
    pub scope_id: String,
    /// 只有本机会话（LocalConversation）为 `true`；远端 PeerSession 必须为 `false`，
    /// 这类 token 一律 403，永远不给浏览器 MCP。
    pub is_local_conversation: bool,
    /// 工具名 -> 策略值。
    pub policy_for: Arc<dyn Fn(&str) -> crate::policy::PolicyValue + Send + Sync>,
}

impl std::fmt::Debug for BrowserScopeInfo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BrowserScopeInfo")
            .field("scope_id", &self.scope_id)
            .field("is_local_conversation", &self.is_local_conversation)
            .finish_non_exhaustive()
    }
}

/// 作用域解析器：主线程集成时把 `ScopeRegistry` 接进来。
pub trait BrowserScopeResolver: Send + Sync {
    /// 根据 Bearer `scope_token` 返回作用域信息；无效 token 返回 `None`。
    fn resolve(&self, token: &str) -> Option<BrowserScopeInfo>;

    /// 把界面上的会话 id 解析成作用域信息（`POST /open` 与 `POST .../share` 用）。
    /// 默认无映射，主线程需要覆盖。
    fn resolve_conversation(&self, conversation_id: &str) -> Option<BrowserScopeInfo> {
        self.resolve(conversation_id)
    }
}

/// 审批钩子：`ask` 策略的工具在调用前询问它。
///
/// 默认无审批器时 `ask` 直接拒绝（明确错误），不会静默放行。
pub trait BrowserApprover: Send + Sync {
    /// 返回是否批准。`input` 是工具入参。
    fn ask<'a>(
        &'a self,
        scope_id: &'a str,
        tool: &'a str,
        input: &'a serde_json::Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>;

    /// 在指定工具卡 `call_id` 上呈现审批；返回 `(是否批准, 审批器是否已更新该工具卡)`。
    /// 默认忽略 `call_id` 调 `ask`（测试与独立使用不受影响）；宿主桥接覆盖以复用同一张卡。
    fn ask_with_id<'a>(
        &'a self,
        scope_id: &'a str,
        call_id: &'a str,
        tool: &'a str,
        input: &'a serde_json::Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = (bool, bool)> + Send + 'a>> {
        let _ = call_id;
        Box::pin(async move { (self.ask(scope_id, tool, input).await, false) })
    }
}

/// 一次浏览器工具调用事件（用于桥接到会话工具卡，避免浏览器调用静默执行）。
pub struct ToolReport<'a> {
    pub scope_id: &'a str,
    pub call_id: &'a str,
    pub name: &'a str,
    pub input: &'a serde_json::Value,
    /// kebab-case 状态：`input-available` / `output-available` / `output-error`。
    pub state: &'a str,
    pub output: Option<serde_json::Value>,
    pub error_text: Option<&'a str>,
}

pub type ToolReporter = std::sync::Arc<dyn Fn(ToolReport<'_>) + Send + Sync>;

/// 按 PRD 5.1 返回某预设下 17 个浏览器工具的策略字符串。
///
/// 未知预设按 `standard` 处理。字符串取 `allow` / `ask` / `off`。
pub fn default_policy_entries(preset: &str) -> Vec<(&'static str, &'static str)> {
    use BROWSER_TOOL_NAMES as ALL;
    let strict = [
        "browser_click",
        "browser_type",
        "browser_press",
        "browser_goto",
    ];
    ALL.iter()
        .map(|name| {
            let value = match *name {
                "browser_cdp" => "off",
                "browser_fill_password" => {
                    if preset == "open" {
                        "allow"
                    } else {
                        "ask"
                    }
                }
                other if preset == "strict" && strict.contains(&other) => "ask",
                _ => "allow",
            };
            (*name, value)
        })
        .collect()
}

impl BrowserManager {
    /// 构造 `/api/browser` 路由器；调用方 `nest("/api/browser", ...)` 即用。
    pub fn router(self: &Arc<Self>) -> Router {
        http::router(self)
    }
}
