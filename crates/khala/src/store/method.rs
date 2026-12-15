//! 方法图库：`methods.db`。
//!
//! 方法图是「可复用的方法模板」：意图、版本、状态、验收、标签与范围、前置条件、
//! 环境/工具要求、来源运行、使用统计，以及带契约的节点（`does`/`returns`/`check`/
//! `op`/`resolve_when`）与边。它与运行图分开存放、分开建表，不把一次运行的
//! 运行态污染模板。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_rusqlite::Connection as AsyncConnection;

use super::StoreError;
use super::experience::Scope;
use crate::graph::{EdgeKind, Role};
use crate::util::random_hex;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS methods (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    intent TEXT NOT NULL,
    version TEXT NOT NULL,
    status TEXT NOT NULL,
    criteria TEXT NOT NULL,
    tags TEXT NOT NULL,
    scope TEXT NOT NULL,
    preconditions TEXT NOT NULL,
    resolve_when TEXT NOT NULL,
    tools TEXT NOT NULL,
    env TEXT NOT NULL,
    source_runs TEXT NOT NULL,
    uses INTEGER NOT NULL,
    success_rate REAL NOT NULL,
    avg_cost REAL NOT NULL,
    last_used INTEGER,
    signature TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS method_nodes (
    method_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    id TEXT NOT NULL,
    title TEXT NOT NULL,
    role TEXT NOT NULL,
    agent TEXT NOT NULL,
    does TEXT NOT NULL,
    returns TEXT NOT NULL,
    check_text TEXT NOT NULL,
    op TEXT NOT NULL,
    resolve_when TEXT NOT NULL,
    needs TEXT NOT NULL,
    context TEXT NOT NULL,
    PRIMARY KEY (method_id, id)
);
CREATE TABLE IF NOT EXISTS method_edges (
    method_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    from_node TEXT NOT NULL,
    to_node TEXT NOT NULL,
    kind TEXT NOT NULL,
    PRIMARY KEY (method_id, from_node, to_node)
);
"#;

/// 方法图状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MethodStatus {
    /// 草稿。
    #[default]
    Draft,
    /// 可用。
    Active,
    /// 已退役。
    Retired,
    /// 被新版本取代。
    Superseded,
}

impl MethodStatus {
    /// 状态名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Active => "active",
            Self::Retired => "retired",
            Self::Superseded => "superseded",
        }
    }

    /// 从字符串解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "draft" => Some(Self::Draft),
            "active" => Some(Self::Active),
            "retired" => Some(Self::Retired),
            "superseded" => Some(Self::Superseded),
            _ => None,
        }
    }
}

/// 方法节点：带契约的可复用步骤。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MethodNode {
    /// 节点 id。
    pub id: String,
    /// 标题。
    pub title: String,
    /// 角色。
    pub role: Role,
    /// 建议的智能体引用（如卡片 URL 或智能体名）；可空。
    pub agent: String,
    /// 这个节点做什么。
    pub does: String,
    /// 返回什么。
    pub returns: String,
    /// 如何检查完成。
    pub check: String,
    /// 操作类型（如 generate/merge/verify）。
    pub op: String,
    /// 未决时何时能解决。
    pub resolve_when: String,
    /// 阻塞依赖的节点 id。
    pub needs: Vec<String>,
    /// 引用的上下文条目 id。
    pub context: Vec<String>,
}

impl Default for MethodNode {
    fn default() -> Self {
        Self {
            id: String::new(),
            title: String::new(),
            role: Role::Worker,
            agent: String::new(),
            does: String::new(),
            returns: String::new(),
            check: String::new(),
            op: String::new(),
            resolve_when: String::new(),
            needs: Vec::new(),
            context: Vec::new(),
        }
    }
}

/// 方法边。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MethodEdge {
    /// 上游节点 id。
    pub from: String,
    /// 下游节点 id。
    pub to: String,
    /// 边类型。
    pub kind: EdgeKind,
}

/// 一张方法图。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Method {
    /// 方法 id。
    pub id: String,
    /// 名称。
    pub name: String,
    /// 意图/目标。
    pub intent: String,
    /// 版本。
    pub version: String,
    /// 状态。
    pub status: MethodStatus,
    /// 验收标准。
    pub criteria: String,
    /// 标签。
    pub tags: Vec<String>,
    /// 适用范围。
    pub scope: Scope,
    /// 前置条件。
    pub preconditions: String,
    /// 未决时的解决条件。
    pub resolve_when: String,
    /// 工具要求。
    pub tools: Vec<String>,
    /// 环境要求。
    pub env: Vec<String>,
    /// 来源运行（图 id）。
    pub source_runs: Vec<String>,
    /// 使用次数。
    pub uses: u64,
    /// 历史成功率。
    pub success_rate: f64,
    /// 历史平均成本。
    pub avg_cost: f64,
    /// 最近使用时间（Unix 秒）。
    pub last_used: Option<i64>,
    /// 内容签名（合约内容的 SHA-256）。
    pub signature: String,
    /// 节点。
    pub nodes: Vec<MethodNode>,
    /// 边。
    pub edges: Vec<MethodEdge>,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 更新时间（Unix 秒）。
    pub updated_at: i64,
}

