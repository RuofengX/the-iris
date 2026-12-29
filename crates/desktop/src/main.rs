#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]
//! iris-app：iris-app 的桌面壳。
//!
//! 宿主（infer / khala / boxes / skill + `/api/*`）在同一个进程的 tokio 运行时
//! 里起在回环随机端口，Tauri 窗口直接打开这个地址。没有任何 Tauri 命令或
//! 插件：前端就是普通的 web 应用，与浏览器里打开同一个页面完全一致。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use tauri::{
    AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_dialog::DialogExt;

use iris_app::host::{HostOptions, RunningHost};
use iris_app::windows::{
    MAIN_WINDOW_LABEL, OpenOutcome, SESSION_WINDOW_MIN_SIZE, SESSION_WINDOW_SIZE, SessionRef,
    WindowInfo, WindowManager, WindowManagerSlot, conversation_window_url, session_ref_from_url,
    window_label,
};

/// 主窗口尺寸（与 0.1.1 一致）。
const MAIN_WINDOW_SIZE: (f64, f64) = (1180.0, 820.0);
/// 主窗口最小尺寸（与 0.1.1 一致）。
const MAIN_WINDOW_MIN_SIZE: (f64, f64) = (720.0, 520.0);
/// 宿主超过该秒数仍未就绪时，在主窗口提示启动较慢（只提示，不退出进程）。
const HOST_SLOW_HINT_SECS: u64 = 60;

/// 宿主就绪后写入的共享 `base_url` 槽，窗口管理器每次调用时读取最新值。
type BaseUrlSlot = Arc<Mutex<Option<String>>>;

/// 宿主后台任务发给桌面壳监督任务的事件。
enum HostStartupEvent {
    /// `host::run` 调用 `on_ready` 回调。
    Ready(String),
    /// `host::run` 返回（正常结束或提前报错）。
    Finished(Result<(), String>),
}

/// 桌面窗口管理器：把窗口创建/聚焦/关闭都经 `run_on_main_thread` 送到主线程执行，
/// 结果用 oneshot 回传（路由 handler 在 tokio 线程上跑，不能直接碰 Tauri 窗口）。
struct TauriWindowManager {
    app: AppHandle,
    base_url: BaseUrlSlot,
}

impl TauriWindowManager {
    fn new(app: AppHandle, base_url: BaseUrlSlot) -> Self {
        Self { app, base_url }
    }

    /// 读取当前已就绪的宿主地址；未就绪时返回明确错误，不拿空值或旧值建窗口。
    fn ready_base_url(&self) -> Result<String, String> {
        self.base_url
            .lock()
            .map_err(|_| "宿主地址状态锁异常".to_string())?
            .clone()
            .ok_or_else(|| "宿主仍在启动中，请稍候".to_string())
    }

    /// 在主线程上跑一段窗口操作并等结果。
    async fn on_main<T, F>(&self, op: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&AppHandle) -> Result<T, String> + Send + 'static,
    {
        run_on_main(&self.app, op).await
    }

    /// 建一个自绘无边框窗口（主窗口与副窗口共用）。
    fn build_window(
        app: &AppHandle,
        label: &str,
        title: &str,
        url: tauri::Url,
        size: (f64, f64),
        min_size: (f64, f64),
        base_url_slot: BaseUrlSlot,
    ) -> Result<(), String> {
        let builder = WebviewWindowBuilder::new(app, label, WebviewUrl::External(url))
            .title(title)
            .inner_size(size.0, size.1)
            .min_inner_size(min_size.0, min_size.1)
            // 所有平台统一无边框自绘（与主窗口一致）。
            .decorations(false)
            // 禁止鼠标侧键/历史回退把窗口带回旧页面或外来地址。
            .on_navigation(make_navigation_guard(base_url_slot, false));
        // 显式给窗口设置任务栏/Alt-Tab 图标：与界面内部品牌标识 IrisMark 完全一致的虹膜图标。
        let builder = match app_window_icon() {
            Some(icon) => builder.icon(icon).map_err(|error| error.to_string())?,
            None => builder,
        };
        builder
            .build()
            .map(|_| ())
            .map_err(|error| format!("创建窗口 {label} 失败：{error}"))
    }
}

