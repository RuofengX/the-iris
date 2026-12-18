//! 设置视图：多层菜单（GPUI Kit `Settings`：分组 -> 页面 -> 设置组）。
//!
//! 六个页面：开始使用（容器引擎 + 模型 + API key + 保存并连接）、WSL2 工具、外观、
//! 本机工具、关于。页面文案只用人话：不出现「套接字」「租户」「MCP」这类词。
//! 字段写入 `SettingsModel`（Entity），保存时组装成 [`Settings`] 发出事件由
//! `AppView` 落盘并重连；API key 只写不读，不写进 settings.json。

use std::path::Path;

use gpui_kit::base::Disableable as _;
use gpui_kit::component::group_box::GroupBoxVariant;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::radio::RadioGroup;
use gpui_kit::component::setting::{
    SettingField, SettingGroup, SettingItem, SettingPage, SettingSection,
    Settings as SettingsPanel, SettingsState as SettingsPanelState,
};
use gpui_kit::component::stepper::{Stepper, StepperItem};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, EventEmitter, IntoElement, SharedString, Window, div, px,
};

use crate::app::AppView;
use crate::settings::{ContainerEngine, ProviderConfig, Settings, ThemeChoice, WslDeployConfig};
use crate::ui::widgets;
use crate::worker::{ConnectionState, DeployReport};
use crate::wsl_deploy::{self, StepStatus};

/// 设置模型发出的事件，由 `AppView` 订阅并执行副作用。
#[derive(Clone, Debug)]
pub enum SettingsEvent {
    /// 保存设置并重连。
    SaveAndConnect {
        /// 新设置。
        settings: Settings,
        /// 新的 API key（空为保留已有密钥）。
        api_key: Option<String>,
    },
    /// 停止并断开后台服务。
    StopBackend,
    /// 主题切换即时生效并保存。
    ThemeChanged(ThemeChoice),
    /// 开始部署 WSL2 + AlmaLinux + podman。
    StartDeploy {
        /// 含工具选项的设置。
        settings: Settings,
    },
}

/// 向导步骤的界面状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepState {
    /// 尚未执行。
    Pending,
    /// 进行中。
    Running,
    /// 完成。
    Ok,
    /// 失败。
    Failed,
}

impl StepState {
    fn label(self) -> &'static str {
        match self {
            Self::Pending => "待执行",
            Self::Running => "进行中",
            Self::Ok => "完成",
            Self::Failed => "失败",
        }
    }
}

/// 单步向导状态（标题 + 状态 + 说明）。
#[derive(Clone, Debug)]
pub struct DeployStepView {
    /// 步骤标题。
    pub label: String,
    /// 状态。
    pub state: StepState,
    /// 最近一条说明。
    pub message: String,
}

/// 设置视图模型：所有表单控件的状态与动作都在这里，页面渲染通过 `Entity` 共享。
pub struct SettingsModel {
    /// 已保存设置的副本（用于保留未在表单里单独编辑的字段）。
    pub settings: Settings,
    /// GPUI Kit `Settings` 的选中页/搜索状态。
    pub panel: Entity<SettingsPanelState>,
    /// 容器引擎（命令或地址，留空自动探测）。
    pub engine: Entity<InputState>,
    /// 模型名。
    pub model: Entity<InputState>,
    /// 接口地址。
    pub base_url: Entity<InputState>,
    /// API key（只写不读）。
    pub api_key: Entity<InputState>,
    /// 主题。
    pub theme: ThemeChoice,
    /// 是否允许模型在本机执行 shell 命令。
    pub local_shell: bool,
    /// WSL2 工具目标发行版。
    pub deploy_distro: Entity<InputState>,
    /// 是否正在部署。
    pub deploying: bool,
    /// 向导步骤状态。
    pub deploy_steps: Vec<DeployStepView>,
    /// 部署结果（装好的发行版与建议填的命令）。
    pub deploy_result: Option<DeployReport>,
    /// 部署错误。
    pub deploy_error: Option<String>,
    /// 保存/连接错误。
    pub save_error: Option<String>,
    /// 连接状态（由 AppView 更新）。
    pub connection: ConnectionState,
    /// 数据目录（关于页）。
    pub data_dir: String,
    /// 设置文件路径（关于页）。
    pub settings_path: String,
    /// 应用版本。
    pub version: String,
}

