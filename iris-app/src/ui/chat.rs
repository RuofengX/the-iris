//! 对话视图：本地会话列表、流式回答（Markdown）、思考/进度与取消。

use std::path::Path;

use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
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

use crate::app::{AppView, Notice};
use crate::client::chat::{state_label_from_name, state_name};
use crate::format::truncate;
use crate::session::{ChatMessage, ChatSession, SessionStore, now_unix};
use crate::settings::data_dir;
use crate::worker::{ChatEvent, Command, ConnectionState, NoticeLevel};

/// 对话视图的状态。
pub struct ChatState {
    /// 本地会话列表（按更新时间倒序）。
    pub sessions: Vec<ChatSession>,
    /// 当前会话 id。
    pub active: Option<String>,
    /// 输入框状态。
    pub input: Entity<TextareaState>,
    /// 新会话/当前选中的智能体 id。
    pub agent_id: String,
    /// 是否有一轮在跑。
    pub busy: bool,
    /// 消息滚动区。
    pub scroll: ScrollHandle,
    /// 会话列表滚动区。
    pub sessions_scroll: ScrollHandle,
    /// 错误提示。
    pub error: Option<String>,
}

impl ChatState {
    /// 从磁盘加载会话并创建输入框。
    pub fn new(
        window: &mut Window,
        cx: &mut Context<AppView>,
        data_dir: &Path,
        settings: &crate::settings::Settings,
    ) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(2)
                .auto_grow(1, 6)
                .submit_on_enter(true)
                .placeholder("输入问题，Enter 发送，Shift+Enter 换行")
        });
        let sessions = SessionStore::default_location(data_dir).load_all();
        let active = sessions.first().map(|session| session.id.clone());
        let agent_id = settings.last_agent.clone().unwrap_or_default();
        Self {
            sessions,
            active,
            input,
            agent_id,
            busy: false,
            scroll: ScrollHandle::new(),
            sessions_scroll: ScrollHandle::new(),
            error: None,
        }
    }

    /// 当前会话的只读引用。
    pub fn active_session(&self) -> Option<&ChatSession> {
        let id = self.active.as_ref()?;
        self.sessions.iter().find(|session| &session.id == id)
    }

    /// 当前会话的可变引用。
    pub fn active_session_mut(&mut self) -> Option<&mut ChatSession> {
        let id = self.active.clone()?;
        self.sessions.iter_mut().find(|session| session.id == id)
    }
}

impl AppView {
    fn session_store(&self) -> SessionStore {
        SessionStore::default_location(&data_dir())
    }

    /// 卡片列表更新后，保证选中的智能体仍然存在。
    pub(crate) fn ensure_chat_agent(&mut self) {
        let exists = |id: &str| self.cards.iter().any(|card| card.id == id);
        if !self.chat.agent_id.is_empty() && exists(&self.chat.agent_id) {
            return;
        }
        let fallback = self
            .settings
            .last_agent
            .clone()
            .filter(|id| exists(id))
            .or_else(|| {
                self.cards
                    .iter()
                    .find(|card| card.default)
                    .map(|card| card.id.clone())
            })
            .or_else(|| self.cards.first().map(|card| card.id.clone()))
            .unwrap_or_default();
        self.chat.agent_id = fallback;
    }

    /// 新建一个本地会话并设为当前。
    pub(crate) fn new_chat(&mut self, cx: &mut Context<Self>) {
        if self.chat.agent_id.is_empty() {
            self.chat.error = Some("还没有可用的智能体卡片，请先在「智能体」里创建".to_string());
            cx.notify();
            return;
        }
        let mut session = ChatSession::new(self.chat.agent_id.clone());
        session.updated_at = now_unix();
        let _ = self.session_store().save(&session);
        let id = session.id.clone();
        self.chat.sessions.insert(0, session);
        self.chat.active = Some(id);
        self.chat.busy = false;
        self.chat.error = None;
        self.chat.scroll.scroll_to_bottom();
        cx.notify();
    }