impl Default for Method {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            intent: String::new(),
            version: "1".to_string(),
            status: MethodStatus::Draft,
            criteria: String::new(),
            tags: Vec::new(),
            scope: Scope::default(),
            preconditions: String::new(),
            resolve_when: String::new(),
            tools: Vec::new(),
            env: Vec::new(),
            source_runs: Vec::new(),
            uses: 0,
            success_rate: 0.0,
            avg_cost: 0.0,
            last_used: None,
            signature: String::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
            created_at: 0,
            updated_at: 0,
        }
    }
}

/// 创建方法图的输入。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MethodInput {
    /// 可选 id；为空时自动生成。
    pub id: String,
    /// 名称。
    pub name: String,
    /// 意图/目标。
    pub intent: String,
    /// 版本。
    pub version: String,
    /// 验收标准。
    pub criteria: String,
    /// 标签。
    pub tags: Vec<String>,
    /// 适用范围。
    pub scope: Scope,
    /// 前置条件。
    pub preconditions: String,
    /// 未决时的解决条件。
    pub resolve_when: String,
    /// 工具要求。
    pub tools: Vec<String>,
    /// 环境要求。
    pub env: Vec<String>,
    /// 来源运行。
    pub source_runs: Vec<String>,
}

/// 方法查询条件。
#[derive(Debug, Clone, Default)]
pub struct MethodQuery {
    /// 关键词，匹配名称/意图/标签/节点契约。
    pub query: String,
    /// 必须包含的标签。
    pub tags: Vec<String>,
    /// 节点 op 过滤。
    pub op: String,
    /// 状态过滤。
    pub status: Option<MethodStatus>,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn json_text<T: Serialize>(value: &T) -> Result<String, rusqlite::Error> {
    serde_json::to_string(value)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn from_json<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, rusqlite::Error> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn role_from_str(value: &str) -> Result<Role, rusqlite::Error> {
    match value {
        "planner" => Ok(Role::Planner),
        "scout" => Ok(Role::Scout),
        "worker" => Ok(Role::Worker),
        "deliverer" => Ok(Role::Deliverer),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            2,
            rusqlite::types::Type::Text,
            format!("未知角色 {other}").into(),
        )),
    }
}

fn edge_kind_from_str(value: &str) -> Result<EdgeKind, rusqlite::Error> {
    match value {
        "needs" => Ok(EdgeKind::Needs),
        "joins" => Ok(EdgeKind::Joins),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            2,
            rusqlite::types::Type::Text,
            format!("未知边类型 {other}").into(),
        )),
    }
}

/// 计算方法内容签名：合约字段的稳定 JSON 的 SHA-256。
fn compute_signature(method: &Method) -> String {
    #[derive(Serialize)]
    struct Body<'a> {
        name: &'a str,
        intent: &'a str,
        version: &'a str,
        criteria: &'a str,
        tags: &'a [String],
        scope: &'a Scope,
        preconditions: &'a str,
        resolve_when: &'a str,
        tools: &'a [String],
        env: &'a [String],
        nodes: &'a [MethodNode],
        edges: &'a [MethodEdge],
    }
    let body = Body {
        name: &method.name,
        intent: &method.intent,
        version: &method.version,
        criteria: &method.criteria,
        tags: &method.tags,
        scope: &method.scope,
        preconditions: &method.preconditions,
        resolve_when: &method.resolve_when,
        tools: &method.tools,
        env: &method.env,
        nodes: &method.nodes,
        edges: &method.edges,
    };
    let bytes = serde_json::to_vec(&body).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn load_method_nodes(
    conn: &rusqlite::Connection,
    method_id: &str,
) -> rusqlite::Result<Vec<MethodNode>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, role, agent, does, returns, check_text, op, resolve_when, needs, context \
         FROM method_nodes WHERE method_id = ?1 ORDER BY ord",
    )?;
    let rows = stmt.query_map([method_id], |row| {
        let role: String = row.get(2)?;
        let needs: String = row.get(9)?;
        let context: String = row.get(10)?;
        Ok(MethodNode {
            id: row.get(0)?,
            title: row.get(1)?,
            role: role_from_str(&role)?,
            agent: row.get(3)?,
            does: row.get(4)?,
            returns: row.get(5)?,
            check: row.get(6)?,
            op: row.get(7)?,
            resolve_when: row.get(8)?,
            needs: from_json(&needs)?,
            context: from_json(&context)?,
        })
    })?;
    rows.collect()
}