impl EventEmitter<SettingsEvent> for SettingsModel {}

impl SettingsModel {
    /// 创建模型，并用当前设置初始化所有输入框。
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        settings: &Settings,
        data_dir: &Path,
        settings_path: &Path,
        connection: ConnectionState,
    ) -> Self {
        let panel = cx.new(|cx| SettingsPanelState::new(window, cx));
        let input =
            |window: &mut Window, cx: &mut Context<Self>, placeholder: &str, value: &str| {
                widgets::new_input(window, cx, placeholder, value)
            };
        let engine = input(
            window,
            cx,
            "留空自动识别；也可以填 docker、podman 或引擎地址",
            &settings.engine.value,
        );
        let model_input = input(
            window,
            cx,
            "模型名（如 gpt-4o-mini）",
            &settings.provider.model,
        );
        let base_url = input(
            window,
            cx,
            "接口地址（OpenAI 兼容，填到 /v1；空用官方地址）",
            &settings.provider.base_url,
        );
        let api_key = input(window, cx, "留空保留已有密钥", "");
        let deploy_distro = input(
            window,
            cx,
            "发行版名（默认 iris-app）",
            &settings.wsl_deploy.distro,
        );
        Self {
            settings: settings.clone(),
            panel,
            engine,
            model: model_input,
            base_url,
            api_key,
            theme: settings.theme,
            local_shell: settings.local_shell,
            deploy_distro,
            deploying: false,
            deploy_steps: new_deploy_steps(),
            deploy_result: None,
            deploy_error: None,
            save_error: None,
            connection,
            data_dir: data_dir.display().to_string(),
            settings_path: settings_path.display().to_string(),
            version: crate::version().to_string(),
        }
    }

    /// 更新连接状态展示。
    pub fn set_connection(&mut self, state: ConnectionState, cx: &mut Context<Self>) {
        if self.connection != state {
            self.connection = state;
            cx.notify();
        }
    }

    fn collect(&self, cx: &App) -> Result<(Settings, Option<String>), String> {
        let mut settings = self.settings.clone();
        settings.engine = ContainerEngine {
            value: widgets::input_value(&self.engine, cx).trim().to_string(),
        };
        settings.provider = ProviderConfig {
            model: widgets::input_value(&self.model, cx).trim().to_string(),
            base_url: widgets::input_value(&self.base_url, cx).trim().to_string(),
        };
        settings.theme = self.theme;
        settings.local_shell = self.local_shell;
        let deploy_distro = {
            let raw = widgets::input_value(&self.deploy_distro, cx)
                .trim()
                .to_string();
            if raw.is_empty() {
                "iris-app".to_string()
            } else {
                raw
            }
        };
        settings.wsl_deploy = WslDeployConfig {
            distro: deploy_distro,
        };
        let api_key = widgets::input_value(&self.api_key, cx).trim().to_string();
        let api_key = (!api_key.is_empty()).then_some(api_key);
        Ok((settings, api_key))
    }

    fn save_and_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (settings, api_key) = match self.collect(cx) {
            Ok(values) => values,
            Err(error) => {
                self.save_error = Some(error);
                cx.notify();
                return;
            }
        };
        self.save_error = None;
        self.settings = settings.clone();
        if api_key.is_some() {
            widgets::set_input_value(&self.api_key, "", window, cx);
        }
        cx.emit(SettingsEvent::SaveAndConnect { settings, api_key });
        cx.notify();
    }

    fn stop_backend(&mut self, cx: &mut Context<Self>) {
        cx.emit(SettingsEvent::StopBackend);
        cx.notify();
    }

    fn start_deploy(&mut self, cx: &mut Context<Self>) {
        if self.deploying {
            return;
        }
        let distro = widgets::input_value(&self.deploy_distro, cx)
            .trim()
            .to_string();
        let distro = if distro.is_empty() {
            "iris-app".to_string()
        } else {
            distro
        };
        let mut settings = self.settings.clone();
        settings.wsl_deploy = WslDeployConfig { distro };
        self.save_error = None;
        self.deploy_error = None;
        self.deploy_result = None;
        self.deploying = true;
        self.deploy_steps = new_deploy_steps();
        cx.emit(SettingsEvent::StartDeploy { settings });
        cx.notify();
    }

    /// 处理一条部署进度事件。
    pub fn on_deploy_progress(
        &mut self,
        step: usize,
        status: StepStatus,
        message: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.deploy_steps.get_mut(step) {
            view.state = match status {
                StepStatus::Running => StepState::Running,
                StepStatus::Ok => StepState::Ok,
                StepStatus::Failed => StepState::Failed,
            };
            view.message = message;
        }
        cx.notify();
    }

    /// 部署结束：成功时记下可用的命令，失败时记下错误。
    pub fn on_deploy_finished(
        &mut self,
        result: Result<DeployReport, String>,
        cx: &mut Context<Self>,
    ) {
        self.deploying = false;
        match result {
            Ok(report) => {
                self.deploy_error = None;
                self.deploy_result = Some(report);
            }
            Err(error) => {
                self.deploy_error = Some(error);
            }
        }
        cx.notify();
    }
}

