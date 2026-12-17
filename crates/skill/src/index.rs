//! SQLite 索引层。
//!
//! 数据库只存元数据：根配置、技能记录、文件清单（路径/大小/摘要/mtime）、
//! 目录 mtime、诊断；不存 `SKILL.md` 正文，读取内容时直接读磁盘原文件（零拷贝）。

use std::path::PathBuf;

use rmcp::model::SkillFrontmatter;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use crate::model::{Diagnostic, RootRow, Severity, SkillDir, SkillFile, SkillRecord};
use crate::scanner::{ScanOutput, ScannedSkill};

const SKILL_COLUMNS: &str = "id, root_alias, root_index, root_priority, writable, \
include_hidden, dir_rel, dir_path, base_uri, uri, name, description, frontmatter, \
raw_frontmatter, digest, size, mtime_ns, dir_mtime_ns, nested, disabled, diagnostics";

/// 建表并打开外键约束。
pub fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r#"
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS roots (
    alias TEXT PRIMARY KEY,
    path TEXT NOT NULL,
    canonical_path TEXT,
    writable INTEGER NOT NULL,
    include_hidden INTEGER NOT NULL,
    root_index INTEGER NOT NULL,
    priority INTEGER NOT NULL,
    dir_mtime_ns INTEGER
);
CREATE TABLE IF NOT EXISTS skills (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    root_alias TEXT NOT NULL,
    root_index INTEGER NOT NULL,
    root_priority INTEGER NOT NULL,
    writable INTEGER NOT NULL,
    include_hidden INTEGER NOT NULL,
    dir_rel TEXT NOT NULL,
    dir_path TEXT NOT NULL,
    base_uri TEXT NOT NULL,
    uri TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    frontmatter TEXT NOT NULL,
    raw_frontmatter TEXT,
    digest TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    dir_mtime_ns INTEGER NOT NULL,
    nested INTEGER NOT NULL,
    disabled INTEGER NOT NULL,
    diagnostics TEXT NOT NULL,
    UNIQUE(root_alias, dir_rel)
);
CREATE INDEX IF NOT EXISTS idx_skills_root ON skills(root_alias);
CREATE INDEX IF NOT EXISTS idx_skills_name ON skills(name);
CREATE TABLE IF NOT EXISTS skill_files (
    skill_id INTEGER NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    digest TEXT NOT NULL,
    PRIMARY KEY (skill_id, path)
);
CREATE TABLE IF NOT EXISTS skill_dirs (
    skill_id INTEGER NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    mtime_ns INTEGER NOT NULL,
    PRIMARY KEY (skill_id, path)
);
CREATE TABLE IF NOT EXISTS diagnostics (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    root_alias TEXT,
    path TEXT,
    code TEXT NOT NULL,
    severity TEXT NOT NULL,
    message TEXT NOT NULL
);
"#,
    )
}

fn json_text<T: Serialize>(value: &T) -> rusqlite::Result<String> {
    serde_json::to_string(value)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

/// 全量替换索引：清空后写入一次扫描的结果。
pub fn save_scan(conn: &mut Connection, output: &ScanOutput) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM skill_files", [])?;
    tx.execute("DELETE FROM skill_dirs", [])?;
    tx.execute("DELETE FROM skills", [])?;
    tx.execute("DELETE FROM diagnostics", [])?;
    tx.execute("DELETE FROM roots", [])?;
    for root in &output.roots {
        tx.execute(
            "INSERT INTO roots (alias, path, canonical_path, writable, include_hidden, \
             root_index, priority, dir_mtime_ns) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                root.alias,
                root.path.to_string_lossy(),
                root.canonical_path
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                root.writable as i64,
                root.include_hidden as i64,
                root.root_index as i64,
                root.priority as i64,
                root.dir_mtime_ns,
            ],
        )?;
    }
    for skill in &output.skills {
        insert_skill(&tx, skill)?;
    }
    for diagnostic in &output.diagnostics {
        insert_diagnostic(&tx, diagnostic)?;
    }
    tx.commit()
}

fn insert_diagnostic(conn: &Connection, diagnostic: &Diagnostic) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO diagnostics (root_alias, path, code, severity, message) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            diagnostic.root,
            diagnostic.path,
            diagnostic.code,
            diagnostic.severity.as_str(),
            diagnostic.message,
        ],
    )?;
    Ok(())
}

