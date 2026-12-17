//! MCP 工具的参数结构体与类型化操作：读端点与写端点分开。
//!
//! - 读端点：只查询，不改图/不改库；
//! - 写端点：建图、改图、运行控制、经验与方法写入；凭秘密图 id 开放，不做鉴权；
//! - 节点端点（见 `attempts`）：只 `submit` / `fail` / `cancel`，由 token 定作用域。
//!
//! 参数结构体由 rmcp 的 `#[tool]` 宏转成 inputSchema；工具逻辑仍走这里的
//! 函数，所有错误都变成 [`OpError`]，由 MCP 层写进工具结果文本与错误码。

use rig_core::completion::Usage;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::graph::{
    Actor, Agent, EdgeKind, Entry, Graph, GraphError, Node, NodeStatus, Role, WriteOp, add_usage,
    topo_sort,
};
use crate::store::{
    ExperienceInput, ExperienceQuery, Method, MethodInput, MethodNode, MethodQuery, MethodStatus,
    Scope,
};

use super::args::parse_usage;
use super::error::OpError;
use super::expand;
use super::registry::App;
use super::session::{GraphHandle, GraphView};

/// 读端点工具名。
pub const TOOL_LIST_GRAPHS: &str = "list_graphs";
/// 读端点工具名。
pub const TOOL_GET_GRAPH: &str = "get_graph";
/// 读端点工具名。
pub const TOOL_GRAPH_TREE: &str = "graph_tree";
/// 读端点工具名。
pub const TOOL_GET_NODE: &str = "get_node";
/// 读端点工具名。
pub const TOOL_GRAPH_CONTEXT: &str = "graph_context";
/// 读端点工具名。
pub const TOOL_GRAPH_READY: &str = "graph_ready";
/// 读端点工具名。
pub const TOOL_GRAPH_LOG: &str = "graph_log";
/// 读端点工具名。
pub const TOOL_GRAPH_STATS: &str = "graph_stats";
/// 读端点工具名。
pub const TOOL_SEARCH_EXPERIENCES: &str = "search_experiences";
/// 读端点工具名。
pub const TOOL_GET_EXPERIENCE: &str = "get_experience";
/// 读端点工具名。
pub const TOOL_RELATED_EXPERIENCES: &str = "related_experiences";
/// 读端点工具名。
pub const TOOL_LIST_METHODS: &str = "list_methods";
/// 读端点工具名。
pub const TOOL_GET_METHOD: &str = "get_method";
/// 读端点工具名。
pub const TOOL_SEARCH_METHODS: &str = "search_methods";
/// 读端点工具名。
pub const TOOL_GET_REPLAY: &str = "get_replay";

/// 写端点工具名。
pub const TOOL_CREATE_GRAPH: &str = "create_graph";
/// 写端点工具名。
pub const TOOL_DELETE_GRAPH: &str = "delete_graph";
/// 写端点工具名。
pub const TOOL_ADD_AGENT: &str = "add_agent";
/// 写端点工具名。
pub const TOOL_ADD_NODE: &str = "add_node";
/// 写端点工具名。
pub const TOOL_LINK_NODES: &str = "link_nodes";
/// 写端点工具名。
pub const TOOL_WRITE_ENTRY: &str = "write_entry";
/// 写端点工具名。
pub const TOOL_CLAIM_NODE: &str = "claim_node";
/// 写端点工具名。
pub const TOOL_SUBMIT_NODE: &str = "submit_node";
/// 写端点工具名。
pub const TOOL_FAIL_NODE: &str = "fail_node";
/// 写端点工具名。
pub const TOOL_CANCEL_NODE: &str = "cancel_node";
/// 写端点工具名。
pub const TOOL_RETRY_NODE: &str = "retry_node";
/// 写端点工具名。
pub const TOOL_SUPERSEDE_NODE: &str = "supersede_node";
/// 写端点工具名。
pub const TOOL_REVISE_NODE: &str = "revise_node";
/// 写端点工具名。
pub const TOOL_ACCEPT_GRAPH: &str = "accept_graph";
/// 写端点工具名。
pub const TOOL_FINISH_GRAPH: &str = "finish_graph";
/// 写端点工具名。
pub const TOOL_RUN_GRAPH: &str = "run_graph";
/// 写端点工具名。
pub const TOOL_PAUSE_GRAPH: &str = "pause_graph";
/// 写端点工具名。
pub const TOOL_STEP_GRAPH: &str = "step_graph";
/// 写端点工具名。
pub const TOOL_WRITE_EXPERIENCE: &str = "write_experience";
/// 写端点工具名。
pub const TOOL_VERIFY_EXPERIENCE: &str = "verify_experience";
/// 写端点工具名。
pub const TOOL_EXPAND_METHOD: &str = "expand_method";
/// 写端点工具名。
pub const TOOL_EXPORT_REPLAY: &str = "export_replay";
/// 写端点工具名。
pub const TOOL_CREATE_METHOD: &str = "create_method";
/// 写端点工具名。
pub const TOOL_ADD_METHOD_NODE: &str = "add_method_node";
/// 写端点工具名。
pub const TOOL_LINK_METHOD_NODES: &str = "link_method_nodes";
/// 写端点工具名。
pub const TOOL_UPDATE_METHOD_STATUS: &str = "update_method_status";

/// 无参数工具的空参数结构体。
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct EmptyParams {}

/// 只带秘密图 id 的读/写参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct GraphParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
}

/// `get_node` 的图 + 节点参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct GetNodeParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 节点 id（如 goal）
    pub node: String,
}

/// `graph_context` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct GraphContextParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 可选：节点 id，过滤该节点的 context 条目
    #[serde(default)]
    pub node: Option<String>,
    /// 可选：条目 id
    #[serde(default)]
    pub entry: Option<String>,
}

/// `graph_log` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct GraphLogParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 可选：只返回 seq 大于该值的日志
    #[serde(default)]
    pub since: Option<u64>,
}

/// 经验/方法作用范围。
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(crate) struct ScopeParam {
    /// 操作系统或发行版
    #[serde(default)]
    pub os: Option<String>,
    /// 运行时（如 rust、node）
    #[serde(default)]
    pub runtime: Option<String>,
    /// 工具名
    #[serde(default)]
    pub tool: Option<String>,
    /// 版本
    #[serde(default)]
    pub version: Option<String>,
    /// 其他限定说明
    #[serde(default)]
    pub note: Option<String>,
}

