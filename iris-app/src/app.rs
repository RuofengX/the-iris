//! 应用根视图：导航、标题栏、状态栏、后台事件轮询与各视图的分发。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::component::label::Label;
use gpui_kit::component::sidebar::{Sidebar, SidebarMenu, SidebarMenuItem};
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, TitleBar, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, ElementId, Entity, FontWeight, IntoElement, Render, Subscription, Window,
    div, px,
};

use crate::format::truncate;
use crate::model::CardSpec;
use crate::settings::{Profile, Settings, SettingsStore, data_dir};
use crate::ui::{agents, boxes, chat, khala, settings as settings_ui, widgets};
use crate::worker::{Command, ConnectionState, Event, NoticeLevel, WorkerHandle};

/// 左侧导航的五个视图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    /// 对话。
    Chat,
    /// 智能体卡片。
    Agents,
    /// Khala 图谱。
    Khala,
    /// boxes 沙盒。
    Boxes,
    /// 设置。
    Settings,
}

impl Section {
    /// 导航顺序。
    pub const ALL: [Section; 5] = [
        Section::Chat,
        Section::Agents,
        Section::Khala,
        Section::Boxes,
        Section::Settings,
    ];

    /// 中文标题。
    pub fn label(self) -> &'static str {
        match self {
            Section::Chat => "对话",
            Section::Agents => "智能体",
            Section::Khala => "图谱",
            Section::Boxes => "沙盒",
            Section::Settings => "设置",
        }
    }

    /// 导航图标（都在默认图标包里）。
    pub fn icon(self) -> IconName {
        match self {
            Section::Chat => IconName::Bot,
            Section::Agents => IconName::User,
            Section::Khala => IconName::Network,
            Section::Boxes => IconName::SquareTerminal,
            Section::Settings => IconName::Settings,
        }
    }

    /// 导航项的稳定元素 id 后缀（界面测试用）。
    pub fn key(self) -> &'static str {
        match self {
            Section::Chat => "chat",
            Section::Agents => "agents",
            Section::Khala => "khala",
            Section::Boxes => "boxes",
            Section::Settings => "settings",
        }
    }
}

/// 服务健康状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HealthState {
    /// infer 是否健康。
    pub infer: bool,
    /// khala 是否可达。
    pub khala: bool,
    /// boxes 是否可达。
    pub boxes: bool,
}

/// 界面提示消息。
#[derive(Clone, Debug)]
pub struct Notice {
    /// 级别。
    pub level: NoticeLevel,
    /// 文本。
    pub text: String,
}

/// 应用根视图。
pub struct AppView {
    /// 应用数据目录（设置、会话、WSL 安装）。
    pub data_dir: PathBuf,
    /// 设置存储。
    pub settings_store: SettingsStore,
    /// 当前设置。
    pub settings: Settings,
    /// 后台 worker 句柄。
    pub worker: WorkerHandle,
    /// 当前视图。
    pub section: Section,
    /// 连接状态。
    pub connection: ConnectionState,
    /// 健康状态。
    pub health: HealthState,
    /// 最近一条提示。
    pub notice: Option<Notice>,
    /// 卡片列表（供对话选择器与智能体视图共用）。
    pub cards: Vec<CardSpec>,
    /// 对话视图状态。
    pub chat: ChatState,
    /// 智能体视图状态。
    pub agents: agents::AgentsState,
    /// 图谱视图状态。
    pub khala: khala::KhalaState,
    /// 沙盒视图状态。
    pub boxes: boxes::BoxesState,
    /// 设置视图模型。
    pub settings_ui: Entity<settings_ui::SettingsModel>,
    /// 输入框订阅。
    _subscriptions: Vec<Subscription>,
    /// 上次检查健康的时间。
    pub last_health: Option<Instant>,
}

/// 对话状态从 `ui::chat` 导入，避免重复定义。
pub use crate::ui::chat::ChatState;