impl Render for SettingsModel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        // 设置模型不单独渲染，作为 AppView 的状态载体。
        div()
    }
}

fn new_deploy_steps() -> Vec<DeployStepView> {
    wsl_deploy::STEPS
        .iter()
        .map(|label| DeployStepView {
            label: (*label).to_string(),
            state: StepState::Pending,
            message: String::new(),
        })
        .collect()
}

fn input_item(
    model: Entity<SettingsModel>,
    id: &'static str,
    title: &'static str,
    description: Option<&'static str>,
    pick: fn(&SettingsModel) -> Entity<InputState>,
) -> SettingItem {
    let field = SettingField::<SharedString>::render(move |_, _, cx| {
        let input = pick(model.read(cx));
        Input::new(&input).w(px(340.0))
    });
    let item = SettingItem::new(title, field).id(id);
    match description {
        Some(description) => item.description(description),
        None => item,
    }
}

fn connection_label(state: &ConnectionState) -> &'static str {
    match state {
        ConnectionState::Connecting => "正在启动…",
        ConnectionState::Ready => "运行中",
        ConnectionState::Disconnected => "已停止",
        ConnectionState::Error(_) => "启动失败",
    }
}

fn status_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new()
        .title("运行状态")
        .item(SettingItem::render(move |_, _, cx| {
            let state = model.read(cx).connection.clone();
            let error = model.read(cx).save_error.clone();
            let save_entity = model.clone();
            let stop_entity = model.clone();
            v_flex()
                .w_full()
                .gap(px(8.0))
                .child(widgets::status_dot(
                    state == ConnectionState::Ready,
                    connection_label(&state),
                    cx,
                ))
                .when_some(error, |this, error| {
                    this.child(widgets::error_text(error, cx))
                })
                .child(
                    h_flex()
                        .gap(px(8.0))
                        .child(
                            Button::new("settings-save-connect")
                                .primary()
                                .icon(Icon::new(IconName::Check))
                                .label("保存并开始")
                                .on_click(move |_, window, cx| {
                                    save_entity
                                        .update(cx, |model, cx| model.save_and_connect(window, cx));
                                }),
                        )
                        .child(
                            Button::new("settings-stop-backend")
                                .outline()
                                .label("停止")
                                .on_click(move |_, _, cx| {
                                    stop_entity.update(cx, |model, cx| model.stop_backend(cx));
                                }),
                        ),
                )
        }))
}