fn load_method_edges(
    conn: &rusqlite::Connection,
    method_id: &str,
) -> rusqlite::Result<Vec<MethodEdge>> {
    let mut stmt = conn.prepare(
        "SELECT from_node, to_node, kind FROM method_edges WHERE method_id = ?1 ORDER BY ord",
    )?;
    let rows = stmt.query_map([method_id], |row| {
        Ok(MethodEdge {
            from: row.get(0)?,
            to: row.get(1)?,
            kind: edge_kind_from_str(&row.get::<_, String>(2)?)?,
        })
    })?;
    rows.collect()
}

const METHOD_COLUMNS: &str = "id, name, intent, version, status, criteria, tags, scope, \
    preconditions, resolve_when, tools, env, source_runs, uses, success_rate, avg_cost, \
    last_used, signature, created_at, updated_at";

fn load_method(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Option<Method>> {
    let row = conn.query_row(
        &format!("SELECT {METHOD_COLUMNS} FROM methods WHERE id = ?1"),
        [id],
        |row| {
            let status: String = row.get(4)?;
            let tags: String = row.get(6)?;
            let scope: String = row.get(7)?;
            let tools: String = row.get(10)?;
            let env: String = row.get(11)?;
            let source_runs: String = row.get(12)?;
            Ok(Method {
                id: row.get(0)?,
                name: row.get(1)?,
                intent: row.get(2)?,
                version: row.get(3)?,
                status: MethodStatus::parse(&status).unwrap_or_default(),
                criteria: row.get(5)?,
                tags: from_json(&tags)?,
                scope: from_json(&scope)?,
                preconditions: row.get(8)?,
                resolve_when: row.get(9)?,
                tools: from_json(&tools)?,
                env: from_json(&env)?,
                source_runs: from_json(&source_runs)?,
                uses: row.get::<_, i64>(13)? as u64,
                success_rate: row.get(14)?,
                avg_cost: row.get(15)?,
                last_used: row.get(16)?,
                signature: row.get(17)?,
                created_at: row.get(18)?,
                updated_at: row.get(19)?,
                nodes: Vec::new(),
                edges: Vec::new(),
            })
        },
    );
    let mut method = match row {
        Ok(method) => method,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(error) => return Err(error),
    };
    method.nodes = load_method_nodes(conn, id)?;
    method.edges = load_method_edges(conn, id)?;
    Ok(Some(method))
}

fn save_method(conn: &mut rusqlite::Connection, method: &Method) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM method_nodes WHERE method_id = ?1",
        [&method.id],
    )?;
    tx.execute(
        "DELETE FROM method_edges WHERE method_id = ?1",
        [&method.id],
    )?;
    tx.execute(
        "INSERT INTO methods (id, name, intent, version, status, criteria, tags, scope, \
         preconditions, resolve_when, tools, env, source_runs, uses, success_rate, avg_cost, \
         last_used, signature, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, \
         ?17, ?18, ?19, ?20) \
         ON CONFLICT(id) DO UPDATE SET name = excluded.name, intent = excluded.intent, \
         version = excluded.version, status = excluded.status, criteria = excluded.criteria, \
         tags = excluded.tags, scope = excluded.scope, preconditions = excluded.preconditions, \
         resolve_when = excluded.resolve_when, tools = excluded.tools, env = excluded.env, \
         source_runs = excluded.source_runs, uses = excluded.uses, \
         success_rate = excluded.success_rate, avg_cost = excluded.avg_cost, \
         last_used = excluded.last_used, signature = excluded.signature, \
         created_at = excluded.created_at, updated_at = excluded.updated_at",
        params![
            method.id,
            method.name,
            method.intent,
            method.version,
            method.status.as_str(),
            method.criteria,
            json_text(&method.tags)?,
            json_text(&method.scope)?,
            method.preconditions,
            method.resolve_when,
            json_text(&method.tools)?,
            json_text(&method.env)?,
            json_text(&method.source_runs)?,
            method.uses as i64,
            method.success_rate,
            method.avg_cost,
            method.last_used,
            method.signature,
            method.created_at,
            method.updated_at,
        ],
    )?;
    for (ord, node) in method.nodes.iter().enumerate() {
        tx.execute(
            "INSERT INTO method_nodes (method_id, ord, id, title, role, agent, does, \
             returns, check_text, op, resolve_when, needs, context) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                method.id,
                ord as i64,
                node.id,
                node.title,
                node.role.as_str(),
                node.agent,
                node.does,
                node.returns,
                node.check,
                node.op,
                node.resolve_when,
                json_text(&node.needs)?,
                json_text(&node.context)?,
            ],
        )?;
    }
    for (ord, edge) in method.edges.iter().enumerate() {
        tx.execute(
            "INSERT INTO method_edges (method_id, ord, from_node, to_node, kind) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                method.id,
                ord as i64,
                edge.from,
                edge.to,
                edge.kind.as_str()
            ],
        )?;
    }
    tx.commit()
}

