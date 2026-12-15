//! khala 的 MCP 端点：读端点（只查询）与写端点（图编辑/运行控制/经验与方法写入）。
//!
//! 读端点只注册读工具，不注册任何写操作；写端点只注册写工具，凭秘密图 id 开放，
//! 不做鉴权。节点作用域端点见 `attempts`，只注册 `submit` / `fail` / `cancel`。
//!
//! 工具调用失败返回 `CallToolResult::error`（工具结果里的文本与错误码），
//! 不抛 JSON-RPC 协议错误；客户端能直接读到错误码与说明。

use std::future::Future;
use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::{Value, json};

use super::ops::*;
use super::registry::App;

fn tool(
    name: &'static str,
    description: &'static str,
    properties: Value,
    required: &[&str],
) -> Tool {
    let mut object = properties.as_object().cloned().unwrap_or_default();
    object.insert("type".into(), json!("object"));
    object.insert("additionalProperties".into(), json!(false));
    if !required.is_empty() {
        object.insert("required".into(), json!(required));
    }
    Tool::new(name, description, Arc::new(object))
}

fn format_value(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// 读端点工具定义（只查询）。
pub fn read_tool_definitions() -> Vec<Tool> {
    let graph =
        json!({"type": "string", "description": "秘密图 id（create_graph 返回的 graph 字段）"});
    vec![
        tool(
            TOOL_LIST_GRAPHS,
            "列出所有图。返回每个图的 id、目标、状态、rev、节点计数与调度状态。图 id 是编辑凭据，只分享给需要的人。",
            json!({}),
            &[],
        ),
        tool(
            TOOL_GET_GRAPH,
            "读取一张图的完整内容：目标、状态、rev/seq、验收、智能体、节点、边、上下文条目与日志。",
            json!({"graph": graph}),
            &["graph"],
        ),
        tool(
            TOOL_GRAPH_TREE,
            "读取图的拓扑视图：节点列表（含状态、needs、joins、context）、边与拓扑顺序。",
            json!({"graph": graph}),
            &["graph"],
        ),
        tool(
            TOOL_GET_NODE,
            "读取一个节点的全部字段：标题、绑定智能体、指令、依赖、条目、状态、结果、备注与用量。",
            json!({
                "graph": graph,
                "node": {"type": "string", "description": "节点 id（如 goal）"}
            }),
            &["graph", "node"],
        ),
        tool(
            TOOL_GRAPH_CONTEXT,
            "读取图的上下文条目；传 node 只看该节点包含的条目，传 entry 只看指定条目，都不传返回全部。",
            json!({
                "graph": graph,
                "node": {"type": "string", "description": "可选：节点 id，过滤该节点的 context 条目"},
                "entry": {"type": "string", "description": "可选：条目 id"}
            }),
            &["graph"],
        ),
        tool(
            TOOL_GRAPH_READY,
            "读取图的前沿与调度状态：ready（可启动节点）、running（在飞节点）、in_flight、paused、auto、last_error。",
            json!({"graph": graph}),
            &["graph"],
        ),
        tool(
            TOOL_GRAPH_LOG,
            "读取图的写日志。since 可选，只返回 seq 大于 since 的条目。",
            json!({
                "graph": graph,
                "since": {"type": "integer", "description": "可选：只返回 seq 大于该值的日志"}
            }),
            &["graph"],
        ),
        tool(
            TOOL_GRAPH_STATS,
            "读取图的统计：节点状态计数、智能体/条目数、验收、累计用量、调度状态。",
            json!({"graph": graph}),
            &["graph"],
        ),
        tool(
            TOOL_SEARCH_EXPERIENCES,
            "检索经验：question 做全文检索（中文按 bigram 展开），tags 必须全部包含，scope 逐字段过滤（os/runtime/tool/version/note），按相关性、置信度、时效与反驳数综合排序。limit 默认 20。",
            json!({
                "question": {"type": "string", "description": "可选：问题或关键词；留空则不过滤关键词"},
                "tags": {"type": "array", "items": {"type": "string"}, "description": "可选：必须全部包含的标签"},
                "scope": {
                    "type": "object",
                    "description": "可选：适用范围过滤（非空字段按精确匹配过滤）",
                    "properties": {
                        "os": {"type": "string"},
                        "runtime": {"type": "string"},
                        "tool": {"type": "string"},
                        "version": {"type": "string"},
                        "note": {"type": "string"}
                    }
                },
                "limit": {"type": "integer", "description": "可选：最多返回条数，默认 20"}
            }),
            &[],
        ),
        tool(
            TOOL_GET_EXPERIENCE,
            "按 id 读取一条经验的全部字段、证据、适用范围、验证计数与关联。",
            json!({"id": {"type": "string", "description": "经验 id"}}),
            &["id"],
        ),
        tool(
            TOOL_RELATED_EXPERIENCES,
            "列出与一条经验有显式关联（包括出边与入边）的经验及关系名。",
            json!({"id": {"type": "string", "description": "经验 id"}}),
            &["id"],
        ),
        tool(
            TOOL_LIST_METHODS,
            "列出方法图模板；可选按状态（draft/active/retired/superseded）与标签过滤。",
            json!({
                "status": {"type": "string", "enum": ["draft", "active", "retired", "superseded"], "description": "可选：方法状态"},
                "tag": {"type": "string", "description": "可选：必须包含的标签"}
            }),
            &[],
        ),
        tool(
            TOOL_GET_METHOD,
            "按 id 读取一个方法图：元属性、统计、签名、节点契约与边。",
            json!({"id": {"type": "string", "description": "方法 id"}}),
            &["id"],
        ),
        tool(
            TOOL_SEARCH_METHODS,
            "检索方法图：query 匹配名称/意图/标签/节点契约，tag 必须包含，op 匹配节点 op，status 过滤状态。",
            json!({
                "query": {"type": "string", "description": "可选：关键词"},
                "tag": {"type": "string", "description": "可选：必须包含的标签"},
                "op": {"type": "string", "description": "可选：节点 op（如 generate/merge/verify）"},
                "status": {"type": "string", "enum": ["draft", "active", "retired", "superseded"], "description": "可选：方法状态"}
            }),
            &[],
        ),
    ]
}

/// 写端点工具定义（图编辑、运行控制、经验与方法写入）。
pub fn write_tool_definitions() -> Vec<Tool> {
    let graph =
        json!({"type": "string", "description": "秘密图 id（create_graph 返回的 graph 字段）"});
    let rev = json!({"type": "integer", "description": "图版本号；取上一次写操作返回的 rev 或用 get_graph 查询。版本不符返回 rev_conflict 与当前 rev"});
    let usage = json!({"type": "object", "description": "可选：模型用量对象（input_tokens/output_tokens/total_tokens 等）"});
    let node = json!({"type": "string", "description": "节点 id"});
    vec![
        tool(
            TOOL_CREATE_GRAPH,
            "新建推理图。自动生成随机、不可枚举的秘密图 id，并创建默认 planner 智能体与 goal 节点；凭返回的 graph id 即可在写端点编辑。card_url 留空时用 khala 配置的默认 A2A 卡片地址。返回 {graph, rev}。",
            json!({
                "goal": {"type": "string", "description": "图的目标"},
                "criteria": {"type": "string", "description": "可选：验收标准"},
                "card_url": {"type": "string", "description": "可选：planner 智能体的 A2A 卡片地址"},
                "method_id": {"type": "string", "description": "可选：引用的方法模板 id（必须在 methods.db 里存在）"},
                "method_version": {"type": "string", "description": "可选：方法模板版本；留空用方法当前版本"}
            }),
            &["goal"],
        ),
        tool(
            TOOL_DELETE_GRAPH,
            "删除一张图：停止在飞节点并删除 SQLite 里的图数据。",
            json!({"graph": graph}),
            &["graph"],
        ),
        tool(
            TOOL_ADD_AGENT,
            "给图加一个智能体。role 只能是 planner/scout/worker/deliverer（system 被拒）；card_url 是该智能体的 A2A 卡片地址，空串用默认地址。",
            json!({
                "graph": graph,
                "rev": rev,
                "id": {"type": "string", "description": "智能体 id，图内唯一"},
                "role": {"type": "string", "enum": ["planner", "scout", "worker", "deliverer"], "description": "角色"},
                "card_url": {"type": "string", "description": "可选：A2A 卡片地址"}
            }),
            &["graph", "rev", "id", "role"],
        ),
        tool(
            TOOL_ADD_NODE,
            "给图加一个节点（初始为 pending）。needs 列为阻塞依赖的已有节点 id；context 为已有条目 id；agent 必须是已添加的智能体。",
            json!({
                "graph": graph,
                "rev": rev,
                "id": {"type": "string", "description": "节点 id，图内唯一，只能包含字母、数字、.、_、-，最长 64 字节"},
                "agent": {"type": "string", "description": "绑定的智能体 id"},
                "title": {"type": "string", "description": "可选：标题"},
                "payload": {"type": "string", "description": "可选：给节点的指令"},
                "needs": {"type": "array", "items": {"type": "string"}, "description": "可选：阻塞依赖的上游节点 id"},
                "context": {"type": "array", "items": {"type": "string"}, "description": "可选：本节点使用的条目 id"}
            }),
            &["graph", "rev", "id", "agent"],
        ),
        tool(
            TOOL_LINK_NODES,
            "给两个节点连边。kind=needs 阻塞下游直到上游 done；kind=joins 只并入输入，不阻塞。不能成环，同一对节点不能重复连边。",
            json!({
                "graph": graph,
                "rev": rev,
                "from": {"type": "string", "description": "上游节点 id"},
                "to": {"type": "string", "description": "下游节点 id"},
                "kind": {"type": "string", "enum": ["needs", "joins"], "description": "可选：边类型，默认 needs"}
            }),
            &["graph", "rev", "from", "to"],
        ),
        tool(
            TOOL_WRITE_ENTRY,
            "向图写入一个上下文条目（不可变，按文本 SHA-256 去重；同文会复用已有条目 id 并把它加入 owner 节点的 context）。owner 必须是已有节点 id。",
            json!({
                "graph": graph,
                "rev": rev,
                "id": {"type": "string", "description": "新条目的 id（若同文已存在则返回已有 id）"},
                "owner": {"type": "string", "description": "创建该条目的节点 id"},
                "text": {"type": "string", "description": "条目文本"},
                "kind": {"type": "string", "description": "可选：用途标记，如 note/spec"}
            }),
            &["graph", "rev", "id", "owner", "text"],
        ),
        tool(
            TOOL_CLAIM_NODE,
            "把 pending/interrupted 节点置为 running（领受执行）。",
            json!({"graph": graph, "rev": rev, "node": node}),
            &["graph", "rev", "node"],
        ),
        tool(
            TOOL_SUBMIT_NODE,
            "提交正在 running 的节点结果，节点转为 done。",
            json!({
                "graph": graph,
                "rev": rev,
                "node": node,
                "result": {"type": "string", "description": "节点结果文本"},
                "usage": usage
            }),
            &["graph", "rev", "node", "result"],
        ),
        tool(
            TOOL_FAIL_NODE,
            "把 running 节点标为 failed，note 写失败原因。",
            json!({
                "graph": graph,
                "rev": rev,
                "node": node,
                "note": {"type": "string", "description": "可选：失败说明"},
                "usage": usage
            }),
            &["graph", "rev", "node"],
        ),
        tool(
            TOOL_CANCEL_NODE,
            "取消节点（pending/running/interrupted -> cancelled）。若节点正在跑 A2A 任务，同时请求取消远端任务。",
            json!({
                "graph": graph,
                "rev": rev,
                "node": node,
                "note": {"type": "string", "description": "可选：取消说明"},
                "usage": usage
            }),
            &["graph", "rev", "node"],
        ),
        tool(
            TOOL_RETRY_NODE,
            "把 interrupted 节点放回 pending，等待重新调度。",
            json!({"graph": graph, "rev": rev, "node": node}),
            &["graph", "rev", "node"],
        ),
        tool(
            TOOL_SUPERSEDE_NODE,
            "取代节点（保留节点并标为 superseded）；有下游 needs 依赖时必须用 revise_node。",
            json!({
                "graph": graph,
                "rev": rev,
                "node": node,
                "note": {"type": "string", "description": "可选：取代说明"}
            }),
            &["graph", "rev", "node"],
        ),
        tool(
            TOOL_REVISE_NODE,
            "修订节点：追加一个替代节点并把下游 needs 边改指替代节点，旧节点标 superseded。replacement 是完整的新节点对象。",
            json!({
                "graph": graph,
                "rev": rev,
                "node": node,
                "replacement": {
                    "type": "object",
                    "description": "替代节点：{id, agent, title?, payload?, needs?, context?}",
                    "properties": {
                        "id": {"type": "string"},
                        "agent": {"type": "string"},
                        "title": {"type": "string"},
                        "payload": {"type": "string"},
                        "needs": {"type": "array", "items": {"type": "string"}},
                        "context": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["id", "agent"]
                }
            }),
            &["graph", "rev", "node", "replacement"],
        ),
        tool(
            TOOL_ACCEPT_GRAPH,
            "标记验收通过（记录通过者）。",
            json!({"graph": graph, "rev": rev}),
            &["graph", "rev"],
        ),
        tool(
            TOOL_FINISH_GRAPH,
            "结束图。要求图静止（无 running 节点）且验收已通过；system 可以越过验收结束。",
            json!({"graph": graph, "rev": rev}),
            &["graph", "rev"],
        ),
        tool(
            TOOL_RUN_GRAPH,
            "开始自动推进图：按前沿调度节点，节点推理经 A2A 交给 infer。立刻返回。",
            json!({"graph": graph}),
            &["graph"],
        ),
        tool(
            TOOL_PAUSE_GRAPH,
            "暂停调度：在飞节点自然结束，不再起新节点。立刻返回。",
            json!({"graph": graph}),
            &["graph"],
        ),
        tool(
            TOOL_STEP_GRAPH,
            "跑一轮前沿并等到图静止，返回本轮 started/done/failed/cancelled、累计 usage 与 rev。",
            json!({"graph": graph}),
            &["graph"],
        ),
        tool(
            TOOL_WRITE_EXPERIENCE,
            "写入一条结构化经验。无 evidence 时自动降级为 rumor；同一 question 与 scope 已存在时更新它而不重复插入；返回完整经验。",
            json!({
                "question": {"type": "string", "description": "检索问题（必填，非空）"},
                "answer": {"type": "string", "description": "结论答案（必填，非空）"},
                "evidence": {"type": "array", "items": {}, "description": "可选：证据列表；留空则 kind=rumor"},
                "scope": {
                    "type": "object",
                    "description": "可选：适用范围",
                    "properties": {
                        "os": {"type": "string"},
                        "runtime": {"type": "string"},
                        "tool": {"type": "string"},
                        "version": {"type": "string"},
                        "note": {"type": "string"}
                    }
                },
                "tags": {"type": "array", "items": {"type": "string"}, "description": "可选：标签"},
                "confidence": {"type": "number", "description": "可选：置信度 0..1，默认 0.5"},
                "ttl_days": {"type": "integer", "description": "可选：有效期天数，默认 180"},
                "author": {"type": "string", "description": "可选：作者或来源"},
                "links": {
                    "type": "array",
                    "description": "可选：与其他经验的关联 [{to, relation?}]",
                    "items": {
                        "type": "object",
                        "properties": {
                            "to": {"type": "string"},
                            "relation": {"type": "string"}
                        },
                        "required": ["to"]
                    }
                }
            }),
            &["question", "answer"],
        ),
        tool(
            TOOL_VERIFY_EXPERIENCE,
            "追加一条经验验证（只追加不删除）。verdict=corroborate 增加佐证并记录验证时间；verdict=refute 增加反驳并把状态置 disputed。",
            json!({
                "id": {"type": "string", "description": "经验 id"},
                "verdict": {"type": "string", "enum": ["corroborate", "refute"], "description": "验证结论"},
                "note": {"type": "string", "description": "可选：说明"}
            }),
            &["id", "verdict"],
        ),
        tool(
            TOOL_CREATE_METHOD,
            "创建一个可复用的方法图模板（状态 draft，生成内容签名）。id 可省略自动生成。",
            json!({
                "id": {"type": "string", "description": "可选：方法 id"},
                "name": {"type": "string", "description": "方法名称"},
                "intent": {"type": "string", "description": "可选：意图/目标"},
                "version": {"type": "string", "description": "可选：版本，默认 1"},
                "criteria": {"type": "string", "description": "可选：验收标准"},
                "tags": {"type": "array", "items": {"type": "string"}, "description": "可选：标签"},
                "scope": {"type": "object", "description": "可选：适用范围"},
                "preconditions": {"type": "string", "description": "可选：前置条件"},
                "resolve_when": {"type": "string", "description": "可选：未决时的解决条件"},
                "tools": {"type": "array", "items": {"type": "string"}, "description": "可选：工具要求"},
                "env": {"type": "array", "items": {"type": "string"}, "description": "可选：环境要求"},
                "source_runs": {"type": "array", "items": {"type": "string"}, "description": "可选：来源运行（图 id）"}
            }),
            &["name"],
        ),
        tool(
            TOOL_ADD_METHOD_NODE,
            "给方法图加一个带契约的节点：does/returns/check/op/resolve_when。needs 必须是已有方法节点 id；不能重复或成环。",
            json!({
                "method": {"type": "string", "description": "方法 id"},
                "id": {"type": "string", "description": "方法节点 id"},
                "title": {"type": "string", "description": "可选：标题"},
                "role": {"type": "string", "enum": ["planner", "scout", "worker", "deliverer"], "description": "可选：角色，默认 worker"},
                "agent": {"type": "string", "description": "可选：建议的智能体引用"},
                "does": {"type": "string", "description": "可选：这个节点做什么"},
                "returns": {"type": "string", "description": "可选：返回什么"},
                "check": {"type": "string", "description": "可选：如何检查完成"},
                "op": {"type": "string", "description": "可选：操作类型，如 generate/merge/verify"},
                "resolve_when": {"type": "string", "description": "可选：未决时何时能解决"},
                "needs": {"type": "array", "items": {"type": "string"}, "description": "可选：阻塞依赖的方法节点 id"},
                "context": {"type": "array", "items": {"type": "string"}, "description": "可选：上下文条目 id"}
            }),
            &["method", "id"],
        ),
        tool(
            TOOL_LINK_METHOD_NODES,
            "给方法图的两个节点连边。kind=needs 或 joins；不能成环或重边。",
            json!({
                "method": {"type": "string", "description": "方法 id"},
                "from": {"type": "string", "description": "上游方法节点 id"},
                "to": {"type": "string", "description": "下游方法节点 id"},
                "kind": {"type": "string", "enum": ["needs", "joins"], "description": "可选：边类型，默认 needs"}
            }),
            &["method", "from", "to"],
        ),
        tool(
            TOOL_UPDATE_METHOD_STATUS,
            "更新方法图状态：draft/active/retired/superseded。",
            json!({
                "method": {"type": "string", "description": "方法 id"},
                "status": {"type": "string", "enum": ["draft", "active", "retired", "superseded"], "description": "新状态"}
            }),
            &["method", "status"],
        ),
    ]
}

/// 读端点处理器：只注册查询工具。
#[derive(Clone)]
pub struct ReadHandler {
    app: Arc<App>,
}

impl ReadHandler {
    /// 用共享应用状态建读端点。
    pub fn new(app: Arc<App>) -> Self {
        Self { app }
    }
}

impl ServerHandler for ReadHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("khala", env!("CARGO_PKG_VERSION")))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(read_tool_definitions())))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        let app = self.app.clone();
        async move {
            let arguments = request.arguments.unwrap_or_default();
            let result = match call_read(&app, request.name.as_ref(), &arguments).await {
                Ok(value) => {
                    CallToolResult::success(vec![ContentBlock::text(format_value(&value))])
                }
                Err(error) => {
                    CallToolResult::error(vec![ContentBlock::text(format_value(&error.to_json()))])
                }
            };
            Ok(CallToolResponse::Complete(result))
        }
    }
}

/// 写端点处理器：只注册写工具（凭秘密图 id 开放，不做鉴权）。
#[derive(Clone)]
pub struct WriteHandler {
    app: Arc<App>,
}

impl WriteHandler {
    /// 用共享应用状态建写端点。
    pub fn new(app: Arc<App>) -> Self {
        Self { app }
    }
}

impl ServerHandler for WriteHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new("khala-write", env!("CARGO_PKG_VERSION")),
        )
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        std::future::ready(Ok(
            ListToolsResult::with_all_items(write_tool_definitions()),
        ))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        let app = self.app.clone();
        async move {
            let arguments = request.arguments.unwrap_or_default();
            let result = match call_write(&app, request.name.as_ref(), &arguments).await {
                Ok(value) => {
                    CallToolResult::success(vec![ContentBlock::text(format_value(&value))])
                }
                Err(error) => {
                    CallToolResult::error(vec![ContentBlock::text(format_value(&error.to_json()))])
                }
            };
            Ok(CallToolResponse::Complete(result))
        }
    }
}