#[async_trait::async_trait]
impl WindowManager for TauriWindowManager {
    async fn open_or_focus(&self, target: &SessionRef) -> Result<OpenOutcome, String> {
        let base_url = self.ready_base_url()?;
        let base_url_slot_for_build = Arc::clone(&self.base_url);
        let label = target.label();
        let title = target.title();
        let url = conversation_window_url(&base_url, &label, target);
        self.on_main(move |app| {
            if let Some(window) = app.get_webview_window(&label) {
                window
                    .set_focus()
                    .map_err(|error| format!("聚焦窗口 {label} 失败：{error}"))?;
                return Ok(OpenOutcome {
                    label,
                    created: false,
                });
            }
            let parsed =
                tauri::Url::parse(&url).map_err(|error| format!("窗口地址非法：{error}"))?;
            Self::build_window(
                app,
                &label,
                &title,
                parsed,
                SESSION_WINDOW_SIZE,
                SESSION_WINDOW_MIN_SIZE,
                base_url_slot_for_build,
            )?;
            Ok(OpenOutcome {
                label,
                created: true,
            })
        })
        .await
    }

    async fn focus(&self, label: &str, open: Option<&SessionRef>) -> Result<(), String> {
        let label = label.to_string();
        let base_url_slot = Arc::clone(&self.base_url);
        let base_url_slot_for_build = Arc::clone(&base_url_slot);
        let open = open.cloned();
        self.on_main(move |app| {
            if let Some(window) = app.get_webview_window(&label) {
                window
                    .set_focus()
                    .map_err(|error| format!("聚焦窗口 {label} 失败：{error}"))?;
                return Ok(());
            }
            // 目标窗口不在且是主窗口：重建主窗口（可带要打开的会话）。
            if label == MAIN_WINDOW_LABEL {
                let base_url = base_url_slot
                    .lock()
                    .map_err(|_| "宿主地址状态锁异常".to_string())?
                    .clone()
                    .ok_or_else(|| "宿主仍在启动中，请稍候".to_string())?;
                let url = match &open {
                    Some(target) => conversation_window_url(&base_url, &target.label(), target),
                    None => base_url,
                };
                let parsed =
                    tauri::Url::parse(&url).map_err(|error| format!("主窗口地址非法：{error}"))?;
                return Self::build_window(
                    app,
                    MAIN_WINDOW_LABEL,
                    "Iris",
                    parsed,
                    MAIN_WINDOW_SIZE,
                    MAIN_WINDOW_MIN_SIZE,
                    base_url_slot_for_build,
                );
            }
            Err(format!("窗口不存在：{label}"))
        })
        .await
    }

    async fn close(&self, label: &str) -> Result<bool, String> {
        let label = label.to_string();
        self.on_main(move |app| {
            let Some(window) = app.get_webview_window(&label) else {
                return Ok(false);
            };
            window
                .close()
                .map_err(|error| format!("关闭窗口 {label} 失败：{error}"))?;
            Ok(true)
        })
        .await
    }

    async fn list(&self) -> Vec<WindowInfo> {
        let windows = self
            .on_main(move |app| Ok(app.webview_windows().into_values().collect::<Vec<_>>()))
            .await
            .unwrap_or_default();
        let mut out: Vec<WindowInfo> = Vec::new();
        for window in windows {
            if let Ok(url) = window.url()
                && let Some(info) = session_ref_from_url(&url)
            {
                // 统一按会话身份算 label，避免 URL 参数被前端改写导致不一致。
                let label = window_label(&info.agent_ref, &info.context_id);
                out.push(WindowInfo { label, ..info });
            }
        }
        out
    }

    async fn is_open(&self, label: &str) -> bool {
        let label = label.to_string();
        self.on_main(move |app| Ok(app.get_webview_window(&label).is_some()))
            .await
            .unwrap_or(false)
    }
}

/// 桌面壳的启动参数（环境变量覆盖，便于调试）。
struct DesktopOptions {
    /// 宿主监听地址；默认 `127.0.0.1:0`（随机空闲端口，避免与已运行的实例冲突）。
    listen: String,
    /// 前端构建产物目录。
    dist: std::path::PathBuf,
}

impl DesktopOptions {
    fn from_env() -> Self {
        Self {
            listen: std::env::var("IRIS_APP__LISTEN")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "127.0.0.1:0".to_string()),
            dist: std::env::var("IRIS_APP__DIST")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| default_dist()),
        }
    }
}

