//! 图数据模型、校验与改图操作。
//!
//! 图是一张运行图的状态：目标、验收、智能体、节点、边、上下文条目与日志。
//! 图里的上下文条目用 [`Entry`] 表示，它不是对话上下文 `core::Context`。
//! 图谱以 SQLite 持久化见 `store::graph`；经验与方法图在各自的库与模块里。
//!
//! # 写规则
//!
//! - 所有写操作走 [`Graph::apply`]，带发起者 [`Actor`] 与期望版本 `rev`。
//!   版本不符直接拒绝（[`GraphError::RevConflict`]）。
//! - 每次成功写入追加一条日志，并递增 `rev` 与 `seq`。
//! - 改图只追加：节点不删除，修订用取代标记（[`WriteOp::Supersede`] /
//!   [`WriteOp::Revise`]），旧节点标成 `superseded` 并保留。
//! - `revise` 追加替代节点，并把下游指向旧节点的 `needs` 边与 `node.needs`
//!   改指替代节点；失败或取消的节点可以这样恢复执行。有下游 `needs` 的节点
//!   不能直接 `supersede`（必须用 `revise` 给出替代）。已 `superseded` 的节点
//!   不能再修订，修订它的替代节点。
//! - 保留角色制：planner、scout、worker、deliverer、system。角色是图的语义标签
//!   与方法模板的契约；system 角色只用于外部写端点与守护进程，图内智能体不能
//!   是 system（[`WriteOp::AddAgent`] 与 [`Graph::validate`] 都会拒绝）。节点
//!   智能体的凭据绑定到具体的 `(agent, node)`，只能 `claim` / `submit` / `fail`
//!   / `cancel` 自己这个节点；改图结构、验收与结束走写端点（system）。带
//!   `agent` 的发起者以图内该智能体的角色为准，调用方填的 [`Actor::role`] 不
//!   生效；带 `agent` 的发起者拿不到 system 权限。
//! - 节点 id 与图内其他标识是非空字符串，图内唯一。
//!
//! # 版本与日志不变量
//!
//! 每次成功写入同时递增 `rev` 与 `seq`，所以 `rev == seq`。日志条目的 `seq`
//! 与 `rev` 严格递增且彼此相等；日志不为空时最后一条的 `seq`/`rev` 等于图的
//! `seq`/`rev`。`rev = seq = 0` 的初始图日志为空。
//!
//! # 验收与结束
//!
//! 验收简化成一个整体结论 [`Criteria`]：`text` 是标准，`passed` 是否通过。
//! 结束（[`WriteOp::Finish`]）由写端点（system）发起，要求图静止（没有
//! `running` 节点）且验收通过；验收未通过时只有 system 能越过，并在日志里
//! 记一条「system 越过验收」。

use std::collections::HashSet;
use std::fmt;

use rig_core::completion::Usage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::topo_sort;

/// 图状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GraphStatus {
    /// 打开，可以继续改图与执行节点。
    #[default]
    Open,
    /// 已通过结束门槛。
    Finished,
}

impl GraphStatus {
    /// 状态名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Finished => "finished",
        }
    }

    /// 从字符串解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "open" => Some(Self::Open),
            "finished" => Some(Self::Finished),
            _ => None,
        }
    }
}

impl fmt::Display for GraphStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 智能体角色。保留老设计的角色制（待定项 1 采纳建议）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// 计划：拆节点、连边、修复与验收。
    Planner,
    /// 侦察：查资料。
    Scout,
    /// 执行：做具体任务。
    Worker,
    /// 交付：产出交付物与验收。
    Deliverer,
    /// 系统：外部 MCP 客户端与守护进程的入口，能越过验收结束图。
    ///
    /// 不能用作图内智能体（[`Agent::role`]），只能出现在发起者 [`Actor`] 与
    /// 写日志的 `role` 里。
    System,
}

impl Role {
    /// 角色名，与 TOML 里的写法一致。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planner => "planner",
            Self::Scout => "scout",
            Self::Worker => "worker",
            Self::Deliverer => "deliverer",
            Self::System => "system",
        }
    }

    /// 从字符串解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "planner" => Some(Self::Planner),
            "scout" => Some(Self::Scout),
            "worker" => Some(Self::Worker),
            "deliverer" => Some(Self::Deliverer),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 节点状态。
///
/// `interrupted` 来自存储节：启动时扫描到上次留下的 `running` 节点，就改写成
/// `interrupted` 并附说明，由客户端决定重跑还是取代。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeStatus {
    /// 等待执行。
    #[default]
    Pending,
    /// 在飞。
    Running,
    /// 完成。
    Done,
    /// 失败。
    Failed,
    /// 被取消。
    Cancelled,
    /// 被取代，保留在图中供追溯。
    Superseded,
    /// 上次进程退出时正在运行，执行被打断。
    Interrupted,
}

impl NodeStatus {
    /// 状态名，与 TOML 里的写法一致。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Superseded => "superseded",
            Self::Interrupted => "interrupted",
        }
    }

    /// 从字符串解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "pending" => Some(Self::Pending),
            "running" => Some(Self::Running),
            "done" => Some(Self::Done),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "superseded" => Some(Self::Superseded),
            "interrupted" => Some(Self::Interrupted),
            _ => None,
        }
    }
}

impl fmt::Display for NodeStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 边类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeKind {
    /// 决定顺序，上游完成才解锁下游。
    #[default]
    Needs,
    /// 只并入输入，不阻塞；也可以用来显式引用更远的节点。
    Joins,
}

impl EdgeKind {
    /// 边类型名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Needs => "needs",
            Self::Joins => "joins",
        }
    }

    /// 从字符串解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "needs" => Some(Self::Needs),
            "joins" => Some(Self::Joins),
            _ => None,
        }
    }
}

impl fmt::Display for EdgeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 验收：标准文本、是否通过、通过者。
///
/// v1 把验收简化成一个整体结论：`text` 是标准，`passed` 为真表示验收通过，
/// `by` 记录通过者。通过验收用 [`WriteOp::Accept`]；结束用 [`WriteOp::Finish`]，
/// 尚未通过时只有 system 角色能越过，并在日志里留记录。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Criteria {
    /// 验收标准。
    #[serde(default)]
    pub text: String,
    /// 是否已经通过。
    #[serde(default)]
    pub passed: bool,
    /// 谁让它通过的。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

/// 图内智能体。
///
/// `role` 不能是 [`Role::System`]：节点绑定的智能体若拥有 system 角色就能越权
/// 改图，所以 [`Graph::validate`] 与 [`WriteOp::AddAgent`] 都拒绝 system 智能体。
/// 模型与工具策略归 infer，这里只记录 A2A 智能体卡片地址。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// 智能体 id，图内唯一。
    pub id: String,
    /// 角色，不能是 system。
    pub role: Role,
    /// A2A 智能体 AgentCard 地址；空串表示用 khala 配置里的默认地址。
    #[serde(default)]
    pub card_url: String,
}

/// 图节点：一次任务。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// 节点 id，图内唯一。
    pub id: String,
    /// 标题。
    #[serde(default)]
    pub title: String,
    /// 绑定的智能体 id。
    pub agent: String,
    /// 给节点的指令。
    #[serde(default)]
    pub payload: String,
    /// 阻塞依赖的上游节点 id，与指向本节点的 `needs` 边保持一致。
    #[serde(default)]
    pub needs: Vec<String>,
    /// 本节点使用的上下文条目 id，按顺序。
    #[serde(default)]
    pub context: Vec<String>,
    /// 节点状态。
    #[serde(default)]
    pub status: NodeStatus,
    /// 执行结果（回答文本）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// 备注：失败原因、取消原因、取代说明等。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// 节点当前尝试序号（单调递增，持久化在节点行里）。
    #[serde(default)]
    pub attempt: u64,
    /// 当前尝试的 A2A 会话 id（随机值，不反推出图 id）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub attempt_session: String,
    /// 模型用量，直接复用 rig 的 [`Usage`]。
    #[serde(default, skip_serializing_if = "usage_is_empty")]
    pub usage: Usage,
}

