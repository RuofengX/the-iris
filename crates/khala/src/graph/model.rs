//! 图数据模型、校验与改图操作。
//!
//! 图是 khala 的唯一状态：目标、验收、智能体、节点、边、上下文条目、经验与
//! 日志都在一张图里，可以序列化成 TOML。图里的上下文条目用 [`Entry`] 表示，
//! 它不是对话上下文 `iris_core::Context`。
//!
//! # 写规则
//!
//! - 所有写操作走 [`Graph::apply`]，带发起者 [`Actor`] 与期望版本 `rev`。
//!   版本不符直接拒绝（[`GraphError::RevConflict`]）。
//! - 每次成功写入追加一条日志，并递增 `rev` 与 `seq`。日志最多保留最近
//!   [`MAX_LOG`] 条：达到上限后追加会丢弃最旧条目，保留条目的 `seq`/`rev`
//!   不变，`seq`/`rev` 继续递增，所以日志满不会让图变成只读。
//! - 单图规模上限在核心写入口统一检查：节点数（`add_node` 与 `revise` 的
//!   替代节点）不超过 [`MAX_NODES`]，上下文条目数（`add_context` 新建条目）
//!   不超过 [`MAX_CONTEXTS`]，超限返回 [`GraphError::LimitExceeded`]。
//! - 改图只追加：节点不删除，修订用取代标记（[`WriteOp::Supersede`] /
//!   [`WriteOp::Revise`]），旧节点标成 `superseded` 并保留。
//! - `revise` 追加替代节点，并把下游指向旧节点的 `needs` 边与 `node.needs`
//!   改指替代节点；失败或取消的节点可以这样恢复执行。有下游 `needs` 的节点
//!   不能直接 `supersede`（必须用 `revise` 给出替代）。已 `superseded` 的节点
//!   不能再修订，修订它的替代节点。
//! - 保留角色制：planner、scout、worker、deliverer、system。system 角色只用于
//!   外部 MCP 客户端与守护进程，图内智能体不能是 system（[`WriteOp::AddAgent`]
//!   与 [`Graph::validate`] 都会拒绝）。节点智能体只能改自己绑定的节点。带
//!   `agent` 的发起者以图内该智能体的角色为准，调用方填的 [`Actor::role`] 不
//!   生效；带 `agent` 的发起者永远拿不到 system 权限。
//! - 图 id 与节点 id 必须满足 [`valid_id`]（非空、最多 [`MAX_ID_LEN`] 字节、
//!   只含 `[A-Za-z0-9._-]`、不是 `.` 或 `..`），避免拼文件路径时穿越目录。
//!
//! # 版本与日志不变量
//!
//! 每次成功写入同时递增 `rev` 与 `seq`，所以 `rev == seq`。日志条目的 `seq`
//! 与 `rev` 严格递增且彼此相等；日志不为空时最后一条的 `seq`/`rev` 等于图的
//! `seq`/`rev`。`rev = seq = 0` 的初始图日志为空。滚动丢弃旧日志后这些关系
//! 仍然成立（只是第一条日志的 `seq` 不再从 1 开始）。
//!
//! # 验收与结束
//!
//! 验收简化成一个整体结论 [`Criteria`]：`text` 是标准，`passed` 是否通过。
//! 结束（[`WriteOp::Finish`]）可以由 planner、deliverer 或 system 发起，要求
//! 图静止（没有 `running` 节点）且验收通过；验收未通过时非 system 返回
//! [`GraphError::NotAccepted`]，system 角色可以越过，并在日志里记一条
//! 「system 越过验收」。交付与经验在 v1 不作为结束门槛。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use rig_core::completion::Usage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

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
}

impl fmt::Display for NodeStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 边类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeKind {
    /// 决定顺序，上游完成才解锁下游。
    Needs,
    /// 只并入输入，不阻塞；也可以用来显式引用更远的节点。
    Joins,
}

impl EdgeKind {
    /// 边类型名，与 TOML 里的写法一致。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Needs => "needs",
            Self::Joins => "joins",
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// 智能体 id，图内唯一。
    pub id: String,
    /// 角色，不能是 system。
    pub role: Role,
    /// 模型名（如 `provider/model`），具体怎么解释交给模型工厂。
    #[serde(default)]
    pub model: String,
    /// 允许使用的工具名。
    #[serde(default)]
    pub tools: Vec<String>,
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

/// 图上下文条目（不是对话上下文 `iris_core::Context`）。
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
        let digest = Sha256::digest(text.as_bytes());
        let mut out = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }
}

/// 写日志的一条记录。每次成功写入追加一条。
///
/// 日志只保留最近 [`MAX_LOG`] 条；旧条目被滚动丢弃后，保留条目的 `seq`/`rev`
/// 保持写入时的原值，不会重新编号。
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
/// 加一。两者同步递增，所以始终 `rev == seq`。`log` 只保留最近 [`MAX_LOG`] 条：
/// 超过上限时丢弃最旧条目，保留条目的 `seq`/`rev` 原值不变，最后一条日志的
/// `seq` 与 `rev` 等于图的 `seq` 与 `rev`（日志非空时）。因此 `log.len()` 不再
/// 等于 `seq`。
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
    /// 经验。v1 可选，不作为结束门槛。
    #[serde(default)]
    pub lessons: Vec<String>,
    /// 写日志。
    #[serde(default)]
    pub log: Vec<LogEntry>,
}

/// 写操作的发起者。
///
/// 外部 MCP 客户端等同 system；节点智能体用 [`Actor::agent`] 带上自己的
/// agent id，只能改绑定到自己 agent 的节点。带 agent id 时角色以图内该智能体
/// 为准，[`Actor::role`] 会被图内的角色覆盖，避免构造错角色越权；图内智能体
/// 不能是 system，带 agent 的发起者也不会被解析成 system 权限。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actor {
    /// 角色。
    pub role: Role,
    /// 节点智能体绑定的 agent id；system 为 `None`。
    pub agent: Option<String>,
}

impl Actor {
    /// 外部客户端或守护进程：system 角色。
    pub fn system() -> Self {
        Self {
            role: Role::System,
            agent: None,
        }
    }