    /// 选中一个已有会话。
    pub(crate) fn select_session(&mut self, id: String, cx: &mut Context<Self>) {
        if let Some(session) = self.chat.sessions.iter().find(|session| session.id == id) {
            self.chat.agent_id = session.agent_id.clone();
            self.chat.active = Some(id);
            self.chat.error = None;
            let busy = session.in_progress();
            self.chat.busy = busy;
            self.chat.scroll.scroll_to_bottom();
            cx.notify();
        }
    }

    /// 删除当前会话。
    pub(crate) fn delete_active_session(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.chat.active.clone() else {
            return;
        };
        let _ = self.session_store().delete(&id);
        self.chat.sessions.retain(|session| session.id != id);
        self.chat.active = self.chat.sessions.first().map(|session| session.id.clone());
        self.chat.busy = false;
        self.chat.error = None;
        cx.notify();
    }

    /// 切换当前会话（或新会话）使用的智能体；切智能体会重置服务端上下文。
    pub(crate) fn set_chat_agent(&mut self, agent_id: String, cx: &mut Context<Self>) {
        self.chat.agent_id = agent_id.clone();
        if let Some(session) = self.chat.active_session_mut() {
            if session.agent_id != agent_id {
                session.agent_id = agent_id.clone();
                session.context_id = None;
                session.task_id = None;
                session.updated_at = now_unix();
            }
        }
        self.settings.last_agent = Some(agent_id);
        let _ = self.settings_store.save(&self.settings);
        cx.notify();
    }

    /// 发送输入框里的提问。
    pub(crate) fn submit_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.chat.input.read(cx).value().trim().to_string();
        if text.is_empty() || self.chat.busy {
            return;
        }
        if self.connection != ConnectionState::Ready {
            self.chat.error = Some("尚未连接后端".to_string());
            cx.notify();
            return;
        }
        if self.chat.agent_id.is_empty() {
            self.chat.error = Some("没有可用的智能体卡片".to_string());
            cx.notify();
            return;
        }
        let store = self.session_store();
        let agent_id = self.chat.agent_id.clone();
        if self.chat.active_session().is_none() {
            let mut session = ChatSession::new(agent_id);
            session.messages.push(ChatMessage::user(text.clone()));
            session.messages.push(ChatMessage::assistant_placeholder());
            session.derive_title();
            session.updated_at = now_unix();
            let _ = store.save(&session);
            let id = session.id.clone();
            self.chat.sessions.insert(0, session);
            self.chat.active = Some(id);
        } else if let Some(session) = self.chat.active_session_mut() {
            if session.agent_id.is_empty() {
                session.agent_id = agent_id;
            }
            session.messages.push(ChatMessage::user(text.clone()));
            session.messages.push(ChatMessage::assistant_placeholder());
            session.derive_title();
            session.updated_at = now_unix();
            let _ = store.save(session);
        }
        let Some(session) = self.chat.active_session().cloned() else {
            return;
        };
        self.chat.busy = true;
        self.chat.error = None;
        self.chat
            .input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.chat.scroll.scroll_to_bottom();
        self.worker.send(Command::ChatSend {
            session_id: session.id,
            agent_id: session.agent_id,
            text,
            context_id: session.context_id,
            task_id: session.task_id,
        });
        cx.notify();
    }

    /// 取消当前会话正在跑的一轮。
    pub(crate) fn cancel_chat(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.chat.active_session() else {
            return;
        };
        self.worker.send(Command::ChatCancel {
            session_id: session.id.clone(),
        });
        cx.notify();
    }

    /// 处理 worker 发来的对话事件（可能属于非当前会话）。
    pub(crate) fn apply_chat_event(
        &mut self,
        session_id: &str,
        event: ChatEvent,
        cx: &mut Context<Self>,
    ) {
        let store = self.session_store();
        let active = self.chat.active.as_deref() == Some(session_id);
        let mut save = false;
        {
            let Some(session) = self
                .chat
                .sessions
                .iter_mut()
                .find(|session| session.id == session_id)
            else {
                return;
            };
            let message = session.messages.last_mut();
            match event {
                ChatEvent::Started => {
                    if active {
                        self.chat.busy = true;
                        self.chat.error = None;
                    }
                }
                ChatEvent::TextDelta(delta) => {
                    if let Some(message) = message {
                        message.text.push_str(&delta);
                    }
                }
                ChatEvent::TextReplace(text) => {
                    if let Some(message) = message {
                        message.text = text;
                    }
                }
                ChatEvent::ReasoningDelta(delta) => {
                    if let Some(message) = message {
                        message.reasoning.push_str(&delta);
                    }
                }
                ChatEvent::ReasoningReplace(text) => {
                    if let Some(message) = message {
                        message.reasoning = text;
                    }
                }
                ChatEvent::Progress(text) => {
                    if let Some(message) = message
                        && message.progress.last().map(String::as_str) != Some(text.as_str())
                    {
                        message.progress.push(text);
                    }
                }
                ChatEvent::Finished {
                    text,
                    reasoning,
                    state,
                    context_id,
                    task_id,
                    error,
                } => {
                    if let Some(message) = message {
                        if !text.is_empty() {
                            message.text = text;
                        }
                        if !reasoning.is_empty() {
                            message.reasoning = reasoning;
                        }
                        message.state = state;
                        message.error = error.clone();
                    }
                    if let Some(context_id) = context_id {
                        session.context_id = Some(context_id);
                    }
                    session.task_id = task_id;
                    save = true;
                    if active {
                        self.chat.busy = false;
                    }
                    if let Some(error) = error {
                        if active {
                            self.chat.error = Some(error.clone());
                        }
                        self.notice = Some(Notice {
                            level: NoticeLevel::Error,
                            text: error,
                        });
                    }
                }
            }
            session.updated_at = now_unix();
            if save {
                let _ = store.save(session);
            }
        }
        if active {
            self.chat.scroll.scroll_to_bottom();
        }
        cx.notify();
    }
}

