//! 浏览器 MCP 服务：恰好 18 个 `browser_*` 工具（rmcp Streamable HTTP）。
//!
//! 鉴权在 `http` 层的 `/mcp` 路由先做（Bearer token → 作用域，非本机会话 403），
//! 作用域通过 [`ScopeExtension`] 放进请求 extensions 供这里读取。
//!
//! 工具定义与参数 schema 直接用 `schemars` 从 `deny_unknown_fields` 的结构体生成；
//! 分派由本文件手写（不使用 `#[tool_router]`，因为同一个处理器要按会话策略过滤工具）。

use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::schemars::JsonSchema;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler};
use serde::Deserialize;
use serde_json::{Value, json};

use super::manager::{BrowserManager, WindowMode};
use super::{BROWSER_TOOL_NAMES, BrowserScopeInfo, ToolReport, USER_BUSY_MESSAGE};
use crate::policy::PolicyValue;

/// 挂在请求 extensions 里的已鉴权作用域。
#[derive(Clone)]
pub struct ScopeExtension(pub BrowserScopeInfo);

/// 浏览器 MCP 处理器（每个会话一个）。
#[derive(Clone)]
pub struct BrowserMcp {
    pub(crate) manager: Arc<BrowserManager>,
    pub(crate) scope: BrowserScopeInfo,
}

/// 工具描述（与 PRD 5 节一致）。
pub fn tool_description(name: &str) -> &'static str {
    match name {
        "browser_open" => {
            "新建或复用浏览器实例（主机原生 Chrome）。url 只允许 http/https/about:blank；内嵌模式在应用内无窗口运行；instance_id 传则复用当前会话可见的实例；display 为 embedded（默认，渲染进 Iris 窗口）或 attached（独立窗口）。"
        }
        "browser_list" => {
            "列出当前会话可见的浏览器实例（instance_id、window_mode、headless、running、input_state、active_tab_id、tab_count）。"
        }
        "browser_close" => {
            "关闭浏览器实例的 Chrome 进程并释放 CDP 连接；不删 profile 目录（Cookie 保留）。"
        }
        "browser_focus" => {
            "把浏览器实例展示到前台：embedded 展开内嵌面板并激活当前标签；attached 恢复并置前原生 Chrome 窗口。"
        }
        "browser_tabs" => "列出实例内全部标签页（tab_id、index、title、url、active）。",
        "browser_open_tab" => {
            "在实例内新建标签页；url 默认 about:blank；active 默认 true 并切为当前标签。"
        }
        "browser_switch_tab" => {
            "切到指定标签页（CDP Target.activateTarget），并更新该会话的 last_tab_id。"
        }
        "browser_close_tab" => "关闭指定标签页；最后一个标签关闭后自动补 about:blank。",
        "browser_goto" => {
            "在指定标签页（默认当前标签）导航到 url；只允许 http/https/about:blank，最多等 30 秒。"
        }
        "browser_read" => {
            "读取页面正文与可交互元素（ref/tag/text/role/input_type；password 字段绝不返回值，其它 input 值截断 200 字）。"
        }
        "browser_click" => {
            "点击页面元素：ref（browser_read 返回的元素编号）与 (x, y) 坐标必须且只能给一种。"
        }
        "browser_type" => {
            "向页面输入文本（CDP Input.insertText，中文可用）；可选 ref 聚焦、clear 先清空；password 字段不回显。"
        }
        "browser_press" => {
            "按键盘：keys 为字符串数组（如 [\"ENTER\"]、[\"CTRL\",\"A\"]），映射到 CDP Input.dispatchKeyEvent。"
        }
        "browser_screenshot" => {
            "截取当前标签页图像并返回图像块；可选 save_as 额外保存到统一目录空间（local/<路径> 映射本机工作目录，sandbox/<沙箱名>/<路径> 映射指定沙箱容器 /workspace/<路径>）；截图只含网页区。"
        }
        "browser_save" => {
            "按 CSS 选择器把页面元素保存为文件：图片优先保存原图字节，非图片或跨域取不到原图时回退为该元素的区域截图 PNG。save_as 必填，使用统一路径空间：local/<路径> 写入本机工作目录，sandbox/<沙箱名>/<路径> 写入指定沙箱容器的 /workspace/<路径>；返回保存路径与字节数。"
        }
        "browser_handoff" => {
            "把浏览器交给用户操作（解锁，必要时把 headless 实例切为可视化窗口）；立即返回，不挂起；用户重新锁定前你的浏览器工具调用都会返回稍等。"
        }
        "browser_fill_password" => {
            "由宿主从密码库按当前页面 origin 精确匹配并注入密码输入框；不回显密码明文；默认需要用户审批。"
        }
        "browser_cdp" => {
            "受限 CDP 直通（高级调试）；默认策略为 off，需用户手动开启；即使开启也拒绝 Runtime.evaluate、Runtime.callFunctionOn、Runtime.getProperties 与 Browser.close。"
        }
        _ => "浏览器工具",
    }
}

