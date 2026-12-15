//! 节点可用的工具集：进程内角色 `graph` 工具、外部 MCP 工具与系统外壳白名单。
//!
//! 白名单规则（按 `Agent.tools`）：
//! - 角色 `graph` 工具始终可用，actor 由 `Agent.id` 与 `Agent.role` 构造，
//!   不信任模型传入的角色；写操作权限由 `Graph::apply` 再检查一次。
//! - 外部 MCP 工具按名字精确匹配（含 `<服务器名>__` 前缀后的名字）才给节点。
//! - 系统外壳仅在构造时允许（`allow_shell`）且 `Agent.tools` 含 `shell` 时给节点。
//! - 未列出的外部工具与外壳不给；未知名字忽略，不报错。
//! - `graph` 与 `shell` 是进程内工具保留的名字，外部同名工具不会顶掉它们。
//!
//! 真实入口由 `App::from_config` 连接 `[mcp]` 配置里的服务器并调用
//! [`graph_tools`]；测试可注入现成的 [`DynamicTool`] 列表，无需启动外部服务器。

use std::collections::HashSet;
use std::sync::Arc;

use rig_core::completion::message::ToolName;
use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use rig_core::wasm_compat::WasmBoxedFuture;
use serde_json::{Value, json};

use crate::graph::{Actor, Agent, ToolsFactory};
use iris_core::tool::{McpConfig, McpServer, ShellTool};

use super::error::OpError;
use super::mcp::TOOL_GRAPH;
use super::ops::{
    GRAPH_ARGS_SHAPES, NODE_WRITE_OPS, READ_OPS, REV_GUIDE, call_node_graph, node_tool_ops,
};
use super::session::{GraphHandle, GraphToolsFactory, NodeToolsContext};

/// 系统外壳工具的名字，与 [`ShellTool`] 定义的 `NAME` 一致。
const SHELL_TOOL: &str = "shell";

/// 用外部工具列表与外壳开关构造按图节点工具工厂。
///
/// - `external`：启动时从 `[mcp]` 服务器取回的工具，已按服务器配置加好前缀。
/// - `allow_shell`：是否允许系统外壳；为真时还要节点所属智能体的
///   `Agent.tools` 里含 `shell` 才会真正给。
///
/// 测试可直接传入测试用 [`DynamicTool`]，不需要连接 MCP 服务器，也不需要
/// 真执行命令。
///
/// [`NodeToolsContext`] 里的图句柄交给角色 `graph` 工具；工具按 `Agent` 的
/// 角色与 `Agent.tools` 白名单过滤。
pub fn graph_tools(external: Vec<DynamicTool>, allow_shell: bool) -> GraphToolsFactory {
    let external = Arc::new(external);
    Arc::new(move |context: &NodeToolsContext| {
        let graph_id = context.graph_id.clone();
        let handle = context.graph.clone();
        let external = external.clone();
        let factory: ToolsFactory = Arc::new(move |agent: &Agent| {
            agent_tools(agent, &graph_id, &handle, &external, allow_shell)
        });
        factory
    })
}

/// 判断这个 MCP 条目是不是指向 khala 自身（例如共用配置里的 `khala mcp`）。
///
/// `khala serve` 启动时会先连接 `[mcp]` 里的服务器，再开始监听套接字；若配置里
/// 有指向自己的 `khala mcp`，子进程会去连还没监听的套接字，双方互相等待死锁。
/// 所以跳过指向自身的条目（command 文件名是 `khala`，或 args 里同时有 `khala`
/// 与 `mcp`，例如 `env khala mcp`）。HTTP 条目不做这种判断。
pub(crate) fn is_self_mcp_entry(server: &McpConfig) -> bool {
    if server.is_http() {
        return false;
    }
    fn is_khala_name(value: &str) -> bool {
        std::path::Path::new(value)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == "khala" || name == "khala.exe")
    }
    if is_khala_name(server.command.trim()) {
        return true;
    }
    let has_khala_arg = server.args.iter().any(|arg| is_khala_name(arg));
    let has_mcp_arg = server.args.iter().any(|arg| arg == "mcp");
    has_khala_arg && has_mcp_arg
}

/// 连接配置里的外部 MCP 服务器，取回工具列表与警告信息。
///
/// 每个服务器按 `prefix_tools` 决定是否给工具名加 `<服务器名>__` 前缀。
/// 指向 khala 自身的条目会被跳过并给出警告，避免 `khala serve` 启动死锁。
/// 连不上或取工具失败只收集警告并继续下一个服务器，不中断启动；调用方把
/// 警告写到 stderr。
pub(crate) async fn connect_mcp_tools(servers: &[McpConfig]) -> (Vec<DynamicTool>, Vec<String>) {
    let mut tools = Vec::new();
    let mut warnings = Vec::new();
    for server in servers {
        let name = server.name.clone();
        if is_self_mcp_entry(server) {
            warnings.push(format!(
                "警告：跳过 khala 自身条目 {name}（khala serve 不能通过 MCP 连自己，避免启动死锁）"
            ));
            continue;
        }
        let prefix = server.prefix_tools;
        match McpServer::connect(server.clone()).await {
            Ok(connection) => match connection.tools(prefix).await {
                Ok(found) => tools.extend(found),
                Err(error) => warnings.push(format!("警告：MCP {name} 取工具失败：{error}")),
            },
            Err(error) => warnings.push(format!("警告：MCP {name} 连不上：{error}")),
        }
    }
    (tools, warnings)
}

