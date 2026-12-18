//! 沙盒视图：多沙箱管理（新建/切换/删除）、工作目录浏览/文件编辑与 shell 命令
//! （经 boxes 对外 HTTP MCP 与管理接口）。

use gpui_kit::base::Disableable as _;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::ButtonVariant;
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::label::Label;
use gpui_kit::component::list::ListItem;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, ElementId, Entity, FontWeight, IntoElement, ScrollHandle, Window, div, px,
};

use crate::app::AppView;
use crate::format::truncate;
use crate::model::{BoxEntry, SandboxInfo};
use crate::ui::widgets;
use crate::worker::Command;

/// 沙盒视图状态。
pub struct BoxesState {
    /// 文件列表滚动区。
    pub entries_scroll: ScrollHandle,
    /// 文件编辑器滚动区。
    pub editor_scroll: ScrollHandle,
    /// shell 输出滚动区。
    pub output_scroll: ScrollHandle,
    /// 当前目录（相对工作目录）。
    pub path: String,
    /// 当前目录条目。
    pub entries: Vec<BoxEntry>,
    /// 目录错误。
    pub entries_error: Option<String>,
    /// 选中的文件/目录。
    pub selected_entry: Option<String>,
    /// 正在编辑的文件路径。
    pub editor_path: Option<String>,
    /// 编辑器状态。
    pub editor: Entity<TextareaState>,
    /// 待回填到编辑器的内容。
    pub pending_editor_content: Option<String>,
    /// 文件错误。
    pub file_error: Option<String>,
    /// shell 命令输入。
    pub shell_input: Entity<InputState>,
    /// 最近一次 shell 输出。
    pub shell_output: Option<Result<String, String>>,
    /// shell 是否在跑。
    pub shell_running: bool,
    /// 新目录名输入。
    pub new_dir_input: Entity<InputState>,
    /// 删除目录时是否递归。
    pub recursive_remove: bool,
    /// 沙箱列表。
    pub sandboxes: Vec<SandboxInfo>,
    /// 沙箱列表错误。
    pub sandboxes_error: Option<String>,
    /// 当前沙箱名（租户 id）。
    pub current_tenant: String,
    /// 沙箱列表滚动区。
    pub sandboxes_scroll: ScrollHandle,
    /// 新建沙箱名称输入。
    pub new_sandbox_input: Entity<InputState>,
    /// 沙箱管理（新建/切换/删除）是否在等待结果。
    pub sandboxes_busy: bool,
}

impl BoxesState {
    /// 创建输入框状态。
    pub fn new(window: &mut Window, cx: &mut Context<AppView>) -> Self {
        Self {
            entries_scroll: ScrollHandle::new(),
            editor_scroll: ScrollHandle::new(),
            output_scroll: ScrollHandle::new(),
            path: ".".to_string(),
            entries: Vec::new(),
            entries_error: None,
            selected_entry: None,
            editor_path: None,
            editor: widgets::new_textarea(window, cx, "从左侧选择文件查看内容", "", 22),
            pending_editor_content: None,
            file_error: None,
            shell_input: widgets::new_input(
                window,
                cx,
                "在沙箱里运行命令（工作目录 /workspace）",
                "",
            ),
            shell_output: None,
            shell_running: false,
            new_dir_input: widgets::new_input(window, cx, "新目录名", ""),
            recursive_remove: false,
            sandboxes: Vec::new(),
            sandboxes_error: None,
            current_tenant: String::new(),
            sandboxes_scroll: ScrollHandle::new(),
            new_sandbox_input: widgets::new_input(window, cx, "新沙箱名称（如 research）", ""),
            sandboxes_busy: false,
        }
    }
}

impl AppView {
    /// 刷新沙箱列表。
    pub(crate) fn boxes_refresh_sandboxes(&mut self, cx: &mut Context<Self>) {
        self.boxes.sandboxes_busy = true;
        self.worker.send(Command::BoxesListSandboxes);
        cx.notify();
    }