/// 前端产物目录：
/// - 安装包（deb / rpm）里 Tauri 把它放在 `<前缀>/lib/Iris/dist`；
/// - 直接跑仓库里的二进制时是 `iris-app/dist`。
///
/// 先看可执行文件旁边与 `<前缀>/lib/Iris/`，都找不到才退回仓库相对路径。
fn default_dist() -> std::path::PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for candidate in [
            dir.join("dist"),
            dir.join("../lib/Iris/dist"),
            dir.join("../lib/iris-app/dist"),
            dir.join("../share/Iris/dist"),
        ] {
            if candidate.join("index.html").is_file() {
                return candidate;
            }
        }
    }
    std::path::PathBuf::from("iris-app/dist")
}

/// Linux 输入法自配置：Nix devShell / 直接运行二进制时 GTK 默认 immodule 目录里没有 `im-ibus.so`，
/// 且 Wayland 下宿主 ibus-daemon 只在 `~/.config/ibus/bus/` 写地址文件、不写 X11 `_IBUS_ADDRESS` 根属性，
/// 不补这几个环境变量中文输入法会完全没反应。只在用户未显式设 `GTK_IM_MODULE` 且本机确有 ibus-daemon 时设置。
// SAFETY: 仅在 main 最开头、任何工作线程与 GTK 初始化之前调用，此时环境变量无并发访问。
#[cfg(target_os = "linux")]
fn set_env(k: &str, v: impl AsRef<std::ffi::OsStr>) {
    unsafe { std::env::set_var(k, v) }
}

#[cfg(target_os = "linux")]
fn setup_linux_ime() {
    if std::env::var_os("GTK_IM_MODULE").is_some()
        || std::env::var_os("IRIS_APP_DISABLE_IME_AUTO").is_some()
    {
        return;
    }
    // 确认本机确有 ibus-daemon 在跑，避免在非 IBus 环境硬开 ibus。
    let mut daemon_pid = None;
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid_str) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if pid_str.chars().all(|c| c.is_ascii_digit())
                && std::fs::read_to_string(entry.path().join("comm"))
                    .ok()
                    .as_deref()
                    == Some("ibus-daemon\n")
            {
                daemon_pid = pid_str.parse::<u32>().ok();
                break;
            }
        }
    }
    let Some(pid) = daemon_pid else {
        return;
    };

    if std::env::var_os("IBUS_ADDRESS").is_none()
        && let Some(home) = std::env::var_os("HOME")
    {
        let bus_dir = std::path::PathBuf::from(home).join(".config/ibus/bus");
        if let Ok(entries) = std::fs::read_dir(bus_dir) {
            for path in entries.flatten().map(|e| e.path()).filter(|p| p.is_file()) {
                if let Ok(text) = std::fs::read_to_string(path) {
                    let addr = text.lines().find_map(|l| l.strip_prefix("IBUS_ADDRESS="));
                    let file_pid = text
                        .lines()
                        .find_map(|l| l.strip_prefix("IBUS_DAEMON_PID="))
                        .and_then(|s| s.trim().parse::<u32>().ok());
                    if let Some(addr) = addr.filter(|a| !a.trim().is_empty())
                        && (file_pid.is_none() || file_pid == Some(pid))
                    {
                        set_env("IBUS_ADDRESS", addr.trim());
                        if file_pid == Some(pid) {
                            set_env("IBUS_DAEMON_PID", pid.to_string());
                        }
                        break;
                    }
                }
            }
        }
    }

    // GTK 找不到 ibus 模块文件时，在 nix store 里找 im-ibus.so 并写一份单模块 cache 指给 GTK。
    if std::env::var_os("GTK_IM_MODULE_FILE").is_none()
        && let Ok(entries) = std::fs::read_dir("/nix/store")
    {
        let mut candidates: Vec<std::path::PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter_map(|p| {
                let name = p.file_name()?.to_str()?.to_string();
                if name.contains("-ibus-") && !name.ends_with(".drv") {
                    let so = p.join("lib/gtk-3.0/3.0.0/immodules/im-ibus.so");
                    return so.is_file().then_some(so);
                }
                None
            })
            .collect();
        candidates.sort();
        if let Some(so) = candidates.last() {
            let cache_path = iris_app::config::data_dir().join("immodules-ibus.cache");
            if let Some(parent) = cache_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let content = format!(
                "# GTK+ Input Method Modules file\n\"{}\" \n\"ibus\" \"IBus (Intelligent Input Bus)\" \"ibus\" \"\" \"ja:ko:zh:*\" \n\n",
                so.display()
            );
            if std::fs::write(&cache_path, content).is_ok() {
                set_env("GTK_IM_MODULE_FILE", cache_path);
            }
        }
    }

    set_env("GTK_IM_MODULE", "ibus");
    if std::env::var_os("XMODIFIERS").is_none() {
        set_env("XMODIFIERS", "@im=ibus");
    }
}

