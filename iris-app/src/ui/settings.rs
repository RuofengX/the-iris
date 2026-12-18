//! 设置视图：多层菜单（GPUI Kit `Settings`：分组 -> 页面 -> 设置组）。
//!
//! 页面：后端（主后端 + 四种 boxes 后端 + 远端入口）、模型、WSL2 一键部署、外观、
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
use crate::settings::{
    BoxesBackend, Profile, ProviderConfig, RemoteProfile, Settings, ThemeChoice, WslDeployConfig,
};
use crate::ui::widgets;
use crate::worker::ConnectionState;
use crate::wsl_deploy::{self, StepStatus};

/// 主后端类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileKind {
    /// 本地 WSL2 发行版（自包含后端）。
    LocalWsl,
    /// 远端 irisOS / 已部署的 HTTP 入口。
    Remote,
}

impl ProfileKind {
    fn index(self) -> usize {
        match self {
            Self::LocalWsl => 0,
            Self::Remote => 1,
        }
    }

    fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Remote,
            _ => Self::LocalWsl,
        }
    }
}

/// boxes 沙盒后端类型（四种）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoxesKind {
    /// podman（irisOS 原生）。
    Podman,
    /// Docker 引擎。
    Docker,
    /// WSL2（AlmaLinux 镜像中的 podman）。
    Wsl2,
    /// SSH 远端引擎。
    Ssh,
}

impl BoxesKind {
    /// 单选项标签（顺序与 index 一致）。
    pub const LABELS: [&'static str; 4] = [
        "podman（irisOS 原生）",
        "docker",
        "wsl2（AlmaLinux 镜像中的 podman）",
        "ssh",
    ];

    fn index(self) -> usize {
        match self {
            Self::Podman => 0,
            Self::Docker => 1,
            Self::Wsl2 => 2,
            Self::Ssh => 3,
        }
    }

    fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Docker,
            2 => Self::Wsl2,
            3 => Self::Ssh,
            _ => Self::Podman,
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
        /// 新的 API key（空为保留后端已有密钥）。
        api_key: Option<String>,
    },
    /// 停止并断开本地后端。
    StopBackend {
        /// 当前设置。
        settings: Settings,
    },
    /// 主题切换即时生效并保存。
    ThemeChanged(ThemeChoice),
    /// 开始 WSL2 一键部署。
    StartDeploy {
        /// 含向导选项的设置。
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
    /// 主后端类型。
    pub profile_kind: ProfileKind,
    /// 本地 WSL2 发行版名。
    pub distro: Entity<InputState>,
    /// 本地/远端 boxes 租户。
    pub tenant: Entity<InputState>,
    /// 远端 infer URL。
    pub infer_url: Entity<InputState>,
    /// 远端 infer token 文件。
    pub infer_token_file: Entity<InputState>,
    /// 远端 khala 读端点。
    pub khala_read_url: Entity<InputState>,
    /// 远端 khala 读 token 文件。
    pub khala_read_token_file: Entity<InputState>,
    /// 远端 khala 写端点。
    pub khala_write_url: Entity<InputState>,
    /// 远端 khala 写 token 文件。
    pub khala_write_token_file: Entity<InputState>,
    /// 远端 boxes 端点。
    pub boxes_url: Entity<InputState>,
    /// 远端 boxes token 文件。
    pub boxes_token_file: Entity<InputState>,
    /// 远端 boxes 租户。
    pub boxes_tenant: Entity<InputState>,
    /// boxes 后端类型。
    pub boxes_kind: BoxesKind,
    /// Docker 引擎端点。
    pub docker_endpoint: Entity<InputState>,
    /// WSL2 boxes 发行版名。
    pub boxes_wsl_distro: Entity<InputState>,
    /// SSH 引擎端点。
    pub ssh_endpoint: Entity<InputState>,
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
    /// 部署向导目标发行版。
    pub deploy_distro: Entity<InputState>,
    /// 后端套件地址/路径。
    pub deploy_bundle_url: Entity<InputState>,
    /// 是否正在部署。
    pub deploying: bool,
    /// 向导步骤状态。
    pub deploy_steps: Vec<DeployStepView>,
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
    /// 部署完成后待回填到输入框的设置。
    pending_sync: Option<Settings>,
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
        let (profile_kind, distro, tenant, remote) = match &settings.profile {
            Profile::LocalWsl { distro, tenant } => (
                ProfileKind::LocalWsl,
                distro.clone(),
                tenant.clone(),
                RemoteProfile::default(),
            ),
            Profile::Remote { remote } => (
                ProfileKind::Remote,
                settings.wsl_deploy.distro.clone(),
                "iris".to_string(),
                remote.clone(),
            ),
        };
        let (boxes_kind, docker_endpoint, boxes_wsl_distro, ssh_endpoint) = match &settings.boxes {
            BoxesBackend::Podman => (
                BoxesKind::Podman,
                "unix:///var/run/docker.sock".to_string(),
                "iris-app".to_string(),
                "ssh://user@host:22".to_string(),
            ),
            BoxesBackend::Docker { endpoint } => (
                BoxesKind::Docker,
                endpoint.clone(),
                "iris-app".to_string(),
                "ssh://user@host:22".to_string(),
            ),
            BoxesBackend::Wsl2 { distro } => (
                BoxesKind::Wsl2,
                "unix:///var/run/docker.sock".to_string(),
                distro.clone(),
                "ssh://user@host:22".to_string(),
            ),
            BoxesBackend::Ssh { endpoint } => (
                BoxesKind::Ssh,
                "unix:///var/run/docker.sock".to_string(),
                "iris-app".to_string(),
                endpoint.clone(),
            ),
        };
        let input =
            |window: &mut Window, cx: &mut Context<Self>, placeholder: &str, value: &str| {
                widgets::new_input(window, cx, placeholder, value)
            };
        let distro_input = input(window, cx, "WSL 发行版名（如 iris-app）", &distro);
        let tenant_input = input(window, cx, "boxes 租户 id（如 iris）", &tenant);
        let infer_url = input(window, cx, "http://iris.local:8080", &remote.infer_url);
        let infer_token_file = input(window, cx, "infer token 文件路径", &remote.infer_token_file);
        let khala_read_url = input(
            window,
            cx,
            "khala 读端点 URL（可空）",
            &remote.khala_read_url,
        );
        let khala_read_token_file = input(
            window,
            cx,
            "khala 读 token 文件",
            &remote.khala_read_token_file,
        );
        let khala_write_url = input(
            window,
            cx,
            "khala 写端点 URL（可空）",
            &remote.khala_write_url,
        );
        let khala_write_token_file = input(
            window,
            cx,
            "khala 写 token 文件",
            &remote.khala_write_token_file,
        );
        let boxes_url_input = input(window, cx, "boxes 端点 URL（可空）", &remote.boxes_url);
        let boxes_token_file = input(window, cx, "boxes token 文件", &remote.boxes_token_file);
        let boxes_tenant_input = input(window, cx, "boxes 租户", &remote.boxes_tenant);
        let docker_endpoint = input(window, cx, "unix:///var/run/docker.sock", &docker_endpoint);
        let boxes_wsl_distro = input(
            window,
            cx,
            "WSL2 发行版名（如 iris-app）",
            &boxes_wsl_distro,
        );
        let ssh_endpoint = input(window, cx, "ssh://user@host[:port]", &ssh_endpoint);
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
        let deploy_bundle_url = input(
            window,
            cx,
            "iris-wsl-backend.tar.gz 下载地址或本地路径",
            &settings.wsl_deploy.backend_bundle_url,
        );
        Self {
            settings: settings.clone(),
            panel,
            profile_kind,
            distro: distro_input,
            tenant: tenant_input,
            infer_url,
            infer_token_file,
            khala_read_url,
            khala_read_token_file,
            khala_write_url,
            khala_write_token_file,
            boxes_url: boxes_url_input,
            boxes_token_file,
            boxes_tenant: boxes_tenant_input,
            boxes_kind,
            docker_endpoint,
            boxes_wsl_distro,
            ssh_endpoint,
            model: model_input,
            base_url,
            api_key,
            theme: settings.theme,
            local_shell: settings.local_shell,
            deploy_distro,
            deploy_bundle_url,
            deploying: false,
            deploy_steps: new_deploy_steps(),
            deploy_error: None,
            save_error: None,
            connection,
            data_dir: data_dir.display().to_string(),
            settings_path: settings_path.display().to_string(),
            version: crate::version().to_string(),
            pending_sync: None,
        }
    }

    /// 更新连接状态展示。
    pub fn set_connection(&mut self, state: ConnectionState, cx: &mut Context<Self>) {
        if self.connection != state {
            self.connection = state;
            cx.notify();
        }
    }

    fn apply_pending_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(settings) = self.pending_sync.take() else {
            return;
        };
        self.settings = settings.clone();
        self.theme = settings.theme;
        self.local_shell = settings.local_shell;
        match &settings.profile {
            Profile::LocalWsl { distro, tenant } => {
                self.profile_kind = ProfileKind::LocalWsl;
                widgets::set_input_value(&self.distro, distro, window, cx);
                widgets::set_input_value(&self.tenant, tenant, window, cx);
            }
            Profile::Remote { remote } => {
                self.profile_kind = ProfileKind::Remote;
                widgets::set_input_value(&self.infer_url, &remote.infer_url, window, cx);
                widgets::set_input_value(
                    &self.infer_token_file,
                    &remote.infer_token_file,
                    window,
                    cx,
                );
                widgets::set_input_value(&self.boxes_url, &remote.boxes_url, window, cx);
                widgets::set_input_value(
                    &self.boxes_token_file,
                    &remote.boxes_token_file,
                    window,
                    cx,
                );
                widgets::set_input_value(&self.boxes_tenant, &remote.boxes_tenant, window, cx);
            }
        }
        match &settings.boxes {
            BoxesBackend::Wsl2 { distro } => {
                self.boxes_kind = BoxesKind::Wsl2;
                widgets::set_input_value(&self.boxes_wsl_distro, distro, window, cx);
            }
            BoxesBackend::Docker { endpoint } => {
                self.boxes_kind = BoxesKind::Docker;
                widgets::set_input_value(&self.docker_endpoint, endpoint, window, cx);
            }
            BoxesBackend::Ssh { endpoint } => {
                self.boxes_kind = BoxesKind::Ssh;
                widgets::set_input_value(&self.ssh_endpoint, endpoint, window, cx);
            }
            BoxesBackend::Podman => self.boxes_kind = BoxesKind::Podman,
        }
        widgets::set_input_value(&self.deploy_distro, &settings.wsl_deploy.distro, window, cx);
        widgets::set_input_value(
            &self.deploy_bundle_url,
            &settings.wsl_deploy.backend_bundle_url,
            window,
            cx,
        );
    }

    fn collect(&self, cx: &App) -> Result<(Settings, Option<String>), String> {
        let profile = match self.profile_kind {
            ProfileKind::LocalWsl => {
                let distro = widgets::input_value(&self.distro, cx).trim().to_string();
                let tenant = widgets::input_value(&self.tenant, cx).trim().to_string();
                if distro.is_empty() {
                    return Err("本地 WSL2 需要填写发行版名".to_string());
                }
                if tenant.is_empty() {
                    return Err("boxes 租户 id 不能为空".to_string());
                }
                Profile::LocalWsl { distro, tenant }
            }
            ProfileKind::Remote => {
                let infer_url = widgets::input_value(&self.infer_url, cx).trim().to_string();
                let infer_token_file = widgets::input_value(&self.infer_token_file, cx)
                    .trim()
                    .to_string();
                if infer_url.is_empty() {
                    return Err("远端模式需要填写 infer URL".to_string());
                }
                if infer_token_file.is_empty() {
                    return Err("远端模式需要填写 infer token 文件".to_string());
                }
                let boxes_tenant = widgets::input_value(&self.boxes_tenant, cx)
                    .trim()
                    .to_string();
                Profile::Remote {
                    remote: RemoteProfile {
                        infer_url,
                        infer_token_file,
                        khala_read_url: widgets::input_value(&self.khala_read_url, cx)
                            .trim()
                            .to_string(),
                        khala_read_token_file: widgets::input_value(
                            &self.khala_read_token_file,
                            cx,
                        )
                        .trim()
                        .to_string(),
                        khala_write_url: widgets::input_value(&self.khala_write_url, cx)
                            .trim()
                            .to_string(),
                        khala_write_token_file: widgets::input_value(
                            &self.khala_write_token_file,
                            cx,
                        )
                        .trim()
                        .to_string(),
                        boxes_url: widgets::input_value(&self.boxes_url, cx).trim().to_string(),
                        boxes_token_file: widgets::input_value(&self.boxes_token_file, cx)
                            .trim()
                            .to_string(),
                        boxes_tenant: if boxes_tenant.is_empty() {
                            "iris".to_string()
                        } else {
                            boxes_tenant
                        },
                    },
                }
            }
        };
        let boxes = match self.boxes_kind {
            BoxesKind::Podman => BoxesBackend::Podman,
            BoxesKind::Docker => {
                let endpoint = widgets::input_value(&self.docker_endpoint, cx)
                    .trim()
                    .to_string();
                if endpoint.is_empty() {
                    return Err("Docker 引擎端点不能为空".to_string());
                }
                if !(endpoint.starts_with("unix://")
                    || endpoint.starts_with("npipe://")
                    || endpoint.starts_with("ssh://"))
                {
                    return Err(
                        "Docker 引擎端点必须是 unix://、npipe:// 或 ssh:// 开头".to_string()
                    );
                }
                BoxesBackend::Docker { endpoint }
            }
            BoxesKind::Wsl2 => {
                let distro = widgets::input_value(&self.boxes_wsl_distro, cx)
                    .trim()
                    .to_string();
                if distro.is_empty() {
                    return Err("WSL2 沙盒后端需要填写发行版名".to_string());
                }
                BoxesBackend::Wsl2 { distro }
            }
            BoxesKind::Ssh => {
                let endpoint = widgets::input_value(&self.ssh_endpoint, cx)
                    .trim()
                    .to_string();
                if endpoint.is_empty() {
                    return Err("SSH 引擎端点不能为空".to_string());
                }
                if !endpoint.starts_with("ssh://") {
                    return Err("SSH 引擎端点必须以 ssh:// 开头".to_string());
                }
                BoxesBackend::Ssh { endpoint }
            }
        };
        let deploy_distro = widgets::input_value(&self.deploy_distro, cx)
            .trim()
            .to_string();
        let deploy_distro = if deploy_distro.is_empty() {
            "iris-app".to_string()
        } else {
            deploy_distro
        };
        let mut settings = self.settings.clone();
        settings.provider = ProviderConfig {
            model: widgets::input_value(&self.model, cx).trim().to_string(),
            base_url: widgets::input_value(&self.base_url, cx).trim().to_string(),
        };
        settings.profile = profile;
        settings.boxes = boxes;
        settings.theme = self.theme;
        settings.local_shell = self.local_shell;
        settings.wsl_deploy = WslDeployConfig {
            distro: deploy_distro,
            backend_bundle_url: widgets::input_value(&self.deploy_bundle_url, cx)
                .trim()
                .to_string(),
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
        let settings = match self.collect(cx) {
            Ok((settings, _)) => settings,
            Err(error) => {
                self.save_error = Some(error);
                cx.notify();
                return;
            }
        };
        self.save_error = None;
        cx.emit(SettingsEvent::StopBackend { settings });
        cx.notify();
    }

    fn start_deploy(&mut self, cx: &mut Context<Self>) {
        if self.deploying {
            return;
        }
        // 部署向导只依赖向导自己的两个字段；不要求当前主后端已经填完整
        // （新系统里用户可能还在默认/未配置状态）。
        let distro = widgets::input_value(&self.deploy_distro, cx)
            .trim()
            .to_string();
        let distro = if distro.is_empty() {
            "iris-app".to_string()
        } else {
            distro
        };
        let mut settings = self.settings.clone();
        settings.wsl_deploy = WslDeployConfig {
            distro,
            backend_bundle_url: widgets::input_value(&self.deploy_bundle_url, cx)
                .trim()
                .to_string(),
        };
        self.save_error = None;
        self.deploy_error = None;
        self.deploying = true;
        self.deploy_steps = new_deploy_steps();
        self.settings = settings.clone();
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

    /// 部署结束：成功时保存新设置并等待下一帧回填输入框。
    pub fn on_deploy_finished(&mut self, result: Result<Settings, String>, cx: &mut Context<Self>) {
        self.deploying = false;
        match result {
            Ok(settings) => {
                self.deploy_error = None;
                self.settings = settings.clone();
                self.pending_sync = Some(settings);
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

fn profile_group(model: Entity<SettingsModel>, kind: ProfileKind) -> SettingGroup {
    let radio_model = model.clone();
    let group = SettingGroup::new().title("主后端").item(
        SettingItem::new(
            "连接方式",
            SettingField::<SharedString>::render(move |_, _, cx| {
                let current = radio_model.read(cx).profile_kind.index();
                let entity = radio_model.clone();
                RadioGroup::horizontal("settings-profile-radio")
                    .children(["本地 WSL2 后端", "远端 irisOS"])
                    .selected_index(Some(current))
                    .on_change(move |index, _, cx| {
                        let kind = ProfileKind::from_index(*index);
                        entity.update(cx, |model, cx| {
                            model.profile_kind = kind;
                            cx.notify();
                        });
                    })
            }),
        )
        .id("profile-kind")
        .description("本地 WSL2 在后端发行版里自包含 infer + boxes + khala；远端模式连接已部署的 irisOS 对外 HTTP 入口。"),
    );
    match kind {
        ProfileKind::LocalWsl => group
            .item(input_item(
                model.clone(),
                "field-distro",
                "WSL 发行版名",
                Some("只允许字母、数字、连字符与下划线；首次连接按需导入 rootfs 或使用 WSL2 一键部署"),
                |model| model.distro.clone(),
            ))
            .item(input_item(
                model,
                "field-tenant",
                "boxes 租户 id",
                Some("初始/默认沙箱；其余沙箱在沙盒面板里新建、切换、删除"),
                |model| model.tenant.clone(),
            )),
        ProfileKind::Remote => group,
    }
}

fn remote_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new()
        .title("远端 irisOS 入口")
        .item(input_item(
            model.clone(),
            "field-infer-url",
            "infer URL",
            None,
            |model| model.infer_url.clone(),
        ))
        .item(input_item(
            model.clone(),
            "field-infer-token-file",
            "infer token 文件",
            Some("本地路径，~ 可展开"),
            |model| model.infer_token_file.clone(),
        ))
        .item(input_item(
            model.clone(),
            "field-khala-read-url",
            "khala 读端点 URL",
            Some("空表示不接 khala"),
            |model| model.khala_read_url.clone(),
        ))
        .item(input_item(
            model.clone(),
            "field-khala-read-token",
            "khala 读 token 文件",
            None,
            |model| model.khala_read_token_file.clone(),
        ))
        .item(input_item(
            model.clone(),
            "field-khala-write-url",
            "khala 写端点 URL",
            Some("空表示只读（不能改图）"),
            |model| model.khala_write_url.clone(),
        ))
        .item(input_item(
            model.clone(),
            "field-khala-write-token",
            "khala 写 token 文件",
            None,
            |model| model.khala_write_token_file.clone(),
        ))
        .item(input_item(
            model.clone(),
            "field-boxes-url",
            "boxes 端点 URL",
            Some("形如 http://host:4723/tenants/<tenant>/mcp；空表示不接沙盒面板"),
            |model| model.boxes_url.clone(),
        ))
        .item(input_item(
            model.clone(),
            "field-boxes-token-file",
            "boxes token 文件",
            None,
            |model| model.boxes_token_file.clone(),
        ))
        .item(input_item(
            model,
            "field-boxes-tenant",
            "boxes 租户",
            Some("默认初始沙箱名，如 iris"),
            |model| model.boxes_tenant.clone(),
        ))
}

fn boxes_group(model: Entity<SettingsModel>, kind: BoxesKind) -> SettingGroup {
    let radio_model = model.clone();
    let group = SettingGroup::new().title("沙盒后端（boxes）").item(
        SettingItem::new(
            "沙盒容器跑在哪里",
            SettingField::<SharedString>::render(move |_, _, cx| {
                let current = radio_model.read(cx).boxes_kind.index();
                let entity = radio_model.clone();
                RadioGroup::vertical("settings-boxes-radio")
                    .children(BoxesKind::LABELS)
                    .selected_index(Some(current))
                    .on_change(move |index, _, cx| {
                        let kind = BoxesKind::from_index(*index);
                        entity.update(cx, |model, cx| {
                            model.boxes_kind = kind;
                            cx.notify();
                        });
                    })
            }),
        )
        .id("boxes-kind")
        .description(
            "四种后端分别配置；多沙箱（新建/切换/删除）在沙盒面板里完成，与后端类型无关。",
        ),
    );
    match kind {
        BoxesKind::Podman => group,
        BoxesKind::Docker => group.item(input_item(
            model,
            "field-docker-endpoint",
            "Docker 引擎端点",
            Some("unix:///var/run/docker.sock、npipe:////./pipe/docker_engine 或 ssh://user@host[:port]"),
            |model| model.docker_endpoint.clone(),
        )),
        BoxesKind::Wsl2 => group.item(input_item(
            model.clone(),
            "field-boxes-wsl-distro",
            "WSL2 发行版名",
            Some("默认 iris-app；与主后端同发行版时直接复用，否则按需导入并只拉起 boxes。AlmaLinux 10 镜像里的 rootless podman 跑沙箱。"),
            |model| model.boxes_wsl_distro.clone(),
        )),
        BoxesKind::Ssh => group.item(input_item(
            model,
            "field-ssh-endpoint",
            "SSH 引擎端点",
            Some("ssh://user@host[:port]；远端需能跑 docker dial-stdio，引擎种类按 /version 自动探测"),
            |model| model.ssh_endpoint.clone(),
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
        .title("保存并生效")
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
                                .label("停止本地后端")
                                .on_click(move |_, _, cx| {
                                    stop_entity.update(cx, |model, cx| model.stop_backend(cx));
                                }),
                        ),
                )
                .child(widgets::hint(
                    "保存后立即应用并重连；API key 只通过标准输入传给后端，不写进 settings.json。",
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
            Some("只通过 wsl 标准输入传给后端，不落 Windows 磁盘；留空保留已有密钥"),
            |model| model.api_key.clone(),
        ))
}

fn deploy_group(model: Entity<SettingsModel>) -> SettingGroup {
    SettingGroup::new()
        .title("部署目标")
        .item(input_item(
            model.clone(),
            "field-deploy-distro",
            "部署到哪条 WSL 发行版",
            Some("默认 iris-app；已存在则复用，缺失则从 AlmaLinux 镜像导入"),
            |model| model.deploy_distro.clone(),
        ))
        .item(input_item(
            model,
            "field-deploy-bundle",
            "后端套件地址",
            Some("iris-wsl-backend.tar.gz 的下载地址或本地路径；空时用应用同目录的套件"),
            |model| model.deploy_bundle_url.clone(),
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
                    "联网部署：下载并校验 AlmaLinux 10 官方 WSL 镜像 → 导入发行版 → 安装 podman → 上传 Iris 后端 → 拉取 AlmaLinux 沙箱镜像 → 配置并启动 boxes → 创建初始沙箱容器。启用 WSL2 需要管理员权限，必要时重启 Windows 后重试。",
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
    SettingGroup::new()
        .title("本机工具")
        .item(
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
            .description("向 infer 暴露本机 shell 工具（随机端口 + 随机 Bearer 凭据，仅本地 WSL2 后端可用；高风险，默认关闭）"),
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
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> AnyElement {
    let model = view.settings_ui.clone();
    model.update(cx, |model, cx| model.apply_pending_sync(window, cx));
    let (profile_kind, boxes_kind, panel) = {
        let model_ref = model.read(cx);
        (
            model_ref.profile_kind,
            model_ref.boxes_kind,
            model_ref.panel.clone(),
        )
    };
    let mut backend_page = SettingPage::new("连接与后端")
        .icon(Icon::new(IconName::Settings))
        .description(
            "主后端（本地 WSL2 / 远端 irisOS）与沙盒后端（podman / docker / wsl2 / ssh）分别配置。",
        )
        .group(profile_group(model.clone(), profile_kind));
    if profile_kind == ProfileKind::Remote {
        backend_page = backend_page.group(remote_group(model.clone()));
    }
    backend_page = backend_page
        .group(boxes_group(model.clone(), boxes_kind))
        .group(save_group(model.clone()));

    let model_page = SettingPage::new("模型")
        .icon(Icon::new(IconName::Settings))
        .description("infer 默认 provider 的模型与接口地址；API key 只写不读。")
        .group(model_group(model.clone()))
        .group(save_group(model.clone()));

    let deploy_page = SettingPage::new("WSL2 一键部署")
        .icon(Icon::new(IconName::Play))
        .description("新系统联网部署 WSL2 + AlmaLinux 10 + podman + 沙箱容器。")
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
                    SettingSection::new("连接")
                        .page(backend_page)
                        .page(model_page),
                )
                .section(SettingSection::new("部署").page(deploy_page))
                .section(
                    SettingSection::new("应用")
                        .page(appearance_page)
                        .page(tools_page)
                        .page(about_page),
                ),
        )
        .into_any_element()
}