    /// 切换当前沙箱（清空文件区，由 worker 返回新沙箱目录）。
    pub(crate) fn boxes_select_sandbox(&mut self, tenant: String, cx: &mut Context<Self>) {
        if tenant == self.boxes.current_tenant || tenant.trim().is_empty() {
            return;
        }
        self.boxes.current_tenant = tenant.clone();
        self.boxes.sandboxes_busy = true;
        self.boxes.path = ".".to_string();
        self.boxes.entries.clear();
        self.boxes.entries_error = None;
        self.boxes.selected_entry = None;
        self.boxes.editor_path = None;
        self.boxes.file_error = None;
        self.boxes.pending_editor_content = None;
        self.boxes.shell_output = None;
        self.worker.send(Command::BoxesSelectSandbox { tenant });
        cx.notify();
    }

    /// 新建沙箱。
    pub(crate) fn boxes_create_sandbox(&mut self, cx: &mut Context<Self>) {
        let tenant = widgets::input_value(&self.boxes.new_sandbox_input, cx)
            .trim()
            .to_string();
        if tenant.is_empty() || self.boxes.sandboxes_busy {
            return;
        }
        self.boxes.sandboxes_busy = true;
        self.boxes.sandboxes_error = None;
        self.worker.send(Command::BoxesCreateSandbox { tenant });
        cx.notify();
    }

    /// 弹确认框后删除沙箱（容器 + 工作目录，不可恢复）。
    pub(crate) fn boxes_confirm_delete_sandbox(
        &mut self,
        tenant: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if tenant.is_empty() || self.boxes.sandboxes_busy {
            return;
        }
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view = view.clone();
            let tenant = tenant.clone();
            alert
                .title(format!("删除沙箱 “{tenant}”？"))
                .description(
                    "会停止并删除这个沙箱的容器，并删除它的工作目录 /workspace；此操作不可撤销。",
                )
                .confirm()
                .ok_text("删除")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    let tenant = tenant.clone();
                    let _ = view.update(cx, |view, cx| {
                        view.boxes.sandboxes_busy = true;
                        view.worker.send(Command::BoxesDeleteSandbox { tenant });
                        cx.notify();
                    });
                    true
                })
        });
    }

    /// 刷新当前目录。
    pub(crate) fn boxes_refresh(&mut self, cx: &mut Context<Self>) {
        self.worker.send(Command::BoxesList {
            path: self.boxes.path.clone(),
        });
        cx.notify();
    }

    /// 列出指定目录。
    pub(crate) fn boxes_list(&mut self, path: String, cx: &mut Context<Self>) {
        self.boxes.selected_entry = None;
        self.worker.send(Command::BoxesList { path });
        cx.notify();
    }

    /// 打开一个文件。
    pub(crate) fn boxes_open_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.boxes.selected_entry = Some(path.clone());
        self.boxes.file_error = None;
        self.worker.send(Command::BoxesRead { path });
        cx.notify();
    }

    /// 保存编辑器内容到文件。
    pub(crate) fn boxes_save_file(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.boxes.editor_path.clone() else {
            return;
        };
        let content = self.boxes.editor.read(cx).value().to_string();
        self.worker.send(Command::BoxesWrite { path, content });
        cx.notify();
    }

    /// 关闭当前文件。
    pub(crate) fn boxes_close_file(&mut self, cx: &mut Context<Self>) {
        self.boxes.editor_path = None;
        self.boxes.file_error = None;
        self.boxes.pending_editor_content = None;
        cx.notify();
    }

    /// 删除选中的文件/目录。
    pub(crate) fn boxes_delete_selected(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.boxes.selected_entry.clone() else {
            return;
        };
        self.worker.send(Command::BoxesRemove {
            path,
            recursive: self.boxes.recursive_remove,
        });
        cx.notify();
    }

    /// 新建目录。
    pub(crate) fn boxes_mkdir(&mut self, cx: &mut Context<Self>) {
        let name = widgets::input_value(&self.boxes.new_dir_input, cx)
            .trim()
            .to_string();
        if name.is_empty() {
            return;
        }
        let path = if self.boxes.path == "." {
            name
        } else {
            format!("{}/{}", self.boxes.path.trim_end_matches('/'), name)
        };
        self.worker.send(Command::BoxesMkdir { path });
        cx.notify();
    }

    /// 运行 shell 命令。
    pub(crate) fn boxes_shell(&mut self, cx: &mut Context<Self>) {
        let command = widgets::input_value(&self.boxes.shell_input, cx);
        if command.trim().is_empty() || self.boxes.shell_running {
            return;
        }
        self.boxes.shell_running = true;
        self.boxes.shell_output = None;
        self.worker.send(Command::BoxesShell { command });
        cx.notify();
    }
}

