//! 桌面端的数据模型与 khala 写操作到 MCP 工具参数的映射。
//!
//! 卡片结构与 infer 的 `InferAgent` JSON 同形；图结构按 khala 的 `get_graph` /
//! `graph_tree` / `list_graphs` 返回值解析。所有可选字段给默认值，khala 新增
//! 字段时不破坏解析。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// infer 智能体卡片（`/cards` 载荷）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CardSpec {
    /// 卡片 id（路由 id）。
    pub id: String,
    /// 卡片名。
    pub name: String,
    /// 卡片描述。
    pub description: String,
    /// 卡片版本。
    pub version: String,
    /// 模型引用。
    pub model: String,
    /// 系统提示词。
    pub system_prompt: String,
    /// 采样温度。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// 允许自调用。
    pub allow_self: bool,
    /// 是否为默认卡片。
    pub default: bool,
    /// 卡片自带的 MCP 服务器。
    pub mcp: Vec<core::McpConfig>,
}

impl CardSpec {
    /// 新卡片草稿（带默认版本）。
    pub fn new_draft(id: &str) -> Self {
        Self {
            id: id.to_string(),
            version: "1.0".to_string(),
            ..Self::default()
        }
    }

    /// 校验卡片字段（id 规则与 temperature）。
    pub fn validate(&self) -> Result<(), String> {
        validate_agent_id(&self.id)?;
        if let Some(temperature) = self.temperature
            && (!temperature.is_finite() || temperature < 0.0)
        {
            return Err("temperature 必须是非负的有限数字".to_string());
        }
        Ok(())
    }
}

/// infer 的卡片 id 规则：非空、小写 ASCII 字母/数字/连字符，不能以连字符开头或结尾。
pub fn validate_agent_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("卡片 id 不能为空".to_string());
    }
    if id.starts_with('-') || id.ends_with('-') {
        return Err("卡片 id 不能以连字符开头或结尾".to_string());
    }
    if !id
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    {
        return Err("卡片 id 只能包含小写字母、数字和连字符".to_string());
    }
    Ok(())
}

/// 节点状态计数（`list_graphs` 的 `nodes`）。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct NodeCounts {
    /// 总数。
    pub total: u64,
    /// 待执行。
    pub pending: u64,
    /// 运行中。
    pub running: u64,
    /// 已完成。
    pub done: u64,
    /// 失败。
    pub failed: u64,
    /// 已取消。
    pub cancelled: u64,
    /// 被取代。
    pub superseded: u64,
    /// 被中断。
    pub interrupted: u64,
}

/// 图摘要（`list_graphs`）。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct GraphSummary {
    /// 秘密图 id。
    pub id: String,
    /// 目标。
    pub goal: String,
    /// 图状态。
    pub status: String,
    /// 版本号。
    pub rev: u64,
    /// 日志序号。
    pub seq: u64,
    /// 验收是否通过。
    pub criteria_passed: bool,
    /// 节点计数。
    pub nodes: NodeCounts,
    /// 上下文条目数。
    pub contexts: u64,
    /// 是否暂停。
    pub paused: bool,
    /// 自动推进是否开启。
    pub running: bool,
    /// 在飞节点数。
    pub in_flight: u64,
    /// 最近错误。
    pub last_error: Option<String>,
}

/// 图的验收信息。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Criteria {
    /// 验收标准文本。
    pub text: String,
    /// 是否通过。
    pub passed: bool,
    /// 通过者。
    pub by: Option<String>,
}

/// 图内智能体。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AgentDoc {
    /// 智能体 id。
    pub id: String,
    /// 角色。
    pub role: String,
    /// A2A 卡片地址。
    pub card_url: String,
}

