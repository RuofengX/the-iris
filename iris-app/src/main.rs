//! `iris-app`：Iris Windows 桌面智能体的可执行入口。
//!
//! 界面与后台逻辑在 `iris_app` 库里；这里只做 GPUI 启动。

#![windows_subsystem = "windows"]

use gpui_kit::component::TitleBar;
use gpui_kit::*;
use iris_app::app::AppView;
use iris_app::settings::SettingsStore;

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(|cx: &mut App| {
            gpui_kit::init(cx);
            let store = SettingsStore::default_location();
            let settings = store.load();
            iris_app::theme::apply_theme(settings.theme, None, cx);
            let bounds = Bounds::centered(None, size(px(1360.0), px(860.0)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(980.0), px(640.0))),
                app_id: Some("iris_app".to_string()),
                window_background: WindowBackgroundAppearance::Opaque,
                window_decorations: Some(WindowDecorations::Client),
                app_owns_titlebar_drag: true,
                titlebar: Some(TitleBar::title_bar_options()),
                ..Default::default()
            };
            let settings_store = store.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| AppView::new(window, cx, settings_store.clone(), settings.clone()))
            })
            .detach_and_log_err(cx);
        });
}
