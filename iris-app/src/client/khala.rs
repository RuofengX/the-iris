//! khala 客户端：读端点做查询，写端点做图编辑与运行控制。
//!
//! 工具名与参数以 `crates/khala/src/daemon/mcp.rs` 的 schema 为准；所有写操作
//! 经 [`KhalaOp`] 转成 `(tool, arguments)`，参数校验不通过时在发请求前报错。

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::client::mcp;
use crate::connection::Connection;
use crate::model::{GraphDetail, GraphDoc, GraphSummary, GraphTree, KhalaOp, MethodSummary};

/// 连接好的 khala 读/写端。
#[derive(Clone)]
pub struct KhalaClient {
    read: Arc<core::McpServer>,
    write: Option<Arc<core::McpServer>>,
}

impl KhalaClient {
    /// 按连接信息连 khala；一个端点都没配时返回 `None`。
    pub async fn connect(connection: &Connection) -> Result<Option<Self>, String> {
        let read = match &connection.khala_read {
            Some(endpoint) => Some(Arc::new(mcp::connect_named("khala-read", endpoint).await?)),
            None => None,
        };
        let write = match &connection.khala_write {
            Some(endpoint) => Some(Arc::new(mcp::connect_named("khala-write", endpoint).await?)),
            None => None,
        };
        if read.is_none() && write.is_none() {
            return Ok(None);
        }
        // 只配了写端点时也拿它做读（写端点包含全部读工具）。
        let read = read
            .or_else(|| write.clone())
            .expect("至少有一个 khala 端点");
        Ok(Some(Self { read, write }))
    }

    /// 是否只读（没有写端点）。
    pub fn read_only(&self) -> bool {
        self.write.is_none()
    }

    /// 列图摘要。
    pub async fn list_graphs(&self) -> Result<Vec<GraphSummary>, String> {
        let value = mcp::call_json(&self.read, "list_graphs", json!({})).await?;
        let graphs = value.get("graphs").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(graphs).map_err(|error| format!("解析图列表失败：{error}"))
    }

    /// 加载一张图的完整详情。
    pub async fn load_graph(&self, id: &str) -> Result<GraphDetail, String> {
        let graph_value = mcp::call_json(&self.read, "get_graph", json!({"graph": id})).await?;
        let graph: GraphDoc = serde_json::from_value(graph_value)
            .map_err(|error| format!("解析图 {id} 失败：{error}"))?;
        let tree_value = mcp::call_json(&self.read, "graph_tree", json!({"graph": id})).await?;
        let tree: GraphTree = serde_json::from_value(tree_value)
            .map_err(|error| format!("解析图拓扑失败：{error}"))?;
        let stats = mcp::call_json(&self.read, "graph_stats", json!({"graph": id}))
            .await
            .unwrap_or(Value::Null);
        let log = self.graph_log(id).await.unwrap_or_default();
        Ok(GraphDetail {
            graph,
            tree,
            stats,
            log,
        })
    }

    async fn graph_log(&self, id: &str) -> Result<Vec<Value>, String> {
        let value = mcp::call_json(&self.read, "graph_log", json!({"graph": id})).await?;
        Ok(value
            .get("log")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    fn writer(&self) -> Result<&Arc<core::McpServer>, String> {
        self.write.as_ref().ok_or_else(|| {
            "未连接 khala 写端点：请在设置里填写写 URL 与写凭据（或使用本地 WSL 后端）".to_string()
        })
    }

    /// 执行一个图操作（读工具走读端点，写工具走写端点）。
    pub async fn exec(&self, op: &KhalaOp) -> Result<Value, String> {
        let (tool, args) = op.tool_call()?;
        let server = match op {
            KhalaOp::SearchExperiences { .. }
            | KhalaOp::ListMethods
            | KhalaOp::GetMethod { .. } => self.read.as_ref(),
            _ => self.writer()?.as_ref(),
        };
        mcp::call_json(server, tool, args).await
    }

    /// 搜索经验（读端点）。
    pub async fn search_experiences(&self, question: &str) -> Result<Value, String> {
        let mut args = Map::new();
        let question = question.trim();
        if !question.is_empty() {
            args.insert("question".to_string(), Value::String(question.to_string()));
        }
        mcp::call_json(&self.read, "search_experiences", Value::Object(args)).await
    }

    /// 列方法模板摘要。
    pub async fn list_methods(&self) -> Result<Vec<MethodSummary>, String> {
        let value = mcp::call_json(&self.read, "list_methods", json!({})).await?;
        let methods = value.get("methods").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(methods).map_err(|error| format!("解析方法列表失败：{error}"))
    }

    /// 取方法详情。
    pub async fn get_method(&self, id: &str) -> Result<Value, String> {
        mcp::call_json(&self.read, "get_method", json!({"id": id})).await
    }
}