#[cfg(not(target_os = "linux"))]
fn setup_linux_ime() {}

/// 优先走 X11 后端（XWayland）。
///
/// WebKitGTK 2.54 在 GNOME Wayland 的分数缩放（1.5x）下会把视口尺寸算成非法值
/// （实测 innerWidth=-108288、devicePixelRatio=-0.0208），页面被挤成一条窄列。
/// 走 XWayland 时一切正常；只在用户没显式设置 `GDK_BACKEND`、并且当前会话
/// 真的有 X11 显示时才替它设 x11（没有 XWayland 就保持 Wayland 原状）。
fn prefer_x11_backend() {
    if std::env::var_os("GDK_BACKEND").is_some() {
        return;
    }
    let has_x11 = std::env::var("DISPLAY")
        .ok()
        .is_some_and(|value| !value.trim().is_empty());
    if has_x11 {
        // SAFETY: main 一开始、任何 GTK 初始化之前调用，没有并发访问。
        unsafe {
            std::env::set_var("GDK_BACKEND", "x11");
        }
    }
}

/// 应用窗口运行时图标：读取由 `scripts/build-brand-assets.py` 与 `IrisMark` 同步生成的 PNG。
/// 主窗口/副窗口的导航白名单：只允许当前宿主回环地址；初始 `data:` 启动页只放行一次，
/// 之后鼠标侧键后退/前进、历史回退或脚本跳回 `data:` 一律拒绝。
///
/// `about:` 也放行：WebKitGTK / WebView2 的 `srcdoc` iframe 文档导航就是 `about:srcdoc`，
/// 拦截它会导致 `render_ui` 沙箱卡片全部空白（卡片 iframe 无法加载，桥接脚本不上报高度）。
/// `about:` 没有网络来源，不会把人带回旧页面或外来地址，安全上等同于当前文档的
/// 空源沙箱子树。
fn make_navigation_guard(
    base_url_slot: BaseUrlSlot,
    allow_initial_data: bool,
) -> impl Fn(&tauri::Url) -> bool + Send + 'static {
    let allow_data_once = std::sync::atomic::AtomicBool::new(allow_initial_data);
    move |url: &tauri::Url| {
        if url.scheme() == "about" {
            return true;
        }
        if url.scheme() == "data" {
            return allow_data_once.swap(false, std::sync::atomic::Ordering::SeqCst)
                && url.path().starts_with("text/html");
        }
        let Some(base) = base_url_slot.lock().ok().and_then(|g| g.clone()) else {
            return false;
        };
        let Ok(expected) = tauri::Url::parse(&base) else {
            return false;
        };
        (url.scheme() == "http" || url.scheme() == "https")
            && url.host_str() == expected.host_str()
            && url.port_or_known_default() == expected.port_or_known_default()
    }
}

fn app_window_icon() -> Option<tauri::image::Image<'static>> {
    tauri::image::Image::from_bytes(include_bytes!("../icons/icon.png")).ok()
}

/// 在指定 AppHandle 的主线程上执行闭包并异步等待结果。
async fn run_on_main<T, F>(app: &AppHandle, op: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&AppHandle) -> Result<T, String> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let _ = tx.send(op(&handle));
    })
    .map_err(|error| format!("调度主线程失败：{error}"))?;
    rx.await
        .map_err(|_| "主线程窗口操作未返回结果".to_string())?
}