impl ScopeParam {
    fn into_scope(self) -> Scope {
        let clean = |value: Option<String>| value.unwrap_or_default().trim().to_string();
        Scope {
            os: clean(self.os),
            runtime: clean(self.runtime),
            tool: clean(self.tool),
            version: clean(self.version),
            note: clean(self.note),
        }
    }
}

/// `search_experiences` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct SearchExperiencesParams {
    /// 可选：问题或关键词；留空则不过滤关键词
    #[serde(default)]
    pub question: Option<String>,
    /// 可选：必须全部包含的标签
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// 可选：适用范围过滤（非空字段按精确匹配过滤）
    #[serde(default)]
    pub scope: Option<ScopeParam>,
    /// 可选：最多返回条数；不传不截断，0 返回空
    #[serde(default)]
    pub limit: Option<u64>,
}

/// 只带经验 id 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct ExperienceIdParams {
    /// 经验 id
    pub id: String,
}

/// 只带方法 id 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct MethodIdParams {
    /// 方法 id
    pub id: String,
}

/// 方法状态参数。
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MethodStatusArg {
    Draft,
    Active,
    Retired,
    Superseded,
}

impl MethodStatusArg {
    fn into_status(self) -> MethodStatus {
        match self {
            Self::Draft => MethodStatus::Draft,
            Self::Active => MethodStatus::Active,
            Self::Retired => MethodStatus::Retired,
            Self::Superseded => MethodStatus::Superseded,
        }
    }
}

/// `list_methods` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct ListMethodsParams {
    /// 可选：方法状态
    #[serde(default)]
    pub status: Option<MethodStatusArg>,
    /// 可选：必须包含的标签
    #[serde(default)]
    pub tag: Option<String>,
}

/// `search_methods` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct SearchMethodsParams {
    /// 可选：关键词
    #[serde(default)]
    pub query: Option<String>,
    /// 可选：必须包含的标签
    #[serde(default)]
    pub tag: Option<String>,
    /// 可选：节点 op（如 generate/merge/verify）
    #[serde(default)]
    pub op: Option<String>,
    /// 可选：方法状态
    #[serde(default)]
    pub status: Option<MethodStatusArg>,
}

/// `create_graph` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct CreateGraphParams {
    /// 图的目标
    pub goal: String,
    /// 可选：验收标准
    #[serde(default)]
    pub criteria: Option<String>,
    /// 可选：planner 智能体的 A2A 卡片地址
    #[serde(default)]
    pub card_url: Option<String>,
    /// 可选：引用的方法模板 id（必须在 methods.db 里存在）
    #[serde(default)]
    pub method_id: Option<String>,
    /// 可选：方法模板版本；留空用方法当前版本
    #[serde(default)]
    pub method_version: Option<String>,
}

/// `expand_method` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct ExpandMethodParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 图版本号；版本不符返回 rev_conflict 与当前 rev
    pub rev: u64,
    /// 方法模板 id
    pub method_id: String,
    /// 可选：方法模板版本；留空用方法当前版本，不一致时拒绝
    #[serde(default)]
    pub method_version: Option<String>,
}

/// 写图的角色参数（图内智能体不能是 system）。
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RoleArg {
    Planner,
    Scout,
    Worker,
    Deliverer,
}

impl RoleArg {
    fn into_role(self) -> Role {
        match self {
            Self::Planner => Role::Planner,
            Self::Scout => Role::Scout,
            Self::Worker => Role::Worker,
            Self::Deliverer => Role::Deliverer,
        }
    }
}

/// 边类型参数。
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EdgeKindArg {
    /// 阻塞下游直到上游完成。
    #[default]
    Needs,
    /// 只并入输入，不阻塞。
    Joins,
}

impl EdgeKindArg {
    fn into_kind(self) -> EdgeKind {
        match self {
            Self::Needs => EdgeKind::Needs,
            Self::Joins => EdgeKind::Joins,
        }
    }
}

/// `add_agent` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct AddAgentParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 图版本号；取上一次写操作返回的 rev 或用 get_graph 查询。版本不符返回 rev_conflict 与当前 rev
    pub rev: u64,
    /// 智能体 id，图内唯一
    pub id: String,
    /// 角色
    pub role: RoleArg,
    /// 可选：A2A 卡片地址
    #[serde(default)]
    pub card_url: Option<String>,
}

/// `add_node` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct AddNodeParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 图版本号；取上一次写操作返回的 rev 或用 get_graph 查询。版本不符返回 rev_conflict 与当前 rev
    pub rev: u64,
    /// 节点 id，图内唯一
    pub id: String,
    /// 绑定的智能体 id
    pub agent: String,
    /// 可选：标题
    #[serde(default)]
    pub title: Option<String>,
    /// 可选：给节点的指令
    #[serde(default)]
    pub payload: Option<String>,
    /// 可选：阻塞依赖的上游节点 id
    #[serde(default)]
    pub needs: Option<Vec<String>>,
    /// 可选：本节点使用的条目 id
    #[serde(default)]
    pub context: Option<Vec<String>>,
}

/// `link_nodes` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct LinkNodesParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 图版本号；取上一次写操作返回的 rev 或用 get_graph 查询。版本不符返回 rev_conflict 与当前 rev
    pub rev: u64,
    /// 上游节点 id
    pub from: String,
    /// 下游节点 id
    pub to: String,
    /// 可选：边类型，默认 needs
    #[serde(default)]
    pub kind: Option<EdgeKindArg>,
}

/// `write_entry` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct WriteEntryParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 图版本号；取上一次写操作返回的 rev 或用 get_graph 查询。版本不符返回 rev_conflict 与当前 rev
    pub rev: u64,
    /// 新条目的 id（若同文已存在则返回已有 id）
    pub id: String,
    /// 创建该条目的节点 id
    pub owner: String,
    /// 条目文本
    pub text: String,
    /// 可选：用途标记，如 note/spec
    #[serde(default)]
    pub kind: Option<String>,
}

/// 只改节点状态的图写参数（claim_node / retry_node）。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct NodeWriteParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 图版本号；取上一次写操作返回的 rev 或用 get_graph 查询。版本不符返回 rev_conflict 与当前 rev
    pub rev: u64,
    /// 节点 id
    pub node: String,
}

