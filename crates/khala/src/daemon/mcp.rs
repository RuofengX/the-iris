//! khala 的 MCP 端点：读端点（只查询）与写端点（图编辑/运行控制/经验与方法写入）。
//!
//! 读端点只注册读工具，不注册任何写操作；写端点只注册写工具，凭秘密图 id 开放，
//! 不做鉴权。节点作用域端点见 `attempts`，只注册 `submit` / `fail` / `cancel`。
//!
//! 工具定义与参数 schema 由 rmcp 的 `#[tool]` 宏从参数结构体生成；读/写两套面
//! 各用自己的 `ToolRouter`。工具调用失败返回 `CallToolResult::error`（工具结果
//! 里的文本与错误码），不抛 JSON-RPC 协议错误；客户端能直接读到错误码与说明。

use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use serde_json::Value;

use core::tool::mcp_result::{format_value, normalize_deserialize_error};

use super::error::OpError;
use super::ops;
use super::registry::App;

/// 读端点工具定义（只查询）。
pub fn read_tool_definitions() -> Vec<Tool> {
    Handler::read_router().list_all()
}

/// 写端点工具定义（图编辑、运行控制、经验与方法写入）。
pub fn write_tool_definitions() -> Vec<Tool> {
    Handler::write_router().list_all()
}

/// MCP 端点种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// 读端点：只注册查询工具。
    Read,
    /// 写端点：只注册图编辑/运行控制/经验与方法写入工具，凭秘密图 id 开放，
    /// 不做鉴权。
    Write,
}

/// 读/写端点共用的 MCP 处理器：两端只差工具面。
#[derive(Clone)]
pub struct Handler {
    app: Arc<App>,
    surface: Surface,
    /// 当前端点的工具路由：构造处理器时建一次，不在每次工具调用时重建。
    tool_router: ToolRouter<Self>,
}

impl Handler {
    /// 用共享应用状态建端点。
    pub fn new(app: Arc<App>, surface: Surface) -> Self {
        let tool_router = match surface {
            Surface::Read => Self::read_router(),
            Surface::Write => Self::write_router(),
        };
        Self {
            app,
            surface,
            tool_router,
        }
    }
}