/// 参数结构体：全部 `deny_unknown_fields`，与 PRD 5 节逐一对应。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct OpenArgs {
    /// 初始 url（默认 about:blank）。
    #[serde(default)]
    pub url: Option<String>,
    /// 是否 headless（默认 false）。
    #[serde(default)]
    pub headless: Option<bool>,
    /// 要复用的实例 id（必须是当前会话可见的实例）。
    #[serde(default)]
    pub instance_id: Option<String>,
    /// 显示形态：embedded（默认）/ attached。
    #[serde(default)]
    pub display: Option<String>,
}

/// `browser_list` 无参数。
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct ListArgs {}

/// 只带实例 id 的参数（close / focus / tabs）。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct InstanceArgs {
    /// 实例 id。
    pub instance_id: String,
}

/// 实例 + tab。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct TabArgs {
    /// 实例 id。
    pub instance_id: String,
    /// 标签 id（browser_read 返回的 tab_id）。
    pub tab_id: String,
}

/// 开新标签。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct OpenTabArgs {
    /// 实例 id。
    pub instance_id: String,
    /// 初始 url（默认 about:blank）。
    #[serde(default)]
    pub url: Option<String>,
    /// 是否切为当前标签（默认 true）。
    #[serde(default)]
    pub active: Option<bool>,
}

/// 导航。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct GotoArgs {
    /// 实例 id。
    pub instance_id: String,
    /// 目标 url。
    pub url: String,
    /// 标签 id（不传用 last_tab_id / active）。
    #[serde(default)]
    pub tab_id: Option<String>,
}

/// 读页面。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    /// 实例 id。
    pub instance_id: String,
    /// 标签 id。
    #[serde(default)]
    pub tab_id: Option<String>,
    /// 正文最大字符数（默认 12000）。
    #[serde(default)]
    pub max_chars: Option<usize>,
}

/// 点击。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct ClickArgs {
    /// 实例 id。
    pub instance_id: String,
    /// browser_read 返回的元素编号。
    #[serde(default, rename = "ref")]
    pub reference: Option<String>,
    /// 像素坐标 x（与 ref 二选一）。
    #[serde(default)]
    pub x: Option<f64>,
    /// 像素坐标 y（与 ref 二选一）。
    #[serde(default)]
    pub y: Option<f64>,
    /// 标签 id。
    #[serde(default)]
    pub tab_id: Option<String>,
}

/// 输入文本。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct TypeArgs {
    /// 实例 id。
    pub instance_id: String,
    /// 要输入的文本。
    pub text: String,
    /// 标签 id。
    #[serde(default)]
    pub tab_id: Option<String>,
    /// 先聚焦的元素编号。
    #[serde(default, rename = "ref")]
    pub reference: Option<String>,
    /// 先清空输入框（默认 false）。
    #[serde(default)]
    pub clear: Option<bool>,
}

/// 按键。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct PressArgs {
    /// 实例 id。
    pub instance_id: String,
    /// 按键名数组（如 ["ENTER"]、["CTRL","A"]）。
    pub keys: Vec<String>,
    /// 标签 id。
    #[serde(default)]
    pub tab_id: Option<String>,
}

/// 截图。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct ScreenshotArgs {
    /// 实例 id。
    pub instance_id: String,
    /// 标签 id。
    #[serde(default)]
    pub tab_id: Option<String>,
    /// 整页截图（默认 false）。
    #[serde(default)]
    pub full_page: Option<bool>,
    /// 可选保存目标路径：local/<路径>（本机工作目录）或 sandbox/<沙箱名>/<路径>（指定沙箱 /workspace）。
    #[serde(default)]
    pub save_as: Option<String>,
}

/// 保存页面元素文件。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct SaveArgs {
    /// 实例 id。
    pub instance_id: String,
    /// 目标元素的 CSS 选择器。
    pub selector: String,
    /// 目标保存路径：local/<路径> 或 sandbox/<沙箱名>/<路径>。
    pub save_as: String,
    /// 标签 id。
    #[serde(default)]
    pub tab_id: Option<String>,
}

/// 交接给用户。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct HandoffArgs {
    /// 实例 id。
    pub instance_id: String,
    /// 原因：pin / certificate / face / password / captcha / confirm / other。
    pub reason: String,
    /// 给用户看的提示。
    #[serde(default)]
    pub message: Option<String>,
}

