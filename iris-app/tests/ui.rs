//! GPUI Kit 无头窗口下的界面冒烟测试：开应用壳并点导航切完五个视图。
//!
//! 不连真实后端：用空的远端配置，连接会在本地校验处失败，不影响界面渲染。

use std::path::PathBuf;

use gpui_kit::base::Root;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext as _, ElementId, TestAppContext, Window, px, size};

fn nav_id(key: &str) -> ElementId {
    // Sidebar 菜单把每个菜单项放在一个以菜单项 id 为前缀的命名子元素里。
    ElementId::NamedChild(
        std::sync::Arc::new(ElementId::Name(format!("nav-{key}").into())),
        "0".into(),
    )
}
use iris_app::app::{AppView, Section};
use iris_app::settings::{Profile, RemoteProfile, Settings, SettingsStore};

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("iris-app-ui-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[gpui_kit::test]
fn 应用壳可以打开并切换五个视图(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let dir = temp_dir();
    // SAFETY: 测试进程内单测串行执行，且目录用本次进程 id 隔离。
    unsafe {
        std::env::set_var("IRIS_APP_DATA_DIR", &dir);
    }
    let store = SettingsStore::new(dir.join("settings.json"));
    let mut settings = Settings::default();
    // 空的远端配置：不触 WSL 命令，连接立即在本地校验处报错。
    settings.profile = Profile::Remote {
        remote: RemoteProfile::default(),
    };

    let mut content = None;
    let window = cx.open_window(size(px(1280.0), px(800.0)), |window, cx| {
        let view = cx.new(|cx| AppView::new(window, cx, store.clone(), settings.clone()));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("window builder ran");

    cx.update_window(window.into(), |_, window: &mut Window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).section, Section::Chat);

        for (key, expected) in [
            ("agents", Section::Agents),
            ("khala", Section::Khala),
            ("boxes", Section::Boxes),
            ("settings", Section::Settings),
            ("chat", Section::Chat),
        ] {
            window.click(nav_id(key), cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).section, expected, "切到 {key} 失败");
        }
    })
    .expect("update window");

    let _ = std::fs::remove_dir_all(&dir);
}