/// `submit_node` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct SubmitNodeParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 图版本号；取上一次写操作返回的 rev 或用 get_graph 查询。版本不符返回 rev_conflict 与当前 rev
    pub rev: u64,
    /// 节点 id
    pub node: String,
    /// 节点结果文本
    pub result: String,
    /// 可选：模型用量对象（input_tokens/output_tokens/total_tokens 等）
    #[serde(default)]
    pub usage: Option<JsonObject>,
}

/// `fail_node` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct FailNodeParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 图版本号；取上一次写操作返回的 rev 或用 get_graph 查询。版本不符返回 rev_conflict 与当前 rev
    pub rev: u64,
    /// 节点 id
    pub node: String,
    /// 可选：失败说明
    #[serde(default)]
    pub note: Option<String>,
    /// 可选：模型用量对象（input_tokens/output_tokens/total_tokens 等）
    #[serde(default)]
    pub usage: Option<JsonObject>,
}

/// `cancel_node` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct CancelNodeParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 图版本号；取上一次写操作返回的 rev 或用 get_graph 查询。版本不符返回 rev_conflict 与当前 rev
    pub rev: u64,
    /// 节点 id
    pub node: String,
    /// 可选：取消说明
    #[serde(default)]
    pub note: Option<String>,
    /// 可选：模型用量对象（input_tokens/output_tokens/total_tokens 等）
    #[serde(default)]
    pub usage: Option<JsonObject>,
}

/// `supersede_node` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct SupersedeNodeParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 图版本号；取上一次写操作返回的 rev 或用 get_graph 查询。版本不符返回 rev_conflict 与当前 rev
    pub rev: u64,
    /// 节点 id
    pub node: String,
    /// 可选：取代说明
    #[serde(default)]
    pub note: Option<String>,
}

/// `revise_node` 的替代节点对象。
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ReplacementParam {
    /// 新节点 id
    #[serde(alias = "node")]
    pub id: String,
    /// 绑定的智能体 id
    pub agent: String,
    /// 可选：标题
    #[serde(default)]
    pub title: Option<String>,
    /// 可选：给节点的指令
    #[serde(default)]
    pub payload: Option<String>,
    /// 可选：阻塞依赖的上游节点 id
    #[serde(default)]
    pub needs: Option<Vec<String>>,
    /// 可选：本节点使用的条目 id
    #[serde(default)]
    pub context: Option<Vec<String>>,
}

impl ReplacementParam {
    fn into_node(self) -> Node {
        Node {
            id: self.id,
            title: self.title.unwrap_or_default(),
            agent: self.agent,
            payload: self.payload.unwrap_or_default(),
            needs: self.needs.unwrap_or_default(),
            context: self.context.unwrap_or_default(),
            status: NodeStatus::Pending,
            result: None,
            note: None,
            attempt: 0,
            attempt_session: String::new(),
            usage: Usage::default(),
        }
    }
}

/// `revise_node` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct ReviseNodeParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 图版本号；取上一次写操作返回的 rev 或用 get_graph 查询。版本不符返回 rev_conflict 与当前 rev
    pub rev: u64,
    /// 节点 id
    pub node: String,
    /// 替代节点：{id, agent, title?, payload?, needs?, context?}
    pub replacement: ReplacementParam,
}

/// 只带图 id 与 rev 的写参数（accept_graph / finish_graph）。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct GraphRevParams {
    /// 秘密图 id（create_graph 返回的 graph 字段）
    pub graph: String,
    /// 图版本号；取上一次写操作返回的 rev 或用 get_graph 查询。版本不符返回 rev_conflict 与当前 rev
    pub rev: u64,
}

/// 经验关联参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct LinkParam {
    /// 目标经验 id
    pub to: String,
    /// 关系名，默认 related
    #[serde(default)]
    pub relation: Option<String>,
}

/// `write_experience` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct WriteExperienceParams {
    /// 检索问题（必填，非空）
    pub question: String,
    /// 结论答案（必填，非空）
    pub answer: String,
    /// 可选：证据列表；留空则 kind=rumor
    #[serde(default)]
    pub evidence: Option<Vec<Value>>,
    /// 可选：适用范围
    #[serde(default)]
    pub scope: Option<ScopeParam>,
    /// 可选：标签
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// 可选：置信度 0..1，默认 0.5
    #[serde(default)]
    pub confidence: Option<f64>,
    /// 可选：有效期天数，默认 180
    #[serde(default)]
    pub ttl_days: Option<i64>,
    /// 可选：作者或来源
    #[serde(default)]
    pub author: Option<String>,
    /// 可选：与其他经验的关联 [{to, relation?}]
    #[serde(default)]
    pub links: Option<Vec<LinkParam>>,
}

/// 经验验证结论。
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VerdictArg {
    Corroborate,
    Refute,
}

impl VerdictArg {
    fn as_str(self) -> &'static str {
        match self {
            Self::Corroborate => "corroborate",
            Self::Refute => "refute",
        }
    }
}

/// `verify_experience` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct VerifyExperienceParams {
    /// 经验 id
    pub id: String,
    /// 验证结论
    pub verdict: VerdictArg,
    /// 可选：说明
    #[serde(default)]
    pub note: Option<String>,
}

/// `create_method` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct CreateMethodParams {
    /// 可选：方法 id
    #[serde(default)]
    pub id: Option<String>,
    /// 方法名称
    pub name: String,
    /// 可选：意图/目标
    #[serde(default)]
    pub intent: Option<String>,
    /// 可选：版本，默认 1
    #[serde(default)]
    pub version: Option<String>,
    /// 可选：验收标准
    #[serde(default)]
    pub criteria: Option<String>,
    /// 可选：标签
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// 可选：适用范围
    #[serde(default)]
    pub scope: Option<ScopeParam>,
    /// 可选：前置条件
    #[serde(default)]
    pub preconditions: Option<String>,
    /// 可选：未决时的解决条件
    #[serde(default)]
    pub resolve_when: Option<String>,
    /// 可选：工具要求
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// 可选：环境要求
    #[serde(default)]
    pub env: Option<Vec<String>>,
    /// 可选：来源运行（图 id）
    #[serde(default)]
    pub source_runs: Option<Vec<String>>,
}

