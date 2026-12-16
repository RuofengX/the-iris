//! 经验库：`experiences.db`。
//!
//! 经验是「问题 → 答案 + 证据 + 适用条件」。字段对齐方法论模型的建议：
//! `question` 是检索键，`answer` 是结论，`evidence` 是证据列表，`scope` 是
//! 适用范围（`os`/`runtime`/`tool`/`version`/`note`），`tags` 是标签，
//! `confidence` 是置信度，`kind` 区分 `experience` 与 `rumor`（无证据降级），
//! `status` 区分 `active`/`disputed`/`stale`，`ttl_days` 是有效期，
//! `corroboration_count`/`refutation_count` 由追加式验证累加。
//!
//! 检索用 FTS5（自带 trigram 不适用时的 CJK bigram 展开，索引与查询同一套展开
//! 规则），再按相关性、置信度、时效与反驳数评分排序。

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_rusqlite::Connection as AsyncConnection;

use super::StoreError;
use crate::util::random_hex;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS experiences (
    id TEXT PRIMARY KEY,
    question TEXT NOT NULL,
    answer TEXT NOT NULL,
    evidence TEXT NOT NULL,
    scope TEXT NOT NULL,
    tags TEXT NOT NULL,
    confidence REAL NOT NULL,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    author TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    verified_at INTEGER,
    ttl_days INTEGER NOT NULL,
    corroboration_count INTEGER NOT NULL,
    refutation_count INTEGER NOT NULL,
    retrieval_count INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS experience_verifications (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    experience_id TEXT NOT NULL,
    verdict TEXT NOT NULL,
    note TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS experience_links (
    from_id TEXT NOT NULL,
    to_id TEXT NOT NULL,
    relation TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (from_id, to_id, relation)
);
CREATE VIRTUAL TABLE IF NOT EXISTS experiences_fts USING fts5(
    question,
    answer,
    tags,
    id UNINDEXED
);
"#;

/// 适用范围；空字段表示不限定。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Scope {
    /// 操作系统或发行版。
    pub os: String,
    /// 运行时（如 rust、node）。
    pub runtime: String,
    /// 工具名。
    pub tool: String,
    /// 版本。
    pub version: String,
    /// 其他限定说明。
    pub note: String,
}

impl Scope {
    /// 是否所有字段为空。
    pub fn is_empty(&self) -> bool {
        self.os.trim().is_empty()
            && self.runtime.trim().is_empty()
            && self.tool.trim().is_empty()
            && self.version.trim().is_empty()
            && self.note.trim().is_empty()
    }

    /// 存储里的 scope 是否满足查询的 scope 条件（查询非空字段逐项匹配）。
    pub fn matches(&self, filter: &Scope) -> bool {
        let check = |want: &str, have: &str| want.trim().is_empty() || want.trim() == have.trim();
        check(&filter.os, &self.os)
            && check(&filter.runtime, &self.runtime)
            && check(&filter.tool, &self.tool)
            && check(&filter.version, &self.version)
            && check(&filter.note, &self.note)
    }
}

/// 经验之间的关联。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperienceLink {
    /// 来源经验 id。
    pub from_id: String,
    /// 目标经验 id。
    pub to_id: String,
    /// 关系：`corroborates` / `refutes` / `derived_from` / `supersedes` / `applies_to` 等。
    pub relation: String,
}

/// 一条经验。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Experience {
    /// 经验 id。
    pub id: String,
    /// 检索问题。
    pub question: String,
    /// 答案。
    pub answer: String,
    /// 证据列表。
    pub evidence: Vec<Value>,
    /// 适用范围。
    pub scope: Scope,
    /// 标签。
    pub tags: Vec<String>,
    /// 置信度 0..=1。
    pub confidence: f64,
    /// `experience` 或 `rumor`。
    pub kind: String,
    /// `active` / `disputed` / `stale`。
    pub status: String,
    /// 作者或来源。
    pub author: String,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 更新时间（Unix 秒）。
    pub updated_at: i64,
    /// 最近一次被佐证的时间。
    pub verified_at: Option<i64>,
    /// 有效期天数。
    pub ttl_days: i64,
    /// 被佐证次数。
    pub corroboration_count: i64,
    /// 被反驳次数。
    pub refutation_count: i64,
    /// 被检索次数。
    pub retrieval_count: i64,
    /// 与其他经验的关联。
    pub links: Vec<ExperienceLink>,
}