/// 图节点。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct NodeDoc {
    /// 节点 id。
    pub id: String,
    /// 标题。
    pub title: String,
    /// 绑定智能体 id。
    pub agent: String,
    /// 指令。
    pub payload: String,
    /// 上游依赖。
    pub needs: Vec<String>,
    /// 上下文条目 id。
    pub context: Vec<String>,
    /// 状态。
    pub status: String,
    /// 结果。
    pub result: Option<String>,
    /// 备注。
    pub note: Option<String>,
    /// 尝试序号。
    pub attempt: u64,
    /// 模型用量。
    #[serde(default)]
    pub usage: Value,
}

/// 图边。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct EdgeDoc {
    /// 上游。
    pub from: String,
    /// 下游。
    pub to: String,
    /// 边类型。
    pub kind: String,
}

/// 图上下文条目。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct EntryDoc {
    /// 条目 id。
    pub id: String,
    /// 文本 SHA-256。
    pub sha: String,
    /// 文本。
    pub text: String,
    /// 创建者节点。
    pub owner: String,
    /// 用途标记。
    pub kind: String,
}

/// 完整图（`get_graph`）。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct GraphDoc {
    /// 图 id。
    pub id: String,
    /// 目标。
    pub goal: String,
    /// 状态。
    pub status: String,
    /// 版本号。
    pub rev: u64,
    /// 日志序号。
    pub seq: u64,
    /// 尝试序号。
    pub attempt_seq: u64,
    /// 验收。
    pub criteria: Criteria,
    /// 智能体。
    pub agents: Vec<AgentDoc>,
    /// 节点。
    pub nodes: Vec<NodeDoc>,
    /// 边。
    pub edges: Vec<EdgeDoc>,
    /// 上下文条目。
    pub contexts: Vec<EntryDoc>,
    /// 方法模板 id。
    pub method_id: String,
    /// 方法模板版本。
    pub method_version: String,
    /// 写日志。
    pub log: Vec<Value>,
}

/// `graph_tree` 的节点。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct TreeNode {
    /// 节点 id。
    pub id: String,
    /// 标题。
    pub title: String,
    /// 智能体。
    pub agent: String,
    /// 状态。
    pub status: String,
    /// 上游依赖。
    pub needs: Vec<String>,
    /// joins 上游。
    pub joins: Vec<String>,
    /// 上下文条目。
    pub context: Vec<String>,
}

/// `graph_tree` 的边。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct TreeEdge {
    /// 上游。
    pub from: String,
    /// 下游。
    pub to: String,
    /// 类型。
    pub kind: String,
}

/// 图拓扑视图（`graph_tree`）。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct GraphTree {
    /// 图 id。
    pub graph: String,
    /// 节点。
    pub nodes: Vec<TreeNode>,
    /// 边。
    pub edges: Vec<TreeEdge>,
    /// 稳定拓扑序。
    pub order: Vec<String>,
}

/// 一次加载的图详情（get_graph + graph_tree + graph_stats + graph_log）。
#[derive(Clone, Debug, Default)]
pub struct GraphDetail {
    /// 完整图。
    pub graph: GraphDoc,
    /// 拓扑树。
    pub tree: GraphTree,
    /// 统计（`graph_stats` 原始 JSON）。
    pub stats: Value,
    /// 自 `since` 之后的日志条目。
    pub log: Vec<Value>,
}

/// 方法模板摘要（`list_methods`）。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct MethodSummary {
    /// 方法 id。
    pub id: String,
    /// 名称。
    pub name: String,
    /// 意图。
    pub intent: String,
    /// 版本。
    pub version: String,
    /// 状态。
    pub status: String,
    /// 标签。
    pub tags: Vec<String>,
    /// 节点数。
    pub nodes: u64,
    /// 边数。
    pub edges: u64,
    /// 使用次数。
    pub uses: u64,
    /// 成功率。
    pub success_rate: f64,
}

/// boxes 工作目录条目（`fs_list`）。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct BoxEntry {
    /// 工作目录内相对路径。
    pub path: String,
    /// 文件名。
    pub name: String,
    /// `file` / `dir` / `symlink` / `other`。
    pub kind: String,
    /// 字节大小。
    pub size: u64,
}