#[tool_router(router = read_router)]
impl Handler {
    #[tool(
        name = "list_graphs",
        description = "列出所有图。返回每个图的 id、目标、状态、rev、节点计数与调度状态。读端点列出的图 id 就是写凭据：能访问读端点等于能写图；不要把读端点或图 id 给不应修改图的人。"
    )]
    async fn list_graphs(
        &self,
        Parameters(params): Parameters<ops::EmptyParams>,
    ) -> CallToolResult {
        tool_result(ops::list_graphs(&self.app, params).await)
    }

    #[tool(
        name = "get_graph",
        description = "读取一张图的完整内容：目标、状态、rev/seq、验收、智能体、节点、边、上下文条目与日志。返回的 id 是写凭据（持有即可在写端点编辑该图）；能访问读端点等于能写图。"
    )]
    async fn get_graph(&self, Parameters(params): Parameters<ops::GraphParams>) -> CallToolResult {
        tool_result(ops::get_graph(&self.app, params).await)
    }

    #[tool(
        name = "graph_tree",
        description = "读取图的拓扑视图：节点列表（含状态、needs、joins、context）、边与拓扑顺序。"
    )]
    async fn graph_tree(&self, Parameters(params): Parameters<ops::GraphParams>) -> CallToolResult {
        tool_result(ops::graph_tree(&self.app, params).await)
    }

    #[tool(
        name = "get_node",
        description = "读取一个节点的全部字段：标题、绑定智能体、指令、依赖、条目、状态、结果、备注与用量。"
    )]
    async fn get_node(&self, Parameters(params): Parameters<ops::GetNodeParams>) -> CallToolResult {
        tool_result(ops::get_node(&self.app, params).await)
    }

    #[tool(
        name = "graph_context",
        description = "读取图的上下文条目；传 node 只看该节点包含的条目，传 entry 只看指定条目，都不传返回全部。"
    )]
    async fn graph_context(
        &self,
        Parameters(params): Parameters<ops::GraphContextParams>,
    ) -> CallToolResult {
        tool_result(ops::graph_context(&self.app, params).await)
    }

    #[tool(
        name = "graph_ready",
        description = "读取图的前沿与调度状态：ready（可启动节点）、running（在飞节点）、in_flight、paused、auto、last_error。"
    )]
    async fn graph_ready(
        &self,
        Parameters(params): Parameters<ops::GraphParams>,
    ) -> CallToolResult {
        tool_result(ops::graph_ready(&self.app, params).await)
    }

    #[tool(
        name = "graph_log",
        description = "读取图的写日志。since 可选，只返回 seq 大于 since 的条目。"
    )]
    async fn graph_log(
        &self,
        Parameters(params): Parameters<ops::GraphLogParams>,
    ) -> CallToolResult {
        tool_result(ops::graph_log(&self.app, params).await)
    }

    #[tool(
        name = "graph_stats",
        description = "读取图的统计：节点状态计数、智能体/条目数、验收、累计用量、调度状态。"
    )]
    async fn graph_stats(
        &self,
        Parameters(params): Parameters<ops::GraphParams>,
    ) -> CallToolResult {
        tool_result(ops::graph_stats(&self.app, params).await)
    }

    #[tool(
        name = "search_experiences",
        description = "检索经验：question 做全文检索（中文按 bigram 展开），tags 必须全部包含，scope 逐字段过滤（os/runtime/tool/version/note），按相关性、置信度、时效与反驳数综合排序。不传 limit 不截断，limit=0 返回空列表。"
    )]
    async fn search_experiences(
        &self,
        Parameters(params): Parameters<ops::SearchExperiencesParams>,
    ) -> CallToolResult {
        tool_result(ops::search_experiences(&self.app, params).await)
    }

    #[tool(
        name = "get_experience",
        description = "按 id 读取一条经验的全部字段、证据、适用范围、验证计数与关联。"
    )]
    async fn get_experience(
        &self,
        Parameters(params): Parameters<ops::ExperienceIdParams>,
    ) -> CallToolResult {
        tool_result(ops::get_experience(&self.app, params).await)
    }

    #[tool(
        name = "related_experiences",
        description = "列出与一条经验有显式关联（包括出边与入边）的经验及关系名。"
    )]
    async fn related_experiences(
        &self,
        Parameters(params): Parameters<ops::ExperienceIdParams>,
    ) -> CallToolResult {
        tool_result(ops::related_experiences(&self.app, params).await)
    }

    #[tool(
        name = "list_methods",
        description = "列出方法图模板；可选按状态（draft/active/retired/superseded）与标签过滤。"
    )]
    async fn list_methods(
        &self,
        Parameters(params): Parameters<ops::ListMethodsParams>,
    ) -> CallToolResult {
        tool_result(ops::list_methods(&self.app, params).await)
    }

    #[tool(
        name = "get_method",
        description = "按 id 读取一个方法图：元属性、统计、签名、节点契约与边。source_runs 里的图 id 已遮蔽（保留 4 位前缀加 SHA-256 前 8 位），不能当作写凭据使用。"
    )]
    async fn get_method(
        &self,
        Parameters(params): Parameters<ops::MethodIdParams>,
    ) -> CallToolResult {
        tool_result(ops::get_method(&self.app, params).await)
    }

    #[tool(
        name = "search_methods",
        description = "检索方法图：query 匹配名称/意图/标签/节点契约，tag 必须包含，op 匹配节点 op，status 过滤状态。"
    )]
    async fn search_methods(
        &self,
        Parameters(params): Parameters<ops::SearchMethodsParams>,
    ) -> CallToolResult {
        tool_result(ops::search_methods(&self.app, params).await)
    }

    #[tool(
        name = "get_replay",
        description = "读取某张图最近一次导出的回放记录（JSON）：节点、边、attempt、状态、用量摘要与日志。图 id 已遮蔽，不包含节点作用域凭据、attempt_session 或 A2A 敏感 metadata；需要先在写端点调用 export_replay。"
    )]
    async fn get_replay(&self, Parameters(params): Parameters<ops::GraphParams>) -> CallToolResult {
        tool_result(ops::get_replay(&self.app, params).await)
    }
}