fn insert_skill(conn: &Connection, skill: &ScannedSkill) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO skills (root_alias, root_index, root_priority, writable, include_hidden, \
         dir_rel, dir_path, base_uri, uri, name, description, frontmatter, raw_frontmatter, \
         digest, size, mtime_ns, dir_mtime_ns, nested, disabled, diagnostics) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
        params![
            skill.root_alias,
            skill.root_index as i64,
            skill.root_priority as i64,
            skill.writable as i64,
            skill.include_hidden as i64,
            skill.dir_rel,
            skill.dir_path.to_string_lossy(),
            skill.base_uri,
            skill.uri,
            skill.name,
            skill.description,
            json_text(&skill.frontmatter)?,
            skill.raw_frontmatter,
            skill.digest,
            skill.size as i64,
            skill.mtime_ns,
            skill.dir_mtime_ns,
            skill.nested as i64,
            skill.disabled as i64,
            json_text(&skill.diagnostics)?,
        ],
    )?;
    let id = conn.last_insert_rowid();
    for file in &skill.files {
        conn.execute(
            "INSERT INTO skill_files (skill_id, path, size, mtime_ns, digest) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, file.path, file.size as i64, file.mtime_ns, file.digest],
        )?;
    }
    for dir in &skill.dirs {
        conn.execute(
            "INSERT INTO skill_dirs (skill_id, path, mtime_ns) VALUES (?1, ?2, ?3)",
            params![id, dir.path, dir.mtime_ns],
        )?;
    }
    Ok(id)
}

/// 按 `(root_alias, dir_rel)` 替换一个技能及其文件清单，返回更新后的记录。
pub fn replace_skill(conn: &mut Connection, skill: &ScannedSkill) -> rusqlite::Result<SkillRecord> {
    let tx = conn.transaction()?;
    let old_id: Option<i64> = tx
        .query_row(
            "SELECT id FROM skills WHERE root_alias = ?1 AND dir_rel = ?2",
            params![skill.root_alias, skill.dir_rel],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = old_id {
        tx.execute("DELETE FROM skill_files WHERE skill_id = ?1", params![id])?;
        tx.execute("DELETE FROM skill_dirs WHERE skill_id = ?1", params![id])?;
        tx.execute("DELETE FROM skills WHERE id = ?1", params![id])?;
    }
    insert_skill(&tx, skill)?;
    tx.commit()?;
    load_skill_by_uri(conn, &skill.uri)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

/// 删除一个技能（及其文件清单）。
pub fn delete_skill_by_location(
    conn: &mut Connection,
    root_alias: &str,
    dir_rel: &str,
) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    let ids: Vec<i64> = {
        let mut stmt =
            tx.prepare("SELECT id FROM skills WHERE root_alias = ?1 AND dir_rel = ?2")?;
        let rows = stmt.query_map(params![root_alias, dir_rel], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in &ids {
        tx.execute("DELETE FROM skill_files WHERE skill_id = ?1", params![id])?;
        tx.execute("DELETE FROM skill_dirs WHERE skill_id = ?1", params![id])?;
        tx.execute("DELETE FROM skills WHERE id = ?1", params![id])?;
    }
    tx.commit()?;
    Ok(ids.len())
}

/// 删除技能及其嵌套子技能（目录前缀匹配）。
pub fn delete_skill_tree(
    conn: &mut Connection,
    root_alias: &str,
    dir_rel: &str,
) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    let ids: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM skills WHERE root_alias = ?1 AND \
             (dir_rel = ?2 OR substr(dir_rel, 1, length(?2) + 1) = ?2 || '/')",
        )?;
        let rows = stmt.query_map(params![root_alias, dir_rel], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in &ids {
        tx.execute("DELETE FROM skill_files WHERE skill_id = ?1", params![id])?;
        tx.execute("DELETE FROM skill_dirs WHERE skill_id = ?1", params![id])?;
        tx.execute("DELETE FROM skills WHERE id = ?1", params![id])?;
    }
    tx.commit()?;
    Ok(ids.len())
}

fn row_to_skill(row: &Row<'_>) -> rusqlite::Result<SkillRecord> {
    let name: String = row.get(10)?;
    let description: String = row.get(11)?;
    let frontmatter_text: String = row.get(12)?;
    let frontmatter: SkillFrontmatter = serde_json::from_str(&frontmatter_text)
        .unwrap_or_else(|_| SkillFrontmatter::new(name.clone(), description.clone()));
    let diagnostics_text: String = row.get(20)?;
    let diagnostics: Vec<Diagnostic> = serde_json::from_str(&diagnostics_text).unwrap_or_default();
    let dir_path: String = row.get(7)?;
    Ok(SkillRecord {
        id: row.get(0)?,
        root_alias: row.get(1)?,
        root_index: row.get::<_, i64>(2)? as usize,
        root_priority: row.get::<_, i64>(3)? as usize,
        writable: row.get::<_, i64>(4)? != 0,
        include_hidden: row.get::<_, i64>(5)? != 0,
        dir_rel: row.get(6)?,
        dir_path: PathBuf::from(dir_path),
        base_uri: row.get(8)?,
        uri: row.get(9)?,
        name,
        description,
        frontmatter,
        raw_frontmatter: row.get(13)?,
        digest: row.get(14)?,
        size: row.get::<_, i64>(15)? as u64,
        mtime_ns: row.get(16)?,
        dir_mtime_ns: row.get(17)?,
        nested: row.get::<_, i64>(18)? != 0,
        disabled: row.get::<_, i64>(19)? != 0,
        diagnostics,
        files: Vec::new(),
    })
}

fn load_files_for(conn: &Connection, skill_id: i64) -> rusqlite::Result<Vec<SkillFile>> {
    let mut stmt = conn.prepare(
        "SELECT path, size, mtime_ns, digest FROM skill_files WHERE skill_id = ?1 ORDER BY path",
    )?;
    let rows = stmt.query_map(params![skill_id], |row| {
        Ok(SkillFile {
            path: row.get(0)?,
            size: row.get::<_, i64>(1)? as u64,
            mtime_ns: row.get(2)?,
            digest: row.get(3)?,
        })
    })?;
    rows.collect()
}

/// 读取可见技能（不含禁用；按 `include_nested` 决定是否含嵌套），文件清单为空。
pub fn load_visible_skills(
    conn: &Connection,
    include_nested: bool,
) -> rusqlite::Result<Vec<SkillRecord>> {
    let sql = format!(
        "SELECT {SKILL_COLUMNS} FROM skills WHERE disabled = 0 AND (nested = 0 OR ?1) \
         ORDER BY root_priority, dir_rel"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![include_nested as i64], row_to_skill)?;
    rows.collect()
}

/// 读取可见技能及其文件清单。
pub fn load_visible_skills_with_files(
    conn: &Connection,
    include_nested: bool,
) -> rusqlite::Result<Vec<(SkillRecord, Vec<SkillFile>)>> {
    let skills = load_visible_skills(conn, include_nested)?;
    let mut out = Vec::with_capacity(skills.len());
    for skill in skills {
        let files = load_files_for(conn, skill.id)?;
        out.push((skill, files));
    }
    Ok(out)
}

/// 读取所有技能（含禁用与嵌套），文件清单为空。
pub fn load_all_skills(conn: &Connection) -> rusqlite::Result<Vec<SkillRecord>> {
    let sql = format!("SELECT {SKILL_COLUMNS} FROM skills ORDER BY root_priority, dir_rel");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], row_to_skill)?;
    rows.collect()
}

