//! 智能体卡片视图：列表 + 编辑器（增删改、默认卡片、自带 MCP JSON）。

use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::label::Label;
use gpui_kit::component::list::ListItem;
use gpui_kit::component::switch::Switch;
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
use crate::model::CardSpec;
use crate::ui::widgets::{self, TagTone};
use crate::worker::Command;

/// 智能体视图状态。
pub struct AgentsState {
    /// 左侧列表滚动区。
    pub list_scroll: ScrollHandle,
    /// 右侧编辑器滚动区。
    pub scroll: ScrollHandle,
    /// 当前编辑的卡片 id；`None` 为新建。
    pub editor_id: Option<String>,
    /// 上一次回填输入框的目标（避免每帧重写）。
    pub synced_for: Option<Option<String>>,
    /// 卡片 id。
    pub id: Entity<InputState>,
    /// 名称。
    pub name: Entity<InputState>,
    /// 描述。
    pub description: Entity<InputState>,
    /// 版本。
    pub version: Entity<InputState>,
    /// 模型引用。
    pub model: Entity<InputState>,
    /// 系统提示词。
    pub system_prompt: Entity<TextareaState>,
    /// 温度。
    pub temperature: Entity<InputState>,
    /// 自带 MCP（JSON 数组）。
    pub mcp_json: Entity<TextareaState>,
    /// 允许自调用。
    pub allow_self: bool,
    /// 设为默认卡片。
    pub default_card: bool,
    /// 表单错误。
    pub error: Option<String>,
}

impl AgentsState {
    /// 创建输入框状态。
    pub fn new(window: &mut Window, cx: &mut Context<AppView>) -> Self {
        Self {
            list_scroll: ScrollHandle::new(),
            scroll: ScrollHandle::new(),
            editor_id: None,
            synced_for: None,
            id: widgets::new_input(window, cx, "例如 research", ""),
            name: widgets::new_input(window, cx, "卡片显示名", ""),
            description: widgets::new_input(window, cx, "这张卡片做什么", ""),
            version: widgets::new_input(window, cx, "1.0", "1.0"),
            model: widgets::new_input(window, cx, "provider/model，空则用默认 provider", ""),
            system_prompt: widgets::new_textarea(
                window,
                cx,
                "系统提示词（空则由 infer 按工具自动生成）",
                "",
                6,
            ),
            temperature: widgets::new_input(window, cx, "留空不传（非负数字）", ""),
            mcp_json: widgets::new_textarea(window, cx, "McpConfig JSON 数组，例如 []", "", 4),
            allow_self: false,
            default_card: false,
            error: None,
        }
    }
}

impl AppView {
    /// 选中一张卡片（或新建）进入编辑器。
    pub(crate) fn select_card_editor(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        self.agents.editor_id = id;
        self.agents.synced_for = None;
        self.agents.error = None;
        cx.notify();
    }