fn parent_path(path: &str) -> String {
    let trimmed = path.trim().trim_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return ".".to_string();
    }
    match trimmed.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => parent.to_string(),
        _ => ".".to_string(),
    }
}

/// 渲染沙盒视图。
pub(crate) fn render(
    view: &mut AppView,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> AnyElement {
    let colors = cx.theme().colors;
    if let Some(content) = view.boxes.pending_editor_content.take() {
        widgets::set_textarea_value(&view.boxes.editor, &content, window, cx);
    }

    let mut rows = Vec::new();
    for entry in &view.boxes.entries {
        let entry_path = entry.path.clone();
        let is_dir = entry.is_dir();
        let selected = view.boxes.selected_entry.as_deref() == Some(entry.path.as_str())
            || view.boxes.editor_path.as_deref() == Some(entry.path.as_str());
        let icon = if is_dir {
            IconName::FolderOpen
        } else {
            IconName::FileText
        };
        let mut line = h_flex()
            .items_center()
            .gap(px(6.0))
            .child(Icon::new(icon).small().text_color(colors.muted_foreground))
            .child(
                Label::new(entry.name.clone())
                    .text_size(px(13.0))
                    .text_color(colors.foreground),
            );
        if !is_dir {
            line = line.child(
                Label::new(format!("{} B", entry.size))
                    .text_size(px(11.0))
                    .text_color(colors.muted_foreground),
            );
        }
        rows.push(
            ListItem::new(ElementId::Name(
                format!("boxes-entry-{}", entry.path).into(),
            ))
            .selected(selected)
            .on_click(cx.listener(move |view, _, _, cx| {
                if is_dir {
                    view.boxes_list(entry_path.clone(), cx);
                } else {
                    view.boxes_open_file(entry_path.clone(), cx);
                }
            }))
            .child(line)
            .into_any_element(),
        );
    }
    if rows.is_empty() {
        rows.push(
            div()
                .p(px(12.0))
                .child(widgets::hint(
                    if view.boxes.entries_error.is_some() {
                        "工作目录不可用"
                    } else {
                        "这个目录是空的"
                    },
                    cx,
                ))
                .into_any_element(),
        );
    }

    let can_up = view.boxes.path.trim() != "." && !view.boxes.path.trim().is_empty();
    let current = if view.boxes.path.trim() == "." {
        "/workspace".to_string()
    } else {
        format!("/workspace/{}", view.boxes.path.trim().trim_matches('/'))
    };

    // 最左：沙箱列表（新建 / 切换 / 删除）
    let mut sandbox_rows = Vec::new();
    for sandbox in &view.boxes.sandboxes {
        let tenant = sandbox.tenant.clone();
        let selected = view.boxes.current_tenant == sandbox.tenant;
        let running = sandbox.running;
        let status_color = if running {
            colors.success
        } else {
            colors.muted_foreground
        };
        let status_text = if running { "运行中" } else { "未启动" };
        sandbox_rows.push(
            ListItem::new(ElementId::Name(
                format!("sandbox-{}", sandbox.tenant).into(),
            ))
            .selected(selected)
            .on_click(cx.listener(move |view, _, _, cx| {
                view.boxes_select_sandbox(tenant.clone(), cx);
            }))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().size(px(6.0)).rounded_full().bg(status_color))
                            .child(
                                Label::new(sandbox.tenant.clone())
                                    .text_size(px(13.0))
                                    .text_color(colors.foreground),
                            ),
                    )
                    .child(
                        Label::new(status_text)
                            .text_size(px(11.0))
                            .text_color(colors.muted_foreground),
                    ),
            )
            .into_any_element(),
        );
    }
    if sandbox_rows.is_empty() {
        sandbox_rows.push(
            div()
                .p(px(10.0))
                .child(widgets::hint(
                    if view.boxes.sandboxes_error.is_some() {
                        "沙箱列表不可用"
                    } else {
                        "还没有沙箱，新建一个开始。"
                    },
                    cx,
                ))
                .into_any_element(),
        );
    }
    let current_label = if view.boxes.current_tenant.trim().is_empty() {
        "未选择".to_string()
    } else {
        view.boxes.current_tenant.clone()
    };
    let sandboxes_column = v_flex()
        .w(px(208.0))
        .flex_shrink_0()
        .h_full()
        .min_h(px(0.0))
        .border_r(px(1.0))
        .border_color(colors.border)
        .bg(colors.sidebar)
        .child(
            v_flex()
                .gap(px(6.0))
                .p(px(10.0))
                .border_b(px(1.0))
                .border_color(colors.border)
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            Label::new("沙箱")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(colors.foreground),
                        )
                        .child(
                            Button::new("boxes-sandboxes-refresh")
                                .small()
                                .ghost()
                                .icon(Icon::new(IconName::RefreshCw))
                                .tooltip("刷新沙箱列表")
                                .disabled(view.boxes.sandboxes_busy)
                                .on_click(
                                    cx.listener(|view, _, _, cx| view.boxes_refresh_sandboxes(cx)),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(&view.boxes.new_sandbox_input)),
                        )
                        .child(
                            Button::new("boxes-create-sandbox")
                                .small()
                                .icon(Icon::new(IconName::Plus))
                                .label("新建")
                                .disabled(view.boxes.sandboxes_busy)
                                .on_click(
                                    cx.listener(|view, _, _, cx| view.boxes_create_sandbox(cx)),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            Label::new(format!("当前：{current_label}"))
                                .text_size(px(12.0))
                                .text_color(colors.muted_foreground),
                        )
                        .child(
                            Button::new("boxes-delete-sandbox")
                                .small()
                                .ghost()
                                .icon(Icon::new(IconName::Delete))
                                .tooltip("删除当前沙箱")
                                .disabled(
                                    view.boxes.current_tenant.trim().is_empty()
                                        || view.boxes.sandboxes_busy,
                                )
                                .on_click(cx.listener(|view, _, window, cx| {
                                    let tenant = view.boxes.current_tenant.clone();
                                    view.boxes_confirm_delete_sandbox(tenant, window, cx);
                                })),
                        ),
                )
                .when_some(view.boxes.sandboxes_error.clone(), |this, error| {
                    this.child(widgets::error_text(error, cx))
                }),
        )
        .child(div().flex_1().min_h(px(0.0)).child(widgets::scroll_area(
            "boxes-sandboxes-scroll",
            &view.boxes.sandboxes_scroll,
            v_flex().w_full().py(px(4.0)).children(sandbox_rows),
        )));

    let left = v_flex()
        .w(px(296.0))
        .flex_shrink_0()
        .h_full()
        .min_h(px(0.0))
        .border_r(px(1.0))
        .border_color(colors.border)
        .bg(colors.sidebar)
        .child(
            v_flex()
                .gap(px(6.0))
                .p(px(10.0))
                .border_b(px(1.0))
                .border_color(colors.border)
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            Label::new(truncate(&current, 34))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(colors.foreground),
                        )
                        .child(
                            h_flex()
                                .gap(px(4.0))
                                .child(
                                    Button::new("boxes-up")
                                        .small()
                                        .ghost()
                                        .icon(Icon::new(IconName::ArrowUp))
                                        .tooltip("上级目录")
                                        .disabled(!can_up)
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            let parent = parent_path(&view.boxes.path);
                                            view.boxes_list(parent, cx);
                                        })),
                                )
                                .child(
                                    Button::new("boxes-refresh")
                                        .small()
                                        .ghost()
                                        .icon(Icon::new(IconName::RefreshCw))
                                        .tooltip("刷新")
                                        .on_click(
                                            cx.listener(|view, _, _, cx| view.boxes_refresh(cx)),
                                        ),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(6.0))
                        .child(div().flex_1().child(Input::new(&view.boxes.new_dir_input)))
                        .child(
                            Button::new("boxes-mkdir")
                                .small()
                                .icon(Icon::new(IconName::FolderOpen))
                                .label("新建目录")
                                .on_click(cx.listener(|view, _, _, cx| view.boxes_mkdir(cx))),
                        ),
                )
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            Switch::new("boxes-recursive")
                                .label("递归删除")
                                .checked(view.boxes.recursive_remove)
                                .on_change(cx.listener(|view, checked, _, cx| {
                                    view.boxes.recursive_remove = *checked;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("boxes-delete")
                                .small()
                                .danger()
                                .icon(Icon::new(IconName::Delete))
                                .label("删除选中")
                                .disabled(view.boxes.selected_entry.is_none())
                                .on_click(
                                    cx.listener(|view, _, _, cx| view.boxes_delete_selected(cx)),
                                ),
                        ),
                )
                .when_some(view.boxes.entries_error.clone(), |this, error| {
                    this.child(widgets::error_text(error, cx))
                }),
        )
        .child(div().flex_1().min_h(px(0.0)).child(widgets::scroll_area(
            "boxes-entries-scroll",
            &view.boxes.entries_scroll,
            v_flex().w_full().py(px(4.0)).children(rows),
        )));

    // 右：编辑器 + shell
    let mut editor_header = h_flex()
        .items_center()
        .justify_between()
        .px(px(12.0))
        .py(px(8.0))
        .border_b(px(1.0))
        .border_color(colors.border)
        .child(
            Label::new(
                view.boxes
                    .editor_path
                    .clone()
                    .map(|path| format!("/workspace/{path}"))
                    .unwrap_or_else(|| "文件编辑器".to_string()),
            )
            .text_size(px(13.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.foreground),
        );
    editor_header = editor_header.child(
        h_flex()
            .gap(px(6.0))
            .child(
                Button::new("boxes-save-file")
                    .small()
                    .primary()
                    .icon(Icon::new(IconName::Check))
                    .label("保存")
                    .disabled(view.boxes.editor_path.is_none())
                    .on_click(cx.listener(|view, _, _, cx| view.boxes_save_file(cx))),
            )
            .child(
                Button::new("boxes-close-file")
                    .small()
                    .ghost()
                    .icon(Icon::new(IconName::Close))
                    .label("关闭")
                    .disabled(view.boxes.editor_path.is_none())
                    .on_click(cx.listener(|view, _, _, cx| view.boxes_close_file(cx))),
            ),
    );

    let mut editor_area = v_flex().gap(px(6.0)).p(px(10.0));
    if let Some(error) = &view.boxes.file_error {
        editor_area = editor_area.child(widgets::error_text(error.clone(), cx));
    }
    if view.boxes.editor_path.is_some() {
        editor_area = editor_area.child(Textarea::new(&view.boxes.editor));
    } else {
        editor_area = editor_area.child(widgets::hint(
            "在左侧点一个文件，内容会加载到这里；修改后点「保存」写回沙盒工作目录。",
            cx,
        ));
    }

    let mut output = v_flex().w_full().gap(px(6.0));
    match &view.boxes.shell_output {
        Some(Ok(text)) => {
            output = output.child(
                TextView::markdown("boxes-shell-output", format!("```text\n{text}\n```"))
                    .selectable(true),
            );
        }
        Some(Err(error)) => {
            output = output.child(widgets::error_text(error.clone(), cx));
        }
        None if view.boxes.shell_running => {
            output = output.child(widgets::hint("正在运行…", cx));
        }
        None => {
            output = output.child(widgets::hint("前台运行命令，结束后在这里显示输出。", cx));
        }
    }

    let shell = v_flex()
        .gap(px(6.0))
        .p(px(10.0))
        .border_t(px(1.0))
        .border_color(colors.border)
        .child(
            h_flex()
                .items_center()
                .gap(px(8.0))
                .child(div().flex_1().child(Input::new(&view.boxes.shell_input)))
                .child(
                    Button::new("boxes-shell-run")
                        .primary()
                        .icon(Icon::new(IconName::Play))
                        .label("运行")
                        .loading(view.boxes.shell_running)
                        .on_click(cx.listener(|view, _, _, cx| view.boxes_shell(cx))),
                ),
        )
        .child(
            div()
                .h(px(190.0))
                .w_full()
                .rounded(px(6.0))
                .border(px(1.0))
                .border_color(colors.border)
                .child(widgets::scroll_area(
                    "boxes-shell-scroll",
                    &view.boxes.output_scroll,
                    div().w_full().p(px(8.0)).child(output),
                )),
        );

    let right = v_flex()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .h_full()
        .child(editor_header)
        .child(div().flex_1().min_h(px(0.0)).child(widgets::scroll_area(
            "boxes-editor-scroll",
            &view.boxes.editor_scroll,
            editor_area,
        )))
        .child(shell);

    div()
        .flex()
        .flex_row()
        .size_full()
        .min_h(px(0.0))
        .child(sandboxes_column)
        .child(left)
        .child(right)
        .into_any_element()
}