/// 渲染对话视图。
pub(crate) fn render(
    view: &mut AppView,
    _window: &mut Window,
    cx: &mut Context<AppView>,
) -> AnyElement {
    let colors = cx.theme().colors;
    let active = view.chat.active_session().cloned();
    let active_agent = active
        .as_ref()
        .map(|session| session.agent_id.clone())
        .unwrap_or_else(|| view.chat.agent_id.clone());

    // 左侧会话列表
    let mut session_items = Vec::new();
    for session in &view.chat.sessions {
        let id = session.id.clone();
        let selected = view.chat.active.as_deref() == Some(session.id.as_str());
        let title = if session.title.trim().is_empty() {
            "新对话".to_string()
        } else {
            session.title.clone()
        };
        let subtitle = format!(
            "{} 条消息{}",
            session.messages.len(),
            if session.agent_id.is_empty() {
                String::new()
            } else {
                format!(" · {}", session.agent_id)
            }
        );
        session_items.push(
            ListItem::new(ElementId::Name(
                format!("chat-session-{}", session.id).into(),
            ))
            .selected(selected)
            .on_click(cx.listener(move |view, _, _, cx| {
                view.select_session(id.clone(), cx);
            }))
            .child(
                v_flex()
                    .gap(px(2.0))
                    .child(
                        Label::new(title)
                            .text_size(px(13.0))
                            .text_color(colors.foreground),
                    )
                    .child(
                        Label::new(subtitle)
                            .text_size(px(11.0))
                            .text_color(colors.muted_foreground),
                    ),
            )
            .into_any_element(),
        );
    }
    if session_items.is_empty() {
        session_items.push(
            div()
                .p(px(12.0))
                .child(
                    Label::new("还没有会话")
                        .text_size(px(12.0))
                        .text_color(colors.muted_foreground),
                )
                .into_any_element(),
        );
    }
    let sessions_panel = div()
        .flex()
        .flex_col()
        .w(px(232.0))
        .flex_shrink_0()
        .h_full()
        .min_h(px(0.0))
        .bg(colors.sidebar)
        .border_r(px(1.0))
        .border_color(colors.border)
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .px(px(12.0))
                .py(px(10.0))
                .border_b(px(1.0))
                .border_color(colors.border)
                .child(
                    Label::new("会话")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.foreground),
                )
                .child(
                    h_flex()
                        .gap(px(4.0))
                        .child(
                            Button::new("chat-new")
                                .small()
                                .ghost()
                                .icon(Icon::new(IconName::Plus))
                                .label("新建")
                                .on_click(cx.listener(|view, _, _, cx| view.new_chat(cx))),
                        )
                        .child(
                            Button::new("chat-delete")
                                .small()
                                .ghost()
                                .icon(Icon::new(IconName::Delete))
                                .disabled(view.chat.active.is_none())
                                .tooltip("删除当前会话")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.delete_active_session(cx);
                                })),
                        ),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_h(px(0.0))
                .child(crate::ui::widgets::scroll_area(
                    "chat-sessions-list",
                    &view.chat.sessions_scroll,
                    v_flex().w_full().py(px(4.0)).children(session_items),
                )),
        );

    // 右侧：智能体选择 + 消息区 + 输入区
    let mut agent_buttons = Vec::new();
    for card in &view.cards {
        let id = card.id.clone();
        let label = if card.name.trim().is_empty() {
            card.id.clone()
        } else {
            card.name.clone()
        };
        let is_active = card.id == active_agent;
        let button = Button::new(ElementId::Name(format!("chat-agent-{}", card.id).into()))
            .small()
            .label(label);
        let button = if is_active {
            button.primary()
        } else {
            button.ghost()
        };
        agent_buttons.push(
            button
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.set_chat_agent(id.clone(), cx);
                }))
                .into_any_element(),
        );
    }
    let header = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .px(px(16.0))
        .py(px(10.0))
        .border_b(px(1.0))
        .border_color(colors.border)
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    Label::new(
                        active
                            .as_ref()
                            .map(|session| {
                                if session.title.trim().is_empty() {
                                    "新对话".to_string()
                                } else {
                                    session.title.clone()
                                }
                            })
                            .unwrap_or_else(|| "新对话".to_string()),
                    )
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(colors.foreground),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            Label::new("智能体")
                                .text_size(px(12.0))
                                .text_color(colors.muted_foreground),
                        )
                        .children(agent_buttons),
                ),
        );
    if view.cards.is_empty() {
        // 没有卡片时给一句引导，不阻断布局。
    }

    let mut message_elements = Vec::new();
    if let Some(session) = &active {
        let session_id = session.id.clone();
        for (index, message) in session.messages.iter().enumerate() {
            if message.is_user() {
                message_elements.push(
                    div()
                        .w_full()
                        .flex()
                        .justify_end()
                        .child(
                            div()
                                .max_w(px(720.0))
                                .rounded(px(8.0))
                                .bg(colors.secondary)
                                .px(px(12.0))
                                .py(px(8.0))
                                .child(
                                    TextView::markdown(
                                        ElementId::Name(
                                            format!("chat-user-{session_id}-{index}").into(),
                                        ),
                                        message.text.clone(),
                                    )
                                    .selectable(true),
                                ),
                        )
                        .into_any_element(),
                );
            } else {
                let mut bubble = v_flex().w_full().gap(px(6.0));
                let mut meta = h_flex().items_center().gap(px(8.0));
                meta = meta
                    .child(Icon::new(IconName::Bot).small().text_color(colors.primary))
                    .child(
                        Label::new("助手")
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.secondary_foreground),
                    );
                if let Some(state) = &message.state {
                    meta = meta.child(crate::ui::widgets::tag(
                        state_label_from_name(state),
                        if state == "TASK_STATE_COMPLETED" {
                            crate::ui::widgets::TagTone::Success
                        } else if state == "TASK_STATE_FAILED" {
                            crate::ui::widgets::TagTone::Danger
                        } else {
                            crate::ui::widgets::TagTone::Secondary
                        },
                    ));
                } else if view.chat.busy && index + 1 == session.messages.len() {
                    meta = meta.child(
                        Label::new("进行中…")
                            .text_size(px(12.0))
                            .text_color(colors.muted_foreground),
                    );
                }
                bubble = bubble.child(meta);
                if !message.reasoning.trim().is_empty() {
                    bubble = bubble.child(
                        div()
                            .rounded(px(6.0))
                            .border(px(1.0))
                            .border_color(colors.border)
                            .px(px(10.0))
                            .py(px(8.0))
                            .child(
                                TextView::markdown(
                                    ElementId::Name(
                                        format!("chat-reasoning-{session_id}-{index}").into(),
                                    ),
                                    message.reasoning.clone(),
                                )
                                .selectable(true),
                            ),
                    );
                }
                for progress in &message.progress {
                    bubble = bubble.child(
                        Label::new(format!("· {}", truncate(progress.trim(), 120)))
                            .text_size(px(12.0))
                            .text_color(colors.muted_foreground),
                    );
                }
                if !message.text.trim().is_empty() {
                    bubble = bubble.child(
                        TextView::markdown(
                            ElementId::Name(format!("chat-answer-{session_id}-{index}").into()),
                            message.text.clone(),
                        )
                        .selectable(true),
                    );
                } else if message.error.is_none() {
                    bubble = bubble.child(
                        Label::new("正在思考…")
                            .text_size(px(12.0))
                            .text_color(colors.muted_foreground),
                    );
                }
                if let Some(error) = &message.error {
                    bubble =
                        bubble.child(crate::ui::widgets::error_text(format!("错误：{error}"), cx));
                }
                message_elements.push(bubble.into_any_element());
            }
        }
    }
    if message_elements.is_empty() {
        message_elements.push(
            v_flex()
                .w_full()
                .items_center()
                .gap(px(8.0))
                .py(px(48.0))
                .child(
                    Icon::new(IconName::Bot)
                        .large()
                        .text_color(colors.muted_foreground),
                )
                .child(
                    Label::new("和一个智能体开始对话")
                        .text_size(px(15.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.foreground),
                )
                .child(
                    Label::new("问题会交给 infer；对外 HTTP 入口会自动挂上 boxes 沙箱工具。")
                        .text_size(px(12.0))
                        .text_color(colors.muted_foreground),
                )
                .into_any_element(),
        );
    }

    let messages = crate::ui::widgets::scroll_area(
        "chat-messages",
        &view.chat.scroll,
        v_flex()
            .w_full()
            .px(px(16.0))
            .py(px(14.0))
            .gap(px(14.0))
            .children(message_elements),
    );

    let ready = view.connection == ConnectionState::Ready;
    let busy = view.chat.busy;
    let mut composer = v_flex()
        .gap(px(8.0))
        .border_t(px(1.0))
        .border_color(colors.border)
        .px(px(16.0))
        .py(px(10.0));
    if let Some(error) = &view.chat.error {
        composer = composer.child(crate::ui::widgets::error_text(error.clone(), cx));
    }
    composer = composer
        .child(
            h_flex()
                .items_end()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(Textarea::new(&view.chat.input)),
                )
                .child(
                    Button::new("chat-send")
                        .primary()
                        .icon(Icon::new(IconName::ArrowUp))
                        .label("发送")
                        .disabled(busy || !ready)
                        .on_click(cx.listener(|view, _, window, cx| view.submit_chat(window, cx))),
                )
                .when(busy, |this| {
                    this.child(
                        Button::new("chat-cancel")
                            .danger()
                            .icon(Icon::new(IconName::CircleX))
                            .label("取消")
                            .on_click(cx.listener(|view, _, _, cx| view.cancel_chat(cx))),
                    )
                }),
        )
        .child(
            Label::new("Enter 发送 · Shift+Enter 换行 · 没有步数、回合或 token 上限，只有取消")
                .text_size(px(11.0))
                .text_color(colors.muted_foreground),
        );

    let right = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .h_full()
        .child(header)
        .child(div().flex_1().min_h(px(0.0)).child(messages))
        .child(composer);

    div()
        .flex()
        .flex_row()
        .size_full()
        .min_h(px(0.0))
        .child(sessions_panel)
        .child(right)
        .into_any_element()
}

/// 处理输入框回车事件（由 AppView 的订阅调用）。
pub(crate) fn submit_from_enter(
    view: &mut AppView,
    window: &mut Window,
    cx: &mut Context<AppView>,
    event: &InputEvent,
) {
    if let InputEvent::PressEnter { secondary, shift } = event
        && !*secondary
        && !*shift
    {
        view.submit_chat(window, cx);
    }
}

/// 状态名工具再导出（给 app 模块少写一个 import）。
pub fn completed_state_name() -> String {
    state_name(&None)
}

/// 仅用于测试/调试：把消息序列化成摘要。
pub fn summarize_messages(messages: &[ChatMessage]) -> String {
    format!("{} 条消息", messages.len())
}