/// 按 SKILL.md URI 精确读取技能。
pub fn load_skill_by_uri(conn: &Connection, uri: &str) -> rusqlite::Result<Option<SkillRecord>> {
    let sql = format!("SELECT {SKILL_COLUMNS} FROM skills WHERE uri = ?1");
    conn.query_row(&sql, params![uri], row_to_skill).optional()
}

/// 按名字读取所有匹配技能（含禁用与嵌套）。
pub fn load_skills_by_name(conn: &Connection, name: &str) -> rusqlite::Result<Vec<SkillRecord>> {
    let sql = format!(
        "SELECT {SKILL_COLUMNS} FROM skills WHERE name = ?1 ORDER BY root_priority, dir_rel"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![name], row_to_skill)?;
    rows.collect()
}

/// 按资源 URI 找所属技能（取 base URI 最长匹配，兼容嵌套）。
pub fn find_skill_for_resource_uri(
    conn: &Connection,
    uri: &str,
) -> rusqlite::Result<Option<SkillRecord>> {
    let sql = format!(
        "SELECT {SKILL_COLUMNS} FROM skills \
         WHERE ?1 = uri OR ?1 = base_uri OR substr(?1, 1, length(base_uri) + 1) = base_uri || '/' \
         ORDER BY length(base_uri) DESC, root_priority ASC LIMIT 1"
    );
    conn.query_row(&sql, params![uri], row_to_skill).optional()
}

/// 读取某个技能的文件清单。
pub fn load_files(conn: &Connection, skill_id: i64) -> rusqlite::Result<Vec<SkillFile>> {
    load_files_for(conn, skill_id)
}