/// 边：`from` 是上游，`to` 是下游。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edge {
    /// 上游节点 id。
    pub from: String,
    /// 下游节点 id。
    pub to: String,
    /// 边的类型。
    pub kind: EdgeKind,
}

/// 图上下文条目（不是对话上下文 `core::Context`）。
///
/// 条目文本不可变；同文条目按 `sha`（文本的 SHA-256 十六进制摘要）去重。
/// `owner` 是创建该条目的节点 id；`kind` 由调用方约定用途（如 `note`、`spec`），
/// 图不解释它。节点用 `Node::context` 列自己包含哪些条目 id。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// 条目 id，图内唯一。
    pub id: String,
    /// 文本的 SHA-256 摘要，十六进制。
    pub sha: String,
    /// 条目文本。
    pub text: String,
    /// 创建该条目的节点 id。
    pub owner: String,
    /// 用途标记，由调用方约定。
    #[serde(default)]
    pub kind: String,
}

impl Entry {
    /// 新建条目并算好摘要。
    pub fn new(
        id: impl Into<String>,
        owner: impl Into<String>,
        kind: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        let text = text.into();
        let sha = Self::sha_of(&text);
        Self {
            id: id.into(),
            sha,
            text,
            owner: owner.into(),
            kind: kind.into(),
        }
    }

    /// 一段文本的 SHA-256 摘要，十六进制小写。
    pub fn sha_of(text: &str) -> String {
        hex::encode(Sha256::digest(text.as_bytes()))
    }
}

/// 写日志的一条记录。每次成功写入追加一条。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    /// 日志序号，与写入前的 `Graph::seq` 加一相同；与写入后的 `Graph::rev`
    /// 数值相等。
    pub seq: u64,
    /// 写入后的图版本，与 `seq` 相等。
    pub rev: u64,
    /// 发起写入的角色。
    pub role: Role,
    /// 操作名，与 [`WriteOp::name`] 一致。
    pub op: String,
    /// 细节。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// 一张图。
///
/// `rev` 是乐观并发版本，每次成功写入加一；`seq` 是日志序号，每次成功写入
/// 加一。两者同步递增，所以始终 `rev == seq`。`log` 保留全部写入历史，
/// 最后一条日志的 `seq` 与 `rev` 等于图的 `seq` 与 `rev`（日志非空时）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Graph {
    /// 图 id。
    pub id: String,
    /// 目标。
    pub goal: String,
    /// 状态。
    #[serde(default)]
    pub status: GraphStatus,
    /// 版本号。
    pub rev: u64,
    /// 日志序号。
    pub seq: u64,
    /// 单调递增的尝试序号（跨重启持久化）。
    #[serde(default)]
    pub attempt_seq: u64,
    /// 验收。
    #[serde(default)]
    pub criteria: Criteria,
    /// 智能体。
    #[serde(default)]
    pub agents: Vec<Agent>,
    /// 节点。
    #[serde(default)]
    pub nodes: Vec<Node>,
    /// 边。
    #[serde(default)]
    pub edges: Vec<Edge>,
    /// 上下文条目。
    #[serde(default)]
    pub contexts: Vec<Entry>,
    /// 创建时引用的方法模板 id；空表示本次运行不使用方法模板。
    #[serde(default)]
    pub method_id: String,
    /// 引用的方法模板版本。
    #[serde(default)]
    pub method_version: String,
    /// 写日志。
    #[serde(default)]
    pub log: Vec<LogEntry>,
}

/// 写操作的发起者。
///
/// 外部 MCP 客户端等同 system；节点智能体的凭据绑定到具体的
/// `(agent, node)`，只能 `submit` / `fail` / `cancel` 自己这个节点的结果。
/// 带 agent id 时角色以图内该智能体为准，[`Actor::role`] 会被图内的角色覆盖，
/// 避免构造错角色越权；图内智能体不能是 system，带 agent 的发起者也不会被
/// 解析成 system 权限。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actor {
    /// 角色。
    pub role: Role,
    /// 节点智能体绑定的 agent id；system 为 `None`。
    pub agent: Option<String>,
    /// 节点作用域绑定的节点 id；只有这个节点的当前尝试能写自己的结果。
    pub node: Option<String>,
}

impl Actor {
    /// 外部客户端或守护进程：system 角色。
    pub fn system() -> Self {
        Self {
            role: Role::System,
            agent: None,
            node: None,
        }
    }

    /// 节点智能体，未绑定具体节点（会被节点写操作的授权拒绝）。
    pub fn agent(id: impl Into<String>, role: Role) -> Self {
        Self {
            role,
            agent: Some(id.into()),
            node: None,
        }
    }

    /// 节点作用域发起者：绑定到自己的 agent 与节点。
    pub fn node(agent: impl Into<String>, role: Role, node: impl Into<String>) -> Self {
        Self {
            role,
            agent: Some(agent.into()),
            node: Some(node.into()),
        }
    }

    /// 写入日志里记录的名字。
    pub fn label(&self) -> String {
        match &self.agent {
            Some(id) => id.clone(),
            None => self.role.as_str().to_string(),
        }
    }
}