/// `add_method_node` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct AddMethodNodeParams {
    /// 方法 id
    pub method: String,
    /// 方法节点 id
    pub id: String,
    /// 可选：标题
    #[serde(default)]
    pub title: Option<String>,
    /// 可选：角色，默认 worker
    #[serde(default)]
    pub role: Option<RoleArg>,
    /// 可选：建议的智能体引用
    #[serde(default)]
    pub agent: Option<String>,
    /// 可选：这个节点做什么
    #[serde(default)]
    pub does: Option<String>,
    /// 可选：返回什么
    #[serde(default)]
    pub returns: Option<String>,
    /// 可选：如何检查完成
    #[serde(default)]
    pub check: Option<String>,
    /// 可选：操作类型，如 generate/merge/verify
    #[serde(default)]
    pub op: Option<String>,
    /// 可选：未决时何时能解决
    #[serde(default)]
    pub resolve_when: Option<String>,
    /// 可选：阻塞依赖的方法节点 id
    #[serde(default)]
    pub needs: Option<Vec<String>>,
    /// 可选：上下文条目 id
    #[serde(default)]
    pub context: Option<Vec<String>>,
}

/// `link_method_nodes` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct LinkMethodNodesParams {
    /// 方法 id
    pub method: String,
    /// 上游方法节点 id
    pub from: String,
    /// 下游方法节点 id
    pub to: String,
    /// 可选：边类型，默认 needs
    #[serde(default)]
    pub kind: Option<EdgeKindArg>,
}

/// `update_method_status` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub(crate) struct UpdateMethodStatusParams {
    /// 方法 id
    pub method: String,
    /// 新状态
    pub status: MethodStatusArg,
}

pub(crate) async fn list_graphs(app: &App, _params: EmptyParams) -> Result<Value, OpError> {
    let mut graphs = Vec::new();
    for id in app.graph_ids() {
        if let Ok(view) = app.snapshot(&id).await {
            graphs.push(summary(&view));
        }
    }
    Ok(json!({ "graphs": graphs }))
}

pub(crate) async fn get_graph(app: &App, params: GraphParams) -> Result<Value, OpError> {
    let view = app.snapshot(&params.graph).await?;
    to_value(&view.graph)
}

pub(crate) async fn graph_tree(app: &App, params: GraphParams) -> Result<Value, OpError> {
    let view = app.snapshot(&params.graph).await?;
    Ok(tree_json(&view.graph))
}

pub(crate) async fn get_node(app: &App, params: GetNodeParams) -> Result<Value, OpError> {
    let view = app.snapshot(&params.graph).await?;
    let node = view
        .graph
        .node(&params.node)
        .ok_or_else(|| GraphError::UnknownNode(params.node.clone()))?;
    to_value(node)
}

pub(crate) async fn graph_context(app: &App, params: GraphContextParams) -> Result<Value, OpError> {
    let view = app.snapshot(&params.graph).await?;
    let node_id = params.node.as_deref();
    let entry_id = params.entry.as_deref();
    let entries: Vec<Entry> = match (node_id, entry_id) {
        (_, Some(entry_id)) => view
            .graph
            .contexts
            .iter()
            .filter(|entry| entry.id == entry_id)
            .cloned()
            .collect(),
        (Some(node_id), None) => {
            let node = view
                .graph
                .node(node_id)
                .ok_or_else(|| GraphError::UnknownNode(node_id.to_string()))?;
            view.graph
                .contexts
                .iter()
                .filter(|entry| node.context.iter().any(|cid| cid == &entry.id))
                .cloned()
                .collect()
        }
        (None, None) => view.graph.contexts.clone(),
    };
    let entries = to_value(&entries)?;
    Ok(json!({
        "graph": params.graph,
        "node": params.node,
        "entry": params.entry,
        "entries": entries,
    }))
}

pub(crate) async fn graph_ready(app: &App, params: GraphParams) -> Result<Value, OpError> {
    let graph_id = params.graph;
    let view = app.snapshot(&graph_id).await?;
    let ready: Vec<&str> = view
        .graph
        .frontier()
        .into_iter()
        .map(|node| node.id.as_str())
        .collect();
    let running: Vec<&str> = view
        .graph
        .nodes
        .iter()
        .filter(|node| node.status == NodeStatus::Running)
        .map(|node| node.id.as_str())
        .collect();
    Ok(json!({
        "graph": graph_id,
        "rev": view.graph.rev,
        "ready": ready,
        "running": running,
        "in_flight": view.in_flight,
        "paused": view.paused,
        "auto": view.running,
        "last_error": view.last_error,
    }))
}

pub(crate) async fn graph_log(app: &App, params: GraphLogParams) -> Result<Value, OpError> {
    let view = app.snapshot(&params.graph).await?;
    let entries: Vec<_> = view
        .graph
        .log
        .iter()
        .filter(|entry| params.since.is_none_or(|since| entry.seq > since))
        .cloned()
        .collect();
    let log = to_value(&entries)?;
    Ok(json!({
        "graph": params.graph,
        "seq": view.graph.seq,
        "rev": view.graph.rev,
        "log": log,
    }))
}

/// 方法模板展开的校验：模板存在、版本一致、未退役/未被取代，且图结构自洽。
pub(crate) async fn load_method_for_expansion(
    app: &App,
    method_id: &str,
    method_version: &str,
) -> Result<Method, OpError> {
    let method_id = method_id.trim();
    if method_id.is_empty() {
        return Err(OpError::BadArgs("method_id 不能为空".to_string()));
    }
    let method = app
        .stores()
        .methods
        .get(method_id)
        .await?
        .ok_or_else(|| OpError::NotFound(format!("方法 {method_id}")))?;
    let requested = method_version.trim();
    if !requested.is_empty() && requested != method.version {
        return Err(OpError::Graph(GraphError::Invalid(format!(
            "方法 {method_id} 版本不匹配：请求 {requested}，当前 {}",
            method.version
        ))));
    }
    if matches!(
        method.status,
        MethodStatus::Retired | MethodStatus::Superseded
    ) {
        return Err(OpError::Graph(GraphError::Invalid(format!(
            "方法 {method_id} 状态为 {}，不能展开",
            method.status.as_str()
        ))));
    }
    expand::validate_method(&method)?;
    Ok(method)
}

