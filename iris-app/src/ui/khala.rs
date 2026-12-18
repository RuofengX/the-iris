//! Khala 视图：图列表与详情（节点、运行控制、图编辑）、经验、方法。

use serde_json::Value;

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::list::ListItem;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, ElementId, Entity, FontWeight, IntoElement, ScrollHandle, Window, div, px,
};

use crate::app::AppView;
use crate::format::{
    graph_status_label, node_status_label, pretty_json, role_label, short_id, truncate,
};
use crate::model::{GraphDetail, GraphSummary, KhalaOp, MethodSummary};
use crate::ui::widgets::{self, TagTone};
use crate::worker::Command;

/// 图谱视图的子页签。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KhalaTab {
    /// 图谱。
    Graphs,
    /// 经验。
    Experiences,
    /// 方法。
    Methods,
}

/// Khala 视图状态。
pub struct KhalaState {
    /// 当前子页签。
    pub tab: KhalaTab,
    /// 详情滚动区。
    pub scroll: ScrollHandle,
    /// 左侧列表滚动区。
    pub list_scroll: ScrollHandle,
    /// 图摘要列表。
    pub graphs: Vec<GraphSummary>,
    /// 图列表错误。
    pub graphs_error: Option<String>,
    /// 当前选中的图 id。
    pub selected: Option<String>,
    /// 当前图详情。
    pub detail: Option<GraphDetail>,
    /// 图详情错误。
    pub detail_error: Option<String>,
    /// 正在执行的操作名。
    pub busy: Option<String>,
    /// 上一个操作的结果文本。
    pub last_result: Option<Result<String, String>>,
    /// 选中的节点 id。
    pub node_selected: Option<String>,
    /// 节点操作备注/结果输入。
    pub node_note: Entity<InputState>,
    /// 新建图：目标。
    pub create_goal: Entity<InputState>,
    /// 新建图：验收标准。
    pub create_criteria: Entity<InputState>,
    /// 加节点：id。
    pub node_id: Entity<InputState>,
    /// 加节点：智能体。
    pub node_agent: Entity<InputState>,
    /// 加节点：标题。
    pub node_title: Entity<InputState>,
    /// 加节点：指令。
    pub node_payload: Entity<InputState>,
    /// 加节点：上游。
    pub node_needs: Entity<InputState>,
    /// 加智能体：id。
    pub agent_id: Entity<InputState>,
    /// 加智能体：角色。
    pub agent_role: Entity<InputState>,
    /// 加智能体：卡片地址。
    pub agent_card: Entity<InputState>,
    /// 连边：上游。
    pub link_from: Entity<InputState>,
    /// 连边：下游。
    pub link_to: Entity<InputState>,
    /// 连边：类型。
    pub link_kind: Entity<InputState>,
    /// 写上下文：条目 id。
    pub entry_id: Entity<InputState>,
    /// 写上下文：所属节点。
    pub entry_owner: Entity<InputState>,
    /// 写上下文：文本。
    pub entry_text: Entity<InputState>,
    /// 写上下文：用途标记。
    pub entry_kind: Entity<InputState>,
    /// 经验搜索输入。
    pub experience_query: Entity<InputState>,
    /// 经验搜索结果。
    pub experiences: Option<Value>,
    /// 经验搜索错误。
    pub experience_error: Option<String>,
    /// 方法模板列表。
    pub methods: Vec<MethodSummary>,
    /// 方法列表错误。
    pub methods_error: Option<String>,
    /// 方法详情（id + JSON）。
    pub method_detail: Option<(String, Value)>,
    /// 方法详情错误。
    pub method_error: Option<String>,
}

impl KhalaState {
    /// 创建所有输入框。
    pub fn new(window: &mut Window, cx: &mut Context<AppView>) -> Self {
        Self {
            tab: KhalaTab::Graphs,
            scroll: ScrollHandle::new(),
            list_scroll: ScrollHandle::new(),
            graphs: Vec::new(),
            graphs_error: None,
            selected: None,
            detail: None,
            detail_error: None,
            busy: None,
            last_result: None,
            node_selected: None,
            node_note: widgets::new_input(window, cx, "节点备注 / 提交结果", ""),
            create_goal: widgets::new_input(window, cx, "图的目标", ""),
            create_criteria: widgets::new_input(window, cx, "验收标准（可空）", ""),
            node_id: widgets::new_input(window, cx, "节点 id", ""),
            node_agent: widgets::new_input(window, cx, "智能体 id（如 worker）", ""),
            node_title: widgets::new_input(window, cx, "节点标题", ""),
            node_payload: widgets::new_input(window, cx, "节点指令", ""),
            node_needs: widgets::new_input(window, cx, "依赖节点，逗号分隔", ""),
            agent_id: widgets::new_input(window, cx, "智能体 id", ""),
            agent_role: widgets::new_input(
                window,
                cx,
                "角色：planner/scout/worker/deliverer",
                "worker",
            ),
            agent_card: widgets::new_input(window, cx, "A2A 卡片地址（可空）", ""),
            link_from: widgets::new_input(window, cx, "上游节点", ""),
            link_to: widgets::new_input(window, cx, "下游节点", ""),
            link_kind: widgets::new_input(window, cx, "边类型 needs / joins", "needs"),
            entry_id: widgets::new_input(window, cx, "条目 id", ""),
            entry_owner: widgets::new_input(window, cx, "所属节点", ""),
            entry_text: widgets::new_input(window, cx, "条目文本", ""),
            entry_kind: widgets::new_input(window, cx, "用途标记（可空）", ""),
            experience_query: widgets::new_input(window, cx, "搜索经验（可空）", ""),
            experiences: None,
            experience_error: None,
            methods: Vec::new(),
            methods_error: None,
            method_detail: None,
            method_error: None,
        }
    }
}

