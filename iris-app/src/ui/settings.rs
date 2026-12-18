//! 设置视图：后端配置（本地 WSL2 / 远端 irisOS）、模型信息、主题与连接状态。
//! 密钥只以 write-only 输入框传入后端，不写进 settings.json。

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::radio::RadioGroup;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, IntoElement, ScrollHandle, Window, div, px};

use crate::app::AppView;
use crate::settings::{Profile, ProviderConfig, RemoteProfile, Settings};
use crate::ui::widgets;
use crate::worker::{Command, ConnectionState};

/// 后端类型选择。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileKind {
    /// 本地 WSL2 后端。
    Local,
    /// 远端 irisOS。
    Remote,
}

impl ProfileKind {
    /// 单选组下标。
    pub fn index(self) -> usize {
        match self {
            ProfileKind::Local => 0,
            ProfileKind::Remote => 1,
        }
    }

    /// 从单选组下标还原。
    pub fn from_index(index: usize) -> Self {
        match index {
            1 => ProfileKind::Remote,
            _ => ProfileKind::Local,
        }
    }
}

/// 设置视图状态。
pub struct SettingsState {
    /// 滚动区。
    pub scroll: ScrollHandle,
    /// 后端类型。
    pub profile_kind: ProfileKind,
    /// 主题单选下标。
    pub theme_index: usize,
    /// WSL 发行版名。
    pub distro: Entity<InputState>,
    /// boxes 租户。
    pub tenant: Entity<InputState>,
    /// 模型名。
    pub model: Entity<InputState>,
    /// 模型接口地址。
    pub base_url: Entity<InputState>,
    /// API key（只写不存）。
    pub api_key: Entity<InputState>,
    /// 远端 infer URL。
    pub infer_url: Entity<InputState>,
    /// 远端 infer token 文件。
    pub infer_token_file: Entity<InputState>,
    /// 远端 khala 读 URL。
    pub khala_read_url: Entity<InputState>,
    /// 远端 khala 读 token 文件。
    pub khala_read_token_file: Entity<InputState>,
    /// 远端 khala 写 URL。
    pub khala_write_url: Entity<InputState>,
    /// 远端 khala 写 token 文件。
    pub khala_write_token_file: Entity<InputState>,
    /// 远端 boxes URL。
    pub boxes_url: Entity<InputState>,
    /// 远端 boxes token 文件。
    pub boxes_token_file: Entity<InputState>,
    /// 远端 boxes 租户。
    pub boxes_tenant: Entity<InputState>,
    /// 是否向 infer 暴露本机 shell 工具。
    pub local_shell: bool,
    /// 错误。
    pub error: Option<String>,
    /// 信息提示。
    pub note: Option<String>,
}

impl SettingsState {
    /// 从当前设置初始化输入框。
    pub fn new(window: &mut Window, cx: &mut Context<AppView>, settings: &Settings) -> Self {
        let (distro, tenant) = match &settings.profile {
            Profile::LocalWsl { distro, tenant } => (distro.clone(), tenant.clone()),
            Profile::Remote { .. } => ("iris-app".to_string(), "iris".to_string()),
        };
        let remote = match &settings.profile {
            Profile::Remote { remote } => remote.clone(),
            Profile::LocalWsl { .. } => RemoteProfile::default(),
        };
        let profile_kind = match &settings.profile {
            Profile::LocalWsl { .. } => ProfileKind::Local,
            Profile::Remote { .. } => ProfileKind::Remote,
        };
        Self {
            scroll: ScrollHandle::new(),
            profile_kind,
            theme_index: crate::theme::theme_index(settings.theme),
            distro: widgets::new_input(window, cx, "例如 iris-app", &distro),
            tenant: widgets::new_input(window, cx, "boxes 租户 id", &tenant),
            model: widgets::new_input(window, cx, "例如 gpt-4o-mini", &settings.provider.model),
            base_url: widgets::new_input(
                window,
                cx,
                "OpenAI 兼容接口地址（填到 /v1）",
                &settings.provider.base_url,
            ),
            api_key: widgets::new_input(
                window,
                cx,
                "粘贴 API key（只写不存，留空不改已有密钥）",
                "",
            ),
            infer_url: widgets::new_input(window, cx, "http://iris.local:8080", &remote.infer_url),
            infer_token_file: widgets::new_input(
                window,
                cx,
                "infer token 文件路径",
                &remote.infer_token_file,
            ),
            khala_read_url: widgets::new_input(
                window,
                cx,
                "http://iris.local:4721/mcp",
                &remote.khala_read_url,
            ),
            khala_read_token_file: widgets::new_input(
                window,
                cx,
                "khala 读 token 文件路径",
                &remote.khala_read_token_file,
            ),
            khala_write_url: widgets::new_input(
                window,
                cx,
                "http://iris.local:4722/mcp（可空）",
                &remote.khala_write_url,
            ),
            khala_write_token_file: widgets::new_input(
                window,
                cx,
                "khala 写 token 文件路径",
                &remote.khala_write_token_file,
            ),
            boxes_url: widgets::new_input(
                window,
                cx,
                "http://iris.local:4723/tenants/iris/mcp",
                &remote.boxes_url,
            ),
            boxes_token_file: widgets::new_input(
                window,
                cx,
                "boxes token 文件路径",
                &remote.boxes_token_file,
            ),
            boxes_tenant: widgets::new_input(window, cx, "iris", &remote.boxes_tenant),
            local_shell: settings.local_shell,
            error: None,
            note: None,
        }
    }
}