impl BoxEntry {
    /// 是否是目录。
    pub fn is_dir(&self) -> bool {
        self.kind == "dir"
    }
}

/// boxes 文件内容（`fs_read`）。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct BoxFile {
    /// 相对路径。
    pub path: String,
    /// 编码（`utf8` 或 `base64`）。
    pub encoding: String,
    /// 内容。
    pub content: String,
    /// 是否还有后续分页。
    pub truncated: bool,
    /// 总行数（文本）。
    pub total_lines: Option<u64>,
    /// 字节大小。
    pub size: Option<u64>,
}

/// 图面板里的写操作。
#[derive(Clone, Debug)]
pub enum KhalaOp {
    /// 新建图。
    CreateGraph {
        /// 目标。
        goal: String,
        /// 验收标准。
        criteria: String,
    },
    /// 自动推进。
    RunGraph {
        /// 图 id。
        graph: String,
    },
    /// 暂停调度。
    PauseGraph {
        /// 图 id。
        graph: String,
    },
    /// 跑一轮前沿。
    StepGraph {
        /// 图 id。
        graph: String,
    },
    /// 结束图。
    FinishGraph {
        /// 图 id。
        graph: String,
        /// 当前 rev。
        rev: u64,
    },
    /// 标记验收通过。
    AcceptGraph {
        /// 图 id。
        graph: String,
        /// 当前 rev。
        rev: u64,
    },
    /// 删除图。
    DeleteGraph {
        /// 图 id。
        graph: String,
    },
    /// 加节点。
    AddNode {
        /// 图 id。
        graph: String,
        /// 当前 rev。
        rev: u64,
        /// 节点 id。
        id: String,
        /// 智能体 id。
        agent: String,
        /// 标题。
        title: String,
        /// 指令。
        payload: String,
        /// 上游节点（逗号或空白分隔）。
        needs: String,
    },
    /// 加智能体。
    AddAgent {
        /// 图 id。
        graph: String,
        /// 当前 rev。
        rev: u64,
        /// 智能体 id。
        id: String,
        /// 角色（planner/scout/worker/deliverer）。
        role: String,
        /// A2A 卡片地址。
        card_url: String,
    },
    /// 连边。
    LinkNodes {
        /// 图 id。
        graph: String,
        /// 当前 rev。
        rev: u64,
        /// 上游。
        from: String,
        /// 下游。
        to: String,
        /// 边类型（needs/joins）。
        kind: String,
    },
    /// 写上下文条目。
    WriteEntry {
        /// 图 id。
        graph: String,
        /// 当前 rev。
        rev: u64,
        /// 条目 id。
        id: String,
        /// 所属节点。
        owner: String,
        /// 文本。
        text: String,
        /// 用途标记。
        kind: String,
    },
    /// 领取节点。
    ClaimNode {
        /// 图 id。
        graph: String,
        /// 当前 rev。
        rev: u64,
        /// 节点 id。
        node: String,
    },
    /// 提交节点结果。
    SubmitNode {
        /// 图 id。
        graph: String,
        /// 当前 rev。
        rev: u64,
        /// 节点 id。
        node: String,
        /// 结果文本。
        result: String,
    },
    /// 标记节点失败。
    FailNode {
        /// 图 id。
        graph: String,
        /// 当前 rev。
        rev: u64,
        /// 节点 id。
        node: String,
        /// 备注。
        note: String,
    },
    /// 取消节点。
    CancelNode {
        /// 图 id。
        graph: String,
        /// 当前 rev。
        rev: u64,
        /// 节点 id。
        node: String,
        /// 备注。
        note: String,
    },
    /// 重试被中断的节点。
    RetryNode {
        /// 图 id。
        graph: String,
        /// 当前 rev。
        rev: u64,
        /// 节点 id。
        node: String,
    },
    /// 取代节点。
    SupersedeNode {
        /// 图 id。
        graph: String,
        /// 当前 rev。
        rev: u64,
        /// 节点 id。
        node: String,
        /// 备注。
        note: String,
    },
    /// 搜索经验。
    SearchExperiences {
        /// 问题文本（可空）。
        question: String,
    },
    /// 列方法。
    ListMethods,
    /// 取方法详情。
    GetMethod {
        /// 方法 id。
        id: String,
    },
}