    /// 把选中卡片的字段回填到输入框（只在切换目标后做一次）。
    fn sync_card_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agents.synced_for == Some(self.agents.editor_id.clone()) {
            return;
        }
        let card = match &self.agents.editor_id {
            Some(id) => match self.cards.iter().find(|card| &card.id == id) {
                Some(card) => card.clone(),
                None => return,
            },
            None => CardSpec::new_draft(""),
        };
        let temperature = card
            .temperature
            .map(|value| value.to_string())
            .unwrap_or_default();
        let mcp_json = if card.mcp.is_empty() {
            String::new()
        } else {
            serde_json::to_string_pretty(&card.mcp).unwrap_or_default()
        };
        widgets::set_input_value(&self.agents.id, &card.id, window, cx);
        widgets::set_input_value(&self.agents.name, &card.name, window, cx);
        widgets::set_input_value(&self.agents.description, &card.description, window, cx);
        widgets::set_input_value(&self.agents.version, &card.version, window, cx);
        widgets::set_input_value(&self.agents.model, &card.model, window, cx);
        widgets::set_textarea_value(&self.agents.system_prompt, &card.system_prompt, window, cx);
        widgets::set_input_value(&self.agents.temperature, &temperature, window, cx);
        widgets::set_textarea_value(&self.agents.mcp_json, &mcp_json, window, cx);
        self.agents.allow_self = card.allow_self;
        self.agents.default_card = card.default;
        self.agents.synced_for = Some(self.agents.editor_id.clone());
    }

    /// 保存当前编辑器里的卡片。
    pub(crate) fn save_card(&mut self, cx: &mut Context<Self>) {
        let temperature_text = widgets::input_value(&self.agents.temperature, cx);
        let temperature = if temperature_text.trim().is_empty() {
            None
        } else {
            match temperature_text.trim().parse::<f64>() {
                Ok(value) => Some(value),
                Err(_) => {
                    self.agents.error = Some("temperature 必须是数字".to_string());
                    cx.notify();
                    return;
                }
            }
        };
        let mcp_text = widgets::textarea_value(&self.agents.mcp_json, cx);
        let mcp = if mcp_text.trim().is_empty() {
            Vec::new()
        } else {
            match serde_json::from_str::<Vec<core::McpConfig>>(&mcp_text) {
                Ok(mcp) => mcp,
                Err(error) => {
                    self.agents.error = Some(format!("自带 MCP JSON 不合法：{error}"));
                    cx.notify();
                    return;
                }
            }
        };
        let card = CardSpec {
            id: widgets::input_value(&self.agents.id, cx).trim().to_string(),
            name: widgets::input_value(&self.agents.name, cx)
                .trim()
                .to_string(),
            description: widgets::input_value(&self.agents.description, cx)
                .trim()
                .to_string(),
            version: widgets::input_value(&self.agents.version, cx)
                .trim()
                .to_string(),
            model: widgets::input_value(&self.agents.model, cx)
                .trim()
                .to_string(),
            system_prompt: widgets::textarea_value(&self.agents.system_prompt, cx),
            temperature,
            allow_self: self.agents.allow_self,
            default: self.agents.default_card,
            mcp,
        };
        if let Err(error) = card.validate() {
            self.agents.error = Some(error);
            cx.notify();
            return;
        }
        self.agents.error = None;
        self.worker.send(Command::SaveCard {
            original_id: self.agents.editor_id.clone(),
            card,
        });
        cx.notify();
    }

    /// 删除当前编辑的卡片。
    pub(crate) fn delete_card(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.agents.editor_id.clone() else {
            return;
        };
        self.worker.send(Command::DeleteCard { id });
        cx.notify();
    }
}

