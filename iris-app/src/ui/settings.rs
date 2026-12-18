//! 设置视图：多层菜单（GPUI Kit `Settings`：分组 -> 页面 -> 设置组）。
//!
//! 页面：沙盒引擎（boxes 的套接字或命令行 + 默认租户 + 保存并连接）、模型、
//! WSL2 工具（部署 WSL2 + AlmaLinux + podman，与 boxes 无关的独立小工具）、外观、
//! 本机工具、关于。字段写入 `SettingsModel`（Entity），保存时组装成 [`Settings`]
//! 发出事件由 `AppView` 落盘并重连；API key 只以 write-only 输入框传入后端，
//! 不写进 settings.json。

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
use crate::settings::{BoxesEngine, ProviderConfig, Settings, ThemeChoice, WslDeployConfig};
use crate::ui::widgets;
use crate::worker::{ConnectionState, DeployReport};
use crate::wsl_deploy::{self, StepStatus};

/// boxes 引擎的接线方式（界面单选项）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineKind {
    /// 容器引擎套接字（unix:// / npipe:// / ssh://）。
    Socket,
    /// 容器引擎命令行（podman / docker / `wsl -d <发行版> -u iris podman`）。
    Cli,
}

impl EngineKind {
    /// 单选项标签（顺序与 index 一致）。
    pub const LABELS: [&'static str; 2] = ["容器引擎套接字", "容器引擎命令行"];

    fn index(self) -> usize {
        match self {
            Self::Socket => 0,
            Self::Cli => 1,
        }
    }

    fn from_index(index: usize) -> Self {
        match index {
            0 => Self::Socket,
            _ => Self::Cli,
        }
    }
}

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
    /// 停止并断开本机后端。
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
    /// 引擎接线方式。
    pub engine_kind: EngineKind,
    /// 引擎套接字端点。
    pub endpoint: Entity<InputState>,
    /// 引擎命令行。
    pub command: Entity<InputState>,
    /// 默认沙盒租户。
    pub tenant: Entity<InputState>,
    /// 模型名。
    pub model: Entity<InputState>,
    /// 接口地址。
    pub base_url: Entity<InputState>,
    /// API key（write-only）。
    pub api_key: Entity<InputState>,
    /// 主题。
    pub theme: ThemeChoice,
    /// 是否启用本机 shell MCP。
    pub local_shell: bool,
    /// WSL2 工具目标发行版。
    pub deploy_distro: Entity<InputState>,
    /// 是否正在部署。
    pub deploying: bool,
    /// 向导步骤状态。
    pub deploy_steps: Vec<DeployStepView>,
    /// 部署结果（装好的发行版与建议填进 boxes 的命令行）。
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
        let (engine_kind, endpoint, command) = match &settings.boxes {
            BoxesEngine::Socket { endpoint } => {
                (EngineKind::Socket, endpoint.clone(), "docker".to_string())
            }
            BoxesEngine::Cli { command } => (
                EngineKind::Cli,
                "unix:///var/run/docker.sock".to_string(),
                command.clone(),
            ),
        };
        let input =
            |window: &mut Window, cx: &mut Context<Self>, placeholder: &str, value: &str| {
                widgets::new_input(window, cx, placeholder, value)
            };
        let endpoint = input(
            window,
            cx,
            "unix:///var/run/docker.sock 或 npipe:////./pipe/docker_engine",
            &endpoint,
        );
        let command = input(
            window,
            cx,
            "podman、docker 或 wsl -d iris-app -u iris podman",
            &command,
        );
        let tenant = input(window, cx, "默认沙盒租户（如 iris）", &settings.tenant);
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
        let api_key = input(window, cx, "API key（write-only，留空保留已有密钥）", "");
        let deploy_distro = input(
            window,
            cx,
            "部署到哪条 WSL 发行版（如 iris-app）",
            &settings.wsl_deploy.distro,
        );
        Self {
            settings: settings.clone(),
            panel,
            engine_kind,
            endpoint,
            command,
            tenant,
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
        let boxes = match self.engine_kind {
            EngineKind::Socket => {
                let endpoint = widgets::input_value(&self.endpoint, cx).trim().to_string();
                if endpoint.is_empty() {
                    return Err(
                        "引擎套接字不能为空（如 unix:///var/run/docker.sock 或 npipe:////./pipe/docker_engine）"
                            .to_string(),
                    );
                }
                if !(endpoint.starts_with("unix://")
                    || endpoint.starts_with("npipe://")
                    || endpoint.starts_with("ssh://")
                    || endpoint.starts_with('/'))
                {
                    return Err(
                        "引擎套接字必须是 unix://、npipe://、ssh:// 开头或绝对路径".to_string()
                    );
                }
                BoxesEngine::Socket { endpoint }
            }
            EngineKind::Cli => {
                let command = widgets::input_value(&self.command, cx).trim().to_string();
                if command.is_empty() {
                    return Err(
                        "引擎命令行不能为空（如 podman、docker 或 wsl -d iris-app -u iris podman）"
                            .to_string(),
                    );
                }
                BoxesEngine::Cli { command }
            }
        };
        let tenant = widgets::input_value(&self.tenant, cx).trim().to_string();
        if tenant.is_empty() {
            return Err("默认沙盒租户不能为空（如 iris）".to_string());
        }
        settings.provider = ProviderConfig {
            model: widgets::input_value(&self.model, cx).trim().to_string(),
            base_url: widgets::input_value(&self.base_url, cx).trim().to_string(),
        };
        settings.boxes = boxes;
        settings.tenant = tenant;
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
        // WSL2 工具只看自己的一个字段：不要求沙盒引擎已经填对（它跟 boxes 无关，
        // 部署期间用户可以继续改 boxes 的设置）。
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

    /// 部署结束：成功时记下可用的引擎命令行，失败时记下错误。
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

fn engine_group(model: Entity<SettingsModel>, kind: EngineKind) -> SettingGroup {
    let radio_model = model.clone();
    let group = SettingGroup::new()
        .title("沙盒引擎（boxes）")
        .item(
            SettingItem::new(
                "引擎接线方式",
                SettingField::<SharedString>::render(move |_, _, cx| {
                    let current = radio_model.read(cx).engine_kind.index();
                    let entity = radio_model.clone();
                    RadioGroup::horizontal("settings-engine-radio")
                        .children(EngineKind::LABELS)
                        .selected_index(Some(current))
                        .on_change(move |index, _, cx| {
                            let kind = EngineKind::from_index(*index);
                            entity.update(cx, |model, cx| {
                                model.engine_kind = kind;
                                cx.notify();
                            });
                        })
                }),
            )
            .id("engine-kind")
            .description(
                "套接字：直接连容器引擎的 API（Docker Desktop 的命名管道或 Linux 的 unix://）；命令行：调 podman / docker，可以是带前缀的命令（如 wsl -d iris-app -u iris podman）。",
            ),
        )
        .item(input_item(
            model.clone(),
            "field-tenant",
            "默认沙盒租户",
            Some("初始沙箱的租户 id；其余沙箱在沙盒面板里新建、切换、删除"),
            |model| model.tenant.clone(),
        ));
    match kind {
        EngineKind::Socket => group.item(input_item(
            model,
            "field-engine-endpoint",
            "引擎套接字",
            Some("unix:///var/run/docker.sock、npipe:////./pipe/docker_engine 或 ssh://user@host[:port]"),
            |model| model.endpoint.clone(),
        )),
        EngineKind::Cli => group.item(input_item(
            model,
            "field-engine-command",
            "引擎命令行",
            Some("podman、docker 或 wsl -d iris-app -u iris podman；命令按空白切成程序与固定参数"),
            |model| model.command.clone(),
        )),
    }
}

fn connection_label(state: &ConnectionState) -> &'static str {
    match state {
        ConnectionState::Connecting => "正在连接…",
        ConnectionState::Ready => "已连接",
        ConnectionState::Disconnected => "未连接",
        ConnectionState::Error(_) => "连接失败",
    }
}

fn save_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new()
        .title("本机后端")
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
                                .label("保存并连接")
                                .on_click(move |_, window, cx| {
                                    save_entity
                                        .update(cx, |model, cx| model.save_and_connect(window, cx));
                                }),
                        )
                        .child(
                            Button::new("settings-stop-backend")
                                .outline()
                                .label("停止本机后端")
                                .on_click(move |_, _, cx| {
                                    stop_entity.update(cx, |model, cx| model.stop_backend(cx));
                                }),
                        ),
                )
                .child(widgets::hint(
                    "保存后立即拉起本机 infer / boxes / khala 并重连；API key 只写进数据目录下权限 0600 的密钥文件，不进 settings.json。",
                    cx,
                ))
        }))
}