/// 检测方法图是否有环。
fn has_cycle(method: &Method) -> bool {
    let index: HashMap<&str, usize> = method
        .nodes
        .iter()
        .enumerate()
        .map(|(position, node)| (node.id.as_str(), position))
        .collect();
    let mut indegree = vec![0usize; method.nodes.len()];
    let mut out: Vec<Vec<usize>> = vec![Vec::new(); method.nodes.len()];
    for edge in &method.edges {
        if let (Some(&from), Some(&to)) =
            (index.get(edge.from.as_str()), index.get(edge.to.as_str()))
        {
            out[from].push(to);
            indegree[to] += 1;
        }
    }
    let mut stack: Vec<usize> = (0..method.nodes.len())
        .filter(|&position| indegree[position] == 0)
        .collect();
    let mut visited = 0;
    while let Some(position) = stack.pop() {
        visited += 1;
        for &next in &out[position] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                stack.push(next);
            }
        }
    }
    visited != method.nodes.len()
}

/// 方法库句柄。
#[derive(Clone)]
pub struct MethodStore {
    conn: AsyncConnection,
}

impl MethodStore {
    /// 打开或创建方法数据库。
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
            Ok(())
        })
        .await?;
        Ok(Self { conn })
    }

    /// 创建一个方法图模板。
    pub async fn create(&self, input: MethodInput) -> Result<Method, StoreError> {
        let name = input.name.trim().to_string();
        if name.is_empty() {
            return Err(StoreError::Data("name 不能为空".to_string()));
        }
        let mut id = input.id.trim().to_string();
        if id.is_empty() {
            id = format!("method_{}", random_hex(8));
        } else if !crate::graph::valid_id(&id) {
            return Err(StoreError::Data(format!("方法 id 不合法：{id}")));
        }
        let now = now_secs();
        let mut method = Method {
            id,
            name,
            intent: input.intent.trim().to_string(),
            version: if input.version.trim().is_empty() {
                "1".to_string()
            } else {
                input.version.trim().to_string()
            },
            status: MethodStatus::Draft,
            criteria: input.criteria.trim().to_string(),
            tags: input.tags,
            scope: input.scope,
            preconditions: input.preconditions.trim().to_string(),
            resolve_when: input.resolve_when.trim().to_string(),
            tools: input.tools,
            env: input.env,
            source_runs: input.source_runs,
            uses: 0,
            success_rate: 0.0,
            avg_cost: 0.0,
            last_used: None,
            signature: String::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        method.signature = compute_signature(&method);
        let to_save = method.clone();
        let method_id = method.id.clone();
        let inserted = self
            .conn
            .call(move |conn| {
                let exists: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM methods WHERE id = ?1",
                    [&to_save.id],
                    |row| row.get(0),
                )?;
                if exists > 0 {
                    return Ok(false);
                }
                save_method(conn, &to_save)?;
                Ok(true)
            })
            .await?;
        if !inserted {
            return Err(StoreError::Data(format!("方法 id 已存在：{method_id}")));
        }
        Ok(method)
    }

    /// 读一个方法。
    pub async fn get(&self, id: &str) -> Result<Option<Method>, StoreError> {
        let id = id.to_string();
        let method = self
            .conn
            .call(move |conn| Ok(load_method(conn, &id)?))
            .await?;
        Ok(method)
    }

    /// 列出全部方法。
    pub async fn list(&self) -> Result<Vec<Method>, StoreError> {
        let ids = self
            .conn
            .call(|conn| {
                let mut stmt = conn.prepare("SELECT id FROM methods ORDER BY id")?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        let mut methods = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(method) = self.get(&id).await? {
                methods.push(method);
            }
        }
        Ok(methods)
    }

    /// 按关键词、标签、节点 op 与状态检索方法。
    pub async fn search(&self, query: MethodQuery) -> Result<Vec<Method>, StoreError> {
        let methods = self.list().await?;
        let needle = query.query.trim().to_lowercase();
        Ok(methods
            .into_iter()
            .filter(|method| {
                query.status.is_none_or(|status| method.status == status)
                    && query.tags.iter().all(|tag| {
                        method
                            .tags
                            .iter()
                            .any(|existing| existing.eq_ignore_ascii_case(tag.trim()))
                    })
                    && (query.op.trim().is_empty()
                        || method
                            .nodes
                            .iter()
                            .any(|node| node.op.eq_ignore_ascii_case(query.op.trim())))
                    && (needle.is_empty()
                        || method.name.to_lowercase().contains(&needle)
                        || method.intent.to_lowercase().contains(&needle)
                        || method
                            .tags
                            .iter()
                            .any(|tag| tag.to_lowercase().contains(&needle))
                        || method
                            .nodes
                            .iter()
                            .any(|node| node.does.to_lowercase().contains(&needle)))
            })
            .collect())
    }

    /// 给方法图加一个节点。
    pub async fn add_node(&self, method_id: &str, node: MethodNode) -> Result<Method, StoreError> {
        let method_id = method_id.to_string();
        let lookup = method_id.clone();
        let updated = self
            .conn
            .call(move |conn| {
                let Some(mut method) = load_method(conn, &lookup)? else {
                    return Ok(None);
                };
                if node.id.trim().is_empty() {
                    return Ok(None);
                }
                if method.nodes.iter().any(|existing| existing.id == node.id) {
                    return Ok(None);
                }
                let node_ids: HashSet<String> =
                    method.nodes.iter().map(|node| node.id.clone()).collect();
                if node.needs.iter().any(|need| !node_ids.contains(need)) {
                    return Ok(None);
                }
                for need in &node.needs {
                    method.edges.push(MethodEdge {
                        from: need.clone(),
                        to: node.id.clone(),
                        kind: EdgeKind::Needs,
                    });
                }
                method.nodes.push(node);
                if has_cycle(&method) {
                    return Ok(None);
                }
                method.updated_at = now_secs();
                method.signature = compute_signature(&method);
                save_method(conn, &method)?;
                Ok(Some(method))
            })
            .await?;
        updated.ok_or_else(|| {
            StoreError::Data(format!(
                "无法给方法 {method_id} 加节点（不存在、重名、依赖缺失或成环）"
            ))
        })
    }

    /// 给方法图加一条边。
    pub async fn link(
        &self,
        method_id: &str,
        from: &str,
        to: &str,
        kind: EdgeKind,
    ) -> Result<Method, StoreError> {
        let method_id = method_id.to_string();
        let lookup = method_id.clone();
        let from = from.to_string();
        let to = to.to_string();
        let updated = self
            .conn
            .call(move |conn| {
                let Some(mut method) = load_method(conn, &lookup)? else {
                    return Ok(None);
                };
                if !method.nodes.iter().any(|node| node.id == from)
                    || !method.nodes.iter().any(|node| node.id == to)
                {
                    return Ok(None);
                }
                if method
                    .edges
                    .iter()
                    .any(|edge| edge.from == from && edge.to == to)
                {
                    return Ok(None);
                }
                method.edges.push(MethodEdge {
                    from: from.clone(),
                    to: to.clone(),
                    kind,
                });
                if has_cycle(&method) {
                    return Ok(None);
                }
                if kind == EdgeKind::Needs
                    && let Some(node) = method.nodes.iter_mut().find(|node| node.id == to)
                    && !node.needs.contains(&from)
                {
                    node.needs.push(from);
                }
                method.updated_at = now_secs();
                method.signature = compute_signature(&method);
                save_method(conn, &method)?;
                Ok(Some(method))
            })
            .await?;
        updated.ok_or_else(|| {
            StoreError::Data(format!("无法给方法 {method_id} 加边（不存在、重名或成环）"))
        })
    }

    /// 更新方法状态。
    pub async fn set_status(
        &self,
        method_id: &str,
        status: MethodStatus,
    ) -> Result<Method, StoreError> {
        let method_id = method_id.to_string();
        let lookup = method_id.clone();
        let updated = self
            .conn
            .call(move |conn| {
                let Some(mut method) = load_method(conn, &lookup)? else {
                    return Ok(None);
                };
                method.status = status;
                method.updated_at = now_secs();
                save_method(conn, &method)?;
                Ok(Some(method))
            })
            .await?;
        updated.ok_or_else(|| StoreError::NotFound(format!("方法 {method_id}")))
    }
}