/// 一次写图操作。
///
/// 写操作统一由 [`Graph::apply`] 做版本检查、角色与领取人检查，成功后递增
/// `rev`/`seq` 并追加日志。所有操作都只追加状态，不删除节点。
#[derive(Debug, Clone, PartialEq)]
pub enum WriteOp {
    /// 加智能体。写端点（system）。
    AddAgent {
        /// 智能体。
        agent: Agent,
    },
    /// 绑定运行图使用的方法模板与版本。写端点（system）。
    ///
    /// 方法模板展开前用它记录图与模板的对应关系；模板本身存在 `methods.db`，
    /// 运行图只保存 id 与版本。
    SetMethod {
        /// 方法模板 id。
        method_id: String,
        /// 方法模板版本。
        method_version: String,
    },
    /// 加节点。写端点（system）。新节点必须是 pending，且不带 result/note、
    /// 用量为空；引用不存在的智能体、节点或条目会被拒绝。
    AddNode {
        /// 节点。
        node: Box<Node>,
    },
    /// 加边。写端点（system）。两种边都检查无环。
    Link {
        /// 上游节点 id。
        from: String,
        /// 下游节点 id。
        to: String,
        /// 边类型。
        kind: EdgeKind,
    },
    /// 加上下文条目。同文按哈希去重，复用已有条目 id。
    AddContext {
        /// 条目；`sha` 必须与文本的 SHA-256 一致。
        entry: Entry,
    },
    /// 领取节点：pending/interrupted -> running。节点绑定的智能体或 system；
    /// 非 system 要求 `needs` 全部 `done`，system 可以越级领取。
    Claim {
        /// 节点 id。
        node: String,
    },
    /// 开始一次节点尝试：节点必须是 running；记录递增的尝试序号与本次 A2A
    /// 会话 id（随机值，用于 A2A contextId，不泄露图 id）。执行器专用。
    BeginAttempt {
        /// 节点 id。
        node: String,
        /// 本次尝试序号，必须大于当前 `attempt_seq`。
        attempt: u64,
        /// 本次尝试的随机会话 id。
        context_id: String,
    },
    /// 重跑节点：interrupted -> pending，清掉备注，等待重新调度。
    ///
    /// 启动恢复把上次退出时的 `running` 节点标成 `interrupted`；客户端决定重跑
    /// 时用这个操作把节点放回前沿。写端点（system）。
    Retry {
        /// 节点 id。
        node: String,
    },
    /// 提交结果：running -> done，写入结果与用量。
    Submit {
        /// 节点 id。
        node: String,
        /// 结果文本。
        result: String,
        /// 模型用量。
        usage: Usage,
        /// 节点作用域写入要求匹配的当前尝试序号；system 可省略。
        expected_attempt: Option<u64>,
    },
    /// 标记失败：running -> failed。
    Fail {
        /// 节点 id。
        node: String,
        /// 失败说明。
        note: String,
        /// 累计用量。
        usage: Usage,
        /// 节点作用域写入要求匹配的当前尝试序号；system 可省略。
        expected_attempt: Option<u64>,
    },
    /// 取消节点：pending/running/interrupted -> cancelled。
    Cancel {
        /// 节点 id。
        node: String,
        /// 取消说明。
        note: String,
        /// 累计用量。
        usage: Usage,
        /// 节点作用域写入要求匹配的当前尝试序号；system 可省略。
        expected_attempt: Option<u64>,
    },
    /// 取代节点：保留节点，只标 superseded 并记下备注。
    ///
    /// 有下游 `needs` 依赖的节点不能直接取代，请用 [`WriteOp::Revise`] 换替代节点。
    Supersede {
        /// 节点 id。
        node: String,
        /// 取代说明。
        note: String,
    },
    /// 修订：追加一个替代节点，并把下游指向旧节点的 `needs` 边与 `node.needs`
    /// 改指替代节点；旧节点标 superseded 并保留。
    ///
    /// running 与已 superseded 的节点不能修订；failed、cancelled、pending、
    /// done、interrupted 可以，用来恢复失败节点的执行。替代节点必须处于干净的
    /// 初始状态，且不能把旧节点列进自己的 `needs`。
    Revise {
        /// 被修订的旧节点 id。
        node: String,
        /// 替代节点。
        replacement: Box<Node>,
    },
    /// 通过验收。写端点（system）。
    Accept,
    /// 结束图：写端点（system）。要求图静止且验收通过；验收未通过时只有
    /// system 可越过但会记日志。
    Finish,
}

impl WriteOp {
    /// 操作名，日志与错误里用。
    pub fn name(&self) -> &'static str {
        match self {
            Self::AddAgent { .. } => "add_agent",
            Self::SetMethod { .. } => "set_method",
            Self::AddNode { .. } => "add_node",
            Self::Link { .. } => "link",
            Self::AddContext { .. } => "add_context",
            Self::Claim { .. } => "claim",
            Self::BeginAttempt { .. } => "begin_attempt",
            Self::Retry { .. } => "retry",
            Self::Submit { .. } => "submit",
            Self::Fail { .. } => "fail",
            Self::Cancel { .. } => "cancel",
            Self::Supersede { .. } => "supersede",
            Self::Revise { .. } => "revise",
            Self::Accept => "accept",
            Self::Finish => "finish",
        }
    }
}

/// 一次成功写入的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// 写入后的图版本。
    pub rev: u64,
    /// 新建或复用的上下文条目 id（仅 [`WriteOp::AddContext`] 给出）。
    pub id: Option<String>,
}

/// 图操作可能出现的错误。
#[derive(Debug, Error)]
pub enum GraphError {
    /// 写操作的版本与当前图版本不符。
    #[error("版本冲突：期望 rev {expected}，实际 {actual}")]
    RevConflict {
        /// 调用方给出的版本。
        expected: u64,
        /// 图当前版本。
        actual: u64,
    },
    /// 图已经结束，不再接受写入。
    #[error("图已经结束")]
    AlreadyFinished,
    /// 引用的节点不存在。
    #[error("节点不存在：{0}")]
    UnknownNode(String),
    /// 引用的上下文条目不存在。
    #[error("上下文条目不存在：{0}")]
    UnknownEntry(String),
    /// 引用的智能体不存在。
    #[error("智能体不存在：{0}")]
    UnknownAgent(String),
    /// 节点 id 重复。
    #[error("节点已存在：{0}")]
    DuplicateNode(String),
    /// 智能体 id 重复。
    #[error("智能体已存在：{0}")]
    DuplicateAgent(String),
    /// 上下文条目 id 重复。
    #[error("上下文条目已存在：{0}")]
    DuplicateEntry(String),
    /// 同一对节点之间已经有边。
    #[error("边已存在：{from} -> {to}")]
    DuplicateEdge {
        /// 上游节点。
        from: String,
        /// 下游节点。
        to: String,
    },
    /// 依赖成环。
    #[error("依赖成环：{0}")]
    Cycle(String),
    /// 节点当前状态不允许该操作。
    #[error("节点 {node} 当前是 {status}，不能执行 {op}")]
    InvalidTransition {
        /// 节点 id。
        node: String,
        /// 当前状态。
        status: NodeStatus,
        /// 操作名。
        op: &'static str,
    },
    /// 节点作用域写入携带的尝试序号已过期（节点已进入下一次尝试）。
    #[error("节点 {node} 的尝试已过期：携带 {expected}，当前 {actual}")]
    AttemptMismatch {
        /// 节点 id。
        node: String,
        /// 写入携带的尝试序号。
        expected: u64,
        /// 节点当前尝试序号。
        actual: u64,
    },
    /// 角色或领取人不允许该操作。
    #[error("权限不足：角色 {role} 不能执行 {op}")]
    Denied {
        /// 发起者角色。
        role: Role,
        /// 操作名。
        op: &'static str,
    },
    /// 图还有在飞节点，不能结束。
    #[error("图尚未静止：仍有在飞节点")]
    NotQuiescent,
    /// 验收未通过，且发起者不是 system。
    #[error("验收尚未通过，只有 system 角色可以越过")]
    NotAccepted,
    /// 验收已经通过。
    #[error("验收已经通过")]
    AlreadyAccepted,
    /// 条目摘要与文本不符。
    #[error("上下文条目哈希不匹配：{0}")]
    BadHash(String),
    /// 内容不合法。
    #[error("内容不合法：{0}")]
    Invalid(String),
    /// 领取节点时依赖尚未完成（system 可以越级领取）。
    #[error("节点依赖尚未完成，不能领取：{0}")]
    NotReady(String),
    /// 存储失败（SQLite 写入）。
    #[error("存储失败：{0}")]
    Store(String),
}

/// 用量为空时序列化跳过。
fn usage_is_empty(usage: &Usage) -> bool {
    !usage.is_reported()
}