fn model_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new()
        .title("模型提供方（infer）")
        .item(input_item(
            model.clone(),
            "field-model",
            "模型",
            Some("默认 provider 的模型名，如 gpt-4o-mini"),
            |model| model.model.clone(),
        ))
        .item(input_item(
            model.clone(),
            "field-base-url",
            "接口地址",
            Some("OpenAI 兼容，填到 /v1；空用官方地址"),
            |model| model.base_url.clone(),
        ))
        .item(input_item(
            model,
            "field-api-key",
            "API key（write-only）",
            Some("写进本机密钥文件，不落 settings.json；留空保留已有密钥"),
            |model| model.api_key.clone(),
        ))
}

fn deploy_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new().title("工具选项").item(input_item(
        model,
        "field-deploy-distro",
        "部署到哪条 WSL 发行版",
        Some("默认 iris-app；已存在则复用，缺失则从 AlmaLinux 官方镜像导入"),
        |model| model.deploy_distro.clone(),
    ))
}

fn deploy_steps_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new()
        .title("部署步骤")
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
                            "{} 已就绪。把 boxes 引擎设为「容器引擎命令行」并填 `{}`，再保存并连接。",
                            report.distro, report.boxes_cli
                        ))
                        .text_size(px(13.0))
                        .text_color(colors.foreground),
                    )
                })
                .child(
                    Button::new("deploy-wsl2")
                        .primary()
                        .icon(Icon::new(IconName::Play))
                        .label(if deploying { "正在部署…" } else { "开始部署" })
                        .loading(deploying)
                        .disabled(deploying)
                        .on_click(move |_, _, cx| {
                            start_entity.update(cx, |model, cx| model.start_deploy(cx));
                        }),
                )
                .child(widgets::hint(
                    "联网部署：下载并校验 AlmaLinux 10 官方 WSL 镜像 → 导入发行版 → 安装 podman → 创建 iris 用户（rootless podman 需要 subuid/subgid）→ 验证 podman。这是和 boxes 无关的独立工具，不改动当前设置；启用 WSL2 需要管理员权限，必要时重启 Windows 后重试。",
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
        .description("主题切换即时生效并保存"),
    )
}

