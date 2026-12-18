//! 主题：把设置里的主题选择应用到 GPUI Kit 的全局 Theme。

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, Window};

use crate::settings::ThemeChoice;

/// 按设置切换 GPUI Kit 主题（亮/暗/跟随系统）。
pub fn apply_theme(choice: ThemeChoice, window: Option<&mut Window>, cx: &mut App) {
    match choice {
        ThemeChoice::Light => Theme::change(ThemeMode::Light, window, cx),
        ThemeChoice::Dark => Theme::change(ThemeMode::Dark, window, cx),
        ThemeChoice::System => Theme::sync_system_appearance(window, cx),
    }
    Theme::sync_scrollbar_appearance(cx);
}

/// 主题选择在设置单选组里的下标。
pub fn theme_index(choice: ThemeChoice) -> usize {
    match choice {
        ThemeChoice::System => 0,
        ThemeChoice::Light => 1,
        ThemeChoice::Dark => 2,
    }
}

/// 从设置单选组下标得到主题选择。
pub fn theme_from_index(index: usize) -> ThemeChoice {
    match index {
        1 => ThemeChoice::Light,
        2 => ThemeChoice::Dark,
        _ => ThemeChoice::System,
    }
}
