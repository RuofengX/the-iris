//! 对外工具：系统外壳、A2A 智能体卡片与外部 MCP 服务器的工具。
//!
//! 工具：
//! - [`ShellTool`]：调用系统自带外壳；默认后台运行，也可以显式前台等待。
//! - [`a2a`]：把一张 A2A `AgentCard` 变成 `DynamicTool`，一张卡一个工具。
//! - [`mcp`]：把外部 MCP 服务器的工具接成 `DynamicTool`。
//! - [`mcp_result`]：MCP 服务端的工具结果文本与参数反序列化错误归一化。
//!
//! 沙箱、系统调用限制这类边界不在这里做，交给 MCP 服务器所在的环境。

pub mod a2a;
pub mod mcp;
pub mod mcp_result;
#[cfg(unix)]
mod shell;

pub use a2a::{A2aCardBuilder, A2aToolError, AgentCard, DEFAULT_PREFIX};
pub use mcp::{McpConfig, McpError, McpServer};
#[cfg(unix)]
pub use shell::{Action, Mode, Shell, ShellTool};

use std::collections::HashSet;

use rig_core::tool::DynamicTool;
use thiserror::Error;

/// 工具装配失败。
#[derive(Debug, Error)]
pub enum ToolboxError {
    /// 工具箱里已经有同名工具。
    ///
    /// 工具名是模型调用时的唯一标识：重名不静默保留其中一份，装配时就拒绝。
    #[error("工具重名: {0}")]
    Duplicate(String),
}

/// 一组待交给推理的工具。
///
/// 顺序就是注册顺序，`definitions()` 与执行查表都用它。工具名在装配时保证唯一：
/// 重名一律报 [`ToolboxError::Duplicate`]，不静默覆盖。
#[derive(Default)]
pub struct Toolbox {
    tools: Vec<DynamicTool>,
}

impl Toolbox {
    /// 空工具箱。
    pub fn new() -> Self {
        Self::default()
    }

    /// 加一个工具。工具名必须唯一；重名直接拒绝，箱里已有的工具保留不动。
    pub fn push(&mut self, tool: DynamicTool) -> Result<(), ToolboxError> {
        let name = tool.name().as_str();
        if self.tools.iter().any(|known| known.name().as_str() == name) {
            return Err(ToolboxError::Duplicate(name.to_string()));
        }
        self.tools.push(tool);
        Ok(())
    }

    /// 加一批现成的工具。遇重名就停止并报错：重名的那个不入表，此前已装配的
    /// 工具（包括批内已经加进去的）都保留，不丢。
    pub fn extend(
        &mut self,
        tools: impl IntoIterator<Item = DynamicTool>,
    ) -> Result<(), ToolboxError> {
        for tool in tools {
            self.push(tool)?;
        }
        Ok(())
    }

    /// 连一个 MCP 服务器，把它上面的工具全部加进来。
    ///
    /// 工具各自持有连接，所以这里连完就把服务器句柄放下也没关系。
    /// 名字与已有工具撞上时返回 [`mcp::McpError::Duplicate`]。
    pub async fn mcp(mut self, config: mcp::McpConfig) -> Result<Self, mcp::McpError> {
        let prefix = config.prefix_tools;
        let server = mcp::McpServer::connect(config).await?;
        let tools = server.tools(prefix).await?;
        match self.extend(tools) {
            Ok(()) => Ok(self),
            Err(ToolboxError::Duplicate(name)) => Err(mcp::McpError::Duplicate(name)),
        }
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
        // unique_name 在所有已注册名之外挑名字，所以 push 不会撞名。
        self.push(tool).expect("unique_name 已避开所有已注册名");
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
}

#[cfg(test)]
mod tests {
    use rig_core::completion::message::ToolName;
    use rig_core::tool::{ToolExecutionError, ToolOutput};
    use rig_core::wasm_compat::WasmBoxedFuture;
    use serde_json::json;

    use super::*;

    /// 一个只认名字的测试工具。
    fn named(name: &str) -> DynamicTool {
        DynamicTool::new(
            ToolName::new(name).unwrap(),
            "测试工具",
            json!({"type": "object", "properties": {}}),
            |_arguments: serde_json::Value| -> WasmBoxedFuture<
                'static,
                Result<ToolOutput, ToolExecutionError>,
            > { Box::pin(async { Ok(ToolOutput::text("ok")) }) },
        )
    }

    #[test]
    fn 重名工具在装配时就拒绝且保留已装配的() {
        let mut toolbox = Toolbox::new();
        toolbox.push(named("dup")).expect("第一次加不撞名");
        let error = toolbox.push(named("dup")).expect_err("重名应被拒绝");
        assert!(
            matches!(&error, ToolboxError::Duplicate(name) if name == "dup"),
            "实际: {error:?}"
        );
        assert_eq!(toolbox.tools().len(), 1, "已装配的工具不能因报错丢掉");

        let mut toolbox = Toolbox::new();
        toolbox.push(named("add")).expect("第一次加不撞名");
        let error = toolbox
            .extend([named("sum"), named("add")])
            .expect_err("批内有重名应被拒绝");
        assert!(
            matches!(&error, ToolboxError::Duplicate(name) if name == "add"),
            "实际: {error:?}"
        );
        let names: Vec<String> = toolbox
            .tools()
            .iter()
            .map(|tool| tool.name().as_str().to_string())
            .collect();
        assert_eq!(names, ["add", "sum"], "已装配的工具与批内先加的都要保留");
    }
}
