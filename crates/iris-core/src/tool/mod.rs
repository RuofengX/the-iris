//! 对外工具：系统外壳、A2A 智能体卡片与外部 MCP 服务器的工具。
//!
//! 工具：
//! - [`ShellTool`]：调用系统自带外壳；默认后台运行，也可以显式前台等待。
//! - [`a2a`]：把一张 A2A `AgentCard` 变成 `DynamicTool`，一张卡一个工具。
//! - [`mcp`]：把外部 MCP 服务器的工具接成 `DynamicTool`。
//!
//! 沙箱、系统调用限制这类边界不在这里做，交给 MCP 服务器所在的环境。

pub mod a2a;
pub mod mcp;
mod shell;

pub use a2a::{A2aCardBuilder, A2aToolError, AgentCard, DEFAULT_PREFIX};
pub use mcp::{McpConfig, McpError, McpServer};
pub use shell::{Action, Mode, Shell, ShellTool};

use std::collections::HashSet;

use rig_core::tool::DynamicTool;

/// 一组待交给推理的工具。
///
/// 顺序就是注册顺序，`definitions()` 与执行查表都用它。
#[derive(Default)]
pub struct Toolbox {
    tools: Vec<DynamicTool>,
}

impl Toolbox {
    /// 空工具箱。
    pub fn new() -> Self {
        Self::default()
    }

    /// 加一个工具。
    pub fn push(mut self, tool: DynamicTool) -> Self {
        self.tools.push(tool);
        self
    }

    /// 加系统外壳工具。
    pub fn shell(self) -> Self {
        let tool = ShellTool::new();
        self.push(tool.tool())
    }

    /// 加一批现成的工具。
    pub fn extend(mut self, tools: impl IntoIterator<Item = DynamicTool>) -> Self {
        self.tools.extend(tools);
        self
    }

    /// 连一个 MCP 服务器，把它上面的工具全部加进来。
    ///
    /// 工具各自持有连接，所以这里连完就把服务器句柄放下也没关系。
    pub async fn mcp(self, config: mcp::McpConfig) -> Result<Self, mcp::McpError> {
        let prefix = config.prefix_tools;
        let server = mcp::McpServer::connect(config).await?;
        let tools = server.tools(prefix).await?;
        Ok(self.extend(tools))
    }

    /// 加一张 A2A AgentCard 对应的工具（默认前缀 `a2a_`，自调用关闭）。
    pub async fn a2a_card(self, card: AgentCard) -> Result<Self, A2aToolError> {
        self.a2a_tool(A2aCardBuilder::new(card)).await
    }

    /// 加多张 A2A 卡片工具；与已有工具或同批卡片撞名时自动加短哈希后缀。
    pub async fn a2a_cards(
        self,
        cards: impl IntoIterator<Item = AgentCard>,
    ) -> Result<Self, A2aToolError> {
        let mut toolbox = self;
        for card in cards {
            toolbox = toolbox.a2a_tool(A2aCardBuilder::new(card)).await?;
        }
        Ok(toolbox)
    }

    /// 用自定义选项（前缀、显式名、鉴权、自调用开关等）加一张 A2A 卡片工具。
    pub async fn a2a_tool(mut self, builder: A2aCardBuilder) -> Result<Self, A2aToolError> {
        let taken: HashSet<String> = self
            .tools
            .iter()
            .map(|tool| tool.name().as_str().to_string())
            .collect();
        let name = builder.unique_name(&taken);
        let tool = builder.with_name_override(name).build().await?;
        self.tools.push(tool);
        Ok(self)
    }

    /// 取出全部工具。
    pub fn into_tools(self) -> Vec<DynamicTool> {
        self.tools
    }

    /// 只读视图。
    pub fn tools(&self) -> &[DynamicTool] {
        &self.tools
    }

    /// 工具数量。
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// 是否没有工具。
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}
