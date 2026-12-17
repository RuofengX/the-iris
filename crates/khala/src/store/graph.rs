//! 运行图库：`graphs.db`。
//!
//! 每张图的元数据、智能体、节点、边、条目与日志存在同一模块的独立库里，
//! 分表存储；图文档整份保存时在一个事务里替换该图的全部行。读回时按写入
//! 顺序还原（`ord` 列）与日志序号还原。

use std::path::Path;

use rig_core::completion::Usage;
use rusqlite::params;
use tokio_rusqlite::Connection as AsyncConnection;

use super::{StoreError, bad_enum, from_json, json_text, now_secs};
use crate::graph::{
    Agent, Edge, EdgeKind, Entry, Graph, GraphStatus, LogEntry, Node, NodeStatus, Role,
};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS graphs (
    id TEXT PRIMARY KEY,
    goal TEXT NOT NULL,
    status TEXT NOT NULL,
    rev INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    attempt_seq INTEGER NOT NULL DEFAULT 0,
    criteria_text TEXT NOT NULL,
    criteria_passed INTEGER NOT NULL,
    criteria_by TEXT,
    method_id TEXT NOT NULL DEFAULT '',
    method_version TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS agents (
    graph_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    id TEXT NOT NULL,
    role TEXT NOT NULL,
    card_url TEXT NOT NULL,
    PRIMARY KEY (graph_id, id)
);
CREATE TABLE IF NOT EXISTS nodes (
    graph_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    id TEXT NOT NULL,
    title TEXT NOT NULL,
    agent TEXT NOT NULL,
    payload TEXT NOT NULL,
    needs TEXT NOT NULL,
    context TEXT NOT NULL,
    status TEXT NOT NULL,
    result TEXT,
    note TEXT,
    usage TEXT,
    attempt INTEGER NOT NULL DEFAULT 0,
    attempt_session TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (graph_id, id)
);
CREATE TABLE IF NOT EXISTS edges (
    graph_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    from_node TEXT NOT NULL,
    to_node TEXT NOT NULL,
    kind TEXT NOT NULL,
    PRIMARY KEY (graph_id, from_node, to_node)
);
CREATE TABLE IF NOT EXISTS entries (
    graph_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    id TEXT NOT NULL,
    sha TEXT NOT NULL,
    text TEXT NOT NULL,
    owner TEXT NOT NULL,
    kind TEXT NOT NULL,
    PRIMARY KEY (graph_id, id)
);
CREATE TABLE IF NOT EXISTS graph_log (
    graph_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    rev INTEGER NOT NULL,
    role TEXT NOT NULL,
    op TEXT NOT NULL,
    detail TEXT NOT NULL,
    PRIMARY KEY (graph_id, seq)
);
CREATE TABLE IF NOT EXISTS replays (
    graph_id TEXT PRIMARY KEY,
    rev INTEGER NOT NULL,
    exported_at INTEGER NOT NULL,
    record TEXT NOT NULL
);
"#;

/// 一次导出的回放记录（存于 `graphs.db` 的 `replays` 表，每图保留最近一次）。
#[derive(Debug, Clone)]
pub struct ReplayRecord {
    /// 图 id。
    pub graph_id: String,
    /// 导出时图的 `rev`。
    pub rev: u64,
    /// 导出时间（Unix 秒）。
    pub exported_at: i64,
    /// 回放记录的 JSON 文本。
    pub record: String,
}

fn role_from_str(value: &str) -> Result<Role, rusqlite::Error> {
    Role::parse(value).ok_or_else(|| bad_enum(2, format!("未知取值 {value}")))
}

fn status_from_str(value: &str) -> Result<GraphStatus, rusqlite::Error> {
    GraphStatus::parse(value).ok_or_else(|| bad_enum(2, format!("未知取值 {value}")))
}

fn node_status_from_str(value: &str) -> Result<NodeStatus, rusqlite::Error> {
    NodeStatus::parse(value).ok_or_else(|| bad_enum(8, format!("未知取值 {value}")))
}

fn edge_kind_from_str(value: &str) -> Result<EdgeKind, rusqlite::Error> {
    EdgeKind::parse(value).ok_or_else(|| bad_enum(4, format!("未知取值 {value}")))
}

/// 图谱库句柄。
#[derive(Clone)]
pub struct GraphStore {
    conn: AsyncConnection,
}

impl GraphStore {
    /// 打开或创建数据库文件并初始化表结构。
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            tokio::fs::create_dir_all(parent).await?;
        }
        let conn = AsyncConnection::open(path).await?;
        conn.call(|conn| {
            conn.execute_batch(SCHEMA)?;
            ensure_column(
                conn,
                "graphs",
                "attempt_seq",
                "attempt_seq INTEGER NOT NULL DEFAULT 0",
            )?;
            ensure_column(
                conn,
                "nodes",
                "attempt",
                "attempt INTEGER NOT NULL DEFAULT 0",
            )?;
            ensure_column(
                conn,
                "nodes",
                "attempt_session",
                "attempt_session TEXT NOT NULL DEFAULT ''",
            )?;
            Ok(())
        })
        .await?;
        Ok(Self { conn })
    }

    /// 保存（新建或整份替换）一张图。
    pub async fn save(&self, graph: &Graph) -> Result<(), StoreError> {
        let graph = graph.clone();
        self.conn
            .call(move |conn| {
                let tx = conn.transaction()?;
                let id = &graph.id;
                for table in ["agents", "nodes", "edges", "entries", "graph_log"] {
                    tx.execute(&format!("DELETE FROM {table} WHERE graph_id = ?1"), [id])?;
                }
                tx.execute(
                    "INSERT INTO graphs (id, goal, status, rev, seq, attempt_seq, criteria_text, \
                     criteria_passed, criteria_by, method_id, method_version) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
                     ON CONFLICT(id) DO UPDATE SET goal = excluded.goal, \
                     status = excluded.status, rev = excluded.rev, seq = excluded.seq, \
                     attempt_seq = excluded.attempt_seq, \
                     criteria_text = excluded.criteria_text, \
                     criteria_passed = excluded.criteria_passed, \
                     criteria_by = excluded.criteria_by, \
                     method_id = excluded.method_id, \
                     method_version = excluded.method_version",
                    params![
                        id,
                        graph.goal,
                        graph.status.as_str(),
                        graph.rev as i64,
                        graph.seq as i64,
                        graph.attempt_seq as i64,
                        graph.criteria.text,
                        graph.criteria.passed as i64,
                        graph.criteria.by,
                        graph.method_id,
                        graph.method_version,
                    ],
                )?;
                for (ord, agent) in graph.agents.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO agents (graph_id, ord, id, role, card_url) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            id,
                            ord as i64,
                            agent.id,
                            agent.role.as_str(),
                            agent.card_url
                        ],
                    )?;
                }
                for (ord, node) in graph.nodes.iter().enumerate() {
                    let needs = json_text(&node.needs)?;
                    let context = json_text(&node.context)?;
                    let usage = if node.usage.is_reported() {
                        Some(json_text(&node.usage)?)
                    } else {
                        None
                    };
                    tx.execute(
                        "INSERT INTO nodes (graph_id, ord, id, title, agent, payload, needs, \
                         context, status, result, note, usage, attempt, attempt_session) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                        params![
                            id,
                            ord as i64,
                            node.id,
                            node.title,
                            node.agent,
                            node.payload,
                            needs,
                            context,
                            node.status.as_str(),
                            node.result,
                            node.note,
                            usage,
                            node.attempt as i64,
                            node.attempt_session,
                        ],
                    )?;
                }
                for (ord, edge) in graph.edges.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO edges (graph_id, ord, from_node, to_node, kind) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![id, ord as i64, edge.from, edge.to, edge.kind.as_str()],
                    )?;
                }
                for (ord, entry) in graph.contexts.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO entries (graph_id, ord, id, sha, text, owner, kind) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            id,
                            ord as i64,
                            entry.id,
                            entry.sha,
                            entry.text,
                            entry.owner,
                            entry.kind
                        ],
                    )?;
                }
                for entry in &graph.log {
                    tx.execute(
                        "INSERT INTO graph_log (graph_id, seq, rev, role, op, detail) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            id,
                            entry.seq as i64,
                            entry.rev as i64,
                            entry.role.as_str(),
                            entry.op,
                            entry.detail,
                        ],
                    )?;
                }
                Ok(tx.commit()?)
            })
            .await?;
        Ok(())
    }

    /// 列出所有图 id，按字典序。
    pub async fn list_ids(&self) -> Result<Vec<String>, StoreError> {
        let ids = self
            .conn
            .call(|conn| {
                let mut stmt = conn.prepare("SELECT id FROM graphs ORDER BY id")?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        Ok(ids)
    }

    /// 按 id 读一张图；不存在返回 `None`。
    pub async fn load(&self, id: &str) -> Result<Option<Graph>, StoreError> {
        let id = id.to_string();
        let graph = self
            .conn
            .call(move |conn| Ok(load_graph(conn, &id)?))
            .await?;
        Ok(graph)
    }

    /// 读回全部图，按 id 字典序。
    pub async fn load_all(&self) -> Result<Vec<Graph>, StoreError> {
        let ids = self.list_ids().await?;
        let mut graphs = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(graph) = self.load(&id).await? {
                graphs.push(graph);
            }
        }
        Ok(graphs)
    }

    /// 删除一张图及其全部关联行。
    pub async fn delete(&self, id: &str) -> Result<(), StoreError> {
        let id = id.to_string();
        self.conn
            .call(move |conn| {
                let tx = conn.transaction()?;
                for table in [
                    "agents",
                    "nodes",
                    "edges",
                    "entries",
                    "graph_log",
                    "replays",
                ] {
                    tx.execute(&format!("DELETE FROM {table} WHERE graph_id = ?1"), [&id])?;
                }
                tx.execute("DELETE FROM graphs WHERE id = ?1", [&id])?;
                Ok(tx.commit()?)
            })
            .await?;
        Ok(())
    }

    /// 保存（覆盖）一张图最近一次导出的回放记录。
    pub async fn save_replay(
        &self,
        graph_id: &str,
        rev: u64,
        record: &str,
    ) -> Result<(), StoreError> {
        let graph_id = graph_id.to_string();
        let record = record.to_string();
        let exported_at = now_secs();
        self.conn
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO replays (graph_id, rev, exported_at, record) \
                     VALUES (?1, ?2, ?3, ?4) \
                     ON CONFLICT(graph_id) DO UPDATE SET rev = excluded.rev, \
                     exported_at = excluded.exported_at, record = excluded.record",
                    params![graph_id, rev as i64, exported_at, record],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// 读一张图最近一次导出的回放记录；没有导出过返回 `None`。
    pub async fn load_replay(&self, graph_id: &str) -> Result<Option<ReplayRecord>, StoreError> {
        let graph_id = graph_id.to_string();
        let record = self
            .conn
            .call(move |conn| {
                let row = conn.query_row(
                    "SELECT graph_id, rev, exported_at, record FROM replays WHERE graph_id = ?1",
                    [&graph_id],
                    |row| {
                        Ok(ReplayRecord {
                            graph_id: row.get(0)?,
                            rev: row.get::<_, i64>(1)? as u64,
                            exported_at: row.get(2)?,
                            record: row.get(3)?,
                        })
                    },
                );
                match row {
                    Ok(record) => Ok(Some(record)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(error) => Err(error.into()),
                }
            })
            .await?;
        Ok(record)
    }
}

fn ensure_column(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !columns.iter().any(|existing| existing == column) {
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {definition}"), [])?;
    }
    Ok(())
}

fn load_graph(conn: &mut rusqlite::Connection, id: &str) -> rusqlite::Result<Option<Graph>> {
    let row = conn.query_row(
        "SELECT goal, status, rev, seq, attempt_seq, criteria_text, criteria_passed, criteria_by, \
         method_id, method_version FROM graphs WHERE id = ?1",
        [id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
            ))
        },
    );
    let (
        goal,
        status,
        rev,
        seq,
        attempt_seq,
        criteria_text,
        criteria_passed,
        criteria_by,
        method_id,
        method_version,
    ) = match row {
        Ok(values) => values,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(error) => return Err(error),
    };

    let agents = {
        let mut stmt =
            conn.prepare("SELECT id, role, card_url FROM agents WHERE graph_id = ?1 ORDER BY ord")?;
        let rows = stmt.query_map([id], |row| {
            Ok(Agent {
                id: row.get(0)?,
                role: role_from_str(&row.get::<_, String>(1)?)?,
                card_url: row.get(2)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let nodes = {
        let mut stmt = conn.prepare(
            "SELECT id, title, agent, payload, needs, context, status, result, note, usage, \
             attempt, attempt_session FROM nodes WHERE graph_id = ?1 ORDER BY ord",
        )?;
        let rows = stmt.query_map([id], |row| {
            let needs: String = row.get(4)?;
            let context: String = row.get(5)?;
            let status: String = row.get(6)?;
            let usage: Option<String> = row.get(9)?;
            Ok(Node {
                id: row.get(0)?,
                title: row.get(1)?,
                agent: row.get(2)?,
                payload: row.get(3)?,
                needs: from_json(&needs)?,
                context: from_json(&context)?,
                status: node_status_from_str(&status)?,
                result: row.get(7)?,
                note: row.get(8)?,
                attempt: row.get::<_, i64>(10)? as u64,
                attempt_session: row.get(11)?,
                usage: match usage {
                    Some(text) => from_json(&text)?,
                    None => Usage::default(),
                },
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let edges = {
        let mut stmt = conn.prepare(
            "SELECT from_node, to_node, kind FROM edges WHERE graph_id = ?1 ORDER BY ord",
        )?;
        let rows = stmt.query_map([id], |row| {
            Ok(Edge {
                from: row.get(0)?,
                to: row.get(1)?,
                kind: edge_kind_from_str(&row.get::<_, String>(2)?)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let contexts = {
        let mut stmt = conn.prepare(
            "SELECT id, sha, text, owner, kind FROM entries WHERE graph_id = ?1 ORDER BY ord",
        )?;
        let rows = stmt.query_map([id], |row| {
            Ok(Entry {
                id: row.get(0)?,
                sha: row.get(1)?,
                text: row.get(2)?,
                owner: row.get(3)?,
                kind: row.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let log = {
        let mut stmt = conn.prepare(
            "SELECT seq, rev, role, op, detail FROM graph_log WHERE graph_id = ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map([id], |row| {
            Ok(LogEntry {
                seq: row.get::<_, i64>(0)? as u64,
                rev: row.get::<_, i64>(1)? as u64,
                role: role_from_str(&row.get::<_, String>(2)?)?,
                op: row.get(3)?,
                detail: row.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    Ok(Some(Graph {
        id: id.to_string(),
        goal,
        status: status_from_str(&status)?,
        rev: rev as u64,
        seq: seq as u64,
        attempt_seq: attempt_seq as u64,
        criteria: crate::graph::Criteria {
            text: criteria_text,
            passed: criteria_passed != 0,
            by: criteria_by,
        },
        agents,
        nodes,
        edges,
        contexts,
        method_id,
        method_version,
        log,
    }))
}