/// 渲染智能体视图。
pub(crate) fn render(
    view: &mut AppView,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> AnyElement {
    view.sync_card_editor(window, cx);
    let colors = cx.theme().colors;

    // 左侧卡片列表
    let mut rows = Vec::new();
    for card in &view.cards {
        let id = card.id.clone();
        let selected = view.agents.editor_id.as_deref() == Some(card.id.as_str());
        let title = if card.name.trim().is_empty() {
            card.id.clone()
        } else {
            format!("{}  ·  {}", card.name, card.id)
        };
        let mut line = h_flex().items_center().gap(px(6.0)).child(
            Label::new(title)
                .text_size(px(13.0))
                .text_color(colors.foreground),
        );
        if card.default {
            line = line.child(widgets::tag("默认", TagTone::Primary));
        }
        let subtitle = if card.model.trim().is_empty() {
            "默认模型".to_string()
        } else {
            card.model.clone()
        };
        rows.push(
            ListItem::new(ElementId::Name(format!("agent-card-{}", card.id).into()))
                .selected(selected)
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.select_card_editor(Some(id.clone()), cx);
                }))
                .child(
                    v_flex().gap(px(3.0)).child(line).child(
                        Label::new(subtitle)
                            .text_size(px(11.0))
                            .text_color(colors.muted_foreground),
                    ),
                )
                .into_any_element(),
        );
    }
    if rows.is_empty() {
        rows.push(
            div()
                .p(px(12.0))
                .child(widgets::hint(
                    "还没有智能体卡片；点击「新建」创建第一张。",
                    cx,
                ))
                .into_any_element(),
        );
    }
    let list_panel = div()
        .flex()
        .flex_col()
        .w(px(288.0))
        .flex_shrink_0()
        .h_full()
        .min_h(px(0.0))
        .border_r(px(1.0))
        .border_color(colors.border)
        .bg(colors.sidebar)
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .px(px(12.0))
                .py(px(10.0))
                .border_b(px(1.0))
                .border_color(colors.border)
                .child(
                    Label::new("智能体卡片")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.foreground),
                )
                .child(
                    h_flex()
                        .gap(px(4.0))
                        .child(
                            Button::new("agents-refresh")
                                .small()
                                .ghost()
                                .icon(Icon::new(IconName::RefreshCw))
                                .tooltip("刷新卡片列表")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.worker.send(Command::ReloadCards);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("agents-new")
                                .small()
                                .primary()
                                .icon(Icon::new(IconName::Plus))
                                .label("新建")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.select_card_editor(None, cx);
                                })),
                        ),
                ),
        )
        .child(div().flex_1().min_h(px(0.0)).child(widgets::scroll_area(
            "agents-list-scroll",
            &view.agents.list_scroll,
            v_flex().w_full().py(px(4.0)).children(rows),
        )));

    // 右侧编辑器
    let editing = view.agents.editor_id.is_some();
    let mut form = v_flex().gap(px(12.0));
    if let Some(error) = &view.agents.error {
        form = form.child(widgets::error_text(error.clone(), cx));
    }
    form = form
        .child(
            h_flex()
                .items_center()
                .gap(px(8.0))
                .child(widgets::page_title(
                    if let Some(id) = &view.agents.editor_id {
                        format!("编辑智能体：{id}")
                    } else {
                        "新建智能体".to_string()
                    },
                    cx,
                ))
                .when(editing, |this| {
                    this.child(widgets::tag("已存在", TagTone::Secondary))
                }),
        )
        .child(widgets::field(
            "卡片 id",
            Some("小写字母、数字与连字符；编辑已有卡片时不能改名"),
            cx,
            Input::new(&view.agents.id).disabled(editing),
        ))
        .child(widgets::field(
            "名称",
            None,
            cx,
            Input::new(&view.agents.name),
        ))
        .child(widgets::field(
            "描述",
            Some("写进技能描述与默认系统提示"),
            cx,
            Input::new(&view.agents.description),
        ))
        .child(
            h_flex()
                .gap(px(12.0))
                .child(div().flex_1().child(widgets::field(
                    "版本",
                    None,
                    cx,
                    Input::new(&view.agents.version),
                )))
                .child(div().flex_1().child(widgets::field(
                    "模型",
                    Some("provider/model；空则用默认 provider"),
                    cx,
                    Input::new(&view.agents.model),
                ))),
        )
        .child(widgets::field(
            "系统提示词",
            Some("空串时由 infer 按实际工具生成"),
            cx,
            Textarea::new(&view.agents.system_prompt),
        ))
        .child(widgets::field(
            "温度",
            Some("留空不传；非负有限数字"),
            cx,
            Input::new(&view.agents.temperature),
        ))
        .child(
            h_flex()
                .items_center()
                .gap(px(24.0))
                .child(
                    Switch::new("card-allow-self")
                        .label("允许自调用（allow_self）")
                        .checked(view.agents.allow_self)
                        .on_change(cx.listener(|view, checked, _, cx| {
                            view.agents.allow_self = *checked;
                            cx.notify();
                        })),
                )
                .child(
                    Switch::new("card-default")
                        .label("设为默认卡片（default）")
                        .checked(view.agents.default_card)
                        .on_change(cx.listener(|view, checked, _, cx| {
                            view.agents.default_card = *checked;
                            cx.notify();
                        })),
                ),
        )
        .child(widgets::field(
            "自带 MCP",
            Some("McpConfig JSON 数组；只接受 HTTP MCP，留空表示不带"),
            cx,
            Textarea::new(&view.agents.mcp_json),
        ))
        .child(
            h_flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    Button::new("card-save")
                        .primary()
                        .icon(Icon::new(IconName::Check))
                        .label("保存")
                        .on_click(cx.listener(|view, _, _, cx| view.save_card(cx))),
                )
                .when(editing, |this| {
                    this.child(
                        Button::new("card-delete")
                            .danger()
                            .icon(Icon::new(IconName::Delete))
                            .label("删除")
                            .on_click(cx.listener(|view, _, _, cx| view.delete_card(cx))),
                    )
                })
                .child(
                    Button::new("card-new-2")
                        .ghost()
                        .icon(Icon::new(IconName::Plus))
                        .label("新建")
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.select_card_editor(None, cx);
                        })),
                ),
        );

    div()
        .flex()
        .flex_row()
        .size_full()
        .min_h(px(0.0))
        .child(list_panel)
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .min_h(px(0.0))
                .h_full()
                .child(widgets::scroll_area(
                    "agents-editor-scroll",
                    &view.agents.scroll,
                    v_flex().w_full().max_w(px(860.0)).p(px(20.0)).child(form),
                )),
        )
        .into_any_element()
}