impl AppView {
    /// 从当前输入框构造设置（不落库）。
    fn build_settings(&self, cx: &App) -> Result<Settings, String> {
        let profile = match self.settings_ui.profile_kind {
            ProfileKind::Local => {
                let distro = widgets::input_value(&self.settings_ui.distro, cx)
                    .trim()
                    .to_string();
                if distro.is_empty() {
                    return Err("WSL 发行版名不能为空".to_string());
                }
                let tenant = widgets::input_value(&self.settings_ui.tenant, cx)
                    .trim()
                    .to_string();
                if tenant.is_empty() {
                    return Err("boxes 租户 id 不能为空".to_string());
                }
                Profile::LocalWsl { distro, tenant }
            }
            ProfileKind::Remote => {
                let remote = RemoteProfile {
                    infer_url: widgets::input_value(&self.settings_ui.infer_url, cx)
                        .trim()
                        .to_string(),
                    infer_token_file: widgets::input_value(&self.settings_ui.infer_token_file, cx)
                        .trim()
                        .to_string(),
                    khala_read_url: widgets::input_value(&self.settings_ui.khala_read_url, cx)
                        .trim()
                        .to_string(),
                    khala_read_token_file: widgets::input_value(
                        &self.settings_ui.khala_read_token_file,
                        cx,
                    )
                    .trim()
                    .to_string(),
                    khala_write_url: widgets::input_value(&self.settings_ui.khala_write_url, cx)
                        .trim()
                        .to_string(),
                    khala_write_token_file: widgets::input_value(
                        &self.settings_ui.khala_write_token_file,
                        cx,
                    )
                    .trim()
                    .to_string(),
                    boxes_url: widgets::input_value(&self.settings_ui.boxes_url, cx)
                        .trim()
                        .to_string(),
                    boxes_token_file: widgets::input_value(&self.settings_ui.boxes_token_file, cx)
                        .trim()
                        .to_string(),
                    boxes_tenant: widgets::input_value(&self.settings_ui.boxes_tenant, cx)
                        .trim()
                        .to_string(),
                };
                if remote.infer_url.is_empty() {
                    return Err("远端模式需要填写 infer URL".to_string());
                }
                Profile::Remote { remote }
            }
        };
        let provider = ProviderConfig {
            model: widgets::input_value(&self.settings_ui.model, cx)
                .trim()
                .to_string(),
            base_url: widgets::input_value(&self.settings_ui.base_url, cx)
                .trim()
                .to_string(),
        };
        let last_agent = if self.chat.agent_id.is_empty() {
            self.settings.last_agent.clone()
        } else {
            Some(self.chat.agent_id.clone())
        };
        Ok(Settings {
            profile,
            provider,
            theme: crate::theme::theme_from_index(self.settings_ui.theme_index),
            last_agent,
            local_shell: self.settings_ui.local_shell,
        })
    }

    /// 保存设置并连接后端。
    pub(crate) fn save_and_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = match self.build_settings(cx) {
            Ok(settings) => settings,
            Err(error) => {
                self.settings_ui.error = Some(error);
                cx.notify();
                return;
            }
        };
        if let Err(error) = self.settings_store.save(&settings) {
            self.settings_ui.error = Some(format!("保存设置失败：{error}"));
            cx.notify();
            return;
        }
        self.settings = settings.clone();
        crate::theme::apply_theme(settings.theme, Some(window), &mut *cx);
        let key = widgets::input_value(&self.settings_ui.api_key, cx);
        let api_key = if key.trim().is_empty() {
            None
        } else {
            Some(key.trim().to_string())
        };
        widgets::set_input_value(&self.settings_ui.api_key, "", window, cx);
        self.settings_ui.error = None;
        self.settings_ui.note = Some("设置已保存，正在连接后端…".to_string());
        self.connection = ConnectionState::Connecting;
        self.chat.error = None;
        self.worker.send(Command::Connect { settings, api_key });
        cx.notify();
    }

    /// 停止本地后端（远端模式只断开）。
    pub(crate) fn stop_backend(&mut self, cx: &mut Context<Self>) {
        match self.build_settings(cx) {
            Ok(settings) => {
                self.settings = settings.clone();
                let _ = self.settings_store.save(&settings);
                self.worker.send(Command::StopBackend { settings });
                self.settings_ui.error = None;
                self.settings_ui.note = Some("已请求停止/断开后端".to_string());
            }
            Err(error) => {
                self.settings_ui.error = Some(error);
            }
        }
        cx.notify();
    }
}