impl AppView {
    /// 发一个 khala 操作并记下忙碌标签。
    pub(crate) fn send_khala_op(&mut self, op: KhalaOp, cx: &mut Context<Self>) {
        self.khala.busy = Some(op.label().to_string());
        self.khala.last_result = None;
        self.worker.send(Command::KhalaOp { op });
        cx.notify();
    }

    /// 选中并加载一张图的详情。
    pub(crate) fn load_graph_detail(&mut self, id: String, cx: &mut Context<Self>) {
        self.khala.selected = Some(id.clone());
        self.khala.detail = None;
        self.khala.detail_error = None;
        self.khala.node_selected = None;
        self.khala.last_result = None;
        self.worker.send(Command::LoadGraph { id });
        cx.notify();
    }

    /// 刷新图摘要。
    pub(crate) fn refresh_graphs(&mut self, cx: &mut Context<Self>) {
        self.worker.send(Command::ReloadGraphs);
        cx.notify();
    }

    /// 搜索经验。
    pub(crate) fn search_experiences(&mut self, cx: &mut Context<Self>) {
        let question = widgets::input_value(&self.khala.experience_query, cx);
        self.worker.send(Command::SearchExperiences { question });
        cx.notify();
    }

    /// 刷新方法模板。
    pub(crate) fn load_methods(&mut self, cx: &mut Context<Self>) {
        self.worker.send(Command::LoadMethods);
        cx.notify();
    }

    /// 读方法详情。
    pub(crate) fn load_method(&mut self, id: String, cx: &mut Context<Self>) {
        self.worker.send(Command::LoadMethod { id });
        cx.notify();
    }
}

fn status_tone(status: &str) -> TagTone {
    match status {
        "done" | "finished" | "completed" => TagTone::Success,
        "running" => TagTone::Info,
        "failed" | "interrupted" => TagTone::Danger,
        "pending" => TagTone::Secondary,
        _ => TagTone::Secondary,
    }
}

/// 渲染 Khala 视图。
pub(crate) fn render(
    view: &mut AppView,
    _window: &mut Window,
    cx: &mut Context<AppView>,
) -> AnyElement {
    let colors = cx.theme().colors;

    let mut header = h_flex()
        .items_center()
        .justify_between()
        .px(px(16.0))
        .py(px(10.0))
        .border_b(px(1.0))
        .border_color(colors.border);
    let mut tabs = h_flex()
        .items_center()
        .gap(px(6.0))
        .child(widgets::page_title("Khala 图谱", cx));
    for (tab, label) in [
        (KhalaTab::Graphs, "图谱"),
        (KhalaTab::Experiences, "经验"),
        (KhalaTab::Methods, "方法"),
    ] {
        let active = view.khala.tab == tab;
        let button = Button::new(ElementId::Name(format!("khala-tab-{label}").into()))
            .small()
            .label(label);
        let button = if active {
            button.primary()
        } else {
            button.ghost()
        };
        tabs = tabs.child(button.on_click(cx.listener(move |view, _, _, cx| {
            view.khala.tab = tab;
            if tab == KhalaTab::Methods && view.khala.methods.is_empty() {
                view.worker.send(Command::LoadMethods);
            }
            cx.notify();
        })));
    }
    header = header.child(tabs);
    header = header.child(match view.khala.tab {
        KhalaTab::Methods => Button::new("khala-refresh")
            .small()
            .ghost()
            .icon(Icon::new(IconName::RefreshCw))
            .label("刷新")
            .on_click(cx.listener(|view, _, _, cx| view.load_methods(cx)))
            .into_any_element(),
        KhalaTab::Graphs => Button::new("khala-refresh")
            .small()
            .ghost()
            .icon(Icon::new(IconName::RefreshCw))
            .label("刷新")
            .on_click(cx.listener(|view, _, _, cx| view.refresh_graphs(cx)))
            .into_any_element(),
        KhalaTab::Experiences => div().into_any_element(),
    });

    let body: AnyElement = match view.khala.tab {
        KhalaTab::Graphs => render_graphs(view, cx),
        KhalaTab::Experiences => render_experiences(view, cx),
        KhalaTab::Methods => render_methods(view, cx),
    };

    v_flex()
        .size_full()
        .min_h(px(0.0))
        .child(header)
        .child(div().flex_1().min_h(px(0.0)).child(body))
        .into_any_element()
}