fn engine_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new()
        .title("智能体运行在哪")
        .item(input_item(
            model,
            "field-engine",
            "容器引擎",
            Some("留空会自动找你电脑上的 Docker 或 Podman；也可以用 WSL2 工具装好后填 wsl -d iris-app -u iris podman，或填引擎地址（unix://…、npipe://…）"),
            |model| model.engine.clone(),
        ))
}

fn model_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new()
        .title("模型")
        .item(input_item(
            model.clone(),
            "field-model",
            "模型名",
            Some("比如 gpt-4o-mini、deepseek-chat"),
            |model| model.model.clone(),
        ))
        .item(input_item(
            model.clone(),
            "field-base-url",
            "接口地址",
            Some("OpenAI 兼容的地址，填到 /v1 为止；留空用官方地址"),
            |model| model.base_url.clone(),
        ))
        .item(input_item(
            model,
            "field-api-key",
            "API key",
            Some("只写不读：保存后不再显示；留空就是沿用上次填的"),
            |model| model.api_key.clone(),
        ))
}

fn deploy_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new().title("装到哪").item(input_item(
        model,
        "field-deploy-distro",
        "WSL 发行版名",
        Some("默认 iris-app；已经有同名发行版会直接用它"),
        |model| model.deploy_distro.clone(),
    ))
}

fn deploy_steps_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new()
        .title("安装进度")
        .item(SettingItem::render(move |_, _, cx| {
            let model_ref = model.read(cx);
            let deploying = model_ref.deploying;
            let steps = model_ref.deploy_steps.clone();
            let error = model_ref.deploy_error.clone();
            let result = model_ref.deploy_result.clone();
            let current = steps
                .iter()
                .position(|step| step.state == StepState::Running)
                .or_else(|| {
                    steps
                        .iter()
                        .rposition(|step| step.state == StepState::Ok || step.state == StepState::Failed)
                })
                .unwrap_or(0);
            let colors = cx.theme().colors;
            let items = steps.iter().enumerate().map(|(index, step)| {
                let title = format!("{}. {} · {}", index + 1, step.label, step.state.label());
                let message = step.message.clone();
                StepperItem::new().child(
                    v_flex()
                        .gap(px(2.0))
                        .child(
                            Label::new(title)
                                .text_size(px(13.0))
                                .text_color(colors.foreground),
                        )
                        .when(!message.is_empty(), |this| {
                            this.child(
                                Label::new(message)
                                    .text_size(px(12.0))
                                    .text_color(colors.muted_foreground),
                            )
                        }),
                )
            });
            let start_entity = model.clone();
            v_flex()
                .w_full()
                .gap(px(10.0))
                .child(
                    Stepper::new("deploy-stepper")
                        .vertical()
                        .disabled(true)
                        .selected_index(current)
                        .items(items),
                )
                .when_some(error, |this, error| this.child(widgets::error_text(error, cx)))
                .when_some(result, |this, report| {
                    this.child(
                        Label::new(format!(
                            "装好了。回「开始使用」，在「容器引擎」里填「{}」，再点「保存并开始」。",
                            report.boxes_cli
                        ))
                        .text_size(px(13.0))
                        .text_color(colors.foreground),
                    )
                })
                .child(
                    Button::new("deploy-wsl2")
                        .primary()
                        .icon(Icon::new(IconName::Play))
                        .label(if deploying { "正在安装…" } else { "开始安装" })
                        .loading(deploying)
                        .disabled(deploying)
                        .on_click(move |_, _, cx| {
                            start_entity.update(cx, |model, cx| model.start_deploy(cx));
                        }),
                )
                .child(widgets::hint(
                    "需要联网；启用 WSL2 要管理员权限，可能要重启电脑后再点一次。",
                    cx,
                ))
        }))
}

fn appearance_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new().title("界面").item(
        SettingItem::new(
            "主题",
            SettingField::<SharedString>::render(move |_, _, cx| {
                let current = crate::theme::theme_index(model.read(cx).theme);
                let entity = model.clone();
                RadioGroup::horizontal("settings-theme-radio")
                    .children(["跟随系统", "亮色", "暗色"])
                    .selected_index(Some(current))
                    .on_change(move |index, _, cx| {
                        let choice = crate::theme::theme_from_index(*index);
                        entity.update(cx, |model, cx| {
                            model.theme = choice;
                            cx.emit(SettingsEvent::ThemeChanged(choice));
                            cx.notify();
                        });
                    })
            }),
        )
        .id("theme")
        .description("切换后立即生效"),
    )
}