/// 写入一条经验的输入。
#[derive(Debug, Clone, Default)]
pub struct ExperienceInput {
    /// 检索问题。
    pub question: String,
    /// 答案。
    pub answer: String,
    /// 证据列表；为空时降级为 `rumor`。
    pub evidence: Vec<Value>,
    /// 适用范围。
    pub scope: Scope,
    /// 标签。
    pub tags: Vec<String>,
    /// 置信度；`None` 按 0.5。
    pub confidence: Option<f64>,
    /// 有效期天数；`None` 或非正数按 180。
    pub ttl_days: Option<i64>,
    /// 作者或来源；空时记为 `system`。
    pub author: String,
    /// 显式关联：`(目标经验 id, 关系)`。
    pub links: Vec<(String, String)>,
}

/// 检索条件。
#[derive(Debug, Clone, Default)]
pub struct ExperienceQuery {
    /// 问题或关键词；为空表示不过滤关键词。
    pub question: String,
    /// 必须包含的标签。
    pub tags: Vec<String>,
    /// 适用范围过滤；空字段不限定。
    pub scope: Scope,
    /// 返回条数上限；`None` 不截断，`Some(0)` 返回空列表。
    pub limit: Option<usize>,
}

/// 一条追加式验证记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    /// 经验 id。
    pub experience_id: String,
    /// `corroborate` 或 `refute`。
    pub verdict: String,
    /// 说明。
    pub note: String,
    /// 时间（Unix 秒）。
    pub at: i64,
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

/// 判断是否 CJK 字符（粗略覆盖汉字与日文假名）。
fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF |
        0x3040..=0x30FF | 0xAC00..=0xD7AF)
}

/// 把文本展开成 FTS5 可检索的词序列。
///
/// 英文等按字母数字连续段保留为小写词；CJK 连续字符展开成重叠 bigram（单字
/// 保留单字）。索引与查询使用同一套展开，避免中文整体成一个不可分的词。
pub fn expand_text(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut cjk_run: Vec<char> = Vec::new();
    let mut word = String::new();
    let flush_word = |word: &mut String, out: &mut Vec<String>| {
        if !word.is_empty() {
            out.push(word.to_lowercase());
            word.clear();
        }
    };
    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
        if run.is_empty() {
            return;
        }
        if run.len() == 1 {
            out.push(run[0].to_string());
        } else {
            for pair in run.windows(2) {
                out.push(pair.iter().collect());
            }
        }
        run.clear();
    };
    for ch in text.chars() {
        if is_cjk(ch) {
            flush_word(&mut word, &mut out);
            cjk_run.push(ch);
        } else if ch.is_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk_run, &mut out);
            word.push(ch);
        } else {
            flush_word(&mut word, &mut out);
            flush_cjk(&mut cjk_run, &mut out);
        }
    }
    flush_word(&mut word, &mut out);
    flush_cjk(&mut cjk_run, &mut out);
    out.join(" ")
}

/// 把用户查询转成 FTS5 MATCH 表达式；空白查询返回 None。
fn fts_match(query: &str) -> Option<String> {
    let expanded = expand_text(query);
    let terms: Vec<String> = expanded
        .split_whitespace()
        .map(|term| term.to_string())
        .collect();
    if terms.is_empty() {
        return None;
    }
    Some(terms.join(" OR "))
}

fn sanitize_tags(tags: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        if !tag.is_empty() && !out.iter().any(|existing| existing == tag) {
            out.push(tag.to_string());
        }
    }
    out
}

fn sanitize_links(links: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (to, relation) in links {
        let to = to.trim();
        if to.is_empty() {
            continue;
        }
        let relation = relation.trim();
        let relation = if relation.is_empty() {
            "related"
        } else {
            relation
        };
        if !out
            .iter()
            .any(|(existing_to, existing_rel)| existing_to == to && existing_rel == relation)
        {
            out.push((to.to_string(), relation.to_string()));
        }
    }
    out
}