/// 密码库注入。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct FillPasswordArgs {
    /// 实例 id。
    pub instance_id: String,
    /// 标签 id。
    #[serde(default)]
    pub tab_id: Option<String>,
    /// 要填的输入框元素编号。
    #[serde(default, rename = "ref")]
    pub reference: Option<String>,
    /// origin（默认取当前 tab origin）。
    #[serde(default)]
    pub origin: Option<String>,
}

/// CDP 直通。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct CdpArgs {
    /// 实例 id。
    pub instance_id: String,
    /// CDP 方法名。
    pub method: String,
    /// CDP 参数。
    #[serde(default)]
    pub params: Option<Value>,
    /// 标签 id。
    #[serde(default)]
    pub tab_id: Option<String>,
}

/// 需要页级 CDP session 的方法前缀（其余走浏览器主连接）。
fn is_page_domain(method: &str) -> bool {
    const PREFIXES: [&str; 8] = [
        "Page.",
        "DOM.",
        "CSS.",
        "Input.",
        "Runtime.",
        "Network.",
        "Emulation.",
        "Accessibility.",
    ];
    PREFIXES.iter().any(|prefix| method.starts_with(prefix))
}

/// `browser_cdp` 黑名单：防读密码框值 / 执行任意脚本 / 绕过关闭语义。
pub const CDP_METHOD_BLACKLIST: [&str; 4] = [
    "Runtime.evaluate",
    "Runtime.callFunctionOn",
    "Runtime.getProperties",
    "Browser.close",
];

/// 把参数类型转成 MCP `Tool`（schema 由 rmcp 重导出的 schemars 从 deny_unknown_fields 生成）。
fn tool_from<T: JsonSchema + 'static>(name: &str) -> Tool {
    let schema = rmcp::handler::server::common::schema_for_input::<T>()
        .unwrap_or_else(|error| panic!("生成 {name} 的参数 schema 失败：{error}"));
    Tool::new(name.to_string(), tool_description(name).to_string(), schema)
}

impl BrowserMcp {
    /// 当前会话可见的、按策略过滤后的工具定义（`off` 不出现）。
    pub fn visible_tools(&self) -> Vec<Tool> {
        let mut tools = Vec::with_capacity(BROWSER_TOOL_NAMES.len());
        for name in BROWSER_TOOL_NAMES {
            if (self.scope.policy_for)(name) == PolicyValue::Off {
                continue;
            }
            let tool = match name {
                "browser_open" => tool_from::<OpenArgs>(name),
                "browser_list" => tool_from::<ListArgs>(name),
                "browser_close" | "browser_focus" | "browser_tabs" => {
                    tool_from::<InstanceArgs>(name)
                }
                "browser_open_tab" => tool_from::<OpenTabArgs>(name),
                "browser_switch_tab" | "browser_close_tab" => tool_from::<TabArgs>(name),
                "browser_goto" => tool_from::<GotoArgs>(name),
                "browser_read" => tool_from::<ReadArgs>(name),
                "browser_click" => tool_from::<ClickArgs>(name),
                "browser_type" => tool_from::<TypeArgs>(name),
                "browser_press" => tool_from::<PressArgs>(name),
                "browser_screenshot" => tool_from::<ScreenshotArgs>(name),
                "browser_save" => tool_from::<SaveArgs>(name),
                "browser_handoff" => tool_from::<HandoffArgs>(name),
                "browser_fill_password" => tool_from::<FillPasswordArgs>(name),
                "browser_cdp" => tool_from::<CdpArgs>(name),
                other => Tool::new(
                    other.to_string(),
                    tool_description(other).to_string(),
                    std::sync::Arc::new(serde_json::Map::new()),
                ),
            };
            tools.push(tool);
        }
        tools
    }

    /// 工具错误结果（`is_error = true`，不是 JSON-RPC 协议错误）。
    fn error_result(message: impl Into<String>) -> CallToolResponse {
        CallToolResponse::Complete(CallToolResult::error(vec![ContentBlock::text(
            message.into(),
        )]))
    }

    /// 成功结果。
    fn ok_result(result: CallToolResult) -> CallToolResponse {
        CallToolResponse::Complete(result)
    }

    fn json_result(value: Value) -> CallToolResponse {
        Self::ok_result(CallToolResult::success(vec![ContentBlock::text(
            value.to_string(),
        )]))
    }
}

