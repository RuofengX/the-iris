//! 界面共用的小构件：输入框构造、滚动区、表单字段、状态标签。

use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::label::Label;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, AppContext, Div, ElementId, Entity, FontWeight, IntoElement, ScrollHandle,
    SharedString, Window, div, px,
};

/// 新建单行输入框状态。
pub fn new_input<C: AppContext>(
    window: &mut Window,
    cx: &mut C,
    placeholder: &str,
    default: &str,
) -> Entity<InputState> {
    let placeholder: SharedString = placeholder.to_string().into();
    let default: SharedString = default.to_string().into();
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder)
            .default_value(default)
    })
}

/// 新建多行输入框状态（普通表单，不启用 Enter 提交）。
pub fn new_textarea<C: AppContext>(
    window: &mut Window,
    cx: &mut C,
    placeholder: &str,
    default: &str,
    rows: usize,
) -> Entity<TextareaState> {
    let placeholder: SharedString = placeholder.to_string().into();
    let default: SharedString = default.to_string().into();
    cx.new(|cx| {
        TextareaState::new(window, cx)
            .rows(rows)
            .placeholder(placeholder)
            .default_value(default)
    })
}

/// 统一的滚动区（GPUI 真滚动）。
pub fn scroll_area(
    id: &'static str,
    handle: &ScrollHandle,
    content: impl IntoElement,
) -> AnyElement {
    div()
        .id(ElementId::Name(SharedString::from(id)))
        .size_full()
        .min_h(px(0.0))
        .overflow_y_scroll()
        .track_scroll(handle)
        .child(content)
        .into_any_element()
}

/// 表单字段：标题 + 可选说明 + 控件。
pub fn field(
    label: &'static str,
    hint: Option<&'static str>,
    cx: &App,
    control: impl IntoElement,
) -> Div {
    let theme = cx.theme();
    v_flex()
        .gap(px(4.0))
        .child(
            Label::new(label)
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground),
        )
        .when_some(hint, |this, hint| {
            this.child(
                div()
                    .text_size(px(11.0))
                    .line_height(px(16.0))
                    .text_color(theme.muted_foreground)
                    .child(hint),
            )
        })
        .child(control)
}

/// 页面标题。
pub fn page_title(title: impl Into<SharedString>, cx: &App) -> Div {
    div().child(
        Label::new(title)
            .text_size(px(18.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(cx.theme().foreground),
    )
}

/// 区块小标题。
pub fn section_label(text: impl Into<SharedString>, cx: &App) -> Div {
    div().child(
        Label::new(text)
            .text_size(px(14.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(cx.theme().foreground),
    )
}

/// 弱化提示文本。
pub fn hint(text: impl Into<SharedString>, cx: &App) -> Div {
    let text: SharedString = text.into();
    div()
        .text_size(px(12.0))
        .line_height(px(18.0))
        .text_color(cx.theme().muted_foreground)
        .child(text)
}

/// 错误文本。
pub fn error_text(text: impl Into<SharedString>, cx: &App) -> Div {
    let text: SharedString = text.into();
    div()
        .text_size(px(12.0))
        .line_height(px(18.0))
        .text_color(cx.theme().danger)
        .child(text)
}

/// 标签颜色语义。
#[derive(Clone, Copy, Debug)]
pub enum TagTone {
    /// 默认。
    Secondary,
    /// 主要。
    Primary,
    /// 成功。
    Success,
    /// 警告。
    Warning,
    /// 危险。
    Danger,
    /// 信息。
    Info,
}

/// 小状态标签（Kit Tag）。
pub fn tag(text: impl Into<SharedString>, tone: TagTone) -> Tag {
    let tag = match tone {
        TagTone::Secondary => Tag::secondary(),
        TagTone::Primary => Tag::primary(),
        TagTone::Success => Tag::success(),
        TagTone::Warning => Tag::warning(),
        TagTone::Danger => Tag::danger(),
        TagTone::Info => Tag::info(),
    };
    tag.child(text.into())
}

/// 状态圆点 + 文本。
pub fn status_dot(ok: bool, label: &str, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    h_flex()
        .items_center()
        .gap(px(6.0))
        .child(div().w(px(8.0)).h(px(8.0)).rounded(px(999.0)).bg(if ok {
            theme.success
        } else {
            theme.danger
        }))
        .child(
            Label::new(label.to_string())
                .text_size(px(12.0))
                .text_color(theme.muted_foreground),
        )
}

/// 图标 + 文本的小按钮（标题栏右侧等）。
pub fn icon_label_button(
    id: impl Into<ElementId>,
    label: &'static str,
    icon: IconName,
) -> gpui_kit::component::button::Button {
    use gpui_kit::component::button::{Button, ButtonVariants as _};
    Button::new(id)
        .ghost()
        .small()
        .icon(Icon::new(icon))
        .label(label)
}

/// 把当前文本同步到输入框状态（用于表单选中项切换时回填）。
pub fn set_input_value<C: AppContext>(
    input: &Entity<InputState>,
    value: &str,
    window: &mut Window,
    cx: &mut C,
) {
    let value: SharedString = value.to_string().into();
    input.update(cx, |state, cx| state.set_value(value, window, cx));
}

/// 把当前文本同步到多行输入框状态。
pub fn set_textarea_value<C: AppContext>(
    input: &Entity<TextareaState>,
    value: &str,
    window: &mut Window,
    cx: &mut C,
) {
    let value: SharedString = value.to_string().into();
    input.update(cx, |state, cx| state.set_value(value, window, cx));
}

/// 读单行输入框的当前值。
pub fn input_value(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().to_string()
}

/// 读多行输入框的当前值。
pub fn textarea_value(input: &Entity<TextareaState>, cx: &App) -> String {
    input.read(cx).value().to_string()
}