impl KhalaOp {
    /// 给界面显示的操作名。
    pub fn label(&self) -> &'static str {
        match self {
            Self::CreateGraph { .. } => "新建图",
            Self::RunGraph { .. } => "开始自动推进",
            Self::PauseGraph { .. } => "暂停",
            Self::StepGraph { .. } => "单步",
            Self::FinishGraph { .. } => "结束图",
            Self::AcceptGraph { .. } => "验收通过",
            Self::DeleteGraph { .. } => "删除图",
            Self::AddNode { .. } => "加节点",
            Self::AddAgent { .. } => "加智能体",
            Self::LinkNodes { .. } => "连边",
            Self::WriteEntry { .. } => "写上下文",
            Self::ClaimNode { .. } => "领取节点",
            Self::SubmitNode { .. } => "提交节点",
            Self::FailNode { .. } => "节点失败",
            Self::CancelNode { .. } => "取消节点",
            Self::RetryNode { .. } => "重试节点",
            Self::SupersedeNode { .. } => "取代节点",
            Self::SearchExperiences { .. } => "搜索经验",
            Self::ListMethods => "列方法",
            Self::GetMethod { .. } => "读方法",
        }
    }

    /// 操作涉及的图 id（如果有），用于操作完成后刷新图详情。
    pub fn graph_id(&self) -> Option<&str> {
        match self {
            Self::CreateGraph { .. }
            | Self::SearchExperiences { .. }
            | Self::ListMethods
            | Self::GetMethod { .. } => None,
            Self::RunGraph { graph }
            | Self::PauseGraph { graph }
            | Self::StepGraph { graph }
            | Self::FinishGraph { graph, .. }
            | Self::AcceptGraph { graph, .. }
            | Self::DeleteGraph { graph }
            | Self::AddNode { graph, .. }
            | Self::AddAgent { graph, .. }
            | Self::LinkNodes { graph, .. }
            | Self::WriteEntry { graph, .. }
            | Self::ClaimNode { graph, .. }
            | Self::SubmitNode { graph, .. }
            | Self::FailNode { graph, .. }
            | Self::CancelNode { graph, .. }
            | Self::RetryNode { graph, .. }
            | Self::SupersedeNode { graph, .. } => Some(graph.as_str()),
        }
    }

    /// 转成 khala 的 `(tool_name, arguments)`；参数不完整时返回给用户看的错误。
    pub fn tool_call(&self) -> Result<(&'static str, Value), String> {
        let require = |value: &str, name: &str| -> Result<String, String> {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(format!("{name} 不能为空"))
            } else {
                Ok(trimmed.to_string())
            }
        };
        let op = |tool: &'static str, mut args: Map<String, Value>| {
            Ok((tool, Value::Object(std::mem::take(&mut args))))
        };
        match self {
            Self::CreateGraph { goal, criteria } => {
                let mut args = Map::new();
                args.insert("goal".to_string(), Value::String(require(goal, "目标")?));
                let criteria = criteria.trim();
                if !criteria.is_empty() {
                    args.insert("criteria".to_string(), Value::String(criteria.to_string()));
                }
                op("create_graph", args)
            }
            Self::RunGraph { graph } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                op("run_graph", args)
            }
            Self::PauseGraph { graph } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                op("pause_graph", args)
            }
            Self::StepGraph { graph } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                op("step_graph", args)
            }
            Self::FinishGraph { graph, rev } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                args.insert("rev".to_string(), json!(rev));
                op("finish_graph", args)
            }
            Self::AcceptGraph { graph, rev } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                args.insert("rev".to_string(), json!(rev));
                op("accept_graph", args)
            }
            Self::DeleteGraph { graph } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                op("delete_graph", args)
            }
            Self::AddNode {
                graph,
                rev,
                id,
                agent,
                title,
                payload,
                needs,
            } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                args.insert("rev".to_string(), json!(rev));
                args.insert("id".to_string(), Value::String(require(id, "节点 id")?));
                args.insert(
                    "agent".to_string(),
                    Value::String(require(agent, "智能体 id")?),
                );
                let title = title.trim();
                if !title.is_empty() {
                    args.insert("title".to_string(), Value::String(title.to_string()));
                }
                let payload = payload.trim();
                if !payload.is_empty() {
                    args.insert("payload".to_string(), Value::String(payload.to_string()));
                }
                let needs = split_list(needs);
                if !needs.is_empty() {
                    args.insert("needs".to_string(), json!(needs));
                }
                op("add_node", args)
            }
            Self::AddAgent {
                graph,
                rev,
                id,
                role,
                card_url,
            } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                args.insert("rev".to_string(), json!(rev));
                args.insert("id".to_string(), Value::String(require(id, "智能体 id")?));
                args.insert("role".to_string(), Value::String(require(role, "角色")?));
                let card_url = card_url.trim();
                if !card_url.is_empty() {
                    args.insert("card_url".to_string(), Value::String(card_url.to_string()));
                }
                op("add_agent", args)
            }
            Self::LinkNodes {
                graph,
                rev,
                from,
                to,
                kind,
            } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                args.insert("rev".to_string(), json!(rev));
                args.insert(
                    "from".to_string(),
                    Value::String(require(from, "上游节点")?),
                );
                args.insert("to".to_string(), Value::String(require(to, "下游节点")?));
                let kind = kind.trim();
                if !kind.is_empty() {
                    args.insert("kind".to_string(), Value::String(kind.to_string()));
                }
                op("link_nodes", args)
            }
            Self::WriteEntry {
                graph,
                rev,
                id,
                owner,
                text,
                kind,
            } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                args.insert("rev".to_string(), json!(rev));
                args.insert("id".to_string(), Value::String(require(id, "条目 id")?));
                args.insert(
                    "owner".to_string(),
                    Value::String(require(owner, "所属节点")?),
                );
                args.insert(
                    "text".to_string(),
                    Value::String(require(text, "条目文本")?),
                );
                let kind = kind.trim();
                if !kind.is_empty() {
                    args.insert("kind".to_string(), Value::String(kind.to_string()));
                }
                op("write_entry", args)
            }
            Self::ClaimNode { graph, rev, node } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                args.insert("rev".to_string(), json!(rev));
                args.insert("node".to_string(), Value::String(require(node, "节点 id")?));
                op("claim_node", args)
            }
            Self::SubmitNode {
                graph,
                rev,
                node,
                result,
            } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                args.insert("rev".to_string(), json!(rev));
                args.insert("node".to_string(), Value::String(require(node, "节点 id")?));
                args.insert(
                    "result".to_string(),
                    Value::String(require(result, "结果")?),
                );
                op("submit_node", args)
            }
            Self::FailNode {
                graph,
                rev,
                node,
                note,
            } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                args.insert("rev".to_string(), json!(rev));
                args.insert("node".to_string(), Value::String(require(node, "节点 id")?));
                let note = note.trim();
                if !note.is_empty() {
                    args.insert("note".to_string(), Value::String(note.to_string()));
                }
                op("fail_node", args)
            }
            Self::CancelNode {
                graph,
                rev,
                node,
                note,
            } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                args.insert("rev".to_string(), json!(rev));
                args.insert("node".to_string(), Value::String(require(node, "节点 id")?));
                let note = note.trim();
                if !note.is_empty() {
                    args.insert("note".to_string(), Value::String(note.to_string()));
                }
                op("cancel_node", args)
            }
            Self::RetryNode { graph, rev, node } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                args.insert("rev".to_string(), json!(rev));
                args.insert("node".to_string(), Value::String(require(node, "节点 id")?));
                op("retry_node", args)
            }
            Self::SupersedeNode {
                graph,
                rev,
                node,
                note,
            } => {
                let mut args = Map::new();
                args.insert("graph".to_string(), Value::String(require(graph, "图 id")?));
                args.insert("rev".to_string(), json!(rev));
                args.insert("node".to_string(), Value::String(require(node, "节点 id")?));
                let note = note.trim();
                if !note.is_empty() {
                    args.insert("note".to_string(), Value::String(note.to_string()));
                }
                op("supersede_node", args)
            }
            Self::SearchExperiences { question } => {
                let mut args = Map::new();
                let question = question.trim();
                if !question.is_empty() {
                    args.insert("question".to_string(), Value::String(question.to_string()));
                }
                op("search_experiences", args)
            }
            Self::ListMethods => op("list_methods", Map::new()),
            Self::GetMethod { id } => {
                let mut args = Map::new();
                args.insert("id".to_string(), Value::String(require(id, "方法 id")?));
                op("get_method", args)
            }
        }
    }
}