impl ServerHandler for BrowserMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new("iris-browser", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        Ok(ListToolsResult::with_all_items(self.visible_tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let name = request.name.to_string();
        let input = Value::Object(request.arguments.unwrap_or_default());
        Ok(self.call_tool_with_report(name, input).await)
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.visible_tools()
            .into_iter()
            .find(|tool| tool.name.as_ref() == name)
    }
}

impl BrowserMcp {
    /// 带会话工具卡上报的工具执行：开始与终态成对上报，绝不静默执行。
    async fn call_tool_with_report(&self, name: String, input: Value) -> CallToolResponse {
        let call_id = format!("bt_{}", crate::scope::random_hex(12));
        let reporter = self.manager.tool_reporter();
        if let Some(rep) = &reporter {
            rep(ToolReport {
                scope_id: &self.scope.scope_id,
                call_id: &call_id,
                name: &name,
                input: &input,
                state: "input-available",
                output: None,
                error_text: None,
            });
        }
        let (response, skip_output) = self.dispatch(&name, input.clone(), &call_id).await;
        if !skip_output && let Some(rep) = &reporter {
            match &response {
                CallToolResponse::Complete(result) => {
                    let text = result
                        .content
                        .iter()
                        .filter_map(|b| b.as_text().map(|t| t.text.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if result.is_error.unwrap_or(false) {
                        let err_msg = if text.is_empty() {
                            "浏览器工具执行失败"
                        } else {
                            text.as_str()
                        };
                        rep(ToolReport {
                            scope_id: &self.scope.scope_id,
                            call_id: &call_id,
                            name: &name,
                            input: &input,
                            state: "output-error",
                            output: None,
                            error_text: Some(err_msg),
                        });
                    } else {
                        let out = result
                            .structured_content
                            .clone()
                            .filter(|v| !v.is_null())
                            .unwrap_or(Value::String(text));
                        rep(ToolReport {
                            scope_id: &self.scope.scope_id,
                            call_id: &call_id,
                            name: &name,
                            input: &input,
                            state: "output-available",
                            output: Some(out),
                            error_text: None,
                        });
                    }
                }
                _ => {
                    rep(ToolReport {
                        scope_id: &self.scope.scope_id,
                        call_id: &call_id,
                        name: &name,
                        input: &input,
                        state: "output-error",
                        output: None,
                        error_text: Some("浏览器工具返回了非终态响应"),
                    });
                }
            }
        }
        response
    }

    /// 统一入口：锁拦截 → 策略过滤 → 审批 → 分发。
    /// 返回 `(响应, 是否跳过上外层上报)`：审批拒绝时审批器已把同一张卡置为拒绝，无需外层覆盖。
    async fn dispatch(&self, name: &str, input: Value, call_id: &str) -> (CallToolResponse, bool) {
        // 1) 锁定总开关（最高优先级，先于策略与参数检查，绝不执行任何 CDP 命令）。
        if self.manager.any_unlocked_for(&self.scope.scope_id) {
            return (Self::error_result(USER_BUSY_MESSAGE), false);
        }
        // 2) 策略：off 直接拒，绝不给。
        match (self.scope.policy_for)(name) {
            PolicyValue::Off => {
                return (Self::error_result(format!("工具已关闭：{name}")), false);
            }
            PolicyValue::Ask => {
                let (approved, card_updated) = match &self.manager.approver {
                    Some(approver) => {
                        approver
                            .ask_with_id(&self.scope.scope_id, call_id, name, &input)
                            .await
                    }
                    None => (false, false),
                };
                if !approved {
                    return (
                        Self::error_result(format!(
                            "工具 {name} 需要用户审批，但当前没有可用的审批器（已拒绝）"
                        )),
                        card_updated,
                    );
                }
            }
            PolicyValue::Allow => {}
        }
        // 3) 参数解析与执行。
        let parsed = match parse_args(name, &input) {
            Ok(parsed) => parsed,
            Err(message) => return (Self::error_result(message), false),
        };
        let response = match parsed {
            ToolCall::Open(args) => self.call_open(args).await,
            ToolCall::List => self.call_list().await,
            ToolCall::Close(args) => self.call_close(args).await,
            ToolCall::Focus(args) => self.call_focus(args).await,
            ToolCall::Tabs(args) => self.call_tabs(args).await,
            ToolCall::OpenTab(args) => self.call_open_tab(args).await,
            ToolCall::SwitchTab(args) => self.call_switch_tab(args).await,
            ToolCall::CloseTab(args) => self.call_close_tab(args).await,
            ToolCall::Goto(args) => self.call_goto(args).await,
            ToolCall::Read(args) => self.call_read(args).await,
            ToolCall::Click(args) => self.call_click(args).await,
            ToolCall::Type(args) => self.call_type(args).await,
            ToolCall::Press(args) => self.call_press(args).await,
            ToolCall::Screenshot(args) => self.call_screenshot(args).await,
            ToolCall::Save(args) => self.call_save(args).await,
            ToolCall::Handoff(args) => self.call_handoff(args).await,
            ToolCall::FillPassword(args) => self.call_fill_password(args).await,
            ToolCall::Cdp(args) => self.call_cdp(args).await,
        };
        (response, false)
    }
}

/// 解析后的调用。
enum ToolCall {
    Open(OpenArgs),
    List,
    Close(InstanceArgs),
    Focus(InstanceArgs),
    Tabs(InstanceArgs),
    OpenTab(OpenTabArgs),
    SwitchTab(TabArgs),
    CloseTab(TabArgs),
    Goto(GotoArgs),
    Read(ReadArgs),
    Click(ClickArgs),
    Type(TypeArgs),
    Press(PressArgs),
    Screenshot(ScreenshotArgs),
    Save(SaveArgs),
    Handoff(HandoffArgs),
    FillPassword(FillPasswordArgs),
    Cdp(CdpArgs),
}

fn parse_args(name: &str, input: &Value) -> Result<ToolCall, String> {
    fn de<T: for<'de> Deserialize<'de>>(input: &Value) -> Result<T, String> {
        serde_json::from_value(input.clone()).map_err(|error| format!("参数不合法：{error}"))
    }
    Ok(match name {
        "browser_open" => ToolCall::Open(de(input)?),
        "browser_list" => {
            let _: ListArgs = de(input)?;
            ToolCall::List
        }
        "browser_close" => ToolCall::Close(de(input)?),
        "browser_focus" => ToolCall::Focus(de(input)?),
        "browser_tabs" => ToolCall::Tabs(de(input)?),
        "browser_open_tab" => ToolCall::OpenTab(de(input)?),
        "browser_switch_tab" => ToolCall::SwitchTab(de(input)?),
        "browser_close_tab" => ToolCall::CloseTab(de(input)?),
        "browser_goto" => ToolCall::Goto(de(input)?),
        "browser_read" => ToolCall::Read(de(input)?),
        "browser_click" => ToolCall::Click(de(input)?),
        "browser_type" => ToolCall::Type(de(input)?),
        "browser_press" => ToolCall::Press(de(input)?),
        "browser_screenshot" => ToolCall::Screenshot(de(input)?),
        "browser_save" => ToolCall::Save(de(input)?),
        "browser_handoff" => ToolCall::Handoff(de(input)?),
        "browser_fill_password" => ToolCall::FillPassword(de(input)?),
        "browser_cdp" => ToolCall::Cdp(de(input)?),
        other => return Err(format!("未知的浏览器工具：{other}")),
    })
}

impl BrowserMcp {
    fn scope_id(&self) -> &str {
        &self.scope.scope_id
    }

    async fn call_open(&self, args: OpenArgs) -> CallToolResponse {
        let display = match args.display.as_deref() {
            Some(raw) => match WindowMode::parse(raw) {
                Ok(mode) => Some(mode),
                Err(message) => return Self::error_result(message),
            },
            None => None,
        };
        match self
            .manager
            .open(
                self.scope_id(),
                args.url.as_deref(),
                args.headless,
                display,
                args.instance_id.as_deref(),
            )
            .await
        {
            Ok(detail) => Self::json_result(json!({
                "instance_id": detail.instance_id,
                "window_mode": detail.window_mode,
                "headless": detail.headless,
                "tabs": detail.tabs,
            })),
            Err(message) => Self::error_result(message),
        }
    }

    async fn call_list(&self) -> CallToolResponse {
        let scope_id = self.scope_id();
        let instances: Vec<Value> = self
            .manager
            .instances()
            .into_iter()
            .filter(|instance| BrowserManager::can_access(instance, scope_id))
            .map(|instance| {
                let tabs = instance.tabs();
                let mode = *instance
                    .window_mode
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                json!({
                    "instance_id": instance.id,
                    "window_mode": mode.as_str(),
                    "headless": instance.headless.load(std::sync::atomic::Ordering::SeqCst),
                    "running": instance.is_running(),
                    "input_state": if instance.unlocked() { "unlocked" } else { "locked" },
                    "active_tab_id": tabs.iter().find(|tab| tab.active).map(|tab| tab.tab_id.clone()).unwrap_or_default(),
                    "tab_count": tabs.len(),
                    "created_by_this_session": instance.created_by_scope == scope_id,
                })
            })
            .collect();
        Self::json_result(json!({ "instances": instances }))
    }

    async fn call_close(&self, args: InstanceArgs) -> CallToolResponse {
        // 先校验权限，再关闭。
        if let Err(message) = self.manager.authorize(self.scope_id(), &args.instance_id) {
            return Self::error_result(message);
        }
        match self.manager.close(&args.instance_id).await {
            Ok(()) => Self::json_result(json!({"closed": true, "instance_id": args.instance_id})),
            Err(message) => Self::error_result(message),
        }
    }

    async fn call_focus(&self, args: InstanceArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        match self.manager.focus(&instance).await {
            Ok(detail) => Self::json_result(serde_json::to_value(detail).unwrap_or_default()),
            Err(message) => Self::error_result(message),
        }
    }

    async fn call_tabs(&self, args: InstanceArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        let tabs = match instance.refresh_tabs().await {
            Ok(tabs) => tabs,
            Err(message) => return Self::error_result(message),
        };
        Self::json_result(json!({"instance_id": instance.id, "tabs": tabs}))
    }

    async fn call_open_tab(&self, args: OpenTabArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        let url = args.url.as_deref().unwrap_or("about:blank");
        let active = args.active.unwrap_or(true);
        match self.manager.create_tab(&instance, url, active).await {
            Ok(tab) => {
                self.manager
                    .remember_tab_for(self.scope_id(), &instance.id, &tab.tab_id);
                Self::json_result(serde_json::to_value(tab).unwrap_or_default())
            }
            Err(message) => Self::error_result(message),
        }
    }

    async fn call_switch_tab(&self, args: TabArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        if let Err(message) = self.manager.activate_tab(&instance, &args.tab_id).await {
            return Self::error_result(message);
        }
        self.manager
            .remember_tab_for(self.scope_id(), &instance.id, &args.tab_id);
        let tabs = instance.tabs();
        match tabs.into_iter().find(|tab| tab.tab_id == args.tab_id) {
            Some(tab) => Self::json_result(serde_json::to_value(tab).unwrap_or_default()),
            None => Self::error_result(format!("切标签后找不到 {}", args.tab_id)),
        }
    }

    async fn call_close_tab(&self, args: TabArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        match self.manager.close_tab(&instance, &args.tab_id).await {
            Ok(tabs) => Self::json_result(json!({"instance_id": instance.id, "tabs": tabs})),
            Err(message) => Self::error_result(message),
        }
    }

    async fn call_goto(&self, args: GotoArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        let tab_id = match self
            .manager
            .resolve_tab(&instance, self.scope_id(), args.tab_id.as_deref())
            .await
        {
            Ok(tab_id) => tab_id,
            Err(message) => return Self::error_result(message),
        };
        match self.manager.goto(&instance, &tab_id, &args.url).await {
            Ok(tab) => Self::json_result(json!({
                "tab_id": tab.tab_id,
                "url": tab.url,
                "title": tab.title,
            })),
            Err(message) => Self::error_result(message),
        }
    }

    async fn call_read(&self, args: ReadArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        let tab_id = match self
            .manager
            .resolve_tab(&instance, self.scope_id(), args.tab_id.as_deref())
            .await
        {
            Ok(tab_id) => tab_id,
            Err(message) => return Self::error_result(message),
        };
        let max_chars = args.max_chars.unwrap_or(12000);
        match self.manager.read(&instance, &tab_id, max_chars).await {
            Ok(value) => Self::json_result(value),
            Err(message) => Self::error_result(message),
        }
    }

    async fn call_click(&self, args: ClickArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        // ref 与 (x, y) 必须且只能给一种。
        let point = match (args.x, args.y) {
            (Some(x), Some(y)) => Some((x, y)),
            (None, None) => None,
            _ => return Self::error_result("x 与 y 必须同时给"),
        };
        if args.reference.is_some() == point.is_some() {
            return Self::error_result("ref 与 (x, y) 必须且只能给一种");
        }
        let tab_id = match self
            .manager
            .resolve_tab(&instance, self.scope_id(), args.tab_id.as_deref())
            .await
        {
            Ok(tab_id) => tab_id,
            Err(message) => return Self::error_result(message),
        };
        match self
            .manager
            .click(&instance, &tab_id, args.reference.as_deref(), point)
            .await
        {
            Ok(value) => Self::json_result(value),
            Err(message) => Self::error_result(message),
        }
    }

    async fn call_type(&self, args: TypeArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        let tab_id = match self
            .manager
            .resolve_tab(&instance, self.scope_id(), args.tab_id.as_deref())
            .await
        {
            Ok(tab_id) => tab_id,
            Err(message) => return Self::error_result(message),
        };
        match self
            .manager
            .type_text(
                &instance,
                &tab_id,
                args.reference.as_deref(),
                &args.text,
                args.clear.unwrap_or(false),
            )
            .await
        {
            Ok(value) => Self::json_result(value),
            Err(message) => Self::error_result(message),
        }
    }

    async fn call_press(&self, args: PressArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        let tab_id = match self
            .manager
            .resolve_tab(&instance, self.scope_id(), args.tab_id.as_deref())
            .await
        {
            Ok(tab_id) => tab_id,
            Err(message) => return Self::error_result(message),
        };
        match self.manager.press(&instance, &tab_id, &args.keys).await {
            Ok(value) => Self::json_result(value),
            Err(message) => Self::error_result(message),
        }
    }

    async fn call_screenshot(&self, args: ScreenshotArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        let tab_id = match self
            .manager
            .resolve_tab(&instance, self.scope_id(), args.tab_id.as_deref())
            .await
        {
            Ok(tab_id) => tab_id,
            Err(message) => return Self::error_result(message),
        };
        let bytes = match self
            .manager
            .screenshot(&instance, &tab_id, args.full_page.unwrap_or(false))
            .await
        {
            Ok(bytes) => bytes,
            Err(message) => return Self::error_result(message),
        };
        let (url, title) = self
            .manager
            .tab_summary(&instance, &tab_id)
            .await
            .unwrap_or_default();
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let mut summary = format!(
            "截图只含网页区，原生证书/PIN 弹窗不在图中。\ninstance_id={}\ntab_id={}\nurl={url}\ntitle={title}",
            instance.id, tab_id
        );
        if let Some(save_as) = args.save_as.as_deref().filter(|s| !s.trim().is_empty()) {
            let space = self.manager.save_space();
            match space.write_file(save_as, &bytes) {
                Ok(saved) => {
                    summary.push_str(&format!(
                        "\n已保存到 {}（{} 字节，宿主位置 {}）",
                        saved.logical_path,
                        saved.size,
                        saved.host_path.display()
                    ));
                }
                Err(message) => {
                    return Self::error_result(format!(
                        "截图已生成，但保存到 save_as 失败：{message}"
                    ));
                }
            }
        }
        Self::ok_result(CallToolResult::success(vec![
            ContentBlock::text(summary),
            ContentBlock::image(data, "image/png"),
        ]))
    }

    async fn call_save(&self, args: SaveArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        let tab_id = match self
            .manager
            .resolve_tab(&instance, self.scope_id(), args.tab_id.as_deref())
            .await
        {
            Ok(tab_id) => tab_id,
            Err(message) => return Self::error_result(message),
        };
        // 先校验 save_as 前缀、路径与目标权限，再抓图，避免参数错误白跑一趟截图。
        let space = self.manager.save_space();
        if let Err(message) = space.resolve_file(&args.save_as) {
            return Self::error_result(message);
        }
        let (bytes, source) = match self
            .manager
            .capture_element(&instance, &tab_id, &args.selector)
            .await
        {
            Ok(pair) => pair,
            Err(message) => return Self::error_result(message),
        };
        match space.write_file(&args.save_as, &bytes) {
            Ok(saved) => Self::json_result(json!({
                "save_as": saved.logical_path,
                "target": saved.target,
                "bytes": saved.size,
                "source": source,
                "host_path": saved.host_path.to_string_lossy(),
            })),
            Err(message) => {
                Self::error_result(format!("元素已抓取，但写入目标位置失败：{message}"))
            }
        }
    }

    async fn call_handoff(&self, args: HandoffArgs) -> CallToolResponse {
        let reason = args.reason.trim().to_lowercase();
        const REASONS: [&str; 7] = [
            "pin",
            "certificate",
            "face",
            "password",
            "captcha",
            "confirm",
            "other",
        ];
        if !REASONS.contains(&reason.as_str()) {
            return Self::error_result(format!(
                "reason 只支持 pin / certificate / face / password / captcha / confirm / other，实得 {}",
                args.reason
            ));
        }
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        if instance.unlocked() {
            return Self::error_result(USER_BUSY_MESSAGE);
        }
        if let Err(message) = self.manager.handoff(&instance).await {
            return Self::error_result(message);
        }
        Self::json_result(json!({
            "status": "unlocked_for_user",
            "reason": reason,
            "message": args.message.unwrap_or_default(),
            "notice": "浏览器已解锁交给用户操作。用户锁定交还前，你的浏览器工具调用会返回稍等。请结束本轮浏览器操作并等待用户交还。",
        }))
    }

    async fn call_fill_password(&self, args: FillPasswordArgs) -> CallToolResponse {
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        let tab_id = match self
            .manager
            .resolve_tab(&instance, self.scope_id(), args.tab_id.as_deref())
            .await
        {
            Ok(tab_id) => tab_id,
            Err(message) => return Self::error_result(message),
        };
        match self
            .manager
            .fill_password(
                &instance,
                &tab_id,
                args.reference.as_deref(),
                args.origin.as_deref(),
            )
            .await
        {
            Ok(value) => Self::json_result(value),
            Err(message) => Self::error_result(message),
        }
    }

    async fn call_cdp(&self, args: CdpArgs) -> CallToolResponse {
        let method = args.method.trim().to_string();
        if CDP_METHOD_BLACKLIST
            .iter()
            .any(|blocked| blocked.eq_ignore_ascii_case(&method))
        {
            return Self::error_result(format!(
                "CDP 方法 {method} 在黑名单里，一律拒绝；请用对应的 browser_* 专门工具"
            ));
        }
        let instance = match self.manager.authorize(self.scope_id(), &args.instance_id) {
            Ok(instance) => instance,
            Err(message) => return Self::error_result(message),
        };
        let params = args.params.unwrap_or_else(|| json!({}));
        // 页面域方法（Page/DOM/Input/Runtime…）必须走该 tab 的 CDP session；
        // 未传 tab_id 时自动落到 active tab。
        let tab_id = match args.tab_id.clone() {
            Some(tab_id) => Some(tab_id),
            None if is_page_domain(&method) => self
                .manager
                .resolve_tab(&instance, self.scope_id(), None)
                .await
                .ok(),
            None => None,
        };
        let value = if let Some(tab_id) = tab_id {
            let page = match instance.page(&tab_id).await {
                Ok(page) => page,
                Err(message) => return Self::error_result(message),
            };
            match super::cdp::page_call(&page, &method, params).await {
                Ok(value) => value,
                Err(message) => return Self::error_result(message),
            }
        } else {
            match instance.browser_call(&method, params).await {
                Ok(value) => value,
                Err(message) => return Self::error_result(message),
            }
        };
        Self::json_result(value)
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;
    use crate::browser::{BrowserApprover, BrowserOptions, BrowserScopeResolver};
    use std::sync::Mutex;

    struct AllowScopes;
    impl BrowserScopeResolver for AllowScopes {
        fn resolve(&self, token: &str) -> Option<BrowserScopeInfo> {
            if token != "tok" {
                return None;
            }
            Some(BrowserScopeInfo {
                scope_id: "scope-test".to_string(),
                is_local_conversation: true,
                policy_for: Arc::new(|tool: &str| {
                    if tool == "browser_cdp" {
                        PolicyValue::Off
                    } else {
                        PolicyValue::Allow
                    }
                }),
            })
        }
    }

    struct NoApprover;
    impl BrowserApprover for NoApprover {
        fn ask<'a>(
            &'a self,
            _scope_id: &'a str,
            _tool: &'a str,
            _input: &'a Value,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            Box::pin(async { false })
        }
    }

    #[tokio::test]
    async fn 浏览器工具调用发出配对开始与终态事件且绝不静默() {
        let dir = std::env::temp_dir().join(format!("iris-mcp-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let manager = Arc::new(BrowserManager::new(
            BrowserOptions::new(&dir),
            Arc::new(AllowScopes),
            Some(Arc::new(NoApprover)),
        ));
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        manager.set_tool_reporter(Arc::new(move |r: ToolReport<'_>| {
            captured.lock().unwrap().push((
                r.call_id.to_string(),
                r.name.to_string(),
                r.state.to_string(),
                r.output.is_some(),
                r.error_text.is_some(),
            ));
        }));
        let mcp = BrowserMcp {
            manager: Arc::clone(&manager),
            scope: BrowserScopeInfo {
                scope_id: "scope-test".to_string(),
                is_local_conversation: true,
                policy_for: Arc::new(|tool: &str| {
                    if tool == "browser_cdp" {
                        PolicyValue::Off
                    } else {
                        PolicyValue::Allow
                    }
                }),
            },
        };

        // 正常工具：input-available + output-available 同 call_id 配对。
        let ok = mcp
            .call_tool_with_report("browser_list".to_string(), json!({}))
            .await;
        assert!(matches!(ok, CallToolResponse::Complete(_)));
        {
            let list = events.lock().unwrap();
            assert_eq!(
                list.len(),
                2,
                "正常浏览器工具必须产生开始与结束两条工具卡事件"
            );
            assert_eq!(list[0].0, list[1].0, "开始与结束必须使用同一工具卡 id");
            assert_eq!(list[0].2, "input-available");
            assert_eq!(list[1].2, "output-available");
            assert!(list[1].3, "成功结果应携带 output");
        }

        // 被策略关闭的工具：input-available + output-error（带 errorText），绝不静默。
        let denied = mcp
            .call_tool_with_report("browser_cdp".to_string(), json!({}))
            .await;
        assert!(matches!(denied, CallToolResponse::Complete(_)));
        let list = events.lock().unwrap();
        assert_eq!(list.len(), 4, "被拒绝的浏览器工具同样要有开始与错误终态");
        assert_eq!(list[2].2, "input-available");
        assert_eq!(list[3].2, "output-error");
        assert!(list[3].4, "失败结果应携带 errorText");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