impl Graph {
    /// 新建一张空图，版本与日志序号从 0 开始。
    pub fn new(
        id: impl Into<String>,
        goal: impl Into<String>,
        criteria: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            goal: goal.into(),
            status: GraphStatus::Open,
            rev: 0,
            seq: 0,
            attempt_seq: 0,
            criteria: Criteria {
                text: criteria.into(),
                passed: false,
                by: None,
            },
            agents: Vec::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
            contexts: Vec::new(),
            method_id: String::new(),
            method_version: String::new(),
            log: Vec::new(),
        }
    }

    // -- 读取 --------------------------------------------------------------

    /// 按 id 找节点。
    pub fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.iter().find(|node| node.id == id)
    }

    /// 按 id 找智能体。
    pub fn agent(&self, id: &str) -> Option<&Agent> {
        self.agents.iter().find(|agent| agent.id == id)
    }

    /// 图是否静止：没有 `running` 节点。
    pub fn is_quiescent(&self) -> bool {
        self.nodes
            .iter()
            .all(|node| node.status != NodeStatus::Running)
    }

    /// 启动恢复：把 `running` 节点标成 `interrupted` 并附说明。
    ///
    /// 只在启动扫描时调用，不走外部写操作的版本检查；仍然遵守 append-only 与
    /// rev/seq 规则：每个被改写的节点使 `rev` 与 `seq` 各加一，并追加一条
    /// `op = "interrupt"` 的日志。返回改写的节点数。
    pub fn recover_interrupted(&mut self, note: &str) -> usize {
        let running: Vec<String> = self
            .nodes
            .iter()
            .filter(|node| node.status == NodeStatus::Running)
            .map(|node| node.id.clone())
            .collect();
        for id in &running {
            if let Some(node) = self.nodes.iter_mut().find(|node| &node.id == id) {
                node.status = NodeStatus::Interrupted;
                node.note = Some(note.to_string());
            }
            self.append_log(
                Role::System,
                "interrupt".to_string(),
                format!("{id}: {note}"),
            );
        }
        running.len()
    }

    /// 前沿：`pending` 且 `needs` 全部 `done` 的节点，按节点声明顺序。
    ///
    /// `joins` 只并入输入，不阻塞，所以不算进这里。图已结束（`finished`）时
    /// 没有前沿：返回空，与执行器的调度判定保持一致（不会把已结束的图当成还有
    /// 可启动节点）。
    pub fn frontier(&self) -> Vec<&Node> {
        if self.status != GraphStatus::Open {
            return Vec::new();
        }
        let done: HashSet<&str> = self
            .nodes
            .iter()
            .filter(|node| node.status == NodeStatus::Done)
            .map(|node| node.id.as_str())
            .collect();
        self.nodes
            .iter()
            .filter(|node| {
                node.status == NodeStatus::Pending
                    && node.needs.iter().all(|need| done.contains(need.as_str()))
            })
            .collect()
    }

    // -- 校验 --------------------------------------------------------------

    /// 校验图的一致性：图内智能体不是 system、引用存在、无重名、
    /// 上下文摘要正确、边与 `needs` 字段一致、依赖无环，以及版本与日志满足
    /// 不变量（`rev == seq`、日志 `seq`/`rev` 严格递增且相等、最后一条日志的
    /// `seq`/`rev` 等于图的 `seq`/`rev`）。
    ///
    /// 初始图 `rev = seq = 0` 且日志为空是合法的。
    pub fn validate(&self) -> Result<(), GraphError> {
        let mut agent_ids = HashSet::new();
        for agent in &self.agents {
            if agent.role == Role::System {
                return Err(GraphError::Invalid(format!(
                    "智能体 {} 不能使用 system 角色：图内智能体只能是 planner、scout、worker 或 deliverer",
                    agent.id
                )));
            }
            if !agent_ids.insert(agent.id.as_str()) {
                return Err(GraphError::DuplicateAgent(agent.id.clone()));
            }
        }

        let mut node_ids = HashSet::new();
        for node in &self.nodes {
            if !node_ids.insert(node.id.as_str()) {
                return Err(GraphError::DuplicateNode(node.id.clone()));
            }
        }

        let mut entry_ids = HashSet::new();
        for entry in &self.contexts {
            if !entry_ids.insert(entry.id.as_str()) {
                return Err(GraphError::DuplicateEntry(entry.id.clone()));
            }
        }

        let mut shas = HashSet::new();
        for entry in &self.contexts {
            if entry.sha != Entry::sha_of(&entry.text) {
                return Err(GraphError::BadHash(entry.id.clone()));
            }
            if !shas.insert(entry.sha.as_str()) {
                return Err(GraphError::Invalid(format!(
                    "上下文哈希重复：{}",
                    entry.sha
                )));
            }
            if !node_ids.contains(entry.owner.as_str()) {
                return Err(GraphError::UnknownNode(entry.owner.clone()));
            }
        }

        for node in &self.nodes {
            if !agent_ids.contains(node.agent.as_str()) {
                return Err(GraphError::UnknownAgent(node.agent.clone()));
            }
            let mut needs = HashSet::new();
            for need in &node.needs {
                if need == &node.id {
                    return Err(GraphError::Cycle(format!("{} -> {}", node.id, node.id)));
                }
                if !needs.insert(need.as_str()) {
                    return Err(GraphError::Invalid(format!(
                        "节点 {} 的 needs 有重复：{need}",
                        node.id
                    )));
                }
                if !node_ids.contains(need.as_str()) {
                    return Err(GraphError::UnknownNode(need.clone()));
                }
            }
            let mut context = HashSet::new();
            for entry in &node.context {
                if !context.insert(entry.as_str()) {
                    return Err(GraphError::Invalid(format!(
                        "节点 {} 的 context 有重复：{entry}",
                        node.id
                    )));
                }
                if !entry_ids.contains(entry.as_str()) {
                    return Err(GraphError::UnknownEntry(entry.clone()));
                }
            }
        }

        let mut pairs = HashSet::new();
        let mut needs_edges = HashSet::new();
        for edge in &self.edges {
            if !node_ids.contains(edge.from.as_str()) {
                return Err(GraphError::UnknownNode(edge.from.clone()));
            }
            if !node_ids.contains(edge.to.as_str()) {
                return Err(GraphError::UnknownNode(edge.to.clone()));
            }
            if edge.from == edge.to {
                return Err(GraphError::Cycle(format!("{} -> {}", edge.from, edge.to)));
            }
            if !pairs.insert((edge.from.as_str(), edge.to.as_str())) {
                return Err(GraphError::DuplicateEdge {
                    from: edge.from.clone(),
                    to: edge.to.clone(),
                });
            }
            if edge.kind == EdgeKind::Needs {
                needs_edges.insert((edge.from.as_str(), edge.to.as_str()));
            }
        }

        // 节点的 needs 字段与 needs 边必须一一对应。
        for node in &self.nodes {
            for need in &node.needs {
                if !needs_edges.contains(&(need.as_str(), node.id.as_str())) {
                    return Err(GraphError::Invalid(format!(
                        "节点 {} 的 needs 缺少对应边：{need}",
                        node.id
                    )));
                }
            }
            for (from, to) in &needs_edges {
                if *to == node.id && !node.needs.iter().any(|need| need == from) {
                    return Err(GraphError::Invalid(format!(
                        "节点 {} 的 needs 与边不一致：{from}",
                        node.id
                    )));
                }
            }
        }

        if self.has_cycle() {
            return Err(GraphError::Cycle("图中有环".to_string()));
        }

        // 版本与日志一致性：递增、彼此相等、最后一条等于图版本。
        if self.rev != self.seq {
            return Err(GraphError::Invalid(format!(
                "图版本 rev {} 与日志序号 seq {} 不一致",
                self.rev, self.seq
            )));
        }
        let mut previous: Option<(u64, u64)> = None;
        for entry in &self.log {
            if entry.seq != entry.rev {
                return Err(GraphError::Invalid(format!(
                    "日志条目 seq {} 与 rev {} 不一致",
                    entry.seq, entry.rev
                )));
            }
            if let Some((seq, rev)) = previous
                && (entry.seq <= seq || entry.rev <= rev)
            {
                return Err(GraphError::Invalid(format!(
                    "日志序号不是严格递增：{} 之后是 {}",
                    seq, entry.seq
                )));
            }
            previous = Some((entry.seq, entry.rev));
        }
        match (previous, self.seq) {
            (None, 0) => {}
            (None, seq) => {
                return Err(GraphError::Invalid(format!("日志为空但 seq 为 {seq}")));
            }
            (Some((seq, rev)), expected) if seq == expected && rev == self.rev => {}
            (Some((seq, rev)), expected) => {
                return Err(GraphError::Invalid(format!(
                    "最后一条日志 seq {seq}、rev {rev} 与图 seq {expected}、rev {} 不一致",
                    self.rev
                )));
            }
        }
        Ok(())
    }

    // -- 写操作 ------------------------------------------------------------

    /// 执行一次写操作。
    ///
    /// 先检查 `rev` 是否等于当前版本，再检查图状态、角色与领取人，全部通过后
    /// 才改图，并递增 `rev`/`seq`、追加日志。任何检查失败都不改图。
    ///
    /// 发起者带 `agent` 时，先按图内该智能体的角色覆盖 [`Actor::role`]。
    /// 权限：写端点（system，不带 agent）全部允许；节点作用域发起者只能
    /// `claim` / `submit` / `fail` / `cancel` 自己绑定的那个节点，不能操作
    /// 别的节点、别的图或修改图结构。
    pub fn apply(&mut self, actor: &Actor, rev: u64, op: WriteOp) -> Result<Applied, GraphError> {
        if rev != self.rev {
            return Err(GraphError::RevConflict {
                expected: rev,
                actual: self.rev,
            });
        }
        if self.status == GraphStatus::Finished {
            return Err(GraphError::AlreadyFinished);
        }
        let actor = self.resolve_actor(actor)?;
        self.authorize(&actor, &op)?;
        let name = op.name();
        let (detail, id) = self.execute(&actor, op)?;
        self.append_log(actor.role, name.to_string(), detail);
        Ok(Applied { rev: self.rev, id })
    }

    /// 递增 `rev`/`seq`，追加一条日志。
    fn append_log(&mut self, role: Role, op: String, detail: String) {
        self.rev += 1;
        self.seq += 1;
        self.log.push(LogEntry {
            seq: self.seq,
            rev: self.rev,
            role,
            op,
            detail,
        });
    }

    /// 追加一条不改变图状态的日志，用于执行器跳过外部已取消或取代的节点等。
    ///
    /// 同样检查 `rev` 与是否已结束，成功后递增 `rev`/`seq` 并追加日志。
    pub(crate) fn record(
        &mut self,
        actor: &Actor,
        rev: u64,
        op: impl Into<String>,
        detail: impl Into<String>,
    ) -> Result<Applied, GraphError> {
        if rev != self.rev {
            return Err(GraphError::RevConflict {
                expected: rev,
                actual: self.rev,
            });
        }
        if self.status == GraphStatus::Finished {
            return Err(GraphError::AlreadyFinished);
        }
        self.append_log(actor.role, op.into(), detail.into());
        Ok(Applied {
            rev: self.rev,
            id: None,
        })
    }

    /// 带 agent id 的发起者以图内该智能体的角色为准，避免调用方伪造角色越权。
    fn resolve_actor(&self, actor: &Actor) -> Result<Actor, GraphError> {
        match &actor.agent {
            Some(id) => {
                let agent = self
                    .agent(id)
                    .ok_or_else(|| GraphError::UnknownAgent(id.clone()))?;
                Ok(Actor {
                    role: agent.role,
                    agent: Some(id.clone()),
                    node: actor.node.clone(),
                })
            }
            None => Ok(actor.clone()),
        }
    }

    /// 权限：system（不带 agent）全部允许；节点作用域发起者（带 agent）只能
    /// `claim` / `submit` / `fail` / `cancel` 自己绑定的那个节点，不能操作别的
    /// 节点、别的图或修改图结构。
    fn authorize(&self, actor: &Actor, op: &WriteOp) -> Result<(), GraphError> {
        if actor.role == Role::System && actor.agent.is_none() {
            return Ok(());
        }
        let allowed = match op {
            WriteOp::Claim { node }
            | WriteOp::Submit { node, .. }
            | WriteOp::Fail { node, .. }
            | WriteOp::Cancel { node, .. } => {
                let target = self
                    .node(node)
                    .ok_or_else(|| GraphError::UnknownNode(node.clone()))?;
                Self::bound(actor, &target.agent) && actor.node.as_deref() == Some(node.as_str())
            }
            _ => false,
        };
        if allowed {
            Ok(())
        } else {
            Err(GraphError::Denied {
                role: actor.role,
                op: op.name(),
            })
        }
    }

    /// 发起者是不是绑在这个 agent 上的节点智能体。
    fn bound(actor: &Actor, agent: &str) -> bool {
        actor.agent.as_deref() == Some(agent)
    }

    /// 执行已经通过权限检查的写操作，返回日志细节与产生的 id。
    fn execute(
        &mut self,
        actor: &Actor,
        op: WriteOp,
    ) -> Result<(String, Option<String>), GraphError> {
        match op {
            WriteOp::SetMethod {
                method_id,
                method_version,
            } => {
                let method_id = method_id.trim().to_string();
                if method_id.is_empty() {
                    return Err(GraphError::Invalid("方法模板 id 不能为空".to_string()));
                }
                let method_version = method_version.trim().to_string();
                let detail = format!("{method_id}@{method_version}");
                self.method_id = method_id;
                self.method_version = method_version;
                Ok((detail, None))
            }
            WriteOp::AddAgent { agent } => {
                if agent.role == Role::System {
                    return Err(GraphError::Invalid(format!(
                        "智能体 {} 不能使用 system 角色：图内智能体只能是 planner、scout、worker 或 deliverer",
                        agent.id
                    )));
                }
                if self.agent(&agent.id).is_some() {
                    return Err(GraphError::DuplicateAgent(agent.id.clone()));
                }
                let detail = format!("{} ({})", agent.id, agent.role);
                self.agents.push(agent);
                Ok((detail, None))
            }
            WriteOp::AddNode { node } => {
                let node = *node;
                self.check_new_node(&node)?;
                let id = node.id.clone();
                for need in &node.needs {
                    self.edges.push(Edge {
                        from: need.clone(),
                        to: id.clone(),
                        kind: EdgeKind::Needs,
                    });
                }
                self.nodes.push(node);
                Ok((id, None))
            }
            WriteOp::Link { from, to, kind } => {
                if self.node(&from).is_none() {
                    return Err(GraphError::UnknownNode(from));
                }
                let to_index = self.node_index(&to)?;
                if from == to || self.reaches(&to, &from) {
                    return Err(GraphError::Cycle(format!("{from} -> {to}")));
                }
                if self
                    .edges
                    .iter()
                    .any(|edge| edge.from == from && edge.to == to)
                {
                    return Err(GraphError::DuplicateEdge {
                        from: from.clone(),
                        to: to.clone(),
                    });
                }
                let detail = format!("{from} -[{}]-> {to}", kind.as_str());
                self.edges.push(Edge {
                    from: from.clone(),
                    to,
                    kind,
                });
                if kind == EdgeKind::Needs && !self.nodes[to_index].needs.contains(&from) {
                    self.nodes[to_index].needs.push(from);
                }
                Ok((detail, None))
            }
            WriteOp::AddContext { entry } => {
                let owner_index = self.node_index(&entry.owner)?;
                if entry.sha != Entry::sha_of(&entry.text) {
                    return Err(GraphError::BadHash(entry.id.clone()));
                }

                // 同文去重：已有同摘要条目就复用它的 id。
                if let Some(existing) = self
                    .contexts
                    .iter()
                    .find(|context| context.sha == entry.sha)
                    .map(|context| context.id.clone())
                {
                    let owner = self.nodes[owner_index].id.clone();
                    if !self.nodes[owner_index].context.contains(&existing) {
                        self.nodes[owner_index].context.push(existing.clone());
                    }
                    let detail = format!("复用条目 {existing}（owner {owner}）");
                    return Ok((detail, Some(existing)));
                }

                if self.contexts.iter().any(|context| context.id == entry.id) {
                    return Err(GraphError::DuplicateEntry(entry.id.clone()));
                }
                let id = entry.id.clone();
                let owner = entry.owner.clone();
                self.contexts.push(entry);
                self.nodes[owner_index].context.push(id.clone());
                let detail = format!("新建条目 {id}（owner {owner}）");
                Ok((detail, Some(id)))
            }
            WriteOp::Claim { node } => {
                let index = self.node_index(&node)?;
                let status = self.nodes[index].status;
                if !matches!(status, NodeStatus::Pending | NodeStatus::Interrupted) {
                    return Err(GraphError::InvalidTransition {
                        node,
                        status,
                        op: "claim",
                    });
                }
                // 非 system 只能领取依赖已完成的节点，防止越级领取。
                if actor.role != Role::System {
                    let done: HashSet<&str> = self
                        .nodes
                        .iter()
                        .filter(|node| node.status == NodeStatus::Done)
                        .map(|node| node.id.as_str())
                        .collect();
                    if let Some(need) = self.nodes[index]
                        .needs
                        .iter()
                        .find(|need| !done.contains(need.as_str()))
                    {
                        return Err(GraphError::NotReady(format!(
                            "{} 还在等 {need}",
                            self.nodes[index].id
                        )));
                    }
                }
                let detail = node.clone();
                self.nodes[index].status = NodeStatus::Running;
                self.nodes[index].note = None;
                Ok((detail, None))
            }
            WriteOp::BeginAttempt {
                node,
                attempt,
                context_id,
            } => {
                let index = self.node_index(&node)?;
                let status = self.nodes[index].status;
                if status != NodeStatus::Running {
                    return Err(GraphError::InvalidTransition {
                        node,
                        status,
                        op: "begin_attempt",
                    });
                }
                if context_id.is_empty() {
                    return Err(GraphError::Invalid(format!(
                        "节点 {node} 的尝试会话 id 不能为空"
                    )));
                }
                if attempt <= self.attempt_seq {
                    return Err(GraphError::Invalid(format!(
                        "节点 {node} 的尝试序号必须递增：当前 {}，收到 {attempt}",
                        self.attempt_seq
                    )));
                }
                self.attempt_seq = attempt;
                let detail = format!("{node}: attempt {attempt}");
                let target = &mut self.nodes[index];
                target.attempt = attempt;
                target.attempt_session = context_id;
                Ok((detail, None))
            }
            WriteOp::Retry { node } => {
                let index = self.node_index(&node)?;
                let status = self.nodes[index].status;
                if status != NodeStatus::Interrupted {
                    return Err(GraphError::InvalidTransition {
                        node,
                        status,
                        op: "retry",
                    });
                }
                let detail = node.clone();
                self.nodes[index].status = NodeStatus::Pending;
                self.nodes[index].note = None;
                Ok((detail, None))
            }
            WriteOp::Submit {
                node,
                result,
                usage,
                expected_attempt,
            } => {
                let index = self.node_index(&node)?;
                self.check_attempt(&node, index, expected_attempt)?;
                let status = self.nodes[index].status;
                if status != NodeStatus::Running {
                    return Err(GraphError::InvalidTransition {
                        node,
                        status,
                        op: "submit",
                    });
                }
                let detail = node.clone();
                let target = &mut self.nodes[index];
                target.status = NodeStatus::Done;
                target.result = Some(result);
                target.usage = usage;
                Ok((detail, None))
            }
            WriteOp::Fail {
                node,
                note,
                usage,
                expected_attempt,
            } => {
                let index = self.node_index(&node)?;
                self.check_attempt(&node, index, expected_attempt)?;
                let status = self.nodes[index].status;
                if status != NodeStatus::Running {
                    return Err(GraphError::InvalidTransition {
                        node,
                        status,
                        op: "fail",
                    });
                }
                let detail = format!("{node}: {note}");
                let target = &mut self.nodes[index];
                target.status = NodeStatus::Failed;
                target.note = Some(note);
                target.usage = usage;
                Ok((detail, None))
            }
            WriteOp::Cancel {
                node,
                note,
                usage,
                expected_attempt,
            } => {
                let index = self.node_index(&node)?;
                self.check_attempt(&node, index, expected_attempt)?;
                let status = self.nodes[index].status;
                if !matches!(
                    status,
                    NodeStatus::Pending | NodeStatus::Running | NodeStatus::Interrupted
                ) {
                    return Err(GraphError::InvalidTransition {
                        node,
                        status,
                        op: "cancel",
                    });
                }
                let detail = if note.is_empty() {
                    node.clone()
                } else {
                    format!("{node}: {note}")
                };
                let target = &mut self.nodes[index];
                target.status = NodeStatus::Cancelled;
                target.note = if note.trim().is_empty() {
                    None
                } else {
                    Some(note)
                };
                target.usage = usage;
                Ok((detail, None))
            }
            WriteOp::Supersede { node, note } => {
                let index = self.node_index(&node)?;
                let status = self.nodes[index].status;
                if matches!(status, NodeStatus::Running | NodeStatus::Superseded) {
                    return Err(GraphError::InvalidTransition {
                        node,
                        status,
                        op: "supersede",
                    });
                }
                if self
                    .edges
                    .iter()
                    .any(|edge| edge.kind == EdgeKind::Needs && edge.from == node)
                {
                    return Err(GraphError::Invalid(format!(
                        "节点 {node} 有下游 needs 依赖，请用 revise 换成替代节点"
                    )));
                }
                let detail = format!("{node}: {note}");
                let target = &mut self.nodes[index];
                target.status = NodeStatus::Superseded;
                target.note = Some(note);
                Ok((detail, None))
            }
            WriteOp::Revise { node, replacement } => {
                let old_index = self.node_index(&node)?;
                let status = self.nodes[old_index].status;
                if matches!(status, NodeStatus::Running | NodeStatus::Superseded) {
                    return Err(GraphError::InvalidTransition {
                        node,
                        status,
                        op: "revise",
                    });
                }
                let replacement = *replacement;
                self.check_new_node(&replacement)?;
                let new_id = replacement.id.clone();
                if replacement.needs.contains(&node) {
                    return Err(GraphError::Invalid(format!(
                        "替代节点 {new_id} 不能依赖被修订的旧节点 {node}"
                    )));
                }

                // 收集旧节点指向的下游：这些下游的 needs 要改指替代节点。
                let downstream: Vec<String> = self
                    .edges
                    .iter()
                    .filter(|edge| edge.kind == EdgeKind::Needs && edge.from == node)
                    .map(|edge| edge.to.clone())
                    .collect();
                // 重连后如果下游能走到替代节点的任一上游，就会成环。
                for target in &downstream {
                    for need in &replacement.needs {
                        if target == need || self.reaches(target, need) {
                            return Err(GraphError::Cycle(format!("{new_id} -> {target}")));
                        }
                    }
                }

                // 先把旧节点发出的 needs 边改指替代节点。
                for edge in &mut self.edges {
                    if edge.kind == EdgeKind::Needs && edge.from == node {
                        edge.from = new_id.clone();
                    }
                }
                for target in &downstream {
                    if let Some(index) = self.nodes.iter().position(|node| &node.id == target)
                        && let Some(position) = self.nodes[index]
                            .needs
                            .iter()
                            .position(|need| need == &node)
                    {
                        self.nodes[index].needs[position] = new_id.clone();
                    }
                }
                // 替代节点自己的 needs 边。
                for need in &replacement.needs {
                    self.edges.push(Edge {
                        from: need.clone(),
                        to: new_id.clone(),
                        kind: EdgeKind::Needs,
                    });
                }
                self.nodes.push(replacement);
                self.nodes[old_index].status = NodeStatus::Superseded;
                self.nodes[old_index].note = Some(format!("被 {new_id} 取代"));
                let detail = format!("{node} -> {new_id}");
                Ok((detail, None))
            }
            WriteOp::Accept => {
                if self.criteria.passed {
                    return Err(GraphError::AlreadyAccepted);
                }
                self.criteria.passed = true;
                self.criteria.by = Some(actor.label());
                Ok(("验收通过".to_string(), None))
            }
            WriteOp::Finish => {
                if !self.is_quiescent() {
                    return Err(GraphError::NotQuiescent);
                }
                let bypass = !self.criteria.passed;
                if bypass && actor.role != Role::System {
                    return Err(GraphError::NotAccepted);
                }
                self.status = GraphStatus::Finished;
                let detail = if bypass {
                    "system 越过验收".to_string()
                } else {
                    "验收通过后结束".to_string()
                };
                Ok((detail, None))
            }
        }
    }

    /// 校验准备追加的节点。
    fn check_new_node(&self, node: &Node) -> Result<(), GraphError> {
        if self.node(&node.id).is_some() {
            return Err(GraphError::DuplicateNode(node.id.clone()));
        }
        if node.status != NodeStatus::Pending {
            return Err(GraphError::Invalid(format!(
                "新节点 {} 必须是 pending，实得 {}",
                node.id, node.status
            )));
        }
        if node.result.is_some() {
            return Err(GraphError::Invalid(format!(
                "新节点 {} 不能带 result",
                node.id
            )));
        }
        if node.note.is_some() {
            return Err(GraphError::Invalid(format!(
                "新节点 {} 不能带 note",
                node.id
            )));
        }
        if node.usage != Usage::default() {
            return Err(GraphError::Invalid(format!(
                "新节点 {} 的 usage 必须为空",
                node.id
            )));
        }
        if node.attempt != 0 || !node.attempt_session.is_empty() {
            return Err(GraphError::Invalid(format!(
                "新节点 {} 不能带尝试记录",
                node.id
            )));
        }
        if let Some(agent) = self.agent(&node.agent) {
            if agent.role == Role::System {
                return Err(GraphError::Invalid(format!(
                    "节点 {} 不能绑定 system 角色智能体 {}",
                    node.id, node.agent
                )));
            }
        } else {
            return Err(GraphError::UnknownAgent(node.agent.clone()));
        }
        let mut needs = HashSet::new();
        for need in &node.needs {
            if need == &node.id {
                return Err(GraphError::Cycle(format!("{} -> {}", node.id, node.id)));
            }
            if !needs.insert(need.as_str()) {
                return Err(GraphError::Invalid(format!(
                    "节点 {} 的 needs 有重复：{need}",
                    node.id
                )));
            }
            if self.node(need).is_none() {
                return Err(GraphError::UnknownNode(need.clone()));
            }
        }
        let mut context = HashSet::new();
        for entry in &node.context {
            if !context.insert(entry.as_str()) {
                return Err(GraphError::Invalid(format!(
                    "节点 {} 的 context 有重复：{entry}",
                    node.id
                )));
            }
            if !self.contexts.iter().any(|context| &context.id == entry) {
                return Err(GraphError::UnknownEntry(entry.clone()));
            }
        }
        Ok(())
    }

    /// 节点作用域写入要求携带的尝试序号等于当前尝试。
    fn check_attempt(
        &self,
        node: &str,
        index: usize,
        expected: Option<u64>,
    ) -> Result<(), GraphError> {
        let Some(expected) = expected else {
            return Ok(());
        };
        let actual = self.nodes[index].attempt;
        if actual == expected {
            Ok(())
        } else {
            Err(GraphError::AttemptMismatch {
                node: node.to_string(),
                expected,
                actual,
            })
        }
    }

    fn node_index(&self, id: &str) -> Result<usize, GraphError> {
        self.nodes
            .iter()
            .position(|node| node.id == id)
            .ok_or_else(|| GraphError::UnknownNode(id.to_string()))
    }

    /// 从 `start` 沿边能不能走到 `goal`。
    fn reaches(&self, start: &str, goal: &str) -> bool {
        let mut seen: HashSet<String> = HashSet::new();
        let mut stack = vec![start.to_string()];
        while let Some(current) = stack.pop() {
            if current == goal {
                return true;
            }
            if !seen.insert(current.clone()) {
                continue;
            }
            for edge in &self.edges {
                if edge.from == current {
                    stack.push(edge.to.clone());
                }
            }
        }
        false
    }

    /// Kahn 拓扑排序判环。`needs` 与 `joins` 一起算。
    fn has_cycle(&self) -> bool {
        let visited = topo_sort(
            self.nodes.iter().map(|node| node.id.as_str()),
            self.edges
                .iter()
                .map(|edge| (edge.from.as_str(), edge.to.as_str())),
        );
        visited.len() != self.nodes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一张最小的合法图：planner 智能体 + goal 节点。
    fn base_graph() -> Graph {
        let mut graph = Graph::new("g1", "目标", "验收");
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
                        card_url: String::new(),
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
                        title: String::new(),
                        agent: "planner".to_string(),
                        payload: String::new(),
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
        graph
    }

    /// 在 `base_graph` 上追加一个 needs 指向 goal 的节点 t1。
    fn graph_with_edge() -> Graph {
        let mut graph = base_graph();
        let rev = graph.rev;
        graph
            .apply(
                &Actor::system(),
                rev,
                WriteOp::AddNode {
                    node: Box::new(Node {
                        id: "t1".to_string(),
                        title: String::new(),
                        agent: "planner".to_string(),
                        payload: String::new(),
                        needs: vec!["goal".to_string()],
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
        graph
    }

    #[test]
    fn 合法图通过校验_空图也合法() {
        base_graph().validate().expect("最小图应当合法");
        Graph::new("empty", "", "")
            .validate()
            .expect("空图应当合法");
    }

    #[test]
    fn 校验拒绝_system_角色与重复标识() {
        let mut graph = base_graph();
        graph.agents[0].role = Role::System;
        assert!(
            matches!(graph.validate(), Err(GraphError::Invalid(msg)) if msg.contains("system 角色"))
        );

        let mut graph = base_graph();
        let agent = graph.agents[0].clone();
        graph.agents.push(agent);
        assert!(matches!(graph.validate(), Err(GraphError::DuplicateAgent(id)) if id == "planner"));

        let mut graph = base_graph();
        let node = graph.nodes[0].clone();
        graph.nodes.push(node);
        assert!(matches!(graph.validate(), Err(GraphError::DuplicateNode(id)) if id == "goal"));

        let mut graph = base_graph();
        let entry = Entry::new("e1", "goal", "note", "文本");
        graph.contexts.push(entry.clone());
        graph.contexts.push(entry);
        assert!(matches!(graph.validate(), Err(GraphError::DuplicateEntry(id)) if id == "e1"));
    }

    #[test]
    fn 校验拒绝_条目摘要与引用() {
        let mut graph = base_graph();
        graph.contexts.push(Entry {
            id: "e1".to_string(),
            sha: "坏摘要".to_string(),
            text: "文本".to_string(),
            owner: "goal".to_string(),
            kind: String::new(),
        });
        assert!(matches!(graph.validate(), Err(GraphError::BadHash(id)) if id == "e1"));

        let mut graph = base_graph();
        let entry = Entry::new("e1", "goal", "note", "同一段文本");
        graph.contexts.push(entry);
        graph
            .contexts
            .push(Entry::new("e2", "goal", "note", "同一段文本"));
        assert!(
            matches!(graph.validate(), Err(GraphError::Invalid(msg)) if msg.contains("上下文哈希重复"))
        );

        let mut graph = base_graph();
        graph
            .contexts
            .push(Entry::new("e1", "ghost", "note", "文本"));
        assert!(matches!(graph.validate(), Err(GraphError::UnknownNode(id)) if id == "ghost"));

        let mut graph = base_graph();
        graph.nodes[0].agent = "ghost".to_string();
        assert!(matches!(graph.validate(), Err(GraphError::UnknownAgent(id)) if id == "ghost"));

        let mut graph = base_graph();
        graph.nodes[0].context = vec!["missing".to_string()];
        assert!(matches!(graph.validate(), Err(GraphError::UnknownEntry(id)) if id == "missing"));

        let mut graph = base_graph();
        let entry = Entry::new("e1", "goal", "note", "文本");
        graph.contexts.push(entry);
        graph.nodes[0].context = vec!["e1".to_string(), "e1".to_string()];
        assert!(
            matches!(graph.validate(), Err(GraphError::Invalid(msg)) if msg.contains("context 有重复"))
        );
    }

    #[test]
    fn 校验拒绝_needs_与边() {
        // 自依赖。
        let mut graph = base_graph();
        graph.nodes[0].needs = vec!["goal".to_string()];
        assert!(matches!(graph.validate(), Err(GraphError::Cycle(_))));

        // 重复 needs。
        let mut graph = graph_with_edge();
        graph.edges.clear();
        graph.nodes[1].needs = vec!["goal".to_string(), "goal".to_string()];
        assert!(
            matches!(graph.validate(), Err(GraphError::Invalid(msg)) if msg.contains("needs 有重复"))
        );

        // needs 引用不存在的节点。
        let mut graph = base_graph();
        graph.nodes[0].needs = vec!["ghost".to_string()];
        assert!(matches!(graph.validate(), Err(GraphError::UnknownNode(id)) if id == "ghost"));

        // 边的端点不存在。
        let mut graph = base_graph();
        graph.edges.push(Edge {
            from: "ghost".to_string(),
            to: "goal".to_string(),
            kind: EdgeKind::Joins,
        });
        assert!(matches!(graph.validate(), Err(GraphError::UnknownNode(id)) if id == "ghost"));

        let mut graph = base_graph();
        graph.edges.push(Edge {
            from: "goal".to_string(),
            to: "ghost".to_string(),
            kind: EdgeKind::Joins,
        });
        assert!(matches!(graph.validate(), Err(GraphError::UnknownNode(id)) if id == "ghost"));

        // 自环边。
        let mut graph = base_graph();
        graph.edges.push(Edge {
            from: "goal".to_string(),
            to: "goal".to_string(),
            kind: EdgeKind::Joins,
        });
        assert!(matches!(graph.validate(), Err(GraphError::Cycle(_))));

        // 重复边。
        let mut graph = graph_with_edge();
        graph.edges.push(Edge {
            from: "goal".to_string(),
            to: "t1".to_string(),
            kind: EdgeKind::Needs,
        });
        assert!(
            matches!(graph.validate(), Err(GraphError::DuplicateEdge { from, to }) if from == "goal" && to == "t1")
        );

        // 节点 needs 缺少对应边。
        let mut graph = graph_with_edge();
        graph.edges.clear();
        assert!(
            matches!(graph.validate(), Err(GraphError::Invalid(msg)) if msg.contains("needs 缺少对应边"))
        );

        // 边存在但节点 needs 没写。
        let mut graph = graph_with_edge();
        graph.nodes[1].needs.clear();
        assert!(
            matches!(graph.validate(), Err(GraphError::Invalid(msg)) if msg.contains("needs 与边不一致"))
        );

        // needs 互相依赖成环。
        let mut graph = graph_with_edge();
        let rev = graph.rev;
        graph
            .apply(
                &Actor::system(),
                rev,
                WriteOp::AddNode {
                    node: Box::new(Node {
                        id: "t2".to_string(),
                        title: String::new(),
                        agent: "planner".to_string(),
                        payload: String::new(),
                        needs: vec!["t1".to_string()],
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
        // 手工把边反向连成环（绕过写操作的成环检查）。
        graph.edges.push(Edge {
            from: "t2".to_string(),
            to: "goal".to_string(),
            kind: EdgeKind::Needs,
        });
        graph.nodes[0].needs.push("t2".to_string());
        assert!(matches!(graph.validate(), Err(GraphError::Cycle(_))));
    }

    #[test]
    fn 校验拒绝_版本与日志不变量() {
        // rev 与 seq 不一致。
        let mut graph = base_graph();
        graph.rev += 1;
        assert!(
            matches!(graph.validate(), Err(GraphError::Invalid(msg)) if msg.contains("rev") && msg.contains("seq"))
        );

        // 日志条目自身 seq != rev。
        let mut graph = base_graph();
        graph.log.push(LogEntry {
            seq: graph.seq + 1,
            rev: graph.rev + 2,
            role: Role::System,
            op: "test".to_string(),
            detail: String::new(),
        });
        assert!(
            matches!(graph.validate(), Err(GraphError::Invalid(msg)) if msg.contains("日志条目"))
        );

        // 日志序号不严格递增。
        let mut graph = base_graph();
        let last = graph.log.last().cloned().unwrap();
        graph.log.push(last);
        assert!(
            matches!(graph.validate(), Err(GraphError::Invalid(msg)) if msg.contains("严格递增"))
        );

        // 日志为空但 seq 非零。
        let mut graph = base_graph();
        graph.log.clear();
        assert!(
            matches!(graph.validate(), Err(GraphError::Invalid(msg)) if msg.contains("日志为空"))
        );

        // 最后一条日志与图版本不一致。
        let mut graph = base_graph();
        graph.log.push(LogEntry {
            seq: graph.seq + 1,
            rev: graph.rev + 1,
            role: Role::System,
            op: "test".to_string(),
            detail: String::new(),
        });
        assert!(
            matches!(graph.validate(), Err(GraphError::Invalid(msg)) if msg.contains("最后一条日志"))
        );
    }

    #[test]
    fn 已结束的图没有前沿() {
        let mut graph = base_graph();
        let rev = graph.rev;
        graph.apply(&Actor::system(), rev, WriteOp::Accept).unwrap();
        let rev = graph.rev;
        graph.apply(&Actor::system(), rev, WriteOp::Finish).unwrap();
        assert_eq!(graph.status, GraphStatus::Finished);
        assert!(graph.frontier().is_empty(), "已结束的图不应再有可启动节点");
        graph.validate().expect("结束后的图仍然合法");
        let rev = graph.rev;
        assert!(matches!(
            graph.apply(&Actor::system(), rev, WriteOp::Accept),
            Err(GraphError::AlreadyFinished)
        ));
    }
}