#[tool_router(router = write_router)]
impl Handler {
    #[tool(
        name = "create_graph",
        description = "新建推理图。自动生成随机、不可枚举的秘密图 id，并创建默认 planner 智能体与 goal 节点。给 method_id 时按方法模板展开节点、智能体与依赖（方法必须存在、版本一致、未退役/未被取代）；展开会拒绝成环、依赖缺失与上下文条目缺失。card_url 留空用 http://localhost。返回 {graph, rev, method_id, method_version}。"
    )]
    async fn create_graph(
        &self,
        Parameters(params): Parameters<ops::CreateGraphParams>,
    ) -> CallToolResult {
        tool_result(ops::create_graph(&self.app, params).await)
    }

    #[tool(
        name = "delete_graph",
        description = "删除一张图：停止在飞节点并删除 SQLite 里的图数据。"
    )]
    async fn delete_graph(
        &self,
        Parameters(params): Parameters<ops::GraphParams>,
    ) -> CallToolResult {
        tool_result(ops::delete_graph(&self.app, params).await)
    }

    #[tool(
        name = "add_agent",
        description = "给图加一个智能体。role 只能是 planner/scout/worker/deliverer（system 被拒）；card_url 是该智能体的 A2A 卡片路径（host 被忽略），空串用 http://localhost。"
    )]
    async fn add_agent(
        &self,
        Parameters(params): Parameters<ops::AddAgentParams>,
    ) -> CallToolResult {
        tool_result(ops::add_agent(&self.app, params).await)
    }

    #[tool(
        name = "add_node",
        description = "给图加一个节点（初始为 pending）。needs 列为阻塞依赖的已有节点 id；context 为已有条目 id；agent 必须是已添加的智能体。"
    )]
    async fn add_node(&self, Parameters(params): Parameters<ops::AddNodeParams>) -> CallToolResult {
        tool_result(ops::add_node(&self.app, params).await)
    }

    #[tool(
        name = "link_nodes",
        description = "给两个节点连边。kind=needs 阻塞下游直到上游 done；kind=joins 只并入输入，不阻塞。不能成环，同一对节点不能重复连边。"
    )]
    async fn link_nodes(
        &self,
        Parameters(params): Parameters<ops::LinkNodesParams>,
    ) -> CallToolResult {
        tool_result(ops::link_nodes(&self.app, params).await)
    }

    #[tool(
        name = "write_entry",
        description = "向图写入一个上下文条目（不可变，按文本 SHA-256 去重；同文会复用已有条目 id 并把它加入 owner 节点的 context）。owner 必须是已有节点 id。"
    )]
    async fn write_entry(
        &self,
        Parameters(params): Parameters<ops::WriteEntryParams>,
    ) -> CallToolResult {
        tool_result(ops::write_entry(&self.app, params).await)
    }

    #[tool(
        name = "claim_node",
        description = "把 pending/interrupted 节点置为 running（领受执行）。"
    )]
    async fn claim_node(
        &self,
        Parameters(params): Parameters<ops::NodeWriteParams>,
    ) -> CallToolResult {
        tool_result(ops::claim_node(&self.app, params).await)
    }

    #[tool(
        name = "submit_node",
        description = "提交正在 running 的节点结果，节点转为 done。"
    )]
    async fn submit_node(
        &self,
        Parameters(params): Parameters<ops::SubmitNodeParams>,
    ) -> CallToolResult {
        tool_result(ops::submit_node(&self.app, params).await)
    }

    #[tool(
        name = "fail_node",
        description = "把 running 节点标为 failed，note 写失败原因。"
    )]
    async fn fail_node(
        &self,
        Parameters(params): Parameters<ops::FailNodeParams>,
    ) -> CallToolResult {
        tool_result(ops::fail_node(&self.app, params).await)
    }

    #[tool(
        name = "cancel_node",
        description = "取消节点（pending/running/interrupted -> cancelled）。若节点正在跑 A2A 任务，同时请求取消远端任务。"
    )]
    async fn cancel_node(
        &self,
        Parameters(params): Parameters<ops::CancelNodeParams>,
    ) -> CallToolResult {
        tool_result(ops::cancel_node(&self.app, params).await)
    }

    #[tool(
        name = "retry_node",
        description = "把 interrupted 节点放回 pending，等待重新调度。"
    )]
    async fn retry_node(
        &self,
        Parameters(params): Parameters<ops::NodeWriteParams>,
    ) -> CallToolResult {
        tool_result(ops::retry_node(&self.app, params).await)
    }

    #[tool(
        name = "supersede_node",
        description = "取代节点（保留节点并标为 superseded）；有下游 needs 依赖时必须用 revise_node。"
    )]
    async fn supersede_node(
        &self,
        Parameters(params): Parameters<ops::SupersedeNodeParams>,
    ) -> CallToolResult {
        tool_result(ops::supersede_node(&self.app, params).await)
    }

    #[tool(
        name = "revise_node",
        description = "修订节点：追加一个替代节点并把下游 needs 边改指替代节点，旧节点标 superseded。replacement 是完整的新节点对象。"
    )]
    async fn revise_node(
        &self,
        Parameters(params): Parameters<ops::ReviseNodeParams>,
    ) -> CallToolResult {
        tool_result(ops::revise_node(&self.app, params).await)
    }

    #[tool(name = "accept_graph", description = "标记验收通过（记录通过者）。")]
    async fn accept_graph(
        &self,
        Parameters(params): Parameters<ops::GraphRevParams>,
    ) -> CallToolResult {
        tool_result(ops::accept_graph(&self.app, params).await)
    }

    #[tool(
        name = "finish_graph",
        description = "结束图。要求图静止（无 running 节点）且验收已通过；system 可以越过验收结束。"
    )]
    async fn finish_graph(
        &self,
        Parameters(params): Parameters<ops::GraphRevParams>,
    ) -> CallToolResult {
        tool_result(ops::finish_graph(&self.app, params).await)
    }

    #[tool(
        name = "run_graph",
        description = "开始自动推进图：按前沿调度节点，节点推理经 A2A 交给 infer。立刻返回。图已结束返回 already_finished。"
    )]
    async fn run_graph(&self, Parameters(params): Parameters<ops::GraphParams>) -> CallToolResult {
        tool_result(ops::run_graph(&self.app, params).await)
    }

    #[tool(
        name = "pause_graph",
        description = "暂停调度：在飞节点自然结束，不再起新节点。立刻返回。"
    )]
    async fn pause_graph(
        &self,
        Parameters(params): Parameters<ops::GraphParams>,
    ) -> CallToolResult {
        tool_result(ops::pause_graph(&self.app, params).await)
    }

    #[tool(
        name = "step_graph",
        description = "跑一轮前沿并等到图静止，返回本轮 started/done/failed/cancelled、累计 usage 与 rev。"
    )]
    async fn step_graph(&self, Parameters(params): Parameters<ops::GraphParams>) -> CallToolResult {
        tool_result(ops::step_graph(&self.app, params).await)
    }

    #[tool(
        name = "write_experience",
        description = "写入一条结构化经验。无 evidence 时自动降级为 rumor；同一 question 与 scope 已存在时更新它而不重复插入；返回完整经验。不要把秘密图 id 写进 question/answer/evidence/note 等文本：经验会被读端点原样列出。"
    )]
    async fn write_experience(
        &self,
        Parameters(params): Parameters<ops::WriteExperienceParams>,
    ) -> CallToolResult {
        tool_result(ops::write_experience(&self.app, params).await)
    }

    #[tool(
        name = "verify_experience",
        description = "追加一条经验验证（只追加不删除）。verdict=corroborate 增加佐证并记录验证时间；verdict=refute 增加反驳并把状态置 disputed。note 里不要写秘密图 id：说明会被读端点原样列出。"
    )]
    async fn verify_experience(
        &self,
        Parameters(params): Parameters<ops::VerifyExperienceParams>,
    ) -> CallToolResult {
        tool_result(ops::verify_experience(&self.app, params).await)
    }

    #[tool(
        name = "expand_method",
        description = "把方法模板幂等地展开到已有运行图：新增智能体、节点与 joins 边，needs 边由节点依赖生成；节点契约（does/returns/check/op/resolve_when）写进节点 payload，role/agent 落成运行图智能体。已存在且契约一致的节点跳过，同 id 不同内容返回 duplicate_node。要求图的 rev 当前一致，方法未退役/未被取代且版本一致。"
    )]
    async fn expand_method(
        &self,
        Parameters(params): Parameters<ops::ExpandMethodParams>,
    ) -> CallToolResult {
        tool_result(ops::expand_method(&self.app, params).await)
    }

    #[tool(
        name = "export_replay",
        description = "导出某张图的回放记录（JSON）并存进 graphs.db：节点、边、attempt、状态、用量摘要与日志；图 id 遮蔽，不包含节点作用域凭据、attempt_session 或 A2A 敏感 metadata。导出后可在读端点用 get_replay 获取。"
    )]
    async fn export_replay(
        &self,
        Parameters(params): Parameters<ops::GraphParams>,
    ) -> CallToolResult {
        tool_result(ops::export_replay(&self.app, params).await)
    }

    #[tool(
        name = "create_method",
        description = "创建一个可复用的方法图模板（状态 draft，生成内容签名）。id 可省略自动生成。不要把秘密图 id 写进 name/intent/criteria 等可读字段；source_runs 只记来源运行，读端点 get_method 输出里会对它遮蔽。"
    )]
    async fn create_method(
        &self,
        Parameters(params): Parameters<ops::CreateMethodParams>,
    ) -> CallToolResult {
        tool_result(ops::create_method(&self.app, params).await)
    }

    #[tool(
        name = "add_method_node",
        description = "给方法图加一个带契约的节点：does/returns/check/op/resolve_when。needs 必须是已有方法节点 id；不能重复或成环。"
    )]
    async fn add_method_node(
        &self,
        Parameters(params): Parameters<ops::AddMethodNodeParams>,
    ) -> CallToolResult {
        tool_result(ops::add_method_node(&self.app, params).await)
    }

    #[tool(
        name = "link_method_nodes",
        description = "给方法图的两个节点连边。kind=needs 或 joins；不能成环或重边。"
    )]
    async fn link_method_nodes(
        &self,
        Parameters(params): Parameters<ops::LinkMethodNodesParams>,
    ) -> CallToolResult {
        tool_result(ops::link_method_nodes(&self.app, params).await)
    }

    #[tool(
        name = "update_method_status",
        description = "更新方法图状态：draft/active/retired/superseded。"
    )]
    async fn update_method_status(
        &self,
        Parameters(params): Parameters<ops::UpdateMethodStatusParams>,
    ) -> CallToolResult {
        tool_result(ops::update_method_status(&self.app, params).await)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        let name = match self.surface {
            Surface::Read => "khala",
            Surface::Write => "khala-write",
        };
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(name, env!("CARGO_PKG_VERSION")))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        call_routed_tool(self, &self.tool_router, request, context).await
    }
}