impl AppView {
    /// 创建根视图并开始连接后端。
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        settings_store: SettingsStore,
        settings: Settings,
    ) -> Self {
        let data_dir = data_dir();
        let chat = ChatState::new(window, cx, &data_dir, &settings);
        let agents_state = agents::AgentsState::new(window, cx);
        let khala_state = khala::KhalaState::new(window, cx);
        let boxes_state = boxes::BoxesState::new(window, cx);
        let settings_path = settings_store.path().to_path_buf();
        let settings_model = cx.new(|cx| {
            settings_ui::SettingsModel::new(
                window,
                cx,
                &settings,
                &data_dir,
                &settings_path,
                ConnectionState::Connecting,
            )
        });
        let worker = WorkerHandle::spawn(data_dir.clone());
        let subscription = cx.subscribe_in(
            &chat.input,
            window,
            |view: &mut AppView, _state, event, window, cx| {
                chat::submit_from_enter(view, window, cx, event);
            },
        );
        let settings_subscription = cx.subscribe_in(
            &settings_model,
            window,
            |view: &mut AppView, _model, event: &settings_ui::SettingsEvent, window, cx| {
                view.on_settings_event(event.clone(), window, cx)
            },
        );
        let mut view = Self {
            data_dir,
            settings_store,
            settings,
            worker,
            section: Section::Chat,
            connection: ConnectionState::Connecting,
            health: HealthState::default(),
            notice: None,
            cards: Vec::new(),
            chat,
            agents: agents_state,
            khala: khala_state,
            boxes: boxes_state,
            settings_ui: settings_model,
            _subscriptions: vec![subscription, settings_subscription],
            last_health: None,
        };
        view.worker.send(Command::Connect {
            settings: view.settings.clone(),
            api_key: None,
        });
        view.start_polling(cx);
        view
    }

    /// 启动后台事件轮询循环（30ms 一拍，只在有事件时重绘）。
    fn start_polling(&mut self, cx: &mut Context<Self>) {
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            loop {
                executor.timer(Duration::from_millis(30)).await;
                let alive = this.update(cx, |view, cx| {
                    let mut changed = false;
                    while let Some(event) = view.worker.try_recv() {
                        changed = true;
                        view.on_event(event, cx);
                    }
                    if view.connection == ConnectionState::Ready {
                        let due = view
                            .last_health
                            .is_none_or(|at| at.elapsed() >= Duration::from_secs(5));
                        if due {
                            view.last_health = Some(Instant::now());
                            view.worker.send(Command::RefreshHealth);
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// 处理设置模型发出的事件：保存、切换主题、开始部署。
    fn on_settings_event(
        &mut self,
        event: settings_ui::SettingsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            settings_ui::SettingsEvent::SaveAndConnect { settings, api_key } => {
                self.settings = settings.clone();
                if let Err(error) = self.settings_store.save(&self.settings) {
                    self.notice = Some(Notice {
                        level: NoticeLevel::Error,
                        text: format!("保存设置失败：{error}"),
                    });
                }
                crate::theme::apply_theme(self.settings.theme, Some(window), cx);
                self.connection = ConnectionState::Connecting;
                self.health = HealthState::default();
                self.last_health = None;
                self.settings_ui.update(cx, |model, cx| {
                    model.set_connection(ConnectionState::Connecting, cx)
                });
                self.worker.send(Command::Connect { settings, api_key });
            }
            settings_ui::SettingsEvent::StopBackend { settings } => {
                self.worker.send(Command::StopBackend { settings });
            }
            settings_ui::SettingsEvent::ThemeChanged(choice) => {
                self.settings.theme = choice;
                let _ = self.settings_store.save(&self.settings);
                crate::theme::apply_theme(choice, Some(window), cx);
            }
            settings_ui::SettingsEvent::StartDeploy { settings } => {
                self.settings = settings.clone();
                if let Err(error) = self.settings_store.save(&self.settings) {
                    self.notice = Some(Notice {
                        level: NoticeLevel::Error,
                        text: format!("保存设置失败：{error}"),
                    });
                }
                self.worker.send(Command::DeployWsl2 { settings });
            }
        }
        cx.notify();
    }

    /// 处理一条 worker 事件。
    fn on_event(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Connection { state } => {
                if let ConnectionState::Error(message) = &state {
                    self.notice = Some(Notice {
                        level: NoticeLevel::Error,
                        text: message.clone(),
                    });
                }
                self.settings_ui
                    .update(cx, |model, cx| model.set_connection(state.clone(), cx));
                self.connection = state;
                if self.connection == ConnectionState::Ready {
                    self.last_health = None;
                    self.worker.send(Command::LoadMethods);
                }
            }
            Event::Notice { level, text } => {
                self.notice = Some(Notice { level, text });
            }
            Event::Cards { result } => match result {
                Ok(cards) => {
                    self.cards = cards;
                    self.ensure_chat_agent();
                    if let Some(id) = &self.agents.editor_id
                        && !self.cards.iter().any(|card| &card.id == id)
                    {
                        self.agents.editor_id = None;
                        self.agents.synced_for = None;
                    }
                }
                Err(error) => {
                    self.chat.error = Some(error);
                }
            },
            Event::Health {
                infer,
                khala,
                boxes,
            } => {
                self.health = HealthState {
                    infer,
                    khala,
                    boxes,
                };
            }
            Event::Chat { session_id, event } => {
                self.apply_chat_event(&session_id, event, cx);
            }
            Event::CardDeleted { result } => match result {
                Ok(id) => {
                    if self.agents.editor_id.as_deref() == Some(id.as_str()) {
                        self.agents.editor_id = None;
                        self.agents.synced_for = None;
                    }
                    self.notice = Some(Notice {
                        level: NoticeLevel::Info,
                        text: format!("已删除卡片 {id}"),
                    });
                }
                Err(error) => {
                    self.notice = Some(Notice {
                        level: NoticeLevel::Error,
                        text: format!("删除卡片失败：{error}"),
                    });
                }
            },
            Event::Graphs { result } => match result {
                Ok(graphs) => {
                    self.khala.graphs = graphs;
                    self.khala.graphs_error = None;
                    if let Some(selected) = self.khala.selected.clone()
                        && !self.khala.graphs.iter().any(|graph| graph.id == selected)
                    {
                        self.khala.selected = None;
                        self.khala.detail = None;
                        self.khala.node_selected = None;
                    }
                    if self.khala.selected.is_none()
                        && let Some(first) = self.khala.graphs.first().map(|graph| graph.id.clone())
                    {
                        self.load_graph_detail(first, cx);
                    }
                }
                Err(error) => {
                    self.khala.graphs_error = Some(error);
                }
            },
            Event::GraphDetail { id, result } => {
                if self.khala.selected.as_deref() == Some(id.as_str()) {
                    match result {
                        Ok(detail) => {
                            if let Some(node) = &self.khala.node_selected
                                && !detail.graph.nodes.iter().any(|item| &item.id == node)
                            {
                                self.khala.node_selected = None;
                            }
                            self.khala.detail = Some(detail);
                            self.khala.detail_error = None;
                        }
                        Err(error) => {
                            self.khala.detail_error = Some(error);
                        }
                    }
                }
            }
            Event::KhalaDone { label, result } => {
                self.khala.busy = None;
                match result {
                    Ok(_) => {
                        self.khala.last_result = Some(Ok(format!("{label} 成功")));
                    }
                    Err(error) => {
                        self.khala.last_result = Some(Err(format!("{label} 失败：{error}")));
                        self.notice = Some(Notice {
                            level: NoticeLevel::Error,
                            text: format!("{label} 失败：{error}"),
                        });
                    }
                }
            }
            Event::Experiences {
                question: _,
                result,
            } => match result {
                Ok(value) => {
                    self.khala.experiences = Some(value);
                    self.khala.experience_error = None;
                }
                Err(error) => {
                    self.khala.experience_error = Some(error);
                    self.khala.experiences = None;
                }
            },
            Event::Methods { result } => match result {
                Ok(methods) => {
                    self.khala.methods = methods;
                    self.khala.methods_error = None;
                }
                Err(error) => {
                    self.khala.methods_error = Some(error);
                }
            },
            Event::MethodDetail { id, result } => match result {
                Ok(value) => {
                    self.khala.method_detail = Some((id, value));
                    self.khala.method_error = None;
                }
                Err(error) => {
                    self.khala.method_error = Some(error);
                }
            },
            Event::BoxesSandboxes { result } => {
                self.boxes.sandboxes_busy = false;
                match result {
                    Ok(sandboxes) => {
                        self.boxes.sandboxes = sandboxes;
                        self.boxes.sandboxes_error = None;
                    }
                    Err(error) => {
                        self.boxes.sandboxes_error = Some(error);
                    }
                }
            }
            Event::BoxesSelected { tenant } => {
                self.boxes.current_tenant = tenant;
                self.boxes.path = ".".to_string();
                self.boxes.selected_entry = None;
                self.boxes.editor_path = None;
                self.boxes.pending_editor_content = None;
                self.boxes.file_error = None;
                self.boxes.shell_output = None;
            }
            Event::DeployProgress {
                step,
                status,
                message,
            } => {
                self.settings_ui.update(cx, |model, cx| {
                    model.on_deploy_progress(step, status, message, cx)
                });
            }
            Event::DeployDone { result } => {
                let updated = result.as_ref().ok().cloned();
                let failed = result.as_ref().err().cloned();
                self.settings_ui
                    .update(cx, |model, cx| model.on_deploy_finished(result, cx));
                match (updated, failed) {
                    (Some(updated), _) => {
                        self.settings.profile = updated.profile.clone();
                        self.settings.boxes = updated.boxes.clone();
                        self.settings.wsl_deploy = updated.wsl_deploy.clone();
                        if let Err(error) = self.settings_store.save(&self.settings) {
                            self.notice = Some(Notice {
                                level: NoticeLevel::Error,
                                text: format!("保存设置失败：{error}"),
                            });
                        }
                        let distro = match &updated.profile {
                            Profile::LocalWsl { distro, .. } => distro.clone(),
                            Profile::Remote { .. } => String::new(),
                        };
                        self.notice = Some(Notice {
                            level: NoticeLevel::Info,
                            text: format!(
                                "WSL2 后端已部署（{distro} + AlmaLinux + podman）。填好模型与 API key 后点「保存并连接」。"
                            ),
                        });
                    }
                    (None, Some(error)) => {
                        self.notice = Some(Notice {
                            level: NoticeLevel::Error,
                            text: format!("WSL2 部署失败：{error}"),
                        });
                    }
                    _ => {}
                }
            }
            Event::BoxesList { path, result } => {
                self.boxes.sandboxes_busy = false;
                match result {
                    Ok(entries) => {
                        if self.boxes.path != path && path != "." {
                            self.boxes.selected_entry = None;
                        }
                        self.boxes.path = path;
                        self.boxes.entries = entries;
                        self.boxes.entries_error = None;
                    }
                    Err(error) => {
                        self.boxes.entries_error = Some(error);
                    }
                }
            }
            Event::BoxesFile { path, result } => match result {
                Ok(file) => {
                    self.boxes.editor_path = Some(path);
                    self.boxes.pending_editor_content = Some(file.content);
                    self.boxes.file_error = None;
                }
                Err(error) => {
                    self.boxes.file_error = Some(error);
                }
            },
            Event::BoxesDone { label, result } => {
                if label.starts_with("新建沙箱") || label.starts_with("删除沙箱") {
                    self.boxes.sandboxes_busy = false;
                }
                match result {
                    Ok(()) => {
                        self.boxes.file_error = None;
                        self.notice = Some(Notice {
                            level: NoticeLevel::Info,
                            text: format!("{label} 成功"),
                        });
                        self.worker.send(Command::BoxesList {
                            path: self.boxes.path.clone(),
                        });
                    }
                    Err(error) => {
                        self.boxes.file_error = Some(error.clone());
                        self.notice = Some(Notice {
                            level: NoticeLevel::Error,
                            text: format!("{label} 失败：{error}"),
                        });
                    }
                }
            }
            Event::BoxesShell { command: _, result } => {
                self.boxes.shell_running = false;
                self.boxes.shell_output = Some(result);
            }
            Event::CardSaved { result } => match result {
                Ok(card) => {
                    self.agents.editor_id = Some(card.id.clone());
                    self.agents.synced_for = None;
                    self.agents.error = None;
                    self.notice = Some(Notice {
                        level: NoticeLevel::Info,
                        text: format!("已保存卡片 {}", card.id),
                    });
                }
                Err(error) => {
                    self.agents.error = Some(error.clone());
                    self.notice = Some(Notice {
                        level: NoticeLevel::Error,
                        text: format!("保存卡片失败：{error}"),
                    });
                }
            },
        }
    }

    /// 当前连接状态的中文名。
    pub fn connection_label(&self) -> String {
        match &self.connection {
            ConnectionState::Connecting => "连接中…".to_string(),
            ConnectionState::Ready => "已连接".to_string(),
            ConnectionState::Disconnected => "未连接".to_string(),
            ConnectionState::Error(message) => format!("连接失败：{}", truncate(message, 40)),
        }
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let section = self.section;

        let nav_items = Section::ALL.into_iter().map(|item| {
            SidebarMenuItem::new(item.label())
                .id(ElementId::Name(format!("nav-{}", item.key()).into()))
                .icon(Icon::new(item.icon()))
                .active(item == section)
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.section = item;
                    cx.notify();
                }))
        });
        let nav = Sidebar::new("iris-nav")
            .w(px(208.0))
            .h_full()
            .bg(colors.sidebar)
            .border_0()
            .collapsible(false)
            .collapsed(false)
            .child(SidebarMenu::new().children(nav_items));

        let content: AnyElement = match section {
            Section::Chat => chat::render(self, window, cx),
            Section::Agents => agents::render(self, window, cx),
            Section::Khala => khala::render(self, window, cx),
            Section::Boxes => boxes::render(self, window, cx),
            Section::Settings => settings_ui::render(self, window, cx),
        };

        let title = TitleBar::new()
            .h(px(36.0))
            .bg(colors.title_bar)
            .border_b(px(1.0))
            .border_color(colors.border)
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.0))
                    .pl(px(10.0))
                    .child(Icon::new(IconName::Bot).small().text_color(colors.primary))
                    .child(
                        Label::new("Iris 智能体")
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.foreground),
                    )
                    .child(
                        Label::new(format!("· {}", section.label()))
                            .text_size(px(12.0))
                            .text_color(colors.muted_foreground),
                    ),
            );

        let connection_ok = self.connection == ConnectionState::Ready;
        let connection_label = self.connection_label();
        let mut status_left = h_flex()
            .items_center()
            .gap(px(12.0))
            .px(px(8.0))
            .child(widgets::status_dot(connection_ok, &connection_label, cx))
            .child(widgets::status_dot(self.health.infer, "infer", cx))
            .child(widgets::status_dot(self.health.khala, "khala", cx))
            .child(widgets::status_dot(self.health.boxes, "boxes", cx));
        if let Some(notice) = &self.notice {
            let color = match notice.level {
                NoticeLevel::Info => colors.muted_foreground,
                NoticeLevel::Warn => colors.warning,
                NoticeLevel::Error => colors.danger,
            };
            status_left = status_left.child(
                Label::new(truncate(notice.text.trim(), 80))
                    .text_size(px(11.0))
                    .text_color(color),
            );
        }
        let status_right = Label::new(format!("iris-app {}", crate::version()))
            .text_size(px(11.0))
            .text_color(colors.muted_foreground);
        let status = StatusBar::new().left(status_left).right(status_right);

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(colors.background)
            .text_color(colors.foreground)
            .child(title)
            .child(
                h_flex()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .child(
                        div()
                            .w(px(208.0))
                            .flex_shrink_0()
                            .h_full()
                            .border_r(px(1.0))
                            .border_color(colors.border)
                            .child(nav),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .min_h(px(0.0))
                            .h_full()
                            .child(content),
                    ),
            )
            .child(status)
    }
}