pub(crate) async fn graph_stats(app: &App, params: GraphParams) -> Result<Value, OpError> {
    let graph_id = params.graph;
    let view = app.snapshot(&graph_id).await?;
    let graph_data = &view.graph;
    let mut usage = Usage::default();
    for node in &graph_data.nodes {
        add_usage(&mut usage, node.usage);
    }
    let usage = to_value(&usage)?;
    let criteria = to_value(&graph_data.criteria)?;
    Ok(json!({
        "graph": graph_id,
        "status": graph_data.status.as_str(),
        "rev": graph_data.rev,
        "seq": graph_data.seq,
        "nodes": node_counts(graph_data),
        "agents": graph_data.agents.len(),
        "contexts": graph_data.contexts.len(),
        "criteria": criteria,
        "usage": usage,
        "in_flight": view.in_flight,
        "paused": view.paused,
        "auto": view.running,
        "last_error": view.last_error,
    }))
}

pub(crate) async fn search_experiences(
    app: &App,
    params: SearchExperiencesParams,
) -> Result<Value, OpError> {
    let query = ExperienceQuery {
        question: params.question.unwrap_or_default(),
        tags: params.tags.unwrap_or_default(),
        scope: params.scope.map(ScopeParam::into_scope).unwrap_or_default(),
        limit: params.limit.map(|limit| limit as usize),
    };
    let experiences = app.stores().experiences.search(query).await?;
    let experiences = to_value(&experiences)?;
    Ok(json!({ "experiences": experiences }))
}

pub(crate) async fn get_experience(
    app: &App,
    params: ExperienceIdParams,
) -> Result<Value, OpError> {
    let experience = app
        .stores()
        .experiences
        .get(&params.id)
        .await?
        .ok_or_else(|| OpError::NotFound(format!("经验 {}", params.id)))?;
    to_value(&experience)
}

pub(crate) async fn related_experiences(
    app: &App,
    params: ExperienceIdParams,
) -> Result<Value, OpError> {
    if app.stores().experiences.get(&params.id).await?.is_none() {
        return Err(OpError::NotFound(format!("经验 {}", params.id)));
    }
    let related = app.stores().experiences.related(&params.id).await?;
    let related: Vec<Value> = related
        .into_iter()
        .map(|(relation, experience)| json!({ "relation": relation, "experience": experience }))
        .collect();
    Ok(json!({ "id": params.id, "related": related }))
}

pub(crate) async fn list_methods(app: &App, params: ListMethodsParams) -> Result<Value, OpError> {
    let methods = app
        .stores()
        .methods
        .search(MethodQuery {
            tags: tag_filter(params.tag),
            status: params.status.map(MethodStatusArg::into_status),
            ..MethodQuery::default()
        })
        .await?;
    let methods: Vec<Value> = methods.iter().map(method_summary).collect();
    Ok(json!({ "methods": methods }))
}

/// 可选的标签过滤：空字符串等于不过滤。
fn tag_filter(tag: Option<String>) -> Vec<String> {
    tag.map(|tag| tag.trim().to_string())
        .filter(|tag| !tag.is_empty())
        .into_iter()
        .collect()
}

pub(crate) async fn get_method(app: &App, params: MethodIdParams) -> Result<Value, OpError> {
    let mut method = app
        .stores()
        .methods
        .get(&params.id)
        .await?
        .ok_or_else(|| OpError::NotFound(format!("方法 {}", params.id)))?;
    // 图 id 是写凭据：读端点的 source_runs 只给可对照的遮蔽值，不把写凭据二次传播。
    for run in &mut method.source_runs {
        *run = mask_graph_id(run);
    }
    to_value(&method)
}

/// 读端点输出里的图 id 遮蔽：保留前 4 个字符便于对照，其余用 SHA-256 前 8 位代替。
///
/// 前 4 位十六进制只泄露 16 位信息（图 id 有 128 位随机量），相同图 id 的遮蔽值
/// 相同、可对比，但不能从遮蔽值反推出可用的写凭据。
pub(crate) fn mask_graph_id(id: &str) -> String {
    let prefix: String = id.chars().take(4).collect();
    let digest = hex::encode(Sha256::digest(id.as_bytes()));
    format!("{prefix}…{}", &digest[..8])
}

pub(crate) async fn search_methods(
    app: &App,
    params: SearchMethodsParams,
) -> Result<Value, OpError> {
    let methods = app
        .stores()
        .methods
        .search(MethodQuery {
            query: params.query.unwrap_or_default(),
            tags: tag_filter(params.tag),
            op: params.op.unwrap_or_default(),
            status: params.status.map(MethodStatusArg::into_status),
        })
        .await?;
    let methods: Vec<Value> = methods.iter().map(method_summary).collect();
    Ok(json!({ "methods": methods }))
}

pub(crate) async fn create_graph(app: &App, params: CreateGraphParams) -> Result<Value, OpError> {
    let criteria = params.criteria.unwrap_or_default();
    let card_url = params.card_url.unwrap_or_default();
    let method_id = params.method_id.unwrap_or_default();
    let method_version = params.method_version.unwrap_or_default();
    let graph = if method_id.trim().is_empty() {
        if !method_version.trim().is_empty() {
            return Err(OpError::BadArgs(
                "method_version 需要同时给 method_id".to_string(),
            ));
        }
        app.create_graph(&params.goal, &criteria, &card_url, "", "")
            .await?
    } else {
        let method = load_method_for_expansion(app, &method_id, &method_version).await?;
        app.create_graph_with_method(&params.goal, &criteria, &card_url, &method)
            .await?
    };
    Ok(json!({
        "graph": graph.id,
        "rev": graph.rev,
        "method_id": graph.method_id,
        "method_version": graph.method_version,
    }))
}

pub(crate) async fn expand_method(app: &App, params: ExpandMethodParams) -> Result<Value, OpError> {
    let method_version = params.method_version.unwrap_or_default();
    let method = load_method_for_expansion(app, &params.method_id, &method_version).await?;
    let handle = app.handle(&params.graph)?;
    let view = handle.snapshot().await?;
    let graph = &view.graph;
    if !graph.method_id.is_empty() && graph.method_id != method.id {
        return Err(OpError::Graph(GraphError::Invalid(format!(
            "图已绑定方法 {}，不能展开方法 {}",
            graph.method_id, method.id
        ))));
    }
    if !graph.method_id.is_empty()
        && !graph.method_version.is_empty()
        && graph.method_version != method.version
    {
        return Err(OpError::Graph(GraphError::Invalid(format!(
            "图已绑定方法 {} 版本 {}，与模板版本 {} 不一致",
            graph.method_id, graph.method_version, method.version
        ))));
    }
    let plan = expand::plan(graph, &method)?;
    let mut ops = Vec::new();
    if graph.method_id != method.id || graph.method_version != method.version {
        ops.push(WriteOp::SetMethod {
            method_id: method.id.clone(),
            method_version: method.version.clone(),
        });
    }
    ops.extend(plan.ops);
    let applied = handle
        .write_batch(&Actor::system(), params.rev, ops)
        .await?;
    Ok(json!({
        "graph": params.graph,
        "rev": applied.rev,
        "method_id": method.id,
        "method_version": method.version,
        "added": plan.added,
        "skipped": plan.skipped,
    }))
}