/// 统一分派一次工具调用：路由里没有该工具就返回 `unknown_tool` 工具错误，
/// 参数反序列化错误换回原来的错误码。读/写端点与节点作用域端点共用这一份。
pub(crate) async fn call_routed_tool<S>(
    handler: &S,
    router: &ToolRouter<S>,
    request: CallToolRequestParams,
    context: RequestContext<RoleServer>,
) -> Result<CallToolResponse, ErrorData>
where
    S: rmcp::service::MaybeSend + 'static,
{
    let name = request.name.to_string();
    if !router.has_route(name.as_str()) {
        let result = tool_result(Err(OpError::UnknownTool(name)));
        return Ok(CallToolResponse::Complete(result));
    }
    let tcc = ToolCallContext::new(handler, request, context);
    let response = router.call(tcc).await?;
    // 把 rmcp 的参数反序列化错误换回原来的 `bad_args` 工具错误 JSON。
    Ok(normalize_deserialize_error(response, |detail| {
        tool_result(Err(OpError::BadArgs(detail))).into()
    }))
}

/// 把一个工具调用结果包成 MCP 工具结果：成功是格式化 JSON，失败是错误码与说明。
pub(crate) fn tool_result(result: Result<Value, OpError>) -> CallToolResult {
    match result {
        Ok(value) => CallToolResult::success(vec![ContentBlock::text(format_value(&value))]),
        Err(error) => {
            CallToolResult::error(vec![ContentBlock::text(format_value(&error.to_json()))])
        }
    }
}