/// 追加一行带 UNIX 秒时间戳的日志；换行压平成单行，避免错误栈把日志撑散。
fn append_startup_log(log_path: &Path, message: &str) {
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let line = format!("[{secs}] {}\n", message.replace(['\n', '\r'], " "));
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// 每次启动先把 `startup.log` 截断清空，避免多次启动后无限增长。
fn reset_startup_log(log_path: &Path) {
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(log_path);
    append_startup_log(log_path, "桌面壳启动：startup.log 已清空并重新初始化");
}

/// HTML 文本转义，防止错误文本中的标签或脚本被当成页面内容执行。
fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// 内嵌启动状态页：纯内联 CSS、系统字体、无网络依赖；`data-tauri-drag-region` 支持无边框窗口拖拽。
fn status_page_html(heading: &str, detail: &str, hint: &str, spinning: bool) -> String {
    let spinner = if spinning {
        "<div class=\"spinner\"></div>"
    } else {
        "<div class=\"mark\">!</div>"
    };
    format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Iris</title>\
<style>\
:root{{color-scheme:light dark}}\
*{{box-sizing:border-box}}\
html,body{{margin:0;height:100%;font-family:-apple-system,BlinkMacSystemFont,\"Segoe UI\",\"Microsoft YaHei\",sans-serif;background:#f6f7f9;color:#1f2328;user-select:none}}\
body{{display:grid;place-items:center}}\
.card{{max-width:620px;padding:36px 40px;text-align:center}}\
.spinner{{width:34px;height:34px;margin:0 auto 22px;border:3px solid rgba(110,118,129,.22);border-top-color:#4f46e5;border-radius:50%;animation:spin 0.9s linear infinite}}\
.mark{{width:34px;height:34px;margin:0 auto 20px;border-radius:50%;background:#dc2626;color:#fff;font-size:22px;font-weight:700;line-height:34px}}\
h1{{margin:0 0 12px;font-size:20px;font-weight:600;letter-spacing:.02em}}\
.detail{{margin:0 0 14px;font-size:14px;line-height:1.7;color:#4b5563;word-break:break-word;white-space:pre-wrap;max-height:220px;overflow:auto;user-select:text}}\
.hint{{margin:0;font-size:12px;line-height:1.6;color:#8a94a6;word-break:break-all;user-select:text}}\
@keyframes spin{{to{{transform:rotate(360deg)}}}}\
@media(prefers-color-scheme:dark){{html,body{{background:#16181d;color:#e6e8eb}}.detail{{color:#b6bcc8}}.hint{{color:#7d8590}}}}\
</style></head>\
<body data-tauri-drag-region><main class=\"card\">{spinner}<h1>{}</h1><p class=\"detail\">{}</p><p class=\"hint\">{}</p></main></body></html>",
        escape_html(heading),
        escape_html(detail),
        escape_html(hint),
    )
}

/// 把内嵌 HTML 编码成 base64 data URL：不依赖外部文件或协议注册，Wry 全平台可直接加载。
fn startup_data_url(html: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(html.as_bytes());
    format!("data:text/html;charset=utf-8;base64,{encoded}")
}

/// 用完整 HTML 替换主窗口当前文档；通过 serde_json 序列化成 JS 字符串字面量，免手工转义。
fn render_status_html(window: &WebviewWindow, html: &str) -> Result<(), String> {
    let literal =
        serde_json::to_string(html).map_err(|error| format!("序列化启动页 HTML 失败：{error}"))?;
    window
        .eval(format!(
            "document.open();document.write({literal});document.close();"
        ))
        .map_err(|error| format!("更新主窗口启动状态页失败：{error}"))
}

/// 在主窗口展示宿主启动失败页（含具体错误与 `startup.log` 路径），同时写日志。
/// 启动失败原因落盘：Windows release 隐藏控制台时可直接查看数据目录里的 startup-error.log。
fn write_startup_error(message: &str) {
    let dir = iris_app::config::data_dir();
    if std::fs::create_dir_all(&dir).is_ok() {
        let _ = std::fs::write(dir.join("startup-error.log"), format!("{message}\n"));
    }
}

async fn show_main_failure(app: &AppHandle, log_path: &Path, error: &str) {
    write_startup_error(error);
    let hint = format!("日志文件：{}（可关闭窗口退出应用）", log_path.display());
    let html = status_page_html("宿主启动失败", error, &hint, false);
    let result = run_on_main(app, move |app| {
        let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) else {
            return Ok(false);
        };
        render_status_html(&window, &html)?;
        Ok(true)
    })
    .await;
    match result {
        Ok(true) => append_startup_log(log_path, "主窗口已展示宿主启动失败页面"),
        Ok(false) => append_startup_log(log_path, "主窗口已不存在，跳过失败页面展示"),
        Err(show_error) => {
            append_startup_log(log_path, &format!("展示宿主启动失败页失败：{show_error}"))
        }
    }
}

/// 构造原生浏览器可执行文件选择器（复用 Tauri 官方 dialog 插件，异步 oneshot 等待用户选择，不占线程）。
fn make_file_picker(
    app_slot: Arc<std::sync::OnceLock<AppHandle>>,
) -> Arc<iris_app::browser::FilePickerHook> {
    Arc::new(move || {
        let app = app_slot.get().cloned();
        Box::pin(async move {
            let app = app?;
            let (tx, rx) = tokio::sync::oneshot::channel();
            app.dialog()
                .file()
                .add_filter("可执行文件", &["exe"])
                .pick_file(move |picked| {
                    let _ = tx.send(picked);
                });
            let picked = rx.await.ok().flatten()?;
            picked.into_path().ok().map(|p| p.to_string_lossy().into_owned())
        })
    })
}

fn main() {
    prefer_x11_backend();
    setup_linux_ime();
    let options = DesktopOptions::from_env();

    // 与 HostOptions 实际传给宿主的 data_dir 保持同一个路径，确保 startup.log 一定落在宿主数据目录。
    let data_dir: PathBuf = iris_app::config::data_dir();
    let _ = std::fs::create_dir_all(&data_dir);
    let data_dir = std::fs::canonicalize(&data_dir).unwrap_or(data_dir);
    let log_path = data_dir.join("startup.log");
    reset_startup_log(&log_path);
    let _ = std::fs::remove_file(data_dir.join("startup-error.log"));
    append_startup_log(
        &log_path,
        &format!("main 入口：桌面壳进程启动，数据目录 {}", data_dir.display()),
    );

    let shutdown = core::Cancel::new();
    let base_url_slot: BaseUrlSlot = Arc::new(Mutex::new(None));
    // 窗口管理器槽：先建槽交给宿主，setup 里拿到 AppHandle 后立刻填入实现。
    let window_manager_slot: WindowManagerSlot = Arc::new(OnceLock::new());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("建立 tokio 运行时失败");
    let supervisor_handle = runtime.handle().clone();
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<HostStartupEvent>();

    // 宿主在后台多线程 tokio 运行时里跑；端口绑定并准备 serve 时触发 on_ready。
    // 返回值只通过通道发给监督任务，绝不在这里或主线程 exit(1) 自杀。
    let host_shutdown = shutdown.clone();
    let slot = Arc::clone(&base_url_slot);
    let manager_slot = Arc::clone(&window_manager_slot);
    let host_log_path = log_path.clone();
    let host_data_dir = data_dir.clone();
    let picker_app_slot: Arc<std::sync::OnceLock<AppHandle>> = Arc::new(std::sync::OnceLock::new());
    let picker_slot_for_host = Arc::clone(&picker_app_slot);
    let picker_slot_for_setup = Arc::clone(&picker_app_slot);
    let host = runtime.spawn(async move {
        append_startup_log(&host_log_path, "宿主后台任务开始调用 host::run");
        let ready_log_path = host_log_path.clone();
        let ready_event_tx = event_tx.clone();
        let outcome = iris_app::host::run(
            HostOptions {
                listen: options.listen,
                dist: options.dist,
                data_dir: Some(host_data_dir),
                peer_listen: None,
                allow_mdns: true,
                window_manager: Some(manager_slot),
                browser_file_picker: Some(make_file_picker(picker_slot_for_host)),
            },
            move |ready: RunningHost| {
                append_startup_log(
                    &ready_log_path,
                    &format!("on_ready 回调触发，宿主地址 {}", ready.base_url),
                );
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(ready.base_url.clone());
                }
                let _ = ready_event_tx.send(HostStartupEvent::Ready(ready.base_url));
            },
            host_shutdown,
        )
        .await;
        match outcome {
            Ok(()) => {
                append_startup_log(&host_log_path, "host::run 正常返回 Ok");
                let _ = event_tx.send(HostStartupEvent::Finished(Ok(())));
            }
            Err(error) => {
                append_startup_log(
                    &host_log_path,
                    &format!("host::run 返回 Err（宿主提前失败）：{error}"),
                );
                let _ = event_tx.send(HostStartupEvent::Finished(Err(error.to_string())));
            }
        }
    });

    let setup_base_url_slot = Arc::clone(&base_url_slot);
    let setup_slot = Arc::clone(&window_manager_slot);
    let setup_log_path = log_path.clone();
    let supervisor_shutdown = shutdown.clone();
    let app = match tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(move |app| {
            let _ = picker_slot_for_setup.set(app.handle().clone());
            // 先注入窗口管理器：base_url 共享槽在 on_ready 时已写入，副窗口调用时读取最新值。
            let setup_main_nav_slot = Arc::clone(&setup_base_url_slot);
            let manager: Arc<dyn WindowManager> = Arc::new(TauriWindowManager::new(
                app.handle().clone(),
                setup_base_url_slot,
            ));
            let _ = setup_slot.set(manager);

            // 第一时间创建主窗口并展示本地启动等待页，不等宿主完成装配。
            let startup_html = status_page_html(
                "Iris 正在启动宿主…",
                "正在初始化本地推理与数据服务，请稍候",
                &format!("启动日志：{}", setup_log_path.display()),
                true,
            );
            let startup_url = tauri::Url::parse(&startup_data_url(&startup_html))?;
            let main_nav_slot = Arc::clone(&setup_main_nav_slot);
            let builder = WebviewWindowBuilder::new(
                app,
                MAIN_WINDOW_LABEL,
                WebviewUrl::External(startup_url),
            )
            .on_navigation(make_navigation_guard(main_nav_slot, true))
            .title("Iris - 正在启动")
            .inner_size(MAIN_WINDOW_SIZE.0, MAIN_WINDOW_SIZE.1)
            .min_inner_size(MAIN_WINDOW_MIN_SIZE.0, MAIN_WINDOW_MIN_SIZE.1)
            // 所有平台都不用原生窗体边框与原生标题栏：边框、拖拽区与窗口按钮全部由前端自绘。
            // 不开 transparent：WebKitGTK 在透明窗口 + backdrop-filter 下会出现顶部白条与视口错位。
            .decorations(false);
            let builder = match app_window_icon() {
                Some(icon) => builder.icon(icon)?,
                None => builder,
            };
            match builder.build() {
                Ok(_) => append_startup_log(&setup_log_path, "主窗口创建完成，已加载本地启动等待页"),
                Err(error) => {
                    append_startup_log(
                        &setup_log_path,
                        &format!("主窗口创建失败：{error}"),
                    );
                    return Err(error.into());
                }
            }

            // 监督任务：监听就绪、提前失败与 60 秒慢启动提示；所有分支都不杀进程。
            let app_handle = app.handle().clone();
            let supervisor_log = setup_log_path.clone();
            supervisor_handle.spawn(async move {
                let mut slow_notified = false;
                let slow_timer = tokio::time::sleep(Duration::from_secs(HOST_SLOW_HINT_SECS));
                tokio::pin!(slow_timer);
                loop {
                    tokio::select! {
                        maybe_event = event_rx.recv() => {
                            match maybe_event {
                                Some(HostStartupEvent::Ready(base_url)) => {
                                    let nav_url = base_url.clone();
                                    let result = run_on_main(&app_handle, move |app| {
                                        let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) else {
                                            return Ok(false);
                                        };
                                        let parsed = tauri::Url::parse(&nav_url)
                                            .map_err(|e| format!("宿主地址无法解析为 URL：{e}"))?;
                                        // 用 location.replace 替换当前启动页历史条目：鼠标侧键后退无历史可退，不会退回启动页。
                                        let _ = window.set_title("Iris");
                                        let _ = &parsed;
                                        let js_url = serde_json::to_string(&nav_url)
                                            .map_err(|e| format!("序列化导航地址失败：{e}"))?;
                                        if window.eval(format!("window.location.replace({js_url});")).is_err() {
                                            window.navigate(parsed)
                                                .map_err(|e| format!("主窗口跳转宿主页面失败：{e}"))?;
                                        }
                                        Ok(true)
                                    }).await;
                                    match result {
                                        Ok(true) => {
                                            append_startup_log(&supervisor_log, &format!("主窗口导航到宿主页面完成（{base_url}），窗口标题：Iris"));
                                        }
                                        Ok(false) => {
                                            append_startup_log(&supervisor_log, "宿主就绪时主窗口已关闭，跳过导航");
                                        }
                                        Err(error) => {
                                            append_startup_log(&supervisor_log, &format!("主窗口导航失败：{error}"));
                                        }
                                    }
                                    break;
                                }
                                Some(HostStartupEvent::Finished(Ok(()))) => {
                                    if !supervisor_shutdown.is_cancelled() {
                                        show_main_failure(&app_handle, &supervisor_log, "宿主后台服务在就绪前提前结束，未返回具体错误").await;
                                    }
                                    break;
                                }
                                Some(HostStartupEvent::Finished(Err(error))) => {
                                    if !supervisor_shutdown.is_cancelled() {
                                        show_main_failure(&app_handle, &supervisor_log, &error).await;
                                    }
                                    break;
                                }
                                None => {
                                    if !supervisor_shutdown.is_cancelled() {
                                        show_main_failure(&app_handle, &supervisor_log, "宿主后台任务异常退出，未发送就绪或失败结果").await;
                                    }
                                    break;
                                }
                            }
                        }
                        _ = &mut slow_timer, if !slow_notified => {
                            slow_notified = true;
                            append_startup_log(&supervisor_log, "超过 60 秒宿主仍未就绪也未报错，主窗口更新慢启动提示并继续等待");
                            let html = status_page_html(
                                "宿主启动较慢，仍在等待…",
                                "宿主仍在初始化，窗口会保持打开并继续等待；您也可以直接关闭窗口退出。",
                                &format!("日志文件：{}", supervisor_log.display()),
                                true,
                            );
                            let result = run_on_main(&app_handle, move |app| {
                                let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) else {
                                    return Ok(false);
                                };
                                render_status_html(&window, &html)?;
                                Ok(true)
                            }).await;
                            if let Err(error) = result {
                                append_startup_log(&supervisor_log, &format!("更新慢启动提示失败：{error}"));
                            }
                        }
                    }
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
    {
        Ok(app) => app,
        Err(error) => {
            append_startup_log(&log_path, &format!("建立 Tauri 应用失败：{error}"));
            return;
        }
    };

    let exit_shutdown = shutdown.clone();
    app.run(move |handle, event| match event {
        // 窗口只作视图：还有窗口存活时用户关掉某个窗口（含主窗口）继续运行；
        // 最后一个窗口关闭或显式退出（code 非空）时停宿主，Tauri 自行走退出流程。
        RunEvent::ExitRequested { code, api, .. } => {
            if code.is_none() && !handle.webview_windows().is_empty() {
                api.prevent_exit();
            } else {
                exit_shutdown.cancel();
            }
        }
        RunEvent::WindowEvent {
            event: WindowEvent::Destroyed,
            ..
        } => {
            // 最后一个窗口被关掉（包括宿主仍在启动/已失败时关主窗口）：兜底取消宿主。
            if handle.webview_windows().is_empty() {
                exit_shutdown.cancel();
            }
        }
        RunEvent::Exit => {
            exit_shutdown.cancel();
        }
        _ => {}
    });

    // 窗口退出后停宿主并限时收尾；即使宿主卡在不可中断步骤，shutdown_timeout 到点也直接返回，
    // main 返回即结束进程，不残留后台僵尸进程。
    append_startup_log(&log_path, "Tauri 事件循环结束，开始收尾宿主任务");
    shutdown.cancel();
    runtime.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(10), host).await;
    });
    runtime.shutdown_timeout(Duration::from_secs(3));
    append_startup_log(&log_path, "桌面壳进程正常结束");
}

#[cfg(test)]
mod nav_guard_tests {
    use super::*;

    #[test]
    fn 导航白名单放行_srcdoc_about_且外部与重复_data_拒绝() {
        let slot: BaseUrlSlot = Arc::new(Mutex::new(Some("http://127.0.0.1:37141".to_string())));
        let guard = make_navigation_guard(slot, true);

        assert!(guard(&tauri::Url::parse("about:srcdoc").unwrap()));
        assert!(guard(&tauri::Url::parse("about:blank").unwrap()));
        assert!(guard(&tauri::Url::parse("http://127.0.0.1:37141/").unwrap()));
        assert!(!guard(&tauri::Url::parse("http://127.0.0.1:9999/").unwrap()));
        assert!(!guard(&tauri::Url::parse("https://evil.example/").unwrap()));
        assert!(guard(&tauri::Url::parse("data:text/html,%3Ch1%3Eboot%3C/h1%3E").unwrap()));
        assert!(!guard(&tauri::Url::parse("data:text/html,%3Ch1%3Eboot%3C/h1%3E").unwrap()));
    }
}
