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

/// boxes 沙箱概要（`GET /sandboxes`）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SandboxInfo {
    /// 租户 id（沙箱名）。
    pub tenant: String,
    /// 容器名。
    pub container: String,
    /// 容器是否在运行。
    pub running: bool,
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

/// 图面板里的 khala 操作：工具名、显示名与参数表统一保存，不再为每个操作写一份
/// 结构与 match。必填字段缺值时在构造时返回给用户看的错误（`empty` 字段跳过）。
#[derive(Clone, Debug)]
pub struct KhalaOp {
    tool: &'static str,
    label: &'static str,
    args: Map<String, Value>,
}

impl KhalaOp {
    fn new(tool: &'static str, label: &'static str) -> Self {
        Self {
            tool,
            label,
            args: Map::new(),
        }
    }

    fn text(mut self, key: &str, value: &str, name: &str) -> Result<Self, String> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(format!("{name} 不能为空"));
        }
        self.args
            .insert(key.to_string(), Value::String(trimmed.to_string()));
        Ok(self)
    }

    fn opt(mut self, key: &str, value: &str) -> Self {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            self.args
                .insert(key.to_string(), Value::String(trimmed.to_string()));
        }
        self
    }

    fn rev(mut self, rev: u64) -> Self {
        self.args.insert("rev".to_string(), json!(rev));
        self
    }

    /// 新建图。
    pub fn create_graph(goal: &str, criteria: &str) -> Result<Self, String> {
        let op = Self::new("create_graph", "新建图").text("goal", goal, "目标")?;
        Ok(op.opt("criteria", criteria))
    }
    /// 自动推进。
    pub fn run_graph(graph: &str) -> Result<Self, String> {
        Self::new("run_graph", "开始自动推进").text("graph", graph, "图 id")
    }
    /// 暂停调度。
    pub fn pause_graph(graph: &str) -> Result<Self, String> {
        Self::new("pause_graph", "暂停").text("graph", graph, "图 id")
    }
    /// 跑一轮前沿。
    pub fn step_graph(graph: &str) -> Result<Self, String> {
        Self::new("step_graph", "单步").text("graph", graph, "图 id")
    }
    /// 结束图。
    pub fn finish_graph(graph: &str, rev: u64) -> Result<Self, String> {
        Ok(Self::new("finish_graph", "结束图")
            .text("graph", graph, "图 id")?
            .rev(rev))
    }
    /// 标记验收通过。
    pub fn accept_graph(graph: &str, rev: u64) -> Result<Self, String> {
        Ok(Self::new("accept_graph", "验收通过")
            .text("graph", graph, "图 id")?
            .rev(rev))
    }
    /// 删除图。
    pub fn delete_graph(graph: &str) -> Result<Self, String> {
        Self::new("delete_graph", "删除图").text("graph", graph, "图 id")
    }
    /// 加节点。
    pub fn add_node(
        graph: &str,
        rev: u64,
        id: &str,
        agent: &str,
        title: &str,
        payload: &str,
        needs: &str,
    ) -> Result<Self, String> {
        let op = Self::new("add_node", "加节点")
            .text("graph", graph, "图 id")?
            .rev(rev)
            .text("id", id, "节点 id")?
            .text("agent", agent, "智能体 id")?
            .opt("title", title)
            .opt("payload", payload);
        let needs = split_list(needs);
        let mut op = op;
        if !needs.is_empty() {
            op.args.insert("needs".to_string(), json!(needs));
        }
        Ok(op)
    }
    /// 加智能体。
    pub fn add_agent(
        graph: &str,
        rev: u64,
        id: &str,
        role: &str,
        card_url: &str,
    ) -> Result<Self, String> {
        Ok(Self::new("add_agent", "加智能体")
            .text("graph", graph, "图 id")?
            .rev(rev)
            .text("id", id, "智能体 id")?
            .text("role", role, "角色")?
            .opt("card_url", card_url))
    }
    /// 连边。
    pub fn link_nodes(
        graph: &str,
        rev: u64,
        from: &str,
        to: &str,
        kind: &str,
    ) -> Result<Self, String> {
        Ok(Self::new("link_nodes", "连边")
            .text("graph", graph, "图 id")?
            .rev(rev)
            .text("from", from, "上游节点")?
            .text("to", to, "下游节点")?
            .opt("kind", kind))
    }
    /// 写上下文条目。
    pub fn write_entry(
        graph: &str,
        rev: u64,
        id: &str,
        owner: &str,
        text: &str,
        kind: &str,
    ) -> Result<Self, String> {
        Ok(Self::new("write_entry", "写上下文")
            .text("graph", graph, "图 id")?
            .rev(rev)
            .text("id", id, "条目 id")?
            .text("owner", owner, "所属节点")?
            .text("text", text, "条目文本")?
            .opt("kind", kind))
    }
    /// 领取节点。
    pub fn claim_node(graph: &str, rev: u64, node: &str) -> Result<Self, String> {
        Self::node_op("claim_node", "领取节点", graph, rev, node, None)
    }
    /// 提交节点结果。
    pub fn submit_node(graph: &str, rev: u64, node: &str, result: &str) -> Result<Self, String> {
        Ok(Self::new("submit_node", "提交节点")
            .text("graph", graph, "图 id")?
            .rev(rev)
            .text("node", node, "节点 id")?
            .text("result", result, "结果")?)
    }
    /// 标记节点失败。
    pub fn fail_node(graph: &str, rev: u64, node: &str, note: &str) -> Result<Self, String> {
        Self::node_op("fail_node", "节点失败", graph, rev, node, Some(note))
    }
    /// 取消节点。
    pub fn cancel_node(graph: &str, rev: u64, node: &str, note: &str) -> Result<Self, String> {
        Self::node_op("cancel_node", "取消节点", graph, rev, node, Some(note))
    }
    /// 重试被中断的节点。
    pub fn retry_node(graph: &str, rev: u64, node: &str) -> Result<Self, String> {
        Self::node_op("retry_node", "重试节点", graph, rev, node, None)
    }
    /// 取代节点。
    pub fn supersede_node(graph: &str, rev: u64, node: &str, note: &str) -> Result<Self, String> {
        Self::node_op("supersede_node", "取代节点", graph, rev, node, Some(note))
    }
    fn node_op(
        tool: &'static str,
        label: &'static str,
        graph: &str,
        rev: u64,
        node: &str,
        note: Option<&str>,
    ) -> Result<Self, String> {
        let op = Self::new(tool, label)
            .text("graph", graph, "图 id")?
            .rev(rev)
            .text("node", node, "节点 id")?;
        Ok(match note {
            Some(note) => op.opt("note", note),
            None => op,
        })
    }
    /// 搜索经验。
    pub fn search_experiences(question: &str) -> Self {
        Self::new("search_experiences", "搜索经验").opt("question", question)
    }
    /// 列方法。
    pub fn list_methods() -> Self {
        Self::new("list_methods", "列方法")
    }
    /// 取方法详情。
    pub fn get_method(id: &str) -> Result<Self, String> {
        Self::new("get_method", "读方法").text("id", id, "方法 id")
    }

    /// 给界面显示的操作名。
    pub fn label(&self) -> &'static str {
        self.label
    }

    /// 操作涉及的图 id（如果有），用于操作完成后刷新图详情。
    pub fn graph_id(&self) -> Option<&str> {
        self.args.get("graph").and_then(Value::as_str)
    }

    /// 读端点工具（不写图）。
    pub fn is_read(&self) -> bool {
        matches!(
            self.tool,
            "search_experiences" | "list_methods" | "get_method"
        )
    }

    /// 转成 khala 的 `(tool_name, arguments)`。
    pub fn tool_call(&self) -> Result<(&'static str, Value), String> {
        Ok((self.tool, Value::Object(self.args.clone())))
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

        let (tool, args) =
            KhalaOp::add_node("g", 3, "research", "worker", "调研", "", "goal, spec  ")
                .unwrap()
                .tool_call()
                .unwrap();
        assert_eq!(tool, "add_node");
        assert_eq!(args["rev"], 3);
        assert_eq!(args["needs"], json!(["goal", "spec"]));
        assert!(args.get("payload").is_none(), "空的可选字段不发送");

        let error = KhalaOp::create_graph("  ", "").expect_err("缺目标应报错");
        assert!(error.contains("目标"));

        let (tool, args) = KhalaOp::write_entry("g", 2, "e1", "goal", "hello", "")
            .unwrap()
            .tool_call()
            .unwrap();
        assert_eq!(tool, "write_entry");
        assert!(args.get("kind").is_none());
        assert_eq!(KhalaOp::list_methods().graph_id(), None);
        assert!(KhalaOp::get_method("m").unwrap().is_read());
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