fn load_links(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Vec<ExperienceLink>> {
    let mut stmt = conn.prepare(
        "SELECT from_id, to_id, relation FROM experience_links WHERE from_id = ?1 ORDER BY rowid",
    )?;
    let rows = stmt.query_map([id], |row| {
        Ok(ExperienceLink {
            from_id: row.get(0)?,
            to_id: row.get(1)?,
            relation: row.get(2)?,
        })
    })?;
    rows.collect()
}

const EXPERIENCE_COLUMNS: &str = "id, question, answer, evidence, scope, tags, confidence, kind, status, author, \
     created_at, updated_at, verified_at, ttl_days, corroboration_count, refutation_count, \
     retrieval_count";

fn experience_from_row(
    conn: &rusqlite::Connection,
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Experience> {
    let evidence: String = row.get(3)?;
    let scope: String = row.get(4)?;
    let tags: String = row.get(5)?;
    let id: String = row.get(0)?;
    let links = load_links(conn, &id)?;
    Ok(Experience {
        id,
        question: row.get(1)?,
        answer: row.get(2)?,
        evidence: from_json(&evidence)?,
        scope: from_json(&scope)?,
        tags: from_json(&tags)?,
        confidence: row.get(6)?,
        kind: row.get(7)?,
        status: row.get(8)?,
        author: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        verified_at: row.get(12)?,
        ttl_days: row.get(13)?,
        corroboration_count: row.get(14)?,
        refutation_count: row.get(15)?,
        retrieval_count: row.get(16)?,
        links,
    })
}

fn index_experience(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    question: &str,
    answer: &str,
    tags: &[String],
) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM experiences_fts WHERE id = ?1", [id])?;
    let tag_text = expand_text(&tags.join(" "));
    tx.execute(
        "INSERT INTO experiences_fts (question, answer, tags, id) VALUES (?1, ?2, ?3, ?4)",
        params![expand_text(question), expand_text(answer), tag_text, id,],
    )?;
    Ok(())
}

/// 经验库句柄。
#[derive(Clone)]
pub struct ExperienceStore {
    conn: AsyncConnection,
}

impl ExperienceStore {
    /// 打开或创建经验数据库。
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

    /// 写入一条经验；同一 question 与 scope 已存在时更新它而不重复插入。
    /// 没有证据的经验自动降级为 `rumor`。
    pub async fn write(&self, input: ExperienceInput) -> Result<Experience, StoreError> {
        let question = input.question.trim().to_string();
        let answer = input.answer.trim().to_string();
        if question.is_empty() {
            return Err(StoreError::Data("question 不能为空".to_string()));
        }
        if answer.is_empty() {
            return Err(StoreError::Data("answer 不能为空".to_string()));
        }
        let evidence = input.evidence;
        let kind = if evidence.is_empty() {
            "rumor"
        } else {
            "experience"
        };
        let tags = sanitize_tags(&input.tags);
        let links = sanitize_links(&input.links);
        let scope = input.scope;
        let confidence = input.confidence.unwrap_or(0.5).clamp(0.0, 1.0);
        let ttl_days = input.ttl_days.filter(|days| *days > 0).unwrap_or(180);
        let author = if input.author.trim().is_empty() {
            "system".to_string()
        } else {
            input.author.trim().to_string()
        };
        let now = now_secs();
        let scope_text = json_text(&scope).map_err(store_sql)?;
        let evidence_text = json_text(&evidence).map_err(store_sql)?;
        let tags_text = json_text(&tags).map_err(store_sql)?;
        let created_id = format!("exp_{}", random_hex(12));

        let experience = self
            .conn
            .call(move |conn| {
                let tx = conn.transaction()?;
                let existing: Option<(String, i64, i64, i64)> = tx
                    .query_row(
                        "SELECT id, created_at, corroboration_count, refutation_count \
                         FROM experiences WHERE question = ?1 AND scope = ?2 LIMIT 1",
                        params![question, scope_text],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .map(Some)
                    .or_else(|error| match error {
                        rusqlite::Error::QueryReturnedNoRows => Ok(None),
                        other => Err(other),
                    })?;
                let id = match existing {
                    Some((id, created_at, corroboration_count, refutation_count)) => {
                        tx.execute(
                            "UPDATE experiences SET answer = ?1, evidence = ?2, tags = ?3, \
                             confidence = ?4, kind = ?5, author = ?6, updated_at = ?7, \
                             ttl_days = ?8, status = 'active' WHERE id = ?9",
                            params![answer, evidence_text, tags_text, confidence, kind, author, now, ttl_days, id],
                        )?;
                        let _ = (created_at, corroboration_count, refutation_count);
                        id
                    }
                    None => {
                        tx.execute(
                            "INSERT INTO experiences (id, question, answer, evidence, scope, \
                             tags, confidence, kind, status, author, created_at, updated_at, \
                             verified_at, ttl_days, corroboration_count, refutation_count, \
                             retrieval_count) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, \
                             'active', ?9, ?10, ?11, NULL, ?12, 0, 0, 0)",
                            params![created_id, question, answer, evidence_text, scope_text, tags_text, confidence, kind, author, now, now, ttl_days],
                        )?;
                        created_id
                    }
                };
                for (to, relation) in &links {
                    tx.execute(
                        "INSERT OR IGNORE INTO experience_links (from_id, to_id, relation, created_at) \
                         VALUES (?1, ?2, ?3, ?4)",
                        params![id, to, relation, now],
                    )?;
                }
                index_experience(&tx, &id, &question, &answer, &tags)?;
                let db: &rusqlite::Connection = &tx;
                let experience = db.query_row(
                    &format!("SELECT {EXPERIENCE_COLUMNS} FROM experiences WHERE id = ?1"),
                    [&id],
                    |row| experience_from_row(db, row),
                )?;
                tx.commit()?;
                Ok(experience)
            })
            .await?;
        Ok(experience)
    }

    /// 读取一条经验并返回它当前的全部字段与关联。
    pub async fn get(&self, id: &str) -> Result<Option<Experience>, StoreError> {
        let id = id.to_string();
        let experience = self
            .conn
            .call(move |conn| {
                let db: &rusqlite::Connection = conn;
                match db.query_row(
                    &format!("SELECT {EXPERIENCE_COLUMNS} FROM experiences WHERE id = ?1"),
                    [&id],
                    |row| experience_from_row(db, row),
                ) {
                    Ok(experience) => Ok(Some(experience)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(error) => Err(error.into()),
                }
            })
            .await?;
        Ok(experience)
    }

    /// 追加一次验证：`corroborate` 或 `refute`。验证只追加，不删除旧记录。
    pub async fn verify(
        &self,
        id: &str,
        verdict: &str,
        note: &str,
    ) -> Result<Experience, StoreError> {
        if !matches!(verdict, "corroborate" | "refute") {
            return Err(StoreError::Data(format!(
                "verdict 只能是 corroborate 或 refute，实得 {verdict}"
            )));
        }
        let id = id.to_string();
        let lookup = id.clone();
        let verdict = verdict.to_string();
        let note = note.trim().to_string();
        let now = now_secs();
        let experience = self
            .conn
            .call(move |conn| {
                let tx = conn.transaction()?;
                let exists: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM experiences WHERE id = ?1",
                    [&lookup],
                    |row| row.get(0),
                )?;
                if exists == 0 {
                    return Ok(None);
                }
                tx.execute(
                    "INSERT INTO experience_verifications (experience_id, verdict, note, at) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![lookup, verdict, note, now],
                )?;
                if verdict == "corroborate" {
                    tx.execute(
                        "UPDATE experiences SET corroboration_count = corroboration_count + 1, \
                         verified_at = ?1, updated_at = ?2, \
                         status = CASE WHEN status = 'disputed' THEN 'disputed' ELSE 'active' END \
                         WHERE id = ?3",
                        params![now, now, lookup],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE experiences SET refutation_count = refutation_count + 1, \
                         updated_at = ?1, status = 'disputed' WHERE id = ?2",
                        params![now, lookup],
                    )?;
                }
                let db: &rusqlite::Connection = &tx;
                let experience = db.query_row(
                    &format!("SELECT {EXPERIENCE_COLUMNS} FROM experiences WHERE id = ?1"),
                    [&lookup],
                    |row| experience_from_row(db, row),
                )?;
                tx.commit()?;
                Ok(Some(experience))
            })
            .await?;
        experience.ok_or_else(|| StoreError::NotFound(format!("经验 {id}")))
    }

    /// 检索经验：问题/关键词 FTS + 标签 + scope 过滤 + 综合排序。
    pub async fn search(&self, query: ExperienceQuery) -> Result<Vec<Experience>, StoreError> {
        let match_expr = fts_match(&query.question);
        let tags = query.tags.clone();
        let scope = query.scope.clone();
        let candidates = self
            .conn
            .call(move |conn| {
                let db: &rusqlite::Connection = conn;
                let experiences = if let Some(match_expr) = match_expr {
                    let mut stmt = db.prepare(&format!(
                        "SELECT {EXPERIENCE_COLUMNS} FROM experiences \
                         WHERE id IN (SELECT id FROM experiences_fts WHERE experiences_fts MATCH ?1)"
                    ))?;
                    let rows = stmt.query_map([&match_expr], |row| experience_from_row(db, row))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                } else {
                    let mut stmt = db.prepare(&format!(
                        "SELECT {EXPERIENCE_COLUMNS} FROM experiences"
                    ))?;
                    let rows = stmt.query_map([], |row| experience_from_row(db, row))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                };
                Ok(experiences)
            })
            .await?;

        let now = now_secs();
        let mut scored: Vec<(f64, Experience)> = candidates
            .into_iter()
            .filter(|experience| experience.scope.matches(&scope))
            .filter(|experience| {
                tags.iter().all(|tag| {
                    experience
                        .tags
                        .iter()
                        .any(|existing| existing.eq_ignore_ascii_case(tag.trim()))
                })
            })
            .map(|experience| {
                let score = score_experience(&experience, now, &query.question);
                (score, experience)
            })
            .collect();
        scored.sort_by(|left, right| {
            right
                .0
                .partial_cmp(&left.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.1.updated_at.cmp(&left.1.updated_at))
        });
        if let Some(limit) = query.limit {
            scored.truncate(limit);
        }
        let ids: Vec<String> = scored
            .iter()
            .map(|(_, experience)| experience.id.clone())
            .collect();
        if !ids.is_empty() {
            let _ = self
                .conn
                .call(move |conn| {
                    let tx = conn.transaction()?;
                    for id in ids {
                        tx.execute(
                            "UPDATE experiences SET retrieval_count = retrieval_count + 1 WHERE id = ?1",
                            [id],
                        )?;
                    }
                    Ok(tx.commit()?)
                })
                .await;
        }
        Ok(scored
            .into_iter()
            .map(|(_, experience)| experience)
            .collect())
    }

    /// 列出与一条经验有显式关联的经验（出边与入边都算）。
    pub async fn related(&self, id: &str) -> Result<Vec<(String, Experience)>, StoreError> {
        let id = id.to_string();
        let related = self
            .conn
            .call(move |conn| {
                let db: &rusqlite::Connection = conn;
                let outgoing = {
                    let mut stmt = db.prepare(
                        "SELECT relation, to_id FROM experience_links WHERE from_id = ?1",
                    )?;
                    stmt.query_map([&id], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
                };
                let incoming = {
                    let mut stmt = db.prepare(
                        "SELECT relation, from_id FROM experience_links WHERE to_id = ?1",
                    )?;
                    stmt.query_map([&id], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
                };
                let mut out = Vec::new();
                for (relation, other) in outgoing.into_iter().chain(incoming) {
                    let experience = db
                        .query_row(
                            &format!("SELECT {EXPERIENCE_COLUMNS} FROM experiences WHERE id = ?1"),
                            [&other],
                            |row| experience_from_row(db, row),
                        )
                        .ok();
                    out.push((relation, other, experience));
                }
                Ok(out)
            })
            .await?;
        Ok(related
            .into_iter()
            .filter_map(|(relation, _other, experience)| experience.map(|exp| (relation, exp)))
            .collect())
    }
}

fn store_sql(error: rusqlite::Error) -> StoreError {
    StoreError::Sql(tokio_rusqlite::Error::Rusqlite(error))
}

/// 综合评分：置信度 × 时效 × 佐证 / (1 + 0.6 × 反驳)。
fn score_experience(experience: &Experience, now: i64, query: &str) -> f64 {
    let confidence = experience.confidence.clamp(0.0, 1.0);
    let age_days = ((now - experience.updated_at).max(0) as f64) / 86_400.0;
    let ttl_days = if experience.ttl_days > 0 {
        experience.ttl_days as f64
    } else {
        180.0
    };
    let freshness = (1.0 + age_days / ttl_days).recip();
    let reputation = 1.0 + experience.corroboration_count as f64;
    let penalty = 1.0 + 0.6 * experience.refutation_count as f64;
    let relevance = if query.trim().is_empty() {
        1.0
    } else {
        let query_terms: Vec<String> = expand_text(query)
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let haystack = format!(
            "{} {} {}",
            expand_text(&experience.question),
            expand_text(&experience.answer),
            expand_text(&experience.tags.join(" "))
        );
        let matched = query_terms
            .iter()
            .filter(|term| haystack.contains(term.as_str()))
            .count() as f64;
        if query_terms.is_empty() {
            1.0
        } else {
            1.0 + matched / query_terms.len() as f64
        }
    };
    relevance * confidence * freshness * reputation / penalty
}
