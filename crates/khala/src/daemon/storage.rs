//! 图存储布局、图 id 校验与落盘。
//!
//! 布局：
//!
//! ```text
//! <graphs_dir>/<id>/graph.toml
//! <graphs_dir>/<id>/nodes/<node>.jsonl
//! <graphs_dir>/<id>/log.jsonl
//! ```
//!
//! `graph.toml` 是图的唯一真源，由 [`Graph::save`] 做唯一临时名加改名原子写入。
//! `log.jsonl` 是派生的镜像文件，每条日志一行 JSON，顺序与 `graph.log` 一致；
//! 加载与启动扫描时以 `graph.toml` 为准校验它，缺失或不一致就按 `graph.log`
//! 重写（[`sync_log_mirror`]）。节点上下文用 JSONL，人可读、可 diff。
//!
//! 单图上限常量与 id 规则都来自图核心，这里重新导出以保持既有公开 API。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::graph::{Graph, GraphError, valid_id};

use super::error::OpError;

/// 单图上下文条目数上限，重新导出图核心常量。
pub use crate::graph::MAX_CONTEXTS;
/// 图与节点 id 最大长度，重新导出图核心常量。
pub use crate::graph::MAX_ID_LEN;
/// 单图日志保留条数上限，重新导出图核心常量。
pub use crate::graph::MAX_LOG;
/// 单图节点数上限，重新导出图核心常量。
pub use crate::graph::MAX_NODES;

/// 校验图 id：它会被当作目录名，必须拒绝路径穿越和非法字符。
///
/// 规则复用 [`crate::graph::valid_id`]：非空、最多 [`MAX_ID_LEN`] 字节、只
/// 允许 ASCII 字母、数字、`.`、`_`、`-`，且不能是 `.` 或 `..`。不允许路径
/// 分隔符，所以不会穿越目录。
pub fn validate_graph_id(id: &str) -> Result<(), OpError> {
    if valid_id(id) {
        return Ok(());
    }
    if id.is_empty() {
        return Err(OpError::BadGraphId("不能为空".to_string()));
    }
    if id.len() > MAX_ID_LEN {
        return Err(OpError::BadGraphId(format!(
            "{id}（最多 {MAX_ID_LEN} 个字符）"
        )));
    }
    if id == "." || id == ".." {
        return Err(OpError::BadGraphId(format!("{id}（不能用 . 或 ..）")));
    }
    Err(OpError::BadGraphId(format!(
        "{id}（只允许字母、数字、.、_、-）"
    )))
}

/// 一张图的目录。
pub fn graph_dir(root: &Path, id: &str) -> PathBuf {
    root.join(id)
}

/// 图文档路径。
pub fn graph_path(dir: &Path) -> PathBuf {
    dir.join("graph.toml")
}

/// 节点上下文目录。
pub fn nodes_dir(dir: &Path) -> PathBuf {
    dir.join("nodes")
}

/// 日志文件路径。
pub fn log_path(dir: &Path) -> PathBuf {
    dir.join("log.jsonl")
}

/// 临时文件序号，避免并发写入互相覆盖。
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 同目录唯一临时文件路径。
fn temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let count = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".{name}.{}.{count}.tmp", std::process::id()))
}

/// 原子写文件：唯一临时名加改名；失败时清理临时文件。
async fn write_atomic(path: &Path, text: &str) -> Result<(), GraphError> {
    let temp = temp_path(path);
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

/// 把图的日志序列化成 JSONL 文本，每行一条。
fn log_jsonl(graph: &Graph) -> Result<String, GraphError> {
    let mut text = String::new();
    for entry in &graph.log {
        let line = serde_json::to_string(entry)
            .map_err(|error| GraphError::Invalid(format!("序列化日志失败：{error}")))?;
        text.push_str(&line);
        text.push('\n');
    }
    Ok(text)
}

/// 原子写入 `log.jsonl` 镜像与图文档。
///
/// 顺序：先原子写派生的 `log.jsonl`（唯一临时名），再原子写 `graph.toml`
/// （[`Graph::save`]）。`graph.toml` 是唯一真源，`log.jsonl` 只是派生镜像：
///
/// - `log.jsonl` 写失败时直接返回错误，`graph.toml` 不会改动，磁盘保持旧版本；
/// - `graph.toml` 写失败时 `log.jsonl` 可能已经领先，但下次加载/启动扫描会以
///   `graph.toml` 为准重写镜像（[`sync_log_mirror`]），不会留下半更新真源。
///
/// 调用方（执行器）在保存失败时回滚内存图，内存与磁盘不会出现半更新。
pub async fn save_graph(dir: &Path, graph: &Graph) -> Result<(), GraphError> {
    tokio::fs::create_dir_all(dir).await?;
    let log = log_jsonl(graph)?;
    write_atomic(&log_path(dir), &log).await?;
    graph.save(graph_path(dir)).await?;
    Ok(())
}

/// 以 `graph.toml` 读回的图为准，检查并重写 `log.jsonl` 派生镜像。
///
/// 镜像缺失或内容与 `graph.log` 不一致时重写，返回 `true`；已经一致返回
/// `false`。启动扫描时调用，把被改坏或过期的镜像修正回来。
pub async fn sync_log_mirror(dir: &Path, graph: &Graph) -> Result<bool, GraphError> {
    let path = log_path(dir);
    let text = log_jsonl(graph)?;
    // 按字节读，镜像被写成非 UTF-8 垃圾也要能识别并重写。
    match tokio::fs::read(&path).await {
        Ok(existing) if existing == text.as_bytes() => return Ok(false),
        _ => {}
    }
    tokio::fs::create_dir_all(dir).await?;
    write_atomic(&path, &text).await?;
    Ok(true)
}