/// 导出运行图的回放记录（JSON）并存入 `graphs.db` 的 `replays` 表。
///
/// 回放只包含显式列出的字段：不包含 `attempt_session`、节点作用域 token、
/// MCP 端点或 A2A metadata；图 id 按 `mask_graph_id` 遮蔽。
pub(crate) async fn export_replay(app: &App, params: GraphParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    let view = handle.snapshot().await?;
    let replay = build_replay(&view)?;
    let text = serde_json::to_string(&replay)
        .map_err(|error| OpError::Store(format!("序列化回放记录失败：{error}")))?;
    app.stores()
        .graphs
        .save_replay(&view.graph.id, view.graph.rev, &text)
        .await?;
    Ok(replay)
}

/// 读端点获取某张图最近一次导出的回放记录。
pub(crate) async fn get_replay(app: &App, params: GraphParams) -> Result<Value, OpError> {
    app.handle(&params.graph)?;
    let record = app
        .stores()
        .graphs
        .load_replay(&params.graph)
        .await?
        .ok_or_else(|| {
            OpError::NotFound(format!(
                "图 {} 的回放记录（先在写端点调用 export_replay）",
                params.graph
            ))
        })?;
    serde_json::from_str(&record.record)
        .map_err(|error| OpError::Store(format!("回放记录损坏：{error}")))
}

/// 从当前图快照构造回放记录；字段显式列出，不直接序列化整张图。
///
/// 节点只取业务字段与 `attempt` 序号，**不带** `attempt_session`；
/// 不放入任何节点作用域凭据或 A2A 请求 metadata。图 id 用遮蔽值。
pub(crate) fn build_replay(view: &GraphView) -> Result<Value, OpError> {
    let graph = &view.graph;
    let mut usage = Usage::default();
    for node in &graph.nodes {
        add_usage(&mut usage, node.usage);
    }
    let nodes: Vec<Value> = graph
        .nodes
        .iter()
        .map(|node| {
            json!({
                "id": node.id,
                "title": node.title,
                "agent": node.agent,
                "payload": node.payload,
                "needs": node.needs,
                "context": node.context,
                "status": node.status.as_str(),
                "result": node.result,
                "note": node.note,
                "attempt": node.attempt,
                "usage": node.usage,
            })
        })
        .collect();
    let attempts: Vec<Value> = graph
        .nodes
        .iter()
        .map(|node| {
            json!({
                "node": node.id,
                "attempt": node.attempt,
                "status": node.status.as_str(),
                "usage": node.usage,
            })
        })
        .collect();
    Ok(json!({
        "format": "khala.replay.v1",
        "graph": mask_graph_id(&graph.id),
        "goal": graph.goal,
        "status": graph.status.as_str(),
        "rev": graph.rev,
        "seq": graph.seq,
        "attempt_seq": graph.attempt_seq,
        "criteria": to_value(&graph.criteria)?,
        "method_id": graph.method_id,
        "method_version": graph.method_version,
        "agents": to_value(&graph.agents)?,
        "nodes": nodes,
        "edges": to_value(&graph.edges)?,
        "contexts": to_value(&graph.contexts)?,
        "attempts": attempts,
        "usage": to_value(&usage)?,
        "log": to_value(&graph.log)?,
        "paused": view.paused,
        "auto": view.running,
        "in_flight": view.in_flight,
        "last_error": view.last_error,
    }))
}

pub(crate) async fn delete_graph(app: &App, params: GraphParams) -> Result<Value, OpError> {
    app.delete_graph(&params.graph).await?;
    Ok(json!({ "graph": params.graph, "deleted": true }))
}

pub(crate) async fn run_graph(app: &App, params: GraphParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    handle.run().await?;
    Ok(json!({ "graph": params.graph, "running": true }))
}

pub(crate) async fn pause_graph(app: &App, params: GraphParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    handle.pause().await?;
    Ok(json!({ "graph": params.graph, "paused": true }))
}

pub(crate) async fn step_graph(app: &App, params: GraphParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    let step = handle.step().await?;
    let usage = to_value(&step.usage)?;
    Ok(json!({
        "graph": params.graph,
        "started": step.started,
        "done": step.done,
        "failed": step.failed,
        "cancelled": step.cancelled,
        "usage": usage,
        "rev": step.rev,
    }))
}

pub(crate) async fn write_experience(
    app: &App,
    params: WriteExperienceParams,
) -> Result<Value, OpError> {
    let links = params
        .links
        .unwrap_or_default()
        .into_iter()
        .map(|link| {
            (
                link.to,
                link.relation.unwrap_or_else(|| "related".to_string()),
            )
        })
        .collect();
    let input = ExperienceInput {
        question: params.question,
        answer: params.answer,
        evidence: params.evidence.unwrap_or_default(),
        scope: params.scope.map(ScopeParam::into_scope).unwrap_or_default(),
        tags: params.tags.unwrap_or_default(),
        confidence: params.confidence,
        ttl_days: params.ttl_days,
        author: params.author.unwrap_or_default(),
        links,
    };
    let experience = app.stores().experiences.write(input).await?;
    to_value(&experience)
}

pub(crate) async fn verify_experience(
    app: &App,
    params: VerifyExperienceParams,
) -> Result<Value, OpError> {
    let experience = app
        .stores()
        .experiences
        .verify(
            &params.id,
            params.verdict.as_str(),
            params.note.as_deref().unwrap_or(""),
        )
        .await?;
    to_value(&experience)
}