    /// 节点智能体。
    pub fn agent(id: impl Into<String>, role: Role) -> Self {
        Self {
            role,
            agent: Some(id.into()),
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
    /// 加智能体。仅 system。
    AddAgent {
        /// 智能体。
        agent: Agent,
    },
    /// 加节点。planner 或 system。新节点必须是 pending，且不带 result/note、
    /// 用量为空；引用不存在的智能体、节点或条目会被拒绝。
    AddNode {
        /// 节点。
        node: Box<Node>,
    },
    /// 加边。planner 或 system。两种边都检查无环。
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
    /// 重跑节点：interrupted -> pending，清掉备注，等待重新调度。
    ///
    /// 启动恢复把上次退出时的 `running` 节点标成 `interrupted`；客户端决定重跑
    /// 时用这个操作把节点放回前沿。planner 或 system。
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
    },
    /// 标记失败：running -> failed。
    Fail {
        /// 节点 id。
        node: String,
        /// 失败说明。
        note: String,
        /// 累计用量。
        usage: Usage,
    },
    /// 取消节点：pending/running/interrupted -> cancelled。
    Cancel {
        /// 节点 id。
        node: String,
        /// 取消说明。
        note: String,
        /// 累计用量。
        usage: Usage,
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
    /// 追加一条经验。planner 或 system。
    Lesson {
        /// 经验文本。
        text: String,
    },
    /// 通过验收。planner、deliverer 或 system。
    Accept,
    /// 结束图：planner、deliverer 或 system 可发起。要求图静止且验收通过；
    /// 验收未通过时非 system 返回 [`GraphError::NotAccepted`]，system 可越过
    /// 验收但会记日志。
    Finish,
}

impl WriteOp {
    /// 操作名，日志与错误里用。
    pub fn name(&self) -> &'static str {
        match self {
            Self::AddAgent { .. } => "add_agent",
            Self::AddNode { .. } => "add_node",
            Self::Link { .. } => "link",
            Self::AddContext { .. } => "add_context",
            Self::Claim { .. } => "claim",
            Self::Retry { .. } => "retry",
            Self::Submit { .. } => "submit",
            Self::Fail { .. } => "fail",
            Self::Cancel { .. } => "cancel",
            Self::Supersede { .. } => "supersede",
            Self::Revise { .. } => "revise",
            Self::Lesson { .. } => "lesson",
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
    /// 超过单图规模上限（节点数或上下文条目数）。
    #[error("超过单图上限：{0}")]
    LimitExceeded(String),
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
    /// 标识不合法；只允许非空、最多 [`MAX_ID_LEN`] 字节、`[A-Za-z0-9._-]+`，
    /// 且不是 `.` 或 `..`。
    #[error("标识不合法：{0}")]
    InvalidId(String),
    /// 领取节点时依赖尚未完成（system 可以越级领取）。
    #[error("节点依赖尚未完成，不能领取：{0}")]
    NotReady(String),
    /// 读写图文件失败。
    #[error("读写图文件失败：{0}")]
    Io(#[from] std::io::Error),
    /// 解析 TOML 失败。
    #[error("读取图 TOML 失败：{0}")]
    TomlRead(#[from] toml::de::Error),
    /// 生成 TOML 失败。
    #[error("生成图 TOML 失败：{0}")]
    TomlWrite(#[from] toml::ser::Error),
}

/// 用量为空时不写进 TOML，读回时用默认值。
fn usage_is_empty(usage: &Usage) -> bool {
    !usage.is_reported()
}

/// 保存临时文件的唯一序号。
static SAVE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 图 id 与节点 id 的最大长度（字节）。
///
/// 节点 id 会拼进 `<节点 id>.jsonl` 的文件名，限制长度避免运行期文件名过长。
pub const MAX_ID_LEN: usize = 64;

/// 单图节点数上限（含已取代的历史节点）。
///
/// 在 [`Graph::apply`] 里统一检查：`add_node` 与 `revise` 追加替代节点超限时
/// 返回 [`GraphError::LimitExceeded`]。
pub const MAX_NODES: usize = 256;

/// 单图上下文条目数上限（同文去重不新增条目的不算）。
///
/// 在 [`Graph::apply`] 里统一检查：`add_context` 新建条目超限时返回
/// [`GraphError::LimitExceeded`]。
pub const MAX_CONTEXTS: usize = 512;

/// 单图日志保留条数上限（`Graph::log` 与 `log.jsonl` 的行数）。
///
/// 日志是滚动窗口：追加后超过上限就丢弃最旧条目，保留条目的 `seq`/`rev`
/// 不变，`seq`/`rev` 继续递增。因此日志达到上限不会拒绝写。
pub const MAX_LOG: usize = 2048;

/// 判断标识是否合法：非空、最多 [`MAX_ID_LEN`] 字节，只含 ASCII 字母、数字、
/// `_`、`-`、`.`，且不是 `.` 或 `..`。
///
/// 图 id 与节点 id 用它校验，避免拼文件路径时穿越目录、避免文件名过长。
pub fn valid_id(id: &str) -> bool {
    if id.is_empty() || id.len() > MAX_ID_LEN || id == "." || id == ".." {
        return false;
    }
    id.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn check_id(id: &str, what: &str) -> Result<(), GraphError> {
    if valid_id(id) {
        Ok(())
    } else {
        Err(GraphError::InvalidId(format!("{what} {id:?}")))
    }
}

impl Graph {
    /// 新建一张空图，版本与日志序号从 0 开始。
    ///
    /// 图 id 应当满足 [`valid_id`]；[`Graph::validate`] 会检查。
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
            criteria: Criteria {
                text: criteria.into(),
                passed: false,
                by: None,
            },
            agents: Vec::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
            contexts: Vec::new(),
            lessons: Vec::new(),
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
    /// `op = "interrupt"` 的日志（日志满时同样滚动）。返回改写的节点数。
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
    /// `joins` 只并入输入，不阻塞，所以不算进这里。
    pub fn frontier(&self) -> Vec<&Node> {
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

    // -- 序列化与落盘 ------------------------------------------------------

    /// 转成 TOML 文本。
    pub fn to_toml(&self) -> Result<String, GraphError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// 从 TOML 文本读回图，并校验图的一致性。
    pub fn from_toml(text: &str) -> Result<Self, GraphError> {
        let graph: Self = toml::from_str(text)?;
        graph.validate()?;
        Ok(graph)
    }

    /// 从文件读回图。
    pub async fn load(path: impl AsRef<Path>) -> Result<Self, GraphError> {
        let text = tokio::fs::read_to_string(path).await?;
        Self::from_toml(&text)
    }

    /// 原子写入文件：同目录临时文件加改名。
    pub async fn save(&self, path: impl AsRef<Path>) -> Result<(), GraphError> {
        let path = path.as_ref();
        let text = self.to_toml()?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("graph.toml");
        // 唯一临时文件名，避免并发保存互相覆盖。
        let count = SAVE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_file_name(format!(".{name}.{}.{count}.tmp", std::process::id()));
        if let Err(error) = tokio::fs::write(&temp, text).await {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(error.into());
        }
        if let Err(error) = tokio::fs::rename(&temp, path).await {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(error.into());
        }
        Ok(())
    }

    // -- 校验 --------------------------------------------------------------

    /// 校验图的一致性：id 合法、图内智能体不是 system、引用存在、无重名、
    /// 上下文摘要正确、边与 `needs` 字段一致、依赖无环，以及版本与日志满足
    /// 不变量（`rev == seq`、日志 `seq`/`rev` 严格递增且相等、最后一条日志的
    /// `seq`/`rev` 等于图的 `seq`/`rev`）。
    ///
    /// 初始图 `rev = seq = 0` 且日志为空是合法的。
    pub fn validate(&self) -> Result<(), GraphError> {
        check_id(&self.id, "图 id")?;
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
            check_id(&node.id, "节点 id")?;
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

        // 版本与日志一致性。滚动日志只影响保留哪段条目：保留条目的 seq/rev
        // 仍是写入时的原值，因此递增、彼此相等、最后一条等于图版本这些关系不变。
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
    /// 才改图，并递增 `rev`/`seq`、追加日志。任何检查失败都不改图。单图规模
    /// 上限（节点数与上下文条目数）也在这里统一检查，超限返回
    /// [`GraphError::LimitExceeded`]；日志长度是滚动上限，不会拒绝写。
    ///
    /// 发起者带 `agent` 时，先按图内该智能体的角色覆盖 [`Actor::role`]；
    /// 图内智能体不能是 system，带 agent 的发起者也不会得到 system 权限。
    ///
    /// 权限：system（不带 agent）全部允许；加节点/连边/取代/修订/经验限 planner；
    /// 验收与结束限 planner、deliverer 或 system；领取、提交、失败、取消限节点
    /// 绑定的 agent 或 system；加智能体限 system。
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

    /// 递增 `rev`/`seq`，追加一条日志并滚动到最多 [`MAX_LOG`] 条。
    ///
    /// 丢弃最旧条目时保留其余条目的 `seq`/`rev` 原值，`seq`/`rev` 继续递增。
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
        if self.log.len() > MAX_LOG {
            let excess = self.log.len() - MAX_LOG;
            self.log.drain(..excess);
        }
    }

    /// 追加一条不改变图状态的日志，用于执行器跳过外部已取消或取代的节点等。
    ///
    /// 同样检查 `rev` 与是否已结束，成功后递增 `rev`/`seq` 并追加日志（日志
    /// 满时滚动）。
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
    ///
    /// 防御性检查：即使图绕过 [`Graph::validate`] 带上了 system 智能体，绑定到
    /// 节点的发起者（`agent.is_some()`）也不会被解析成 system 权限。
    fn resolve_actor(&self, actor: &Actor) -> Result<Actor, GraphError> {
        match &actor.agent {
            Some(id) => {
                let agent = self
                    .agent(id)
                    .ok_or_else(|| GraphError::UnknownAgent(id.clone()))?;
                if agent.role == Role::System {
                    return Err(GraphError::Invalid(format!(
                        "智能体 {id} 不能使用 system 角色：节点智能体不能获得 system 权限"
                    )));
                }
                Ok(Actor {
                    role: agent.role,
                    agent: Some(id.clone()),
                })
            }
            None => Ok(actor.clone()),
        }
    }

    /// 角色与领取人检查。系统角色（只允许不带 agent 的外部发起者）全部允许；
    /// 节点智能体只能改绑定到自己 agent 的节点。
    fn authorize(&self, actor: &Actor, op: &WriteOp) -> Result<(), GraphError> {
        if actor.role == Role::System && actor.agent.is_none() {
            return Ok(());
        }
        let allowed = match op {
            WriteOp::AddAgent { .. } => false,
            WriteOp::AddNode { .. }
            | WriteOp::Link { .. }
            | WriteOp::Supersede { .. }
            | WriteOp::Revise { .. }
            | WriteOp::Lesson { .. } => actor.role == Role::Planner,
            WriteOp::Accept | WriteOp::Finish => {
                matches!(actor.role, Role::Planner | Role::Deliverer)
            }
            WriteOp::AddContext { entry } => {
                let node = self
                    .node(&entry.owner)
                    .ok_or_else(|| GraphError::UnknownNode(entry.owner.clone()))?;
                actor.role == Role::Planner || Self::bound(actor, &node.agent)
            }
            WriteOp::Claim { node }
            | WriteOp::Submit { node, .. }
            | WriteOp::Fail { node, .. }
            | WriteOp::Cancel { node, .. } => {
                let target = self
                    .node(node)
                    .ok_or_else(|| GraphError::UnknownNode(node.clone()))?;
                Self::bound(actor, &target.agent)
            }
            WriteOp::Retry { .. } => actor.role == Role::Planner,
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
                if self.nodes.len() >= MAX_NODES {
                    return Err(GraphError::LimitExceeded(format!(
                        "节点数已达上限 {MAX_NODES}"
                    )));
                }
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
                if self.contexts.len() >= MAX_CONTEXTS {
                    return Err(GraphError::LimitExceeded(format!(
                        "上下文条目数已达上限 {MAX_CONTEXTS}"
                    )));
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
            } => {
                let index = self.node_index(&node)?;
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
            WriteOp::Fail { node, note, usage } => {
                let index = self.node_index(&node)?;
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
            WriteOp::Cancel { node, note, usage } => {
                let index = self.node_index(&node)?;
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
                if self.nodes.len() >= MAX_NODES {
                    return Err(GraphError::LimitExceeded(format!(
                        "节点数已达上限 {MAX_NODES}"
                    )));
                }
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
            WriteOp::Lesson { text } => {
                if text.trim().is_empty() {
                    return Err(GraphError::Invalid("经验不能为空".to_string()));
                }
                self.lessons.push(text);
                let detail = format!("共 {} 条", self.lessons.len());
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
        check_id(&node.id, "节点 id")?;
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
        let index: HashMap<&str, usize> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(position, node)| (node.id.as_str(), position))
            .collect();
        let mut indegree = vec![0usize; self.nodes.len()];
        let mut out = vec![Vec::new(); self.nodes.len()];
        for edge in &self.edges {
            if let (Some(&from), Some(&to)) =
                (index.get(edge.from.as_str()), index.get(edge.to.as_str()))
            {
                out[from].push(to);
                indegree[to] += 1;
            }
        }
        let mut queue: VecDeque<usize> = (0..self.nodes.len())
            .filter(|&position| indegree[position] == 0)
            .collect();
        let mut visited = 0;
        while let Some(position) = queue.pop_front() {
            visited += 1;
            for &next in &out[position] {
                indegree[next] -= 1;
                if indegree[next] == 0 {
                    queue.push_back(next);
                }
            }
        }
        visited != self.nodes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn system() -> Actor {
        Actor::system()
    }

    /// 测试用临时文件路径，含 pid 与递增序号，避免并行冲突。
    fn temp_file(label: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "the-iris-graph-{label}-{}-{id}.toml",
            std::process::id()
        ))
    }

    fn agent(id: &str, role: Role) -> Agent {
        Agent {
            id: id.into(),
            role,
            model: "mock".into(),
            tools: Vec::new(),
        }
    }

    fn node(id: &str, agent: &str) -> Node {
        Node {
            id: id.into(),
            title: format!("节点{id}"),
            agent: agent.into(),
            payload: String::new(),
            needs: Vec::new(),
            context: Vec::new(),
            status: NodeStatus::Pending,
            result: None,
            note: None,
            usage: Usage::default(),
        }
    }

    fn write(graph: &mut Graph, op: WriteOp) -> Result<Applied, GraphError> {
        let rev = graph.rev;
        graph.apply(&system(), rev, op)
    }

    fn setup() -> Graph {
        let mut graph = Graph::new("g", "目标", "验收标准");
        write(
            &mut graph,
            WriteOp::AddAgent {
                agent: agent("planner", Role::Planner),
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::AddAgent {
                agent: agent("worker", Role::Worker),
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::AddNode {
                node: Box::new(node("a", "worker")),
            },
        )
        .unwrap();
        graph
    }

    #[test]
    fn toml_往返一致() {
        let mut graph = Graph::new("g1", "完成计划", "全部测试通过");
        write(
            &mut graph,
            WriteOp::AddAgent {
                agent: agent("planner", Role::Planner),
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::AddAgent {
                agent: agent("worker", Role::Worker),
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::AddNode {
                node: Box::new(node("a", "worker")),
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::AddNode {
                node: Box::new(node("b", "worker")),
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::Link {
                from: "a".into(),
                to: "b".into(),
                kind: EdgeKind::Needs,
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::AddContext {
                entry: Entry::new("e1", "b", "note", "继承的上下文"),
            },
        )
        .unwrap();
        write(&mut graph, WriteOp::Claim { node: "b".into() }).unwrap();
        let usage = Usage::new()
            .input_tokens(10)
            .output_tokens(5)
            .total_tokens(15);
        write(
            &mut graph,
            WriteOp::Submit {
                node: "b".into(),
                result: "结果".into(),
                usage,
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::Lesson {
                text: "先写测试".into(),
            },
        )
        .unwrap();
        write(&mut graph, WriteOp::Accept).unwrap();
        graph.validate().unwrap();

        let text = graph.to_toml().unwrap();
        let round = Graph::from_toml(&text).unwrap();
        assert_eq!(round, graph);
        assert_eq!(round.log.len(), graph.log.len());
        assert_eq!(round.nodes[1].usage, usage);
    }

    #[tokio::test]
    async fn 保存与加载往返() {
        let mut graph = setup();
        let usage = Usage::new().input_tokens(1).output_tokens(2);
        write(&mut graph, WriteOp::Claim { node: "a".into() }).unwrap();
        write(
            &mut graph,
            WriteOp::Submit {
                node: "a".into(),
                result: "做完".into(),
                usage,
            },
        )
        .unwrap();

        let path = temp_file("save");
        let _ = std::fs::remove_file(&path);
        graph.save(&path).await.unwrap();
        let loaded = Graph::load(&path).await.unwrap();
        assert_eq!(loaded, graph);
        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[test]
    fn 边成环被拒() {
        let mut graph = setup();
        for id in ["b", "c"] {
            write(
                &mut graph,
                WriteOp::AddNode {
                    node: Box::new(node(id, "worker")),
                },
            )
            .unwrap();
        }
        write(
            &mut graph,
            WriteOp::Link {
                from: "a".into(),
                to: "b".into(),
                kind: EdgeKind::Needs,
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::Link {
                from: "b".into(),
                to: "c".into(),
                kind: EdgeKind::Needs,
            },
        )
        .unwrap();

        let before = graph.clone();
        let rev = graph.rev;
        let error = graph
            .apply(
                &system(),
                rev,
                WriteOp::Link {
                    from: "c".into(),
                    to: "a".into(),
                    kind: EdgeKind::Needs,
                },
            )
            .unwrap_err();
        assert!(matches!(error, GraphError::Cycle(_)), "实得 {error:?}");
        assert_eq!(graph.rev, before.rev);
        assert_eq!(graph.edges, before.edges);

        // joins 边也查环。
        let error = graph
            .apply(
                &system(),
                graph.rev,
                WriteOp::Link {
                    from: "c".into(),
                    to: "a".into(),
                    kind: EdgeKind::Joins,
                },
            )
            .unwrap_err();
        assert!(matches!(error, GraphError::Cycle(_)), "实得 {error:?}");

        // 自环。
        let error = graph
            .apply(
                &system(),
                graph.rev,
                WriteOp::Link {
                    from: "a".into(),
                    to: "a".into(),
                    kind: EdgeKind::Joins,
                },
            )
            .unwrap_err();
        assert!(matches!(error, GraphError::Cycle(_)), "实得 {error:?}");
    }

    #[test]
    fn 版本冲突被拒() {
        let mut graph = setup();
        let old = graph.rev;
        let applied = graph
            .apply(
                &system(),
                old,
                WriteOp::AddNode {
                    node: Box::new(node("b", "worker")),
                },
            )
            .unwrap();
        assert_eq!(applied.rev, old + 1);
        assert_eq!(graph.seq, graph.rev);

        let nodes_before = graph.nodes.clone();
        let error = graph
            .apply(
                &system(),
                old,
                WriteOp::AddNode {
                    node: Box::new(node("c", "worker")),
                },
            )
            .unwrap_err();
        match error {
            GraphError::RevConflict { expected, actual } => {
                assert_eq!(expected, old);
                assert_eq!(actual, old + 1);
            }
            other => panic!("期望版本冲突，实得 {other:?}"),
        }
        assert_eq!(graph.nodes, nodes_before);
        assert_eq!(graph.seq, graph.rev);
        assert_eq!(graph.log.last().unwrap().seq, graph.seq);
        assert!(graph.log.len() as u64 <= graph.seq);
    }

    #[test]
    fn 上下文同文去重() {
        let mut graph = setup();
        write(
            &mut graph,
            WriteOp::AddNode {
                node: Box::new(node("b", "worker")),
            },
        )
        .unwrap();

        let first = write(
            &mut graph,
            WriteOp::AddContext {
                entry: Entry::new("e1", "a", "note", "同一段文字"),
            },
        )
        .unwrap();
        assert_eq!(first.id.as_deref(), Some("e1"));
        assert_eq!(graph.contexts.len(), 1);
        assert!(graph.node("a").unwrap().context.contains(&"e1".to_string()));

        let again = write(
            &mut graph,
            WriteOp::AddContext {
                entry: Entry::new("e2", "b", "note", "同一段文字"),
            },
        )
        .unwrap();
        assert_eq!(again.id.as_deref(), Some("e1"));
        assert_eq!(graph.contexts.len(), 1, "同文只留一条");
        assert_eq!(graph.contexts[0].owner, "a", "复用已有条目");
        assert!(graph.node("b").unwrap().context.contains(&"e1".to_string()));

        let other = write(
            &mut graph,
            WriteOp::AddContext {
                entry: Entry::new("e3", "b", "note", "另一段文字"),
            },
        )
        .unwrap();
        assert_eq!(other.id.as_deref(), Some("e3"));
        assert_eq!(graph.contexts.len(), 2);
        assert!(graph.node("b").unwrap().context.contains(&"e3".to_string()));

        let mut bad = Entry::new("e9", "a", "note", "篡改");
        bad.sha = "00".into();
        let error = write(&mut graph, WriteOp::AddContext { entry: bad }).unwrap_err();
        assert!(matches!(error, GraphError::BadHash(_)), "实得 {error:?}");
    }

    #[test]
    fn 引用必须存在() {
        let mut graph = setup();
        let error = write(
            &mut graph,
            WriteOp::AddNode {
                node: Box::new(node("b", "nobody")),
            },
        )
        .unwrap_err();
        assert!(matches!(error, GraphError::UnknownAgent(_)));

        let error = write(
            &mut graph,
            WriteOp::Link {
                from: "a".into(),
                to: "nope".into(),
                kind: EdgeKind::Needs,
            },
        )
        .unwrap_err();
        assert!(matches!(error, GraphError::UnknownNode(_)));

        let error = write(
            &mut graph,
            WriteOp::AddContext {
                entry: Entry::new("e1", "nope", "note", "x"),
            },
        )
        .unwrap_err();
        assert!(matches!(error, GraphError::UnknownNode(_)));

        // 手工改坏图再校验。
        let mut broken = graph.clone();
        broken.nodes[0].agent = "nobody".into();
        assert!(matches!(
            broken.validate(),
            Err(GraphError::UnknownAgent(_))
        ));

        let mut broken = graph.clone();
        broken.nodes[0].context.push("missing".into());
        assert!(matches!(
            broken.validate(),
            Err(GraphError::UnknownEntry(_))
        ));
    }

    #[test]
    fn 前沿与_needs_joins() {
        let mut graph = setup();
        for id in ["b", "c", "d", "e"] {
            write(
                &mut graph,
                WriteOp::AddNode {
                    node: Box::new(node(id, "worker")),
                },
            )
            .unwrap();
        }
        write(
            &mut graph,
            WriteOp::Link {
                from: "a".into(),
                to: "b".into(),
                kind: EdgeKind::Needs,
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::Link {
                from: "b".into(),
                to: "c".into(),
                kind: EdgeKind::Needs,
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::Link {
                from: "a".into(),
                to: "d".into(),
                kind: EdgeKind::Joins,
            },
        )
        .unwrap();

        write(&mut graph, WriteOp::Claim { node: "a".into() }).unwrap();
        write(
            &mut graph,
            WriteOp::Submit {
                node: "a".into(),
                result: "完成".into(),
                usage: Usage::default(),
            },
        )
        .unwrap();

        let ready: Vec<&str> = graph
            .frontier()
            .into_iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(ready, ["b", "d", "e"], "joins 不阻塞，b 需要 a 已完成");
        assert!(!ready.contains(&"c"));
        graph.validate().unwrap();
    }

    #[test]
    fn 结束门槛与_system_越过验收() {
        let mut graph = setup();
        write(&mut graph, WriteOp::Claim { node: "a".into() }).unwrap();

        // 有在飞节点时不能结束。
        let error = write(&mut graph, WriteOp::Finish).unwrap_err();
        assert!(matches!(error, GraphError::NotQuiescent), "实得 {error:?}");

        write(
            &mut graph,
            WriteOp::Cancel {
                node: "a".into(),
                note: "结束前取消".into(),
                usage: Usage::default(),
            },
        )
        .unwrap();

        // 非 system 在验收未通过时被拒，返回 NotAccepted。
        let planner = Actor::agent("planner", Role::Planner);
        let error = graph
            .apply(&planner, graph.rev, WriteOp::Finish)
            .unwrap_err();
        assert!(matches!(error, GraphError::NotAccepted), "实得 {error:?}");

        // worker 连验收通过也不能结束。
        let mut worker_graph = setup();
        worker_graph
            .apply(&planner, worker_graph.rev, WriteOp::Accept)
            .unwrap();
        let worker = Actor::agent("worker", Role::Worker);
        let error = worker_graph
            .apply(&worker, worker_graph.rev, WriteOp::Finish)
            .unwrap_err();
        assert!(matches!(error, GraphError::Denied { .. }), "实得 {error:?}");

        // 验收未通过，system 可以越过，但要记日志。
        let applied = graph.apply(&system(), graph.rev, WriteOp::Finish).unwrap();
        assert_eq!(graph.status, GraphStatus::Finished);
        assert_eq!(applied.rev, graph.rev);
        let last = graph.log.last().unwrap();
        assert_eq!(last.op, "finish");
        assert!(last.detail.contains("越过验收"), "实得 {}", last.detail);

        // 结束后不再接受写入。
        let error = graph
            .apply(
                &system(),
                graph.rev,
                WriteOp::Lesson {
                    text: "太晚了".into(),
                },
            )
            .unwrap_err();
        assert!(matches!(error, GraphError::AlreadyFinished));

        // 验收通过后 planner 可以正常结束，日志不带「越过」。
        let mut graph = setup();
        graph.apply(&planner, graph.rev, WriteOp::Accept).unwrap();
        assert!(graph.criteria.passed);
        graph.apply(&planner, graph.rev, WriteOp::Finish).unwrap();
        assert_eq!(graph.status, GraphStatus::Finished);
        let last = graph.log.last().unwrap();
        assert_eq!(last.op, "finish");
        assert!(!last.detail.contains("越过"));
        let error = graph
            .apply(&system(), graph.rev, WriteOp::Accept)
            .unwrap_err();
        assert!(matches!(error, GraphError::AlreadyFinished));

        // deliverer 验收通过后也可以结束。
        let mut graph = setup();
        write(
            &mut graph,
            WriteOp::AddAgent {
                agent: agent("deliverer", Role::Deliverer),
            },
        )
        .unwrap();
        let deliverer = Actor::agent("deliverer", Role::Deliverer);
        graph.apply(&deliverer, graph.rev, WriteOp::Accept).unwrap();
        graph.apply(&deliverer, graph.rev, WriteOp::Finish).unwrap();
        assert_eq!(graph.status, GraphStatus::Finished);
    }

    #[test]
    fn 角色过滤与领取人检查() {
        let mut graph = setup();
        write(
            &mut graph,
            WriteOp::AddNode {
                node: Box::new(node("b", "worker")),
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::AddAgent {
                agent: agent("other", Role::Worker),
            },
        )
        .unwrap();

        let planner = Actor::agent("planner", Role::Planner);
        let worker = Actor::agent("worker", Role::Worker);
        let other = Actor::agent("other", Role::Worker);

        // planner 能加节点、连边；worker 不能。
        graph
            .apply(
                &planner,
                graph.rev,
                WriteOp::Link {
                    from: "a".into(),
                    to: "b".into(),
                    kind: EdgeKind::Needs,
                },
            )
            .unwrap();
        let error = graph
            .apply(
                &worker,
                graph.rev,
                WriteOp::AddNode {
                    node: Box::new(node("c", "worker")),
                },
            )
            .unwrap_err();
        assert!(matches!(error, GraphError::Denied { .. }), "实得 {error:?}");

        // 只有节点绑定的 agent 能领取。
        let error = graph
            .apply(&other, graph.rev, WriteOp::Claim { node: "a".into() })
            .unwrap_err();
        assert!(matches!(error, GraphError::Denied { .. }), "实得 {error:?}");
        graph
            .apply(&worker, graph.rev, WriteOp::Claim { node: "a".into() })
            .unwrap();
        graph
            .apply(
                &worker,
                graph.rev,
                WriteOp::Submit {
                    node: "a".into(),
                    result: "完成".into(),
                    usage: Usage::default(),
                },
            )
            .unwrap();
        assert_eq!(graph.node("a").unwrap().status, NodeStatus::Done);

        // 外部客户端（system）可以改任何节点。
        graph
            .apply(&system(), graph.rev, WriteOp::Claim { node: "b".into() })
            .unwrap();
    }

    #[test]
    fn 修订用取代标记不删除节点() {
        let mut graph = setup();
        write(
            &mut graph,
            WriteOp::Supersede {
                node: "a".into(),
                note: "不再需要".into(),
            },
        )
        .unwrap();
        assert_eq!(graph.nodes.len(), 1, "节点不删除");
        assert_eq!(graph.node("a").unwrap().status, NodeStatus::Superseded);
        assert_eq!(graph.node("a").unwrap().note.as_deref(), Some("不再需要"));

        let mut graph = setup();
        write(
            &mut graph,
            WriteOp::Revise {
                node: "a".into(),
                replacement: Box::new(node("a2", "worker")),
            },
        )
        .unwrap();
        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(graph.node("a").unwrap().status, NodeStatus::Superseded);
        assert!(
            graph
                .node("a")
                .unwrap()
                .note
                .as_deref()
                .unwrap()
                .contains("a2")
        );
        assert_eq!(graph.node("a2").unwrap().status, NodeStatus::Pending);
        graph.validate().unwrap();

        // 在飞节点不能取代。
        let mut graph = setup();
        write(&mut graph, WriteOp::Claim { node: "a".into() }).unwrap();
        let error = write(
            &mut graph,
            WriteOp::Supersede {
                node: "a".into(),
                note: "x".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(error, GraphError::InvalidTransition { .. }));
    }

    fn add_node(graph: &mut Graph, node: Node) {
        write(
            graph,
            WriteOp::AddNode {
                node: Box::new(node),
            },
        )
        .unwrap();
    }

    fn link(graph: &mut Graph, from: &str, to: &str, kind: EdgeKind) {
        write(
            graph,
            WriteOp::Link {
                from: from.into(),
                to: to.into(),
                kind,
            },
        )
        .unwrap();
    }

    #[test]
    fn 非法标识被拒() {
        assert!(valid_id("a"));
        assert!(valid_id("node-1_2.x"));
        assert!(!valid_id(""));
        assert!(!valid_id("."));
        assert!(!valid_id(".."));
        assert!(!valid_id("../evil"));
        assert!(!valid_id("a/b"));
        assert!(!valid_id("a\\b"));
        assert!(!valid_id("a b"));
        assert!(!valid_id("节点"));

        let mut graph = Graph::new("../evil", "目标", "标准");
        assert!(matches!(graph.validate(), Err(GraphError::InvalidId(_))));
        graph.id = "g".into();
        graph.validate().unwrap();

        let mut graph = setup();
        for bad in ["", ".", "..", "../evil", "a/b", "a\\b", "a b"] {
            let error = write(
                &mut graph,
                WriteOp::AddNode {
                    node: Box::new(node(bad, "worker")),
                },
            )
            .unwrap_err();
            assert!(
                matches!(error, GraphError::InvalidId(_)),
                "{bad:?} 实得 {error:?}"
            );
        }
        let mut broken = graph.clone();
        broken.nodes.push(node("../evil", "worker"));
        assert!(matches!(broken.validate(), Err(GraphError::InvalidId(_))));
    }

    #[test]
    fn 新节点必须干净初始状态() {
        let mut graph = setup();

        let mut done = node("b", "worker");
        done.status = NodeStatus::Done;
        assert!(matches!(
            write(
                &mut graph,
                WriteOp::AddNode {
                    node: Box::new(done)
                }
            ),
            Err(GraphError::Invalid(_))
        ));

        let mut fake = node("b", "worker");
        fake.result = Some("伪造结果".into());
        assert!(matches!(
            write(
                &mut graph,
                WriteOp::AddNode {
                    node: Box::new(fake)
                }
            ),
            Err(GraphError::Invalid(_))
        ));

        let mut noted = node("b", "worker");
        noted.note = Some("备注".into());
        assert!(matches!(
            write(
                &mut graph,
                WriteOp::AddNode {
                    node: Box::new(noted)
                }
            ),
            Err(GraphError::Invalid(_))
        ));

        let mut used = node("b", "worker");
        used.usage = Usage::new().input_tokens(1);
        assert!(matches!(
            write(
                &mut graph,
                WriteOp::AddNode {
                    node: Box::new(used)
                }
            ),
            Err(GraphError::Invalid(_))
        ));

        let mut replacement = node("a2", "worker");
        replacement.status = NodeStatus::Running;
        assert!(matches!(
            write(
                &mut graph,
                WriteOp::Revise {
                    node: "a".into(),
                    replacement: Box::new(replacement),
                }
            ),
            Err(GraphError::Invalid(_))
        ));
        assert_eq!(graph.nodes.len(), 1, "失败的写入不改图");
    }

    #[test]
    fn 修订重连下游依赖并从失败恢复() {
        let mut graph = setup();
        add_node(&mut graph, node("b", "worker"));
        link(&mut graph, "a", "b", EdgeKind::Needs);

        // 先让 a 失败，再修订为 a2。
        write(&mut graph, WriteOp::Claim { node: "a".into() }).unwrap();
        write(
            &mut graph,
            WriteOp::Fail {
                node: "a".into(),
                note: "模型失败".into(),
                usage: Usage::default(),
            },
        )
        .unwrap();
        write(
            &mut graph,
            WriteOp::Revise {
                node: "a".into(),
                replacement: Box::new(node("a2", "worker")),
            },
        )
        .unwrap();
        graph.validate().unwrap();

        assert_eq!(graph.node("a").unwrap().status, NodeStatus::Superseded);
        assert_eq!(graph.node("a2").unwrap().status, NodeStatus::Pending);
        assert_eq!(graph.node("b").unwrap().needs, vec!["a2".to_string()]);
        assert!(
            !graph
                .edges
                .iter()
                .any(|edge| edge.kind == EdgeKind::Needs && edge.from == "a")
        );
        assert!(
            graph
                .edges
                .iter()
                .any(|edge| edge.kind == EdgeKind::Needs && edge.from == "a2" && edge.to == "b")
        );

        let ready: Vec<&str> = graph
            .frontier()
            .into_iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(ready, ["a2"], "b 等替代节点完成");

        write(&mut graph, WriteOp::Claim { node: "a2".into() }).unwrap();
        write(
            &mut graph,
            WriteOp::Submit {
                node: "a2".into(),
                result: "重跑成功".into(),
                usage: Usage::default(),
            },
        )
        .unwrap();
        let ready: Vec<&str> = graph
            .frontier()
            .into_iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(ready, ["b"], "a2 完成后下游 b 能运行");

        // 已 superseded 的节点不能再修订；有下游 needs 的节点不能直接 supersede。
        let error = write(
            &mut graph,
            WriteOp::Revise {
                node: "a".into(),
                replacement: Box::new(node("a3", "worker")),
            },
        )
        .unwrap_err();
        assert!(matches!(error, GraphError::InvalidTransition { .. }));

        let mut graph = setup();
        add_node(&mut graph, node("b", "worker"));
        link(&mut graph, "a", "b", EdgeKind::Needs);
        let error = write(
            &mut graph,
            WriteOp::Supersede {
                node: "a".into(),
                note: "不再需要".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");
        assert_eq!(graph.node("a").unwrap().status, NodeStatus::Pending);
    }

    #[test]
    fn 修订不能引入环或依赖旧节点() {
        let mut graph = setup();
        add_node(&mut graph, node("b", "worker"));
        link(&mut graph, "a", "b", EdgeKind::Needs);

        // 替代节点依赖旧节点。
        let mut replacement = node("a2", "worker");
        replacement.needs = vec!["a".into()];
        let error = write(
            &mut graph,
            WriteOp::Revise {
                node: "a".into(),
                replacement: Box::new(replacement),
            },
        )
        .unwrap_err();
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");

        // 替代节点依赖下游 b：重连后 a2 -> b 且 b -> a2 成环。
        let mut replacement = node("a2", "worker");
        replacement.needs = vec!["b".into()];
        let error = write(
            &mut graph,
            WriteOp::Revise {
                node: "a".into(),
                replacement: Box::new(replacement),
            },
        )
        .unwrap_err();
        assert!(matches!(error, GraphError::Cycle(_)), "实得 {error:?}");
        assert_eq!(graph.node("a").unwrap().status, NodeStatus::Pending);
        assert!(graph.node("b").unwrap().needs.contains(&"a".to_string()));
        graph.validate().unwrap();
    }

    #[test]
    fn 领取要求依赖完成() {
        let mut graph = setup();
        add_node(&mut graph, node("b", "worker"));
        link(&mut graph, "a", "b", EdgeKind::Needs);
        let worker = Actor::agent("worker", Role::Worker);

        let error = graph
            .apply(&worker, graph.rev, WriteOp::Claim { node: "b".into() })
            .unwrap_err();
        assert!(matches!(error, GraphError::NotReady(_)), "实得 {error:?}");
        assert_eq!(graph.node("b").unwrap().status, NodeStatus::Pending);

        // system 可以越级领取。
        graph
            .apply(&system(), graph.rev, WriteOp::Claim { node: "b".into() })
            .unwrap();
        assert_eq!(graph.node("b").unwrap().status, NodeStatus::Running);

        // a 完成后 worker 可以正常领取下一个节点。
        let mut graph = setup();
        add_node(&mut graph, node("b", "worker"));
        link(&mut graph, "a", "b", EdgeKind::Needs);
        graph
            .apply(&worker, graph.rev, WriteOp::Claim { node: "a".into() })
            .unwrap();
        graph
            .apply(
                &worker,
                graph.rev,
                WriteOp::Submit {
                    node: "a".into(),
                    result: "好".into(),
                    usage: Usage::default(),
                },
            )
            .unwrap();
        graph
            .apply(&worker, graph.rev, WriteOp::Claim { node: "b".into() })
            .unwrap();
        assert_eq!(graph.node("b").unwrap().status, NodeStatus::Running);
    }

    #[test]
    fn 权限按图内角色解析() {
        let mut graph = setup();

        // worker 伪造 planner 角色，仍按图内 worker 角色拒绝。
        let forged_planner = Actor {
            role: Role::Planner,
            agent: Some("worker".into()),
        };
        let error = graph
            .apply(
                &forged_planner,
                graph.rev,
                WriteOp::AddNode {
                    node: Box::new(node("b", "worker")),
                },
            )
            .unwrap_err();
        assert!(matches!(error, GraphError::Denied { .. }), "实得 {error:?}");

        // worker 伪造 system 角色，仍按图内 worker 角色拒绝结束与越权。
        let forged_system = Actor {
            role: Role::System,
            agent: Some("worker".into()),
        };
        let error = graph
            .apply(&forged_system, graph.rev, WriteOp::Finish)
            .unwrap_err();
        assert!(matches!(error, GraphError::Denied { .. }), "实得 {error:?}");

        // 图内是 planner 的 agent，调用方写 worker 角色也会被覆盖为 planner。
        let planner_agent = Actor::agent("planner", Role::Worker);
        graph
            .apply(
                &planner_agent,
                graph.rev,
                WriteOp::AddNode {
                    node: Box::new(node("b", "worker")),
                },
            )
            .unwrap();

        // 未知 agent 拒绝，不能拿未知 id 兜角色。
        let unknown = Actor::agent("nobody", Role::Planner);
        let error = graph
            .apply(&unknown, graph.rev, WriteOp::Lesson { text: "x".into() })
            .unwrap_err();
        assert!(
            matches!(error, GraphError::UnknownAgent(_)),
            "实得 {error:?}"
        );
    }

    #[test]
    fn 图内智能体不能是_system_角色() {
        // validate 拒绝含 system 智能体的图。
        let mut graph = setup();
        graph.agents.push(agent("root", Role::System));
        let error = graph.validate().unwrap_err();
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");
        assert!(error.to_string().contains("system"), "实得 {error}");

        // AddAgent 传 system 被拒，不改图。
        let mut graph = setup();
        let before = graph.clone();
        let error = write(
            &mut graph,
            WriteOp::AddAgent {
                agent: agent("root", Role::System),
            },
        )
        .unwrap_err();
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");
        assert!(error.to_string().contains("system"), "实得 {error}");
        assert_eq!(graph, before, "失败的写入不改图");

        // 绕过 validate 把节点绑到 system 智能体：新建节点也会拒绝，
        // 手动塞进图的节点也不能解析出 system 权限。
        let mut graph = setup();
        graph.agents.push(agent("root", Role::System));
        let error = write(
            &mut graph,
            WriteOp::AddNode {
                node: Box::new(node("b", "root")),
            },
        )
        .unwrap_err();
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");
        assert!(error.to_string().contains("system"), "实得 {error}");
        graph.nodes.push(node("b", "root"));
        let forged = Actor::agent("root", Role::System);
        let error = graph
            .apply(
                &forged,
                graph.rev,
                WriteOp::Lesson {
                    text: "越权".into(),
                },
            )
            .unwrap_err();
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");
        assert!(error.to_string().contains("system"), "实得 {error}");
        assert!(graph.lessons.is_empty());

        // 外部 Actor::system()（agent 为 None）保持全权。
        graph
            .apply(
                &system(),
                graph.rev,
                WriteOp::Lesson {
                    text: "外部经验".into(),
                },
            )
            .unwrap();
        assert_eq!(graph.lessons, vec!["外部经验".to_string()]);
    }

    #[test]
    fn 标识长度上限与规则() {
        let longest = "a".repeat(MAX_ID_LEN);
        assert!(valid_id(&longest));
        let too_long = "a".repeat(MAX_ID_LEN + 1);
        assert!(!valid_id(&too_long));

        let mut graph = setup();
        let error = write(
            &mut graph,
            WriteOp::AddNode {
                node: Box::new(node(&too_long, "worker")),
            },
        )
        .unwrap_err();
        assert!(matches!(error, GraphError::InvalidId(_)), "实得 {error:?}");

        let mut graph = Graph::new(&too_long, "目标", "验收");
        assert!(matches!(graph.validate(), Err(GraphError::InvalidId(_))));
        graph.id = longest;
        graph.validate().unwrap();
    }

    #[test]
    fn 校验版本与日志一致性() {
        Graph::new("g", "目标", "验收").validate().unwrap();
        let graph = setup();
        graph.validate().unwrap();

        // rev 与 seq 不一致。
        let mut bad = graph.clone();
        bad.rev += 1;
        assert!(
            matches!(bad.validate(), Err(GraphError::Invalid(_))),
            "rev 与 seq 不一致"
        );

        // 日志 seq 不严格递增。
        let mut bad = graph.clone();
        bad.log[1].seq = bad.log[0].seq;
        bad.log[1].rev = bad.log[0].seq;
        assert!(
            matches!(bad.validate(), Err(GraphError::Invalid(_))),
            "日志 seq 不是严格递增"
        );

        // 条目 seq 与 rev 不一致。
        let mut bad = graph.clone();
        bad.log[0].rev += 1;
        assert!(
            matches!(bad.validate(), Err(GraphError::Invalid(_))),
            "条目 seq/rev 不一致"
        );

        // 最后一条日志的 seq 与图 seq 不一致。
        let mut single = Graph::new("g", "目标", "验收");
        write(
            &mut single,
            WriteOp::AddAgent {
                agent: agent("planner", Role::Planner),
            },
        )
        .unwrap();
        let mut bad = single;
        bad.rev += 1;
        bad.seq += 1;
        let error = bad.validate().unwrap_err();
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");
        assert!(error.to_string().contains("最后一条"), "实得 {error}");

        // 日志为空但 seq 非零。
        let mut bad = Graph::new("g", "目标", "验收");
        bad.rev = 1;
        bad.seq = 1;
        let error = bad.validate().unwrap_err();
        assert!(matches!(error, GraphError::Invalid(_)), "实得 {error:?}");
        assert!(error.to_string().contains("日志为空"), "实得 {error}");

        // recover_interrupted 后仍满足不变量。
        let mut graph = setup();
        write(&mut graph, WriteOp::Claim { node: "a".into() }).unwrap();
        let recovered = graph.recover_interrupted("重启");
        assert_eq!(recovered, 1);
        graph.validate().unwrap();
        let last = graph.log.last().unwrap();
        assert_eq!(last.op, "interrupt");
        assert_eq!(last.seq, graph.seq);
        assert_eq!(last.rev, graph.rev);
        assert_eq!(graph.rev, graph.seq);
    }

    #[test]
    fn 单图上限在_apply_里统一检查() {
        // MAX_CONTEXTS：新建条目被拒，同文去重仍可复用已有条目。
        let mut graph = Graph {
            id: "g".into(),
            goal: "目标".into(),
            status: GraphStatus::Open,
            rev: 0,
            seq: 0,
            criteria: Default::default(),
            agents: vec![agent("worker", Role::Worker)],
            nodes: vec![node("a", "worker")],
            edges: Vec::new(),
            contexts: (0..MAX_CONTEXTS)
                .map(|i| Entry::new(format!("e{i}"), "a", "note", format!("文本 {i}")))
                .collect(),
            lessons: Vec::new(),
            log: Vec::new(),
        };
        graph.validate().unwrap();
        let before = graph.clone();
        let error = write(
            &mut graph,
            WriteOp::AddContext {
                entry: Entry::new("new", "a", "note", "新文本"),
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, GraphError::LimitExceeded(_)),
            "实得 {error:?}"
        );
        assert!(error.to_string().contains("上下文"), "实得 {error}");
        assert_eq!(graph.rev, before.rev, "超限不改图");
        let applied = write(
            &mut graph,
            WriteOp::AddContext {
                entry: Entry::new("dup", "a", "note", "文本 0"),
            },
        )
        .unwrap();
        assert_eq!(applied.id.as_deref(), Some("e0"));
        assert_eq!(graph.contexts.len(), MAX_CONTEXTS);

        // MAX_NODES：AddNode 与 Revise 替代节点被拒；既有节点的领取/提交正常。
        let mut graph = Graph {
            id: "g".into(),
            goal: "目标".into(),
            status: GraphStatus::Open,
            rev: 0,
            seq: 0,
            criteria: Default::default(),
            agents: vec![
                agent("planner", Role::Planner),
                agent("worker", Role::Worker),
            ],
            nodes: (0..MAX_NODES)
                .map(|i| node(&format!("n{i}"), "worker"))
                .collect(),
            edges: Vec::new(),
            contexts: Vec::new(),
            lessons: Vec::new(),
            log: Vec::new(),
        };
        graph.validate().unwrap();
        let error = write(
            &mut graph,
            WriteOp::AddNode {
                node: Box::new(node("extra", "worker")),
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, GraphError::LimitExceeded(_)),
            "实得 {error:?}"
        );
        assert!(error.to_string().contains("节点数"), "实得 {error}");
        let error = write(
            &mut graph,
            WriteOp::Revise {
                node: "n0".into(),
                replacement: Box::new(node("n-extra", "worker")),
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, GraphError::LimitExceeded(_)),
            "实得 {error:?}"
        );
        let worker = Actor::agent("worker", Role::Worker);
        graph
            .apply(&worker, graph.rev, WriteOp::Claim { node: "n0".into() })
            .unwrap();
        graph
            .apply(
                &worker,
                graph.rev,
                WriteOp::Submit {
                    node: "n0".into(),
                    result: "好".into(),
                    usage: Usage::default(),
                },
            )
            .unwrap();
        assert_eq!(graph.node("n0").unwrap().status, NodeStatus::Done);
        assert_eq!(graph.nodes.len(), MAX_NODES);
    }

    #[test]
    fn 日志滚动保留最新窗口且版本继续递增() {
        let mut graph = Graph::new("g", "目标", "验收");
        for i in 0..MAX_LOG {
            write(
                &mut graph,
                WriteOp::Lesson {
                    text: format!("经验 {i}"),
                },
            )
            .unwrap();
        }
        assert_eq!(graph.rev, MAX_LOG as u64);
        assert_eq!(graph.seq, MAX_LOG as u64);
        assert_eq!(graph.log.len(), MAX_LOG);
        assert_eq!(graph.log.first().unwrap().seq, 1);
        graph.validate().unwrap();

        for i in 0..3 {
            write(
                &mut graph,
                WriteOp::Lesson {
                    text: format!("滚动 {i}"),
                },
            )
            .unwrap();
        }
        assert_eq!(graph.rev, MAX_LOG as u64 + 3);
        assert_eq!(graph.seq, graph.rev);
        assert_eq!(graph.log.len(), MAX_LOG);
        assert_eq!(graph.log.first().unwrap().seq, 4, "最旧三条被丢弃");
        assert_eq!(graph.log.first().unwrap().rev, 4);
        assert_eq!(graph.log[1].seq, 5, "保留条目的 seq/rev 原值不变");
        assert_eq!(graph.log.last().unwrap().seq, MAX_LOG as u64 + 3);
        assert_eq!(graph.log.last().unwrap().rev, MAX_LOG as u64 + 3);
        graph.validate().unwrap();
    }
}