fn split_list(raw: &str) -> Vec<String> {
    raw.split(|ch: char| ch == ',' || ch == '，' || ch.is_whitespace())
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 卡片_id_校验与_khala_工具参数映射() {
        assert!(validate_agent_id("iris-1").is_ok());
        assert!(validate_agent_id("").is_err());
        assert!(validate_agent_id("-a").is_err());
        assert!(validate_agent_id("A").is_err());
        assert!(validate_agent_id("a_b").is_err());

        let (tool, args) = KhalaOp::AddNode {
            graph: "g".to_string(),
            rev: 3,
            id: "research".to_string(),
            agent: "worker".to_string(),
            title: "调研".to_string(),
            payload: "".to_string(),
            needs: "goal, spec  ".to_string(),
        }
        .tool_call()
        .unwrap();
        assert_eq!(tool, "add_node");
        assert_eq!(args["rev"], 3);
        assert_eq!(args["needs"], json!(["goal", "spec"]));
        assert!(args.get("payload").is_none(), "空的可选字段不发送");

        let error = KhalaOp::CreateGraph {
            goal: "  ".to_string(),
            criteria: String::new(),
        }
        .tool_call()
        .unwrap_err();
        assert!(error.contains("目标"));

        let (tool, args) = KhalaOp::WriteEntry {
            graph: "g".to_string(),
            rev: 2,
            id: "e1".to_string(),
            owner: "goal".to_string(),
            text: "hello".to_string(),
            kind: String::new(),
        }
        .tool_call()
        .unwrap();
        assert_eq!(tool, "write_entry");
        assert!(args.get("kind").is_none());
    }

    #[test]
    fn 图摘要与详情能解析_khala_返回的形状() {
        let summary: GraphSummary = serde_json::from_value(json!({
            "id": "abc",
            "goal": "目标",
            "status": "active",
            "rev": 2,
            "seq": 2,
            "criteria_passed": false,
            "nodes": {"total": 1, "pending": 1},
            "contexts": 0,
            "paused": false,
            "running": false,
            "in_flight": 0,
            "last_error": null
        }))
        .unwrap();
        assert_eq!(summary.id, "abc");
        assert_eq!(summary.nodes.pending, 1);
        assert_eq!(summary.nodes.done, 0);

        let graph: GraphDoc = serde_json::from_value(json!({
            "id": "abc",
            "goal": "目标",
            "status": "active",
            "rev": 2,
            "seq": 2,
            "criteria": {"text": "", "passed": false},
            "agents": [{"id": "planner", "role": "planner", "card_url": ""}],
            "nodes": [{"id": "goal", "agent": "planner", "status": "pending", "needs": [], "context": []}],
            "edges": [],
            "contexts": [],
            "log": []
        }))
        .unwrap();
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.nodes[0].status, "pending");
        assert_eq!(graph.agents[0].role, "planner");
    }
}
