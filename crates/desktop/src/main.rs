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
    let options = DesktopOptions::from_env();
    let shutdown = core::Cancel::new();
    let base_url_slot: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));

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
                    *guard = Some(ready.base_url);
                }
            },
            host_shutdown,
        )
        .await;
        if let Err(error) = outcome {
            eprintln!("iris-app：宿主启动失败：{error}");
            result = Err(error.to_string());
        }
        result
    });

    // 等宿主给出地址（最多 20 秒）；拿不到就退出，不留一个空白窗口。
    let base_url = wait_for_base_url(&base_url_slot);

    let Some(base_url) = base_url else {
        eprintln!("iris-app：等不到宿主地址，退出");
        shutdown.cancel();
        std::process::exit(1);
    };

    let url = tauri::Url::parse(&base_url).expect("宿主地址无法解析为 URL");
    let app = tauri::Builder::default()
        .setup(move |app| {
            let builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url.clone()))
                .title("Iris")
                .inner_size(1180.0, 820.0)
                .min_inner_size(720.0, 520.0);
            // macOS 保留系统红绿灯（透明标题栏叠在内容上），顶栏左侧留出位置；
            // Linux / Windows 去掉原生标题栏，顶栏自己画拖拽区与窗口按钮。
            #[cfg(target_os = "macos")]
            let builder = builder
                .title_bar_style(tauri::TitleBarStyle::Overlay)
                .hidden_title(true);
            #[cfg(not(target_os = "macos"))]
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

/// 轮询宿主给出的地址；`on_ready` 在宿主路由就绪后才会被调用。
fn wait_for_base_url(slot: &Arc<std::sync::Mutex<Option<String>>>) -> Option<String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if let Ok(guard) = slot.lock()
            && let Some(url) = guard.clone()
        {
            return Some(url);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