/// 按智能体角色与白名单组装工具。
///
/// 顺序固定为：角色 `graph` 工具、白名单里的外部工具（按外部列表顺序）、
/// 系统外壳。重名时先加入的胜出，外部工具不能顶掉进程内工具。
fn agent_tools(
    agent: &Agent,
    graph_id: &str,
    handle: &GraphHandle,
    external: &[DynamicTool],
    allow_shell: bool,
) -> Vec<DynamicTool> {
    let actor = Actor::agent(agent.id.clone(), agent.role);
    let whitelist: HashSet<&str> = agent.tools.iter().map(String::as_str).collect();
    let mut names = HashSet::new();
    let mut tools = Vec::new();

    // 角色 graph 工具始终可用，排在最前。
    tools.push(node_graph_tool(actor, graph_id, handle.clone()));
    names.insert(TOOL_GRAPH);

    // 外部工具按名字精确匹配；保留名 graph/shell 跳过，避免顶掉进程内工具。
    for tool in external {
        let name = tool.name().as_str();
        if !whitelist.contains(name)
            || name == TOOL_GRAPH
            || name == SHELL_TOOL
            || names.contains(name)
        {
            continue;
        }
        names.insert(name);
        tools.push(tool.clone());
    }

    // 系统外壳默认关闭，按 agent 白名单开。
    if allow_shell && whitelist.contains(SHELL_TOOL) && names.insert(SHELL_TOOL) {
        let shell = ShellTool::new();
        tools.push(shell.tool());
    }

    tools
}

/// 构造按图内角色过滤的进程内 `graph` 工具。
///
/// 工具名与外部 MCP 的 `graph` 工具相同，参数都是 `op` 加 `args`。解析与分发
/// 复用 `ops`；写操作走 `GraphHandle::write` 消息通道，读操作走快照通道。
fn node_graph_tool(actor: Actor, graph_id: &str, handle: GraphHandle) -> DynamicTool {
    let description = node_tool_description(graph_id);
    let parameters = node_tool_schema();
    DynamicTool::new(
        ToolName::new(TOOL_GRAPH).expect("graph 是合法工具名"),
        description,
        parameters,
        move |arguments: Value| -> WasmBoxedFuture<'static, Result<ToolOutput, ToolExecutionError>> {
            let actor = actor.clone();
            let handle = handle.clone();
            Box::pin(async move {
                let Some(map) = arguments.as_object() else {
                    return Err(tool_error(OpError::BadArgs("工具参数必须是对象".to_string())));
                };
                match call_node_graph(&handle, &actor, map).await {
                    Ok(value) => Ok(ToolOutput::text(json_text(&value))),
                    Err(error) => Err(tool_error(error)),
                }
            })
        },
    )
}

/// 工具描述：op 列表、参数形状、rev 语义与角色限制。
///
/// 操作列表、参数形状与 rev 语义复用 `ops` 里的共享常量，与外部 `graph` 工具
/// 共用；节点不需要 `graph` 字段，也没有 `add_agent` 与运行控制操作。
fn node_tool_description(graph_id: &str) -> String {
    format!(
        "操作当前图 {graph_id} 的图工具。输入形如 {{\"op\": \"操作名\", \"args\": {{...}}}}，
不需要传 graph 字段。\n\
读操作（不改图）：{}。\n\
写操作：{}。\n\
{GRAPH_ARGS_SHAPES}\n\
rev 语义：args 里省略 rev 时工具先读取当前版本再写；也可以显式传入上次返回的 rev。{REV_GUIDE}\n\
角色限制：add_node、link、supersede、revise、lesson、retry 只有 planner 可用；accept、finish 只有 planner 或 deliverer 可用；claim、submit、fail、cancel 只能操作绑定到你自己的节点；add_context 需要 owner 节点绑定到你或你是 planner；finish 要求图没有在飞节点，验收未通过时非 system 会被拒绝。读操作不受限制。",
        READ_OPS.join("、"),
        NODE_WRITE_OPS.join("、"),
    )
}

/// 节点 `graph` 工具的参数结构。
fn node_tool_schema() -> Value {
    let ops = node_tool_ops();
    json!({
        "type": "object",
        "properties": {
            "op": {
                "type": "string",
                "enum": ops,
                "description": "操作名"
            },
            "args": {
                "type": "object",
                "description": "操作参数；写操作可带 rev，省略时自动取当前版本"
            }
        },
        "required": ["op"]
    })
}

/// 工具输出的 JSON 文本。用紧凑格式，少占节点上下文。
fn json_text(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

/// 把图操作错误转成工具错误：模型看到含错误码与文本的 JSON，程序也能从
/// `ToolExecutionError::code()` 读到错误码。
fn tool_error(error: OpError) -> ToolExecutionError {
    let code = error.code();
    let text = json_text(&error.to_json());
    ToolExecutionError::other(text).with_code(code)
}