pub(crate) async fn create_method(app: &App, params: CreateMethodParams) -> Result<Value, OpError> {
    let input = MethodInput {
        id: params.id.unwrap_or_default(),
        name: params.name,
        intent: params.intent.unwrap_or_default(),
        version: params.version.unwrap_or_default(),
        criteria: params.criteria.unwrap_or_default(),
        tags: params.tags.unwrap_or_default(),
        scope: params.scope.map(ScopeParam::into_scope).unwrap_or_default(),
        preconditions: params.preconditions.unwrap_or_default(),
        resolve_when: params.resolve_when.unwrap_or_default(),
        tools: params.tools.unwrap_or_default(),
        env: params.env.unwrap_or_default(),
        source_runs: params.source_runs.unwrap_or_default(),
    };
    let method = app.stores().methods.create(input).await?;
    to_value(&method)
}

pub(crate) async fn add_method_node(
    app: &App,
    params: AddMethodNodeParams,
) -> Result<Value, OpError> {
    let node = MethodNode {
        id: params.id,
        title: params.title.unwrap_or_default(),
        role: params.role.map(RoleArg::into_role).unwrap_or(Role::Worker),
        agent: params.agent.unwrap_or_default(),
        does: params.does.unwrap_or_default(),
        returns: params.returns.unwrap_or_default(),
        check: params.check.unwrap_or_default(),
        op: params.op.unwrap_or_default(),
        resolve_when: params.resolve_when.unwrap_or_default(),
        needs: params.needs.unwrap_or_default(),
        context: params.context.unwrap_or_default(),
    };
    let method = app.stores().methods.add_node(&params.method, node).await?;
    to_value(&method)
}

pub(crate) async fn link_method_nodes(
    app: &App,
    params: LinkMethodNodesParams,
) -> Result<Value, OpError> {
    let kind = params.kind.unwrap_or_default().into_kind();
    let method = app
        .stores()
        .methods
        .link(&params.method, &params.from, &params.to, kind)
        .await?;
    to_value(&method)
}

pub(crate) async fn update_method_status(
    app: &App,
    params: UpdateMethodStatusParams,
) -> Result<Value, OpError> {
    let method = app
        .stores()
        .methods
        .set_status(&params.method, params.status.into_status())
        .await?;
    to_value(&method)
}

pub(crate) async fn add_agent(app: &App, params: AddAgentParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    let agent = Agent {
        id: params.id,
        role: params.role.into_role(),
        card_url: params.card_url.unwrap_or_default(),
    };
    write_op(&handle, params.rev, WriteOp::AddAgent { agent }).await
}

pub(crate) async fn add_node(app: &App, params: AddNodeParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    let node = Node {
        id: params.id,
        title: params.title.unwrap_or_default(),
        agent: params.agent,
        payload: params.payload.unwrap_or_default(),
        needs: params.needs.unwrap_or_default(),
        context: params.context.unwrap_or_default(),
        status: NodeStatus::Pending,
        result: None,
        note: None,
        attempt: 0,
        attempt_session: String::new(),
        usage: Usage::default(),
    };
    write_op(
        &handle,
        params.rev,
        WriteOp::AddNode {
            node: Box::new(node),
        },
    )
    .await
}

pub(crate) async fn link_nodes(app: &App, params: LinkNodesParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    let kind = params.kind.unwrap_or_default().into_kind();
    write_op(
        &handle,
        params.rev,
        WriteOp::Link {
            from: params.from,
            to: params.to,
            kind,
        },
    )
    .await
}

pub(crate) async fn write_entry(app: &App, params: WriteEntryParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    let entry = Entry::new(
        &params.id,
        &params.owner,
        params.kind.as_deref().unwrap_or(""),
        &params.text,
    );
    write_op(&handle, params.rev, WriteOp::AddContext { entry }).await
}

pub(crate) async fn claim_node(app: &App, params: NodeWriteParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    write_op(&handle, params.rev, WriteOp::Claim { node: params.node }).await
}

pub(crate) async fn submit_node(app: &App, params: SubmitNodeParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    let usage = parse_usage(params.usage.as_ref())?;
    write_op(
        &handle,
        params.rev,
        WriteOp::Submit {
            node: params.node,
            result: params.result,
            usage,
            expected_attempt: None,
        },
    )
    .await
}

pub(crate) async fn fail_node(app: &App, params: FailNodeParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    let usage = parse_usage(params.usage.as_ref())?;
    write_op(
        &handle,
        params.rev,
        WriteOp::Fail {
            node: params.node,
            note: params.note.unwrap_or_default(),
            usage,
            expected_attempt: None,
        },
    )
    .await
}

pub(crate) async fn cancel_node(app: &App, params: CancelNodeParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    let usage = parse_usage(params.usage.as_ref())?;
    write_op(
        &handle,
        params.rev,
        WriteOp::Cancel {
            node: params.node,
            note: params.note.unwrap_or_default(),
            usage,
            expected_attempt: None,
        },
    )
    .await
}

pub(crate) async fn retry_node(app: &App, params: NodeWriteParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    write_op(&handle, params.rev, WriteOp::Retry { node: params.node }).await
}

pub(crate) async fn supersede_node(
    app: &App,
    params: SupersedeNodeParams,
) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    write_op(
        &handle,
        params.rev,
        WriteOp::Supersede {
            node: params.node,
            note: params.note.unwrap_or_default(),
        },
    )
    .await
}

pub(crate) async fn revise_node(app: &App, params: ReviseNodeParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    let replacement = params.replacement.into_node();
    write_op(
        &handle,
        params.rev,
        WriteOp::Revise {
            node: params.node,
            replacement: Box::new(replacement),
        },
    )
    .await
}

pub(crate) async fn accept_graph(app: &App, params: GraphRevParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    write_op(&handle, params.rev, WriteOp::Accept).await
}

pub(crate) async fn finish_graph(app: &App, params: GraphRevParams) -> Result<Value, OpError> {
    let handle = app.handle(&params.graph)?;
    write_op(&handle, params.rev, WriteOp::Finish).await
}

async fn write_op(handle: &GraphHandle, rev: u64, op: WriteOp) -> Result<Value, OpError> {
    let applied = handle.write(&Actor::system(), rev, op).await?;
    let mut value = json!({ "graph": handle.id(), "rev": applied.rev });
    if let Some(id) = applied.id {
        value["id"] = json!(id);
    }
    Ok(value)
}