/// 读取某个技能已记录的目录 mtime 清单。
pub fn load_dirs_for(conn: &Connection, skill_id: i64) -> rusqlite::Result<Vec<SkillDir>> {
    let mut stmt =
        conn.prepare("SELECT path, mtime_ns FROM skill_dirs WHERE skill_id = ?1 ORDER BY path")?;
    let rows = stmt.query_map(params![skill_id], |row| {
        Ok(SkillDir {
            path: row.get(0)?,
            mtime_ns: row.get(1)?,
        })
    })?;
    rows.collect()
}

/// 读取根元数据。
pub fn load_roots(conn: &Connection) -> rusqlite::Result<Vec<RootRow>> {
    let mut stmt = conn.prepare(
        "SELECT alias, path, canonical_path, writable, include_hidden, root_index, priority, \
         dir_mtime_ns FROM roots ORDER BY priority",
    )?;
    let rows = stmt.query_map([], |row| {
        let path: String = row.get(1)?;
        let canonical: Option<String> = row.get(2)?;
        Ok(RootRow {
            alias: row.get(0)?,
            path: PathBuf::from(path),
            canonical_path: canonical.map(PathBuf::from),
            writable: row.get::<_, i64>(3)? != 0,
            include_hidden: row.get::<_, i64>(4)? != 0,
            root_index: row.get::<_, i64>(5)? as usize,
            priority: row.get::<_, i64>(6)? as usize,
            dir_mtime_ns: row.get(7)?,
        })
    })?;
    rows.collect()
}

/// 读取全局扫描诊断。
pub fn load_global_diagnostics(conn: &Connection) -> rusqlite::Result<Vec<Diagnostic>> {
    let mut stmt = conn
        .prepare("SELECT root_alias, path, code, severity, message FROM diagnostics ORDER BY id")?;
    let rows = stmt.query_map([], |row| {
        let root: Option<String> = row.get(0)?;
        let path: Option<String> = row.get(1)?;
        let code: String = row.get(2)?;
        let severity: String = row.get(3)?;
        let message: String = row.get(4)?;
        Ok(Diagnostic {
            code,
            severity: Severity::parse(&severity),
            message,
            path,
            root,
        })
    })?;
    rows.collect()
}

/// `base_uri` 是否已被其他技能占用；返回冲突的 URI。
pub fn uri_conflict(conn: &Connection, base_uri: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT uri FROM skills WHERE base_uri = ?1 LIMIT 1",
        params![base_uri],
        |row| row.get(0),
    )
    .optional()
}

/// 刷新时用于判断是否变化的技能定位信息。
///
/// `files` 是该技能已索引的文件清单，刷新检查用其中的 `(path, size, mtime_ns)`
/// 判断支持文件是否被原地修改，不重算摘要。
#[derive(Debug, Clone)]
pub struct SkillStaleInfo {
    pub id: i64,
    pub root_alias: String,
    pub dir_rel: String,
    pub dir_path: PathBuf,
    pub nested: bool,
    pub mtime_ns: i64,
    pub size: u64,
    pub dir_mtime_ns: i64,
    pub files: Vec<SkillFile>,
    /// 已记录的目录及 mtime；为空表示旧库还没补录，需要重扫一次。
    pub dirs: Vec<SkillDir>,
}

/// 读取所有技能定位信息（供 mtime 刷新检查）。
pub fn load_skill_stale_infos(conn: &Connection) -> rusqlite::Result<Vec<SkillStaleInfo>> {
    let mut stmt = conn.prepare(
        "SELECT id, root_alias, dir_rel, dir_path, nested, mtime_ns, size, dir_mtime_ns \
         FROM skills",
    )?;
    let rows = stmt.query_map([], |row| {
        let dir_path: String = row.get(3)?;
        Ok(SkillStaleInfo {
            id: row.get(0)?,
            root_alias: row.get(1)?,
            dir_rel: row.get(2)?,
            dir_path: PathBuf::from(dir_path),
            nested: row.get::<_, i64>(4)? != 0,
            mtime_ns: row.get(5)?,
            size: row.get::<_, i64>(6)? as u64,
            dir_mtime_ns: row.get(7)?,
            files: Vec::new(),
            dirs: Vec::new(),
        })
    })?;
    let mut infos = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    for info in &mut infos {
        info.files = load_files_for(conn, info.id)?;
        info.dirs = load_dirs_for(conn, info.id)?;
    }
    Ok(infos)
}