fn tools_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new().title("本机工具").item(
        SettingItem::new(
            "允许模型直接操作这台电脑",
            SettingField::switch(
                {
                    let model = model.clone();
                    move |cx: &App| model.read(cx).local_shell
                },
                {
                    let model = model.clone();
                    move |checked: bool, cx: &mut App| {
                        model.update(cx, |model, cx| {
                            model.local_shell = checked;
                            cx.notify();
                        });
                    }
                },
            ),
        )
        .id("local-shell")
        .description("打开后，模型可以在你的电脑上执行命令（不经过沙盒）。风险很高，默认关闭。"),
    )
}

fn about_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new()
        .title("关于")
        .item(SettingItem::render(move |_, _, cx| {
            let model_ref = model.read(cx);
            let state = model_ref.connection.clone();
            let data_dir = model_ref.data_dir.clone();
            let settings_path = model_ref.settings_path.clone();
            let version = model_ref.version.clone();
            v_flex()
                .w_full()
                .gap(px(6.0))
                .child(widgets::status_dot(
                    state == ConnectionState::Ready,
                    connection_label(&state),
                    cx,
                ))
                .child(
                    Label::new(format!("版本 {version}"))
                        .text_size(px(12.0))
                        .text_color(cx.theme().muted_foreground),
                )
                .child(
                    Label::new(format!("数据目录：{data_dir}"))
                        .text_size(px(12.0))
                        .text_color(cx.theme().muted_foreground),
                )
                .child(
                    Label::new(format!("设置文件：{settings_path}"))
                        .text_size(px(12.0))
                        .text_color(cx.theme().muted_foreground),
                )
        }))
}

/// 渲染设置视图：从 GPUI Kit `Settings` 左侧多层菜单进入各个页面与设置组。
pub(crate) fn render(
    view: &mut AppView,
    _window: &mut Window,
    cx: &mut Context<AppView>,
) -> AnyElement {
    let model = view.settings_ui.clone();
    let panel = model.read(cx).panel.clone();

    let start_page = SettingPage::new("开始使用")
        .icon(Icon::new(IconName::Settings))
        .description("填好模型和 API key 就能开始对话；容器引擎留空会自动识别。")
        .group(model_group(model.clone()))
        .group(engine_group(model.clone()))
        .group(status_group(model.clone()));

    let deploy_page = SettingPage::new("WSL2 工具")
        .icon(Icon::new(IconName::Play))
        .description("电脑上没有容器引擎时，用它联网装一个（WSL2 + AlmaLinux + podman）。")
        .group(deploy_group(model.clone()))
        .group(deploy_steps_group(model.clone()));

    let appearance_page = SettingPage::new("外观")
        .icon(Icon::new(IconName::Settings))
        .resettable(false)
        .group(appearance_group(model.clone()));

    let tools_page = SettingPage::new("本机工具")
        .icon(Icon::new(IconName::Settings))
        .group(tools_group(model.clone()))
        .group(status_group(model.clone()));

    let about_page = SettingPage::new("关于")
        .icon(Icon::new(IconName::Settings))
        .resettable(false)
        .group(about_group(model));

    div()
        .size_full()
        .min_h(px(0.0))
        .child(
            SettingsPanel::new("iris-settings")
                .state(&panel)
                .sidebar_width(px(230.0))
                .with_group_variant(GroupBoxVariant::Outline)
                .section(SettingSection::new("基本").page(start_page))
                .section(SettingSection::new("工具").page(deploy_page))
                .section(
                    SettingSection::new("应用")
                        .page(appearance_page)
                        .page(tools_page)
                        .page(about_page),
                ),
        )
        .into_any_element()
}