fn tools_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new().title("本机工具").item(
        SettingItem::new(
            "本机 shell MCP",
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
        .description(
            "向 infer 暴露本机 shell 工具（随机端口 + 随机 Bearer 凭据；高风险，默认关闭）",
        ),
    )
}

fn about_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new()
        .title("当前状态")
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
    let (engine_kind, panel) = {
        let model_ref = model.read(cx);
        (model_ref.engine_kind, model_ref.panel.clone())
    };
    let backend_page = SettingPage::new("沙盒引擎")
        .icon(Icon::new(IconName::Settings))
        .description("boxes 用套接字还是命令行接容器引擎；infer / boxes / khala 都是本机原生进程，由应用自己拉起。")
        .group(engine_group(model.clone(), engine_kind))
        .group(save_group(model.clone()));

    let model_page = SettingPage::new("模型")
        .icon(Icon::new(IconName::Settings))
        .description("infer 默认 provider 的模型与接口地址；API key 只写不读。")
        .group(model_group(model.clone()))
        .group(save_group(model.clone()));

    let deploy_page = SettingPage::new("WSL2 工具")
        .icon(Icon::new(IconName::Play))
        .description("在新系统里联网部署 WSL2 + AlmaLinux 10 + podman；与 boxes 无关，装好后把引擎命令行指向它即可。")
        .group(deploy_group(model.clone()))
        .group(deploy_steps_group(model.clone()));

    let appearance_page = SettingPage::new("外观")
        .icon(Icon::new(IconName::Settings))
        .resettable(false)
        .group(appearance_group(model.clone()));

    let tools_page = SettingPage::new("本机工具")
        .icon(Icon::new(IconName::Settings))
        .description("高风险能力默认关闭。")
        .group(tools_group(model.clone()))
        .group(save_group(model.clone()));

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
                .section(
                    SettingSection::new("后端")
                        .page(backend_page)
                        .page(model_page),
                )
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
