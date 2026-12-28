#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]
//! iris-app：iris-app 的桌面壳。
//!
//! 宿主（infer / khala / boxes / skill + `/api/*`）在同一个进程的 tokio 运行时
//! 里起在回环随机端口，Tauri 窗口直接打开这个地址。没有任何 Tauri 命令或
//! 插件：前端就是普通的 web 应用，与浏览器里打开同一个页面完全一致。

use std::sync::Arc;

use tauri::{RunEvent, WebviewUrl, WebviewWindowBuilder};

use iris_app::host::{HostOptions, RunningHost};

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
    if std::env::var_os("GTK_IM_MODULE").is_some() || std::env::var_os("IRIS_APP_DISABLE_IME_AUTO").is_some() {
        return;
    }
    // 确认本机确有 ibus-daemon 在跑，避免在非 IBus 环境硬开 ibus。
    let mut daemon_pid = None;
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid_str) = entry.file_name().to_str().map(str::to_string) else { continue };
            if pid_str.chars().all(|c| c.is_ascii_digit())
                && std::fs::read_to_string(entry.path().join("comm")).ok().as_deref()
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

    if std::env::var_os("IBUS_ADDRESS").is_none() {
        if let Some(home) = std::env::var_os("HOME") {
            let bus_dir = std::path::PathBuf::from(home).join(".config/ibus/bus");
            if let Ok(entries) = std::fs::read_dir(bus_dir) {
                for path in entries.flatten().map(|e| e.path()).filter(|p| p.is_file()) {
                    if let Ok(text) = std::fs::read_to_string(path) {
                        let addr = text.lines().find_map(|l| l.strip_prefix("IBUS_ADDRESS="));
                        let file_pid = text.lines().find_map(|l| l.strip_prefix("IBUS_DAEMON_PID=")).and_then(|s| s.trim().parse::<u32>().ok());
                        if let Some(addr) = addr.filter(|a| !a.trim().is_empty()) {
                            if file_pid.is_none() || file_pid == Some(pid) {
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
        }
    }

    // GTK 找不到 ibus 模块文件时，在 nix store 里找 im-ibus.so 并写一份单模块 cache 指给 GTK。
    if std::env::var_os("GTK_IM_MODULE_FILE").is_none() {
        if let Ok(entries) = std::fs::read_dir("/nix/store") {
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

fn main() {
    prefer_x11_backend();
    setup_linux_ime();
    let options = DesktopOptions::from_env();
    let shutdown = core::Cancel::new();
    let base_url_slot: StartupSlot = Arc::new(std::sync::Mutex::new(None));

    // 宿主在后台线程自己的 tokio 运行时里跑；端口一旦绑定就把 base_url 交出来。
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("建立 tokio 运行时失败");
    let host_shutdown = shutdown.clone();
    let slot = Arc::clone(&base_url_slot);
    let host = runtime.spawn(async move {
        let mut result = Ok(());
        let ready_slot = Arc::clone(&slot);
        let error_slot = Arc::clone(&slot);
        let outcome = iris_app::host::run(
            HostOptions {
                listen: options.listen,
                dist: options.dist,
                data_dir: None,
                peer_listen: None,
                allow_mdns: true,
            },
            move |ready: RunningHost| {
                if let Ok(mut guard) = ready_slot.lock() {
                    *guard = Some(Ok(ready.base_url));
                }
            },
            host_shutdown,
        )
        .await;
        if let Err(error) = outcome {
            eprintln!("iris-app：宿主启动失败：{error}");
            let message = error.to_string();
            if let Ok(mut guard) = error_slot.lock() {
                *guard = Some(Err(message.clone()));
            }
            result = Err(message);
        }
        result
    });

    // 等宿主给出地址或明确报错（最多 20 秒）；失败就退出，不留一个空白窗口。
    let base_url = match wait_for_base_url(&base_url_slot) {
        Ok(base_url) => base_url,
        Err(message) => {
            eprintln!("iris-app：{message}，退出");
            write_startup_error(&message);
            shutdown.cancel();
            std::process::exit(1);
        }
    };

    let url = tauri::Url::parse(&base_url).expect("宿主地址无法解析为 URL");
    let app = tauri::Builder::default()
        .setup(move |app| {
            let builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url.clone()))
                .title("Iris")
                .inner_size(1180.0, 820.0)
                .min_inner_size(720.0, 520.0);
            // 所有平台都不用原生窗体边框与原生标题栏：边框、拖拽区与窗口按钮全部由前端自绘。
            // 不开 transparent：WebKitGTK 在透明窗口 + backdrop-filter 下会出现顶部白条与视口错位；
            // 改为不透明窗口 + 自绘 1px 外框线（外角为直角），macOS 左上角红黄绿同样自绘。
            let builder = builder.decorations(false);
            builder.build()?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("建立 Tauri 应用失败");

    let exit_shutdown = shutdown.clone();
    app.run(move |_handle, event| {
        if matches!(event, RunEvent::Exit | RunEvent::ExitRequested { .. }) {
            exit_shutdown.cancel();
        }
    });

    // 窗口关了：停掉宿主，等后台任务收尾。
    shutdown.cancel();
    runtime.block_on(async {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), host).await;
    });
}

/// 启动阶段地址与错误的共享槽：宿主一失败就立刻唤醒主线程退出，不必白等 20 秒。
type StartupSlot = Arc<std::sync::Mutex<Option<Result<String, String>>>>;

/// 轮询宿主给出的地址；`on_ready` 在宿主路由就绪后才会被调用。
fn wait_for_base_url(slot: &StartupSlot) -> Result<String, String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if let Ok(guard) = slot.lock()
            && let Some(result) = guard.clone()
        {
            return result;
        }
        if std::time::Instant::now() >= deadline {
            return Err("等不到宿主地址（20 秒超时）".to_string());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Windows release 隐藏了控制台窗口，启动失败时把原因落盘到数据目录方便排查。
fn write_startup_error(message: &str) {
    let dir = iris_app::config::data_dir();
    if std::fs::create_dir_all(&dir).is_ok() {
        let _ = std::fs::write(dir.join("startup-error.log"), format!("{message}\n"));
    }
}