fn render_graphs(view: &mut AppView, cx: &mut Context<AppView>) -> AnyElement {
    let colors = cx.theme().colors;

    // 左：新建 + 列表
    let mut rows = Vec::new();
    for summary in &view.khala.graphs {
        let id = summary.id.clone();
        let selected = view.khala.selected.as_deref() == Some(summary.id.as_str());
        let mut tags = h_flex().items_center().gap(px(4.0)).flex_wrap();
        tags = tags.child(widgets::tag(
            graph_status_label(&summary.status),
            if summary.status == "finished" {
                TagTone::Success
            } else {
                TagTone::Info
            },
        ));
        tags = tags.child(widgets::tag(
            format!("rev {}", summary.rev),
            TagTone::Secondary,
        ));
        tags = tags.child(widgets::tag(
            format!("节点 {}/{}", summary.nodes.done, summary.nodes.total),
            TagTone::Secondary,
        ));
        if summary.criteria_passed {
            tags = tags.child(widgets::tag("验收通过", TagTone::Success));
        }
        if summary.paused {
            tags = tags.child(widgets::tag("已暂停", TagTone::Warning));
        }
        if summary.in_flight > 0 {
            tags = tags.child(widgets::tag(
                format!("在飞 {}", summary.in_flight),
                TagTone::Info,
            ));
        }
        let mut cell = v_flex()
            .gap(px(4.0))
            .child(
                Label::new(truncate(summary.goal.trim(), 36))
                    .text_size(px(13.0))
                    .text_color(colors.foreground),
            )
            .child(tags);
        if let Some(error) = &summary.last_error {
            cell = cell.child(widgets::error_text(truncate(error.trim(), 60), cx));
        }
        rows.push(
            ListItem::new(ElementId::Name(
                format!("khala-graph-{}", summary.id).into(),
            ))
            .selected(selected)
            .on_click(cx.listener(move |view, _, _, cx| {
                view.load_graph_detail(id.clone(), cx);
            }))
            .child(cell)
            .into_any_element(),
        );
    }
    if rows.is_empty() {
        rows.push(
            div()
                .p(px(12.0))
                .child(widgets::hint(
                    if view.khala.graphs_error.is_some() {
                        "还没有图（或 khala 未连接）"
                    } else {
                        "还没有图，先在上方新建一张。"
                    },
                    cx,
                ))
                .into_any_element(),
        );
    }

    let left = v_flex()
        .w(px(288.0))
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
                .child(Input::new(&view.khala.create_goal))
                .child(Input::new(&view.khala.create_criteria))
                .child(
                    Button::new("khala-create-graph")
                        .primary()
                        .small()
                        .icon(Icon::new(IconName::Plus))
                        .label("新建图")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let goal = widgets::input_value(&view.khala.create_goal, cx);
                            let criteria = widgets::input_value(&view.khala.create_criteria, cx);
                            view.send_khala_op(KhalaOp::CreateGraph { goal, criteria }, cx);
                        })),
                )
                .when_some(view.khala.graphs_error.clone(), |this, error| {
                    this.child(widgets::error_text(error, cx))
                }),
        )
        .child(div().flex_1().min_h(px(0.0)).child(widgets::scroll_area(
            "khala-graphs-list",
            &view.khala.list_scroll,
            v_flex().w_full().py(px(4.0)).children(rows),
        )));

    // 右：详情
    let detail = view.khala.detail.clone();
    let mut detail_body = v_flex().w_full().gap(px(12.0)).p(px(16.0));
    if let Some(error) = &view.khala.detail_error {
        detail_body = detail_body.child(widgets::error_text(error.clone(), cx));
    }
    if let Some(label) = &view.khala.busy {
        detail_body = detail_body.child(widgets::hint(format!("正在执行：{label}…"), cx));
    }
    if let Some(result) = &view.khala.last_result {
        detail_body = match result {
            Ok(text) => detail_body.child(widgets::hint(text.clone(), cx)),
            Err(text) => detail_body.child(widgets::error_text(text.clone(), cx)),
        };
    }
    match &detail {
        None => {
            detail_body = detail_body.child(widgets::hint(
                if view.khala.selected.is_some() {
                    "正在加载图详情…"
                } else {
                    "选择一张图查看详情，或先在左侧新建图。"
                },
                cx,
            ));
        }
        Some(detail) => {
            let graph = &detail.graph;
            let graph_id = graph.id.clone();
            let rev = graph.rev;
            detail_body = detail_body.child(
                v_flex()
                    .gap(px(6.0))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(8.0))
                            .flex_wrap()
                            .child(
                                Label::new(graph.goal.clone())
                                    .text_size(px(16.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.foreground),
                            )
                            .child(widgets::tag(
                                graph_status_label(&graph.status),
                                if graph.status == "finished" {
                                    TagTone::Success
                                } else {
                                    TagTone::Info
                                },
                            ))
                            .child(widgets::tag(format!("rev {rev}"), TagTone::Secondary))
                            .when(graph.criteria.passed, |this| {
                                this.child(widgets::tag("验收通过", TagTone::Success))
                            }),
                    )
                    .child(widgets::hint(
                        format!(
                            "图 {} · 拓扑序 {} 个节点 · 智能体 {} · 上下文 {} · 日志 {} 条{}",
                            short_id(&graph.id),
                            detail.tree.order.len(),
                            graph.agents.len(),
                            graph.contexts.len(),
                            detail.log.len(),
                            if graph.method_id.is_empty() {
                                String::new()
                            } else {
                                format!(" · 方法 {}@{}", graph.method_id, graph.method_version)
                            }
                        ),
                        cx,
                    ))
                    .when(!graph.criteria.text.trim().is_empty(), |this| {
                        this.child(widgets::hint(
                            format!("验收标准：{}", graph.criteria.text),
                            cx,
                        ))
                    }),
            );

            // 运行控制
            detail_body = detail_body.child(
                h_flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_wrap()
                    .child(
                        Button::new("khala-run")
                            .small()
                            .primary()
                            .icon(Icon::new(IconName::Play))
                            .label("自动推进")
                            .on_click(cx.listener({
                                let id = graph_id.clone();
                                move |view, _, _, cx| {
                                    view.send_khala_op(KhalaOp::RunGraph { graph: id.clone() }, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("khala-step")
                            .small()
                            .icon(Icon::new(IconName::ChevronRight))
                            .label("单步")
                            .on_click(cx.listener({
                                let id = graph_id.clone();
                                move |view, _, _, cx| {
                                    view.send_khala_op(
                                        KhalaOp::StepGraph { graph: id.clone() },
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new("khala-pause")
                            .small()
                            .icon(Icon::new(IconName::Pause))
                            .label("暂停")
                            .on_click(cx.listener({
                                let id = graph_id.clone();
                                move |view, _, _, cx| {
                                    view.send_khala_op(
                                        KhalaOp::PauseGraph { graph: id.clone() },
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new("khala-accept")
                            .small()
                            .icon(Icon::new(IconName::Check))
                            .label("验收通过")
                            .disabled(graph.criteria.passed)
                            .on_click(cx.listener({
                                let id = graph_id.clone();
                                move |view, _, _, cx| {
                                    let rev = view
                                        .khala
                                        .detail
                                        .as_ref()
                                        .map(|d| d.graph.rev)
                                        .unwrap_or(rev);
                                    view.send_khala_op(
                                        KhalaOp::AcceptGraph {
                                            graph: id.clone(),
                                            rev,
                                        },
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new("khala-finish")
                            .small()
                            .icon(Icon::new(IconName::Square))
                            .label("结束图")
                            .on_click(cx.listener({
                                let id = graph_id.clone();
                                move |view, _, _, cx| {
                                    let rev = view
                                        .khala
                                        .detail
                                        .as_ref()
                                        .map(|d| d.graph.rev)
                                        .unwrap_or(rev);
                                    view.send_khala_op(
                                        KhalaOp::FinishGraph {
                                            graph: id.clone(),
                                            rev,
                                        },
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new("khala-delete")
                            .small()
                            .danger()
                            .icon(Icon::new(IconName::Delete))
                            .label("删除图")
                            .on_click(cx.listener({
                                let id = graph_id.clone();
                                move |view, _, _, cx| {
                                    view.send_khala_op(
                                        KhalaOp::DeleteGraph { graph: id.clone() },
                                        cx,
                                    );
                                }
                            })),
                    ),
            );

            // 节点列表
            let mut node_rows = Vec::new();
            for node in &graph.nodes {
                let node_id = node.id.clone();
                let selected = view.khala.node_selected.as_deref() == Some(node.id.as_str());
                let title = if node.title.trim().is_empty() {
                    node.id.clone()
                } else {
                    format!("{} · {}", node.id, node.title)
                };
                let mut meta = format!(
                    "{} · 智能体 {}",
                    node_status_label(&node.status),
                    node.agent
                );
                if !node.needs.is_empty() {
                    meta.push_str(&format!(" · 依赖 {}", node.needs.join(", ")));
                }
                if node.attempt > 0 {
                    meta.push_str(&format!(" · 尝试 {}", node.attempt));
                }
                node_rows.push(
                    ListItem::new(ElementId::Name(format!("khala-node-{}", node.id).into()))
                        .selected(selected)
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.khala.node_selected = Some(node_id.clone());
                            cx.notify();
                        }))
                        .child(
                            v_flex()
                                .gap(px(2.0))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(widgets::tag(
                                            node_status_label(&node.status),
                                            status_tone(&node.status),
                                        ))
                                        .child(
                                            Label::new(title)
                                                .text_size(px(13.0))
                                                .text_color(colors.foreground),
                                        ),
                                )
                                .child(
                                    Label::new(meta)
                                        .text_size(px(11.0))
                                        .text_color(colors.muted_foreground),
                                ),
                        )
                        .into_any_element(),
                );
            }
            detail_body = detail_body.child(widgets::section_label(
                format!("节点（{}）", graph.nodes.len()),
                cx,
            ));
            detail_body = detail_body.child(
                div()
                    .flex()
                    .flex_col()
                    .rounded(px(6.0))
                    .border(px(1.0))
                    .border_color(colors.border)
                    .py(px(2.0))
                    .children(node_rows),
            );

            // 选中节点详情与动作
            if let Some(node_id) = view.khala.node_selected.clone()
                && let Some(node) = graph.nodes.iter().find(|node| node.id == node_id).cloned()
            {
                let mut node_box = v_flex()
                    .gap(px(6.0))
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .border(px(1.0))
                    .border_color(colors.border)
                    .child(widgets::section_label(
                        format!("节点 {} · {}", node.id, node_status_label(&node.status)),
                        cx,
                    ));
                if !node.payload.trim().is_empty() {
                    node_box = node_box.child(widgets::hint("指令", cx)).child(
                        TextView::markdown(
                            ElementId::Name(format!("khala-node-payload-{}", node.id).into()),
                            node.payload.clone(),
                        )
                        .selectable(true),
                    );
                }
                if let Some(result) = &node.result {
                    node_box = node_box.child(widgets::hint("结果", cx)).child(
                        TextView::markdown(
                            ElementId::Name(format!("khala-node-result-{}", node.id).into()),
                            result.clone(),
                        )
                        .selectable(true),
                    );
                }
                if let Some(note) = &node.note {
                    node_box = node_box.child(widgets::hint(format!("备注：{note}"), cx));
                }
                node_box = node_box.child(Input::new(&view.khala.node_note)).child(
                    h_flex()
                        .items_center()
                        .gap(px(6.0))
                        .flex_wrap()
                        .child(Button::new("node-claim").small().label("领取").on_click(
                            cx.listener({
                                let node = node.id.clone();
                                move |view, _, _, cx| {
                                    let id = view
                                        .khala
                                        .detail
                                        .as_ref()
                                        .map(|d| d.graph.id.clone())
                                        .unwrap_or_default();
                                    let rev = view
                                        .khala
                                        .detail
                                        .as_ref()
                                        .map(|d| d.graph.rev)
                                        .unwrap_or(0);
                                    view.send_khala_op(
                                        KhalaOp::ClaimNode {
                                            graph: id,
                                            rev,
                                            node: node.clone(),
                                        },
                                        cx,
                                    );
                                }
                            }),
                        ))
                        .child(
                            Button::new("node-submit")
                                .small()
                                .primary()
                                .label("提交结果")
                                .on_click(cx.listener({
                                    let node = node.id.clone();
                                    move |view, _, _, cx| {
                                        let id = view
                                            .khala
                                            .detail
                                            .as_ref()
                                            .map(|d| d.graph.id.clone())
                                            .unwrap_or_default();
                                        let rev = view
                                            .khala
                                            .detail
                                            .as_ref()
                                            .map(|d| d.graph.rev)
                                            .unwrap_or(0);
                                        let result =
                                            widgets::input_value(&view.khala.node_note, cx);
                                        view.send_khala_op(
                                            KhalaOp::SubmitNode {
                                                graph: id,
                                                rev,
                                                node: node.clone(),
                                                result,
                                            },
                                            cx,
                                        );
                                    }
                                })),
                        )
                        .child(
                            Button::new("node-fail")
                                .small()
                                .warning()
                                .label("失败")
                                .on_click(cx.listener({
                                    let node = node.id.clone();
                                    move |view, _, _, cx| {
                                        let id = view
                                            .khala
                                            .detail
                                            .as_ref()
                                            .map(|d| d.graph.id.clone())
                                            .unwrap_or_default();
                                        let rev = view
                                            .khala
                                            .detail
                                            .as_ref()
                                            .map(|d| d.graph.rev)
                                            .unwrap_or(0);
                                        let note = widgets::input_value(&view.khala.node_note, cx);
                                        view.send_khala_op(
                                            KhalaOp::FailNode {
                                                graph: id,
                                                rev,
                                                node: node.clone(),
                                                note,
                                            },
                                            cx,
                                        );
                                    }
                                })),
                        )
                        .child(Button::new("node-cancel").small().label("取消").on_click(
                            cx.listener({
                                let node = node.id.clone();
                                move |view, _, _, cx| {
                                    let id = view
                                        .khala
                                        .detail
                                        .as_ref()
                                        .map(|d| d.graph.id.clone())
                                        .unwrap_or_default();
                                    let rev = view
                                        .khala
                                        .detail
                                        .as_ref()
                                        .map(|d| d.graph.rev)
                                        .unwrap_or(0);
                                    let note = widgets::input_value(&view.khala.node_note, cx);
                                    view.send_khala_op(
                                        KhalaOp::CancelNode {
                                            graph: id,
                                            rev,
                                            node: node.clone(),
                                            note,
                                        },
                                        cx,
                                    );
                                }
                            }),
                        ))
                        .child(Button::new("node-retry").small().label("重试").on_click(
                            cx.listener({
                                let node = node.id.clone();
                                move |view, _, _, cx| {
                                    let id = view
                                        .khala
                                        .detail
                                        .as_ref()
                                        .map(|d| d.graph.id.clone())
                                        .unwrap_or_default();
                                    let rev = view
                                        .khala
                                        .detail
                                        .as_ref()
                                        .map(|d| d.graph.rev)
                                        .unwrap_or(0);
                                    view.send_khala_op(
                                        KhalaOp::RetryNode {
                                            graph: id,
                                            rev,
                                            node: node.clone(),
                                        },
                                        cx,
                                    );
                                }
                            }),
                        ))
                        .child(
                            Button::new("node-supersede")
                                .small()
                                .label("取代")
                                .on_click(cx.listener({
                                    let node = node.id.clone();
                                    move |view, _, _, cx| {
                                        let id = view
                                            .khala
                                            .detail
                                            .as_ref()
                                            .map(|d| d.graph.id.clone())
                                            .unwrap_or_default();
                                        let rev = view
                                            .khala
                                            .detail
                                            .as_ref()
                                            .map(|d| d.graph.rev)
                                            .unwrap_or(0);
                                        let note = widgets::input_value(&view.khala.node_note, cx);
                                        view.send_khala_op(
                                            KhalaOp::SupersedeNode {
                                                graph: id,
                                                rev,
                                                node: node.clone(),
                                                note,
                                            },
                                            cx,
                                        );
                                    }
                                })),
                        ),
                );
                detail_body = detail_body.child(node_box);
            }

            // 编辑表单：智能体、节点、边、上下文
            detail_body = detail_body.child(widgets::section_label("图编辑", cx));
            detail_body = detail_body.child(
                v_flex()
                    .gap(px(8.0))
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .border(px(1.0))
                    .border_color(colors.border)
                    .child(widgets::hint("智能体", cx))
                    .child(
                        h_flex()
                            .gap(px(6.0))
                            .child(div().flex_1().child(Input::new(&view.khala.agent_id)))
                            .child(div().flex_1().child(Input::new(&view.khala.agent_role)))
                            .child(div().flex_1().child(Input::new(&view.khala.agent_card)))
                            .child(
                                Button::new("khala-add-agent")
                                    .small()
                                    .label("加智能体")
                                    .on_click(cx.listener({
                                        let graph_id = graph_id.clone();
                                        move |view, _, _, cx| {
                                            let rev = view
                                                .khala
                                                .detail
                                                .as_ref()
                                                .map(|d| d.graph.rev)
                                                .unwrap_or(0);
                                            let id = widgets::input_value(&view.khala.agent_id, cx);
                                            let role =
                                                widgets::input_value(&view.khala.agent_role, cx);
                                            let card_url =
                                                widgets::input_value(&view.khala.agent_card, cx);
                                            view.send_khala_op(
                                                KhalaOp::AddAgent {
                                                    graph: graph_id.clone(),
                                                    rev,
                                                    id,
                                                    role,
                                                    card_url,
                                                },
                                                cx,
                                            );
                                        }
                                    })),
                            ),
                    )
                    .child(widgets::hint("节点", cx))
                    .child(
                        h_flex()
                            .gap(px(6.0))
                            .child(div().w(px(110.0)).child(Input::new(&view.khala.node_id)))
                            .child(div().w(px(110.0)).child(Input::new(&view.khala.node_agent)))
                            .child(div().w(px(130.0)).child(Input::new(&view.khala.node_title)))
                            .child(div().flex_1().child(Input::new(&view.khala.node_payload)))
                            .child(div().w(px(130.0)).child(Input::new(&view.khala.node_needs)))
                            .child(
                                Button::new("khala-add-node")
                                    .small()
                                    .label("加节点")
                                    .on_click(cx.listener({
                                        let graph_id = graph_id.clone();
                                        move |view, _, _, cx| {
                                            let rev = view
                                                .khala
                                                .detail
                                                .as_ref()
                                                .map(|d| d.graph.rev)
                                                .unwrap_or(0);
                                            let op = KhalaOp::AddNode {
                                                graph: graph_id.clone(),
                                                rev,
                                                id: widgets::input_value(&view.khala.node_id, cx),
                                                agent: widgets::input_value(
                                                    &view.khala.node_agent,
                                                    cx,
                                                ),
                                                title: widgets::input_value(
                                                    &view.khala.node_title,
                                                    cx,
                                                ),
                                                payload: widgets::input_value(
                                                    &view.khala.node_payload,
                                                    cx,
                                                ),
                                                needs: widgets::input_value(
                                                    &view.khala.node_needs,
                                                    cx,
                                                ),
                                            };
                                            view.send_khala_op(op, cx);
                                        }
                                    })),
                            ),
                    )
                    .child(widgets::hint("连边", cx))
                    .child(
                        h_flex()
                            .gap(px(6.0))
                            .child(div().flex_1().child(Input::new(&view.khala.link_from)))
                            .child(div().flex_1().child(Input::new(&view.khala.link_to)))
                            .child(div().w(px(110.0)).child(Input::new(&view.khala.link_kind)))
                            .child(Button::new("khala-link").small().label("连边").on_click(
                                cx.listener({
                                    let graph_id = graph_id.clone();
                                    move |view, _, _, cx| {
                                        let rev = view
                                            .khala
                                            .detail
                                            .as_ref()
                                            .map(|d| d.graph.rev)
                                            .unwrap_or(0);
                                        let op = KhalaOp::LinkNodes {
                                            graph: graph_id.clone(),
                                            rev,
                                            from: widgets::input_value(&view.khala.link_from, cx),
                                            to: widgets::input_value(&view.khala.link_to, cx),
                                            kind: widgets::input_value(&view.khala.link_kind, cx),
                                        };
                                        view.send_khala_op(op, cx);
                                    }
                                }),
                            )),
                    )
                    .child(widgets::hint("上下文条目", cx))
                    .child(
                        h_flex()
                            .gap(px(6.0))
                            .child(div().w(px(100.0)).child(Input::new(&view.khala.entry_id)))
                            .child(
                                div()
                                    .w(px(100.0))
                                    .child(Input::new(&view.khala.entry_owner)),
                            )
                            .child(div().flex_1().child(Input::new(&view.khala.entry_text)))
                            .child(div().w(px(100.0)).child(Input::new(&view.khala.entry_kind)))
                            .child(
                                Button::new("khala-write-entry")
                                    .small()
                                    .label("写上下文")
                                    .on_click(cx.listener({
                                        let graph_id = graph_id.clone();
                                        move |view, _, _, cx| {
                                            let rev = view
                                                .khala
                                                .detail
                                                .as_ref()
                                                .map(|d| d.graph.rev)
                                                .unwrap_or(0);
                                            let op = KhalaOp::WriteEntry {
                                                graph: graph_id.clone(),
                                                rev,
                                                id: widgets::input_value(&view.khala.entry_id, cx),
                                                owner: widgets::input_value(
                                                    &view.khala.entry_owner,
                                                    cx,
                                                ),
                                                text: widgets::input_value(
                                                    &view.khala.entry_text,
                                                    cx,
                                                ),
                                                kind: widgets::input_value(
                                                    &view.khala.entry_kind,
                                                    cx,
                                                ),
                                            };
                                            view.send_khala_op(op, cx);
                                        }
                                    })),
                            ),
                    ),
            );

            // 智能体与上下文列表
            if !graph.agents.is_empty() {
                let mut agents = String::new();
                for agent in &graph.agents {
                    agents.push_str(&format!(
                        "· {}（{}）{}",
                        agent.id,
                        role_label(&agent.role),
                        if agent.card_url.trim().is_empty() {
                            String::new()
                        } else {
                            format!(" → {}", truncate(&agent.card_url, 60))
                        }
                    ));
                    agents.push('\n');
                }
                detail_body = detail_body.child(widgets::section_label(
                    format!("智能体（{}）", graph.agents.len()),
                    cx,
                ));
                detail_body = detail_body.child(widgets::hint(agents.trim().to_string(), cx));
            }
            if !graph.contexts.is_empty() {
                detail_body = detail_body.child(widgets::section_label(
                    format!("上下文条目（{}）", graph.contexts.len()),
                    cx,
                ));
                for entry in &graph.contexts {
                    detail_body = detail_body.child(
                        v_flex()
                            .gap(px(2.0))
                            .child(widgets::hint(
                                format!(
                                    "{} · owner {} · {}",
                                    entry.id,
                                    entry.owner,
                                    if entry.kind.is_empty() {
                                        "-"
                                    } else {
                                        entry.kind.as_str()
                                    }
                                ),
                                cx,
                            ))
                            .child(
                                TextView::markdown(
                                    ElementId::Name(format!("khala-entry-{}", entry.id).into()),
                                    entry.text.clone(),
                                )
                                .selectable(true),
                            ),
                    );
                }
            }
            if !detail.log.is_empty() {
                let tail: Vec<Value> = detail
                    .log
                    .iter()
                    .rev()
                    .take(8)
                    .cloned()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                detail_body = detail_body.child(widgets::section_label(
                    format!("日志（最近 {} 条）", tail.len()),
                    cx,
                ));
                detail_body = detail_body.child(
                    TextView::markdown(
                        ElementId::Name(format!("khala-log-{}", graph.id).into()),
                        format!("```json\n{}\n```", pretty_json(&Value::Array(tail))),
                    )
                    .selectable(true),
                );
            }
        }
    }

    div()
        .flex()
        .flex_row()
        .size_full()
        .min_h(px(0.0))
        .child(left)
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .min_h(px(0.0))
                .h_full()
                .child(widgets::scroll_area(
                    "khala-detail-scroll",
                    &view.khala.scroll,
                    detail_body,
                )),
        )
        .into_any_element()
}

fn render_experiences(view: &mut AppView, cx: &mut Context<AppView>) -> AnyElement {
    let colors = cx.theme().colors;
    let mut body = v_flex().gap(px(10.0)).p(px(16.0));
    body = body.child(
        h_flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .flex_1()
                    .child(Input::new(&view.khala.experience_query)),
            )
            .child(
                Button::new("khala-search-exp")
                    .primary()
                    .icon(Icon::new(IconName::Search))
                    .label("搜索经验")
                    .on_click(cx.listener(|view, _, _, cx| view.search_experiences(cx))),
            ),
    );
    if let Some(error) = &view.khala.experience_error {
        body = body.child(widgets::error_text(error.clone(), cx));
    }
    match &view.khala.experiences {
        Some(value) => {
            body = body.child(
                TextView::markdown(
                    "khala-experiences-result",
                    format!("```json\n{}\n```", pretty_json(value)),
                )
                .selectable(true),
            );
        }
        None => {
            body = body.child(widgets::hint(
                "输入问题（可空）搜索经验库；结果会累加检索计数。",
                cx,
            ));
        }
    }
    let _ = colors;
    div()
        .size_full()
        .min_h(px(0.0))
        .child(widgets::scroll_area(
            "khala-exp-scroll",
            &view.khala.scroll,
            body,
        ))
        .into_any_element()
}

fn render_methods(view: &mut AppView, cx: &mut Context<AppView>) -> AnyElement {
    let colors = cx.theme().colors;
    let mut rows = Vec::new();
    for method in &view.khala.methods {
        let id = method.id.clone();
        let selected = view
            .khala
            .method_detail
            .as_ref()
            .is_some_and(|(current, _)| current == &method.id);
        rows.push(
            ListItem::new(ElementId::Name(
                format!("khala-method-{}", method.id).into(),
            ))
            .selected(selected)
            .on_click(cx.listener(move |view, _, _, cx| {
                view.load_method(id.clone(), cx);
            }))
            .child(
                v_flex()
                    .gap(px(2.0))
                    .child(
                        Label::new(format!("{} · {}", method.name, method.id))
                            .text_size(px(13.0))
                            .text_color(colors.foreground),
                    )
                    .child(
                        Label::new(format!(
                            "{} · v{} · 节点 {} · 使用 {} · 成功率 {:.0}%",
                            crate::format::method_status_label(&method.status),
                            method.version,
                            method.nodes,
                            method.uses,
                            method.success_rate * 100.0
                        ))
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
                    if view.khala.methods_error.is_some() {
                        "方法列表不可用（khala 未连接）"
                    } else {
                        "还没有方法模板。"
                    },
                    cx,
                ))
                .into_any_element(),
        );
    }
    let mut detail = v_flex().gap(px(10.0)).p(px(16.0));
    if let Some(error) = &view.khala.methods_error {
        detail = detail.child(widgets::error_text(error.clone(), cx));
    }
    if let Some(error) = &view.khala.method_error {
        detail = detail.child(widgets::error_text(error.clone(), cx));
    }
    match &view.khala.method_detail {
        Some((id, value)) => {
            detail = detail
                .child(widgets::page_title(format!("方法 {id}"), cx))
                .child(
                    TextView::markdown(
                        ElementId::Name(format!("khala-method-detail-{id}").into()),
                        format!("```json\n{}\n```", pretty_json(value)),
                    )
                    .selectable(true),
                );
        }
        None => {
            detail = detail.child(widgets::hint("选择一个方法查看详情。", cx));
        }
    }
    div()
        .flex()
        .flex_row()
        .size_full()
        .min_h(px(0.0))
        .child(
            div()
                .w(px(288.0))
                .flex_shrink_0()
                .h_full()
                .min_h(px(0.0))
                .border_r(px(1.0))
                .border_color(colors.border)
                .bg(colors.sidebar)
                .child(widgets::scroll_area(
                    "khala-methods-list",
                    &view.khala.list_scroll,
                    v_flex().w_full().py(px(4.0)).children(rows),
                )),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .min_h(px(0.0))
                .h_full()
                .child(widgets::scroll_area(
                    "khala-method-scroll",
                    &view.khala.scroll,
                    detail,
                )),
        )
        .into_any_element()
}
