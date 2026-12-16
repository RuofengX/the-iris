//! khala 工具层与启动层错误。
//!
//! 工具错误用错误码给程序判断、文本给人读；MCP 层把它们放进工具结果
//! （`CallToolResult::error`）而不是 JSON-RPC 协议错误。

use serde_json::{Value, json};
use thiserror::Error;

use crate::graph::GraphError;
use crate::store::StoreError;

/// 启动与扫描阶段的错误。
#[derive(Debug, Error)]
pub enum AppError {
    /// 打开或扫描存储失败。
    #[error("打开存储失败：{0}")]
    Store(#[from] StoreError),
    /// 图数据不合法。
    #[error("图数据不合法：{0}")]
    InvalidGraph(String),
}

/// MCP 工具层错误。
#[derive(Debug, Error)]
pub enum OpError {
    /// 图操作本身的错误。
    #[error("{0}")]
    Graph(#[from] GraphError),
    /// 存储层错误。
    #[error("存储失败：{0}")]
    Store(String),
    /// 单图规模超限。
    #[error("{0}")]
    LimitExceeded(String),
    /// 图不存在。
    #[error("图不存在：{0}")]
    GraphNotFound(String),
    /// 图 id 已存在。
    #[error("图已存在：{0}")]
    GraphExists(String),
    /// 对象不存在。
    #[error("不存在：{0}")]
    NotFound(String),
    /// 图 id 不合法。
    #[error("图 id 不合法：{0}")]
    BadGraphId(String),
    /// 未知操作。
    #[error("未知操作：{0}")]
    UnknownOp(String),
    /// 未知工具。
    #[error("未知工具：{0}")]
    UnknownTool(String),
    /// 参数不合法。
    #[error("参数不合法：{0}")]
    BadArgs(String),
    /// 节点作用域凭据失效或越权。
    #[error("节点作用域凭据无效：{0}")]
    AttemptInvalid(String),
    /// 图正在忙，例如正在 run 时调 step。
    #[error("{0}")]
    Busy(String),
    /// 图已暂停。
    #[error("{0}")]
    Paused(String),
    /// 图会话已关闭或通道断开。
    #[error("图会话不可用：{0}")]
    Closed(String),
}

impl From<StoreError> for OpError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound(message) => Self::NotFound(message),
            StoreError::Data(message) => Self::BadArgs(message),
            other => Self::Store(other.to_string()),
        }
    }
}

impl OpError {
    /// 错误码，写进工具结果文本供程序判断。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Graph(error) => match error {
                GraphError::RevConflict { .. } => "rev_conflict",
                GraphError::AlreadyFinished => "already_finished",
                GraphError::UnknownNode(_) => "unknown_node",
                GraphError::UnknownEntry(_) => "unknown_entry",
                GraphError::UnknownAgent(_) => "unknown_agent",
                GraphError::DuplicateNode(_) => "duplicate_node",
                GraphError::DuplicateAgent(_) => "duplicate_agent",
                GraphError::DuplicateEntry(_) => "duplicate_entry",
                GraphError::LimitExceeded(_) => "limit_exceeded",
                GraphError::DuplicateEdge { .. } => "duplicate_edge",
                GraphError::Cycle(_) => "cycle",
                GraphError::InvalidTransition { .. } => "invalid_transition",
                GraphError::AttemptMismatch { .. } => "attempt_invalid",
                GraphError::Denied { .. } => "denied",
                GraphError::NotQuiescent => "not_quiescent",
                GraphError::NotAccepted => "not_accepted",
                GraphError::NotReady(_) => "not_ready",
                GraphError::InvalidId(_) => "invalid_id",
                GraphError::AlreadyAccepted => "already_accepted",
                GraphError::BadHash(_) => "bad_hash",
                GraphError::Invalid(_) => "invalid",
                GraphError::Store(_) => "store",
            },
            Self::Store(_) => "store",
            Self::LimitExceeded(_) => "limit_exceeded",
            Self::GraphNotFound(_) => "graph_not_found",
            Self::GraphExists(_) => "graph_exists",
            Self::NotFound(_) => "not_found",
            Self::BadGraphId(_) => "bad_graph_id",
            Self::UnknownOp(_) => "unknown_op",
            Self::UnknownTool(_) => "unknown_tool",
            Self::BadArgs(_) => "bad_args",
            Self::AttemptInvalid(_) => "attempt_invalid",
            Self::Busy(_) => "busy",
            Self::Paused(_) => "paused",
            Self::Closed(_) => "graph_closed",
        }
    }

    /// 版本冲突时图当前的 `rev`，方便客户端带着最新版本重试。
    pub fn current_rev(&self) -> Option<u64> {
        match self {
            Self::Graph(GraphError::RevConflict { actual, .. }) => Some(*actual),
            _ => None,
        }
    }

    /// 工具结果的错误 JSON：`error` 是错误码，`message` 是文本，版本冲突
    /// 另带当前 `rev`。
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "error": self.code(),
            "message": self.to_string(),
        });
        if let Some(rev) = self.current_rev() {
            value["rev"] = json!(rev);
        }
        value
    }
}