fn summary(view: &GraphView) -> Value {
    let graph = &view.graph;
    json!({
        "id": graph.id,
        "goal": graph.goal,
        "status": graph.status.as_str(),
        "rev": graph.rev,
        "seq": graph.seq,
        "criteria_passed": graph.criteria.passed,
        "nodes": node_counts(graph),
        "contexts": graph.contexts.len(),
        "paused": view.paused,
        "running": view.running,
        "in_flight": view.in_flight,
        "last_error": view.last_error,
    })
}

fn method_summary(method: &crate::store::Method) -> Value {
    json!({
        "id": method.id,
        "name": method.name,
        "intent": method.intent,
        "version": method.version,
        "status": method.status.as_str(),
        "tags": method.tags,
        "signature": method.signature,
        "nodes": method.nodes.len(),
        "edges": method.edges.len(),
        "uses": method.uses,
        "success_rate": method.success_rate,
    })
}

fn node_counts(graph: &Graph) -> Value {
    let mut pending = 0usize;
    let mut running = 0usize;
    let mut done = 0usize;
    let mut failed = 0usize;
    let mut cancelled = 0usize;
    let mut superseded = 0usize;
    let mut interrupted = 0usize;
    for node in &graph.nodes {
        match node.status {
            NodeStatus::Pending => pending += 1,
            NodeStatus::Running => running += 1,
            NodeStatus::Done => done += 1,
            NodeStatus::Failed => failed += 1,
            NodeStatus::Cancelled => cancelled += 1,
            NodeStatus::Superseded => superseded += 1,
            NodeStatus::Interrupted => interrupted += 1,
        }
    }
    json!({
        "total": graph.nodes.len(),
        "pending": pending,
        "running": running,
        "done": done,
        "failed": failed,
        "cancelled": cancelled,
        "superseded": superseded,
        "interrupted": interrupted,
    })
}

fn tree_json(graph: &Graph) -> Value {
    let nodes: Vec<Value> = graph
        .nodes
        .iter()
        .map(|node| {
            let joins: Vec<&str> = graph
                .edges
                .iter()
                .filter(|edge| edge.to == node.id && edge.kind == EdgeKind::Joins)
                .map(|edge| edge.from.as_str())
                .collect();
            json!({
                "id": node.id,
                "title": node.title,
                "agent": node.agent,
                "status": node.status,
                "needs": node.needs,
                "joins": joins,
                "context": node.context,
            })
        })
        .collect();
    let edges: Vec<Value> = graph
        .edges
        .iter()
        .map(|edge| json!({ "from": edge.from, "to": edge.to, "kind": edge.kind }))
        .collect();
    json!({
        "graph": graph.id,
        "nodes": nodes,
        "edges": edges,
        "order": topo_order(graph),
    })
}

/// 拓扑顺序：先按 Kahn 输出无环部分，有环时环上节点按原顺序接在后面。
fn topo_order(graph: &Graph) -> Vec<String> {
    let visited = topo_sort(
        graph.nodes.iter().map(|node| node.id.as_str()),
        graph
            .edges
            .iter()
            .map(|edge| (edge.from.as_str(), edge.to.as_str())),
    );
    let mut seen = vec![false; graph.nodes.len()];
    let mut order = Vec::with_capacity(graph.nodes.len());
    for index in visited {
        seen[index] = true;
        order.push(graph.nodes[index].id.clone());
    }
    for (index, node) in graph.nodes.iter().enumerate() {
        if !seen[index] {
            order.push(node.id.clone());
        }
    }
    order
}

fn to_value<T: Serialize>(value: &T) -> Result<Value, OpError> {
    serde_json::to_value(value)
        .map_err(|error| OpError::Graph(GraphError::Invalid(format!("序列化失败：{error}"))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{Agent, NodeStatus, Role};

    #[test]
    fn 回放记录遮蔽图_id_且剔除敏感字段() {
        let mut graph = Graph::new("secretgraphid1234", "目标", "验收");
        let system = Actor::system();
        let rev = graph.rev;
        graph
            .apply(
                &system,
                rev,
                WriteOp::AddAgent {
                    agent: Agent {
                        id: "planner".to_string(),
                        role: Role::Planner,
                        card_url: "/agents/planner".to_string(),
                    },
                },
            )
            .unwrap();
        let rev = graph.rev;
        graph
            .apply(
                &system,
                rev,
                WriteOp::AddNode {
                    node: Box::new(Node {
                        id: "goal".to_string(),
                        title: "目标".to_string(),
                        agent: "planner".to_string(),
                        payload: "做任务".to_string(),
                        needs: Vec::new(),
                        context: Vec::new(),
                        status: NodeStatus::Pending,
                        result: None,
                        note: None,
                        attempt: 0,
                        attempt_session: String::new(),
                        usage: Usage::default(),
                    }),
                },
            )
            .unwrap();
        let rev = graph.rev;
        graph
            .apply(
                &system,
                rev,
                WriteOp::Claim {
                    node: "goal".to_string(),
                },
            )
            .unwrap();
        let rev = graph.rev;
        graph
            .apply(
                &system,
                rev,
                WriteOp::BeginAttempt {
                    node: "goal".to_string(),
                    attempt: 1,
                    context_id: "attempt-session-secret".to_string(),
                },
            )
            .unwrap();
        let rev = graph.rev;
        graph
            .apply(
                &system,
                rev,
                WriteOp::Submit {
                    node: "goal".to_string(),
                    result: "结果".to_string(),
                    usage: Usage::new()
                        .input_tokens(1)
                        .output_tokens(1)
                        .total_tokens(2),
                    expected_attempt: Some(1),
                },
            )
            .unwrap();
        let view = GraphView {
            graph,
            paused: false,
            running: false,
            in_flight: 0,
            last_error: None,
        };
        let replay = build_replay(&view).unwrap();
        let text = replay.to_string();
        assert_eq!(replay["format"], "khala.replay.v1");
        assert_ne!(replay["graph"], "secretgraphid1234");
        assert!(replay["graph"].as_str().unwrap().contains('…'));
        assert!(!text.contains("secretgraphid1234"));
        assert!(!text.contains("attempt-session-secret"));
        assert!(!text.contains("attempt_session"));
        assert_eq!(replay["nodes"][0]["attempt"], 1);
        assert_eq!(replay["nodes"][0]["status"], "done");
        assert_eq!(replay["attempts"][0]["node"], "goal");
        assert_eq!(replay["usage"]["total_tokens"], 2);
    }
}