fn group(
    title: &'static str,
    description: Option<&'static str>,
    cx: &App,
    content: impl IntoElement,
) -> AnyElement {
    v_flex()
        .w_full()
        .gap(px(8.0))
        .child(widgets::section_label(title, cx))
        .when_some(description, |this, description| {
            this.child(widgets::hint(description, cx))
        })
        .child(content)
        .child(div().w_full().h(px(1.0)).bg(cx.theme().border))
        .into_any_element()
}

/// 渲染设置视图。
pub(crate) fn render(
    view: &mut AppView,
    _window: &mut Window,
    cx: &mut Context<AppView>,
) -> AnyElement {
    let colors = cx.theme().colors;
    let profile_index = view.settings_ui.profile_kind.index();
    let theme_index = view.settings_ui.theme_index;

    let mut body = v_flex().w_full().max_w(px(880.0)).gap(px(16.0)).p(px(20.0));
    body = body.child(widgets::page_title("设置", cx));
    if let Some(error) = &view.settings_ui.error {
        body = body.child(widgets::error_text(error.clone(), cx));
    }
    if let Some(note) = &view.settings_ui.note {
        body = body.child(widgets::hint(note.clone(), cx));
    }

    // 连接方式
    body = body.child(group(
        "连接方式",
        Some("本地 WSL2 后端会自包含 infer + boxes + khala；远端模式连接已部署的 irisOS 对外 HTTP 入口。"),
        cx,
        RadioGroup::horizontal("settings-profile")
            .children(["本地 WSL2 后端", "远端 irisOS"])
            .selected_index(Some(profile_index))
            .on_change(cx.listener(|view, index, _, cx| {
                view.settings_ui.profile_kind = ProfileKind::from_index(*index);
                cx.notify();
            })),
    ));

    // 外观
    body = body.child(group(
        "外观",
        Some("主题切换即时生效并保存。"),
        cx,
        RadioGroup::horizontal("settings-theme")
            .children(["跟随系统", "亮色", "暗色"])
            .selected_index(Some(theme_index))
            .on_change(cx.listener(|view, index, window, cx| {
                view.settings_ui.theme_index = *index;
                let choice = crate::theme::theme_from_index(*index);
                view.settings.theme = choice;
                crate::theme::apply_theme(choice, Some(window), &mut *cx);
                let _ = view.settings_store.save(&view.settings);
                cx.notify();
            })),
    ));

    match view.settings_ui.profile_kind {
        ProfileKind::Local => {
            body = body.child(group(
                "本地 WSL2 后端",
                Some("首次连接会按需导入随应用分发的 iris-wsl-rootfs.tar，并在 wsl -d <发行版> 里启动 infer / boxes / khala。"),
                cx,
                v_flex()
                    .gap(px(10.0))
                    .child(
                        h_flex()
                            .gap(px(12.0))
                            .child(div().flex_1().child(widgets::field(
                                "WSL 发行版名",
                                Some("只允许字母、数字、连字符与下划线"),
                                cx,
                                Input::new(&view.settings_ui.distro),
                            )))
                            .child(div().flex_1().child(widgets::field(
                                "boxes 租户 id",
                                Some("沙盒面板与 infer 注入共用"),
                                cx,
                                Input::new(&view.settings_ui.tenant),
                            ))),
                    ),
            ));
            body = body.child(group(
                "模型提供方（infer）",
                Some("API key 只写入 WSL 后端的 0600 密钥文件，不保存在 Windows 设置里；留空保留已有密钥。"),
                cx,
                v_flex()
                    .gap(px(10.0))
                    .child(
                        h_flex()
                            .gap(px(12.0))
                            .child(div().flex_1().child(widgets::field(
                                "模型",
                                Some("默认 provider 的模型名"),
                                cx,
                                Input::new(&view.settings_ui.model),
                            )))
                            .child(div().flex_1().child(widgets::field(
                                "接口地址",
                                Some("OpenAI 兼容，填到 /v1；空用官方地址"),
                                cx,
                                Input::new(&view.settings_ui.base_url),
                            ))),
                    )
                    .child(widgets::field(
                        "API key（write-only）",
                        Some("只通过 wsl 标准输入传给后端，不落 Windows 磁盘"),
                        cx,
                        Input::new(&view.settings_ui.api_key),
                    )),
            ));
        }
        ProfileKind::Remote => {
            body = body.child(group(
                "远端 irisOS 入口",
                Some("token 文件放本地路径（~ 可展开）；填了 URL 就必须给对应 token 文件，不静默降级成匿名访问。"),
                cx,
                v_flex()
                    .gap(px(10.0))
                    .child(widgets::field(
                        "infer URL",
                        None,
                        cx,
                        Input::new(&view.settings_ui.infer_url),
                    ))
                    .child(widgets::field(
                        "infer token 文件",
                        None,
                        cx,
                        Input::new(&view.settings_ui.infer_token_file),
                    ))
                    .child(
                        h_flex()
                            .gap(px(12.0))
                            .child(div().flex_1().child(widgets::field(
                                "khala 读端点 URL",
                                None,
                                cx,
                                Input::new(&view.settings_ui.khala_read_url),
                            )))
                            .child(div().flex_1().child(widgets::field(
                                "khala 读 token 文件",
                                None,
                                cx,
                                Input::new(&view.settings_ui.khala_read_token_file),
                            ))),
                    )
                    .child(
                        h_flex()
                            .gap(px(12.0))
                            .child(div().flex_1().child(widgets::field(
                                "khala 写端点 URL（可空）",
                                Some("空表示只读"),
                                cx,
                                Input::new(&view.settings_ui.khala_write_url),
                            )))
                            .child(div().flex_1().child(widgets::field(
                                "khala 写 token 文件",
                                None,
                                cx,
                                Input::new(&view.settings_ui.khala_write_token_file),
                            ))),
                    )
                    .child(
                        h_flex()
                            .gap(px(12.0))
                            .child(div().flex_1().child(widgets::field(
                                "boxes 端点 URL（可空）",
                                None,
                                cx,
                                Input::new(&view.settings_ui.boxes_url),
                            )))
                            .child(div().flex_1().child(widgets::field(
                                "boxes token 文件",
                                None,
                                cx,
                                Input::new(&view.settings_ui.boxes_token_file),
                            )))
                            .child(div().w(px(140.0)).child(widgets::field(
                                "boxes 租户",
                                None,
                                cx,
                                Input::new(&view.settings_ui.boxes_tenant),
                            ))),
                    ),
            ));
        }
    }

    // 本机工具（MCP 形式提供给 infer）
    body = body.child(group(
        "本机工具（工具管理）",
        Some("开启后桌面端在随机回环端口上以 Bearer 鉴权的 MCP 端点暴露本机 shell 工具，经 iris.mcp 交给 infer。高风险：模型可直接在本机执行命令；只在本地 WSL2 后端可用。"),
        cx,
        h_flex()
            .items_center()
            .gap(px(10.0))
            .child(
                Switch::new("settings-local-shell")
                    .checked(view.settings_ui.local_shell)
                    .on_change(cx.listener(|view, checked, _, cx| {
                        view.settings_ui.local_shell = *checked;
                        cx.notify();
                    })),
            )
            .child(widgets::hint("向 infer 暴露本机 shell MCP 工具", cx)),
    ));

    // 操作按钮
    let stop_label = match view.settings_ui.profile_kind {
        ProfileKind::Local => "停止本地后端",
        ProfileKind::Remote => "断开连接",
    };
    body = body.child(
        h_flex()
            .items_center()
            .gap(px(10.0))
            .child(
                Button::new("settings-save")
                    .primary()
                    .label("保存并连接")
                    .on_click(cx.listener(|view, _, window, cx| view.save_and_connect(window, cx))),
            )
            .child(
                Button::new("settings-stop")
                    .ghost()
                    .label(stop_label)
                    .on_click(cx.listener(|view, _, _, cx| view.stop_backend(cx))),
            ),
    );

    // 状态
    let connection_ok = view.connection == ConnectionState::Ready;
    let connection_label = view.connection_label();
    body = body.child(group(
        "状态",
        None,
        cx,
        v_flex()
            .gap(px(8.0))
            .child(widgets::status_dot(connection_ok, &connection_label, cx))
            .child(
                h_flex()
                    .items_center()
                    .gap(px(14.0))
                    .child(widgets::status_dot(view.health.infer, "infer", cx))
                    .child(widgets::status_dot(view.health.khala, "khala", cx))
                    .child(widgets::status_dot(view.health.boxes, "boxes", cx)),
            )
            .child(widgets::hint(
                format!("数据目录：{}", view.data_dir.display()),
                cx,
            ))
            .child(widgets::hint(
                format!("设置文件：{}", view.settings_store.path().display()),
                cx,
            ))
            .child(widgets::hint(format!("iris-app {}", crate::version()), cx)),
    ));

    let _ = colors;
    div()
        .size_full()
        .min_h(px(0.0))
        .child(widgets::scroll_area(
            "settings-scroll",
            &view.settings_ui.scroll,
            body,
        ))
        .into_any_element()
}
