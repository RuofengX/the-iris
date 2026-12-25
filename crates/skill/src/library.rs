//! 技能库运行时：SQLite 索引 + 磁盘零拷贝读取 + 写入与刷新。

use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use base64::Engine as _;
use rmcp::model::{SKILL_MD, sha256_digest};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::config::{Config, Root};
use crate::frontmatter;
use crate::index;
use crate::model::{Diagnostic, ScanSummary, SkillFile, SkillRecord, ToolError};
use crate::scanner;
use crate::uri;
use core::dir_ops::{self, DirError, EntryKind};

/// 共享的技能库句柄。
#[derive(Clone)]
pub struct Library {
    inner: Arc<Inner>,
}

struct Inner {
    config: Config,
    conn: tokio_rusqlite::Connection,
    /// 只串行化「扫描/刷新索引」与整段写操作；只读查询在刷新完成后不占锁。
    lock: Mutex<()>,
}

/// 读取到的一个文件。
#[derive(Debug, Clone)]
pub struct FileData {
    pub path: String,
    pub bytes: Vec<u8>,
    pub size: u64,
    pub digest: String,
    pub mime_type: String,
}

/// 目录直接子项。
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub digest: Option<String>,
    pub mime_type: Option<String>,
    pub uri: String,
}

/// `skill_create` 的参数。
#[derive(Debug, Clone)]
pub struct CreateSkillArgs {
    pub name: String,
    pub description: String,
    pub body: String,
    pub extras: Map<String, Value>,
    pub source: Option<String>,
}

/// `skill_write` 的参数。
#[derive(Debug, Clone)]
pub struct WriteSkillArgs {
    pub uri: Option<String>,
    pub name: Option<String>,
    pub content: Option<String>,
    pub body: Option<String>,
    pub frontmatter_patch: Option<Map<String, Value>>,
    pub expected_digest: String,
}

/// `skill_write_file` 的参数。
#[derive(Debug, Clone)]
pub struct WriteFileArgs {
    pub uri: Option<String>,
    pub name: Option<String>,
    pub path: String,
    pub content: Vec<u8>,
    pub expected_digest: Option<String>,
}

/// `skill_delete` 的参数。
#[derive(Debug, Clone)]
pub struct DeleteSkillArgs {
    pub uri: Option<String>,
    pub name: Option<String>,
    pub expected_digest: String,
}

/// `skill_write_file` 的返回值。
#[derive(Debug, Clone)]
pub struct FileWriteResult {
    pub skill_uri: String,
    pub file_uri: String,
    pub path: String,
    pub size: u64,
    pub digest: String,
}

/// 解码 base64 写入内容（`skill_write_file` 的 base64 模式）。
pub fn decode_base64_content(text: &str) -> Result<Vec<u8>, ToolError> {
    base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .map_err(|error| {
            ToolError::new(
                "invalid_arguments",
                format!("content 不是合法 base64：{error}"),
            )
        })
}

impl Library {
    /// 打开（或创建）磁盘上的 SQLite 索引库。不会自动扫描，调用方随后调用 `scan_all`。
    pub async fn open(config: Config) -> Result<Self, ToolError> {
        if let Some(parent) = config.db.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|error| {
                ToolError::new(
                    "io_error",
                    format!("创建索引库目录 {} 失败：{error}", parent.display()),
                )
            })?;
        }
        let conn = tokio_rusqlite::Connection::open(&config.db).await?;
        conn.call(|conn| {
            index::init_schema(conn)?;
            Ok(())
        })
        .await?;
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                conn,
                lock: Mutex::new(()),
            }),
        })
    }

    /// 在内存 SQLite 库上打开（测试用）。
    pub async fn open_in_memory(config: Config) -> Result<Self, ToolError> {
        let conn = tokio_rusqlite::Connection::open_in_memory().await?;
        conn.call(|conn| {
            index::init_schema(conn)?;
            Ok(())
        })
        .await?;
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                conn,
                lock: Mutex::new(()),
            }),
        })
    }

    /// 当前配置。
    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    /// 技能所属根的配置与路径。
    fn skill_root(&self, skill: &SkillRecord) -> Result<(Root, PathBuf), ToolError> {
        let (_, root) = self.inner.config.root(&skill.root_alias).ok_or_else(|| {
            ToolError::new("unknown_root", format!("未知根 {:?}", skill.root_alias))
        })?;
        Ok((root.clone(), root.path.clone()))
    }

    /// 全量扫描所有根并替换索引。
    pub async fn scan_all(&self) -> Result<ScanSummary, ToolError> {
        let _guard = self.inner.lock.lock().await;
        self.scan_all_locked().await
    }

    async fn scan_all_locked(&self) -> Result<ScanSummary, ToolError> {
        let roots = self.inner.config.roots.clone();
        let output = tokio::task::spawn_blocking(move || scanner::scan_all_roots(&roots))
            .await
            .map_err(|error| ToolError::new("internal_error", format!("扫描任务失败：{error}")))?;
        let summary = ScanSummary {
            skill_count: output.skills.len(),
            diagnostics: output.diagnostics.clone(),
        };
        self.inner
            .conn
            .call(move |conn| Ok(index::save_scan(conn, &output)?))
            .await?;
        Ok(summary)
    }

    /// 如果根或技能的 mtime 变了，就刷新索引；没有变化时很快返回。
    ///
    /// 刷新在锁内完成（全量扫描、单技能重扫与写索引互斥），返回后锁已释放；
    /// 调用方可以随后不持锁做只读 SQL（单个 `conn.call` 闭包在连接线程上原子执行）。
    pub async fn ensure_fresh(&self) -> Result<(), ToolError> {
        let _guard = self.inner.lock.lock().await;
        self.ensure_fresh_locked().await
    }

    async fn ensure_fresh_locked(&self) -> Result<(), ToolError> {
        let config = &self.inner.config;
        let (roots, infos) = self
            .inner
            .conn
            .call(|conn| {
                Ok((
                    index::load_roots(conn)?,
                    index::load_skill_stale_infos(conn)?,
                ))
            })
            .await?;

        let config_roots = config.roots.clone();
        let roots_mismatch = roots.len() != config_roots.len()
            || roots.iter().any(|db_root| {
                config_roots
                    .iter()
                    .enumerate()
                    .find(|(_, root)| root.alias == db_root.alias)
                    .is_none_or(|(index, root)| {
                        db_root.path != root.path
                            || db_root.writable != root.writable
                            || db_root.include_hidden != root.include_hidden
                            || db_root.root_index != index
                    })
            });
        if roots_mismatch {
            self.scan_all_locked().await?;
            return Ok(());
        }

        let roots_check = roots.clone();
        let infos_check = infos.clone();
        let (root_changed, stale) = tokio::task::spawn_blocking(move || {
            let mut root_changed = false;
            for root in &roots_check {
                let current = fs::metadata(&root.path).ok().map(|meta| mtime_ns(&meta));
                if current != root.dir_mtime_ns {
                    root_changed = true;
                    break;
                }
            }
            if root_changed {
                return (true, Vec::new());
            }
            let mut stale = Vec::new();
            for info in &infos_check {
                let skill_md = info.dir_path.join(SKILL_MD);
                let md_unchanged = match fs::metadata(&skill_md) {
                    Ok(meta) if meta.is_file() => {
                        meta.len() == info.size && mtime_ns(&meta) == info.mtime_ns
                    }
                    _ => false,
                };
                let dir_mtime = fs::metadata(&info.dir_path)
                    .map(|meta| mtime_ns(&meta))
                    .unwrap_or(0);
                // 支持文件被原地修改时 SKILL.md 与目录 mtime 都不变，需逐个 stat
                // 已索引的文件（只看 size 与 mtime_ns，不重算摘要）。缺失、变成目录
                // 或 symlink 都算 stale：扫描对 symlink 有越界/成环规则，重扫最稳。
                let files_unchanged = info.files.iter().all(|file| {
                    if file.path == SKILL_MD {
                        return true;
                    }
                    let path = info.dir_path.join(&file.path);
                    match fs::symlink_metadata(&path) {
                        Ok(meta) if meta.is_file() => {
                            meta.len() == file.size && mtime_ns(&meta) == file.mtime_ns
                        }
                        _ => false,
                    }
                });
                if !md_unchanged || dir_mtime != info.dir_mtime_ns || !files_unchanged {
                    stale.push(info.clone());
                    continue;
                }
                // 子目录 mtime：子目录里新增/删除/改名文件不动技能目录 mtime，
                // 只能逐个比对扫描时记下的目录 mtime。
                // 一条目录记录都没有（旧库尚未补录）一律重扫一次。
                let dirs_unchanged = !info.dirs.is_empty()
                    && info.dirs.iter().all(|dir| {
                        let path = if dir.path.is_empty() {
                            info.dir_path.clone()
                        } else {
                            info.dir_path.join(&dir.path)
                        };
                        match fs::metadata(&path) {
                            Ok(meta) if meta.is_dir() => mtime_ns(&meta) == dir.mtime_ns,
                            _ => false,
                        }
                    });
                if !dirs_unchanged {
                    stale.push(info.clone());
                }
            }
            (false, stale)
        })
        .await
        .map_err(|error| ToolError::new("internal_error", format!("刷新检查失败：{error}")))?;

        if root_changed {
            self.scan_all_locked().await?;
            return Ok(());
        }
        if stale.is_empty() {
            return Ok(());
        }

        let root_scope = scanner::RootScope::from_roots(&self.inner.config.roots);
        for info in stale {
            let Some((root_index, root)) = self
                .inner
                .config
                .root(&info.root_alias)
                .map(|(index, root)| (index, root.clone()))
            else {
                continue;
            };
            let rank =
                scanner::root_priority_rank(&root, root_index, self.inner.config.roots.len());
            let dir_rel = info.dir_rel.clone();
            let dir_path = info.dir_path.clone();
            let nested = info.nested;
            let scope = root_scope.clone();
            let scan = tokio::task::spawn_blocking(move || {
                scanner::scan_single(&root, root_index, rank, &scope, &dir_rel, &dir_path, nested)
            })
            .await
            .map_err(|error| ToolError::new("internal_error", format!("刷新任务失败：{error}")))?;
            match scan {
                Ok(scanned) => {
                    let uri = scanned.uri.clone();
                    let result = self
                        .inner
                        .conn
                        .call(move |conn| Ok(index::replace_skill(conn, &scanned)?))
                        .await;
                    if let Err(error) = result {
                        eprintln!("skill：刷新技能 {uri} 的索引失败：{error}");
                    }
                }
                Err(message) => {
                    eprintln!("skill：技能 {} 已失效，从索引移除：{message}", info.dir_rel);
                    let root_alias = info.root_alias.clone();
                    let dir_rel = info.dir_rel.clone();
                    let _ = self
                        .inner
                        .conn
                        .call(move |conn| {
                            Ok(index::delete_skill_by_location(
                                conn,
                                &root_alias,
                                &dir_rel,
                            )?)
                        })
                        .await;
                }
            }
        }
        Ok(())
    }

    // ---------- 只读接口 ----------

    /// 可见技能列表（不含禁用，嵌套按参数决定），带查询与来源过滤。
    pub async fn list_visible_skills(
        &self,
        include_nested: bool,
        query: Option<&str>,
        source: Option<&str>,
    ) -> Result<Vec<SkillRecord>, ToolError> {
        self.ensure_fresh().await?;
        let query = query.map(str::to_lowercase);
        let source = source.map(str::to_string);
        let skills = self
            .inner
            .conn
            .call(move |conn| Ok(index::load_visible_skills(conn, include_nested)?))
            .await?;
        Ok(skills
            .into_iter()
            .filter(|skill| {
                if let Some(source) = &source
                    && &skill.root_alias != source
                {
                    return false;
                }
                if let Some(query) = &query
                    && !query.is_empty()
                    && !skill.name.to_lowercase().contains(query)
                    && !skill.description.to_lowercase().contains(query)
                {
                    return false;
                }
                true
            })
            .collect())
    }

    /// 可见技能列表（含文件清单，供 SEP-2640 skills/list 使用）。
    pub async fn list_visible_skills_with_files(
        &self,
        include_nested: bool,
    ) -> Result<Vec<(SkillRecord, Vec<SkillFile>)>, ToolError> {
        self.ensure_fresh().await?;
        Ok(self
            .inner
            .conn
            .call(move |conn| Ok(index::load_visible_skills_with_files(conn, include_nested)?))
            .await?)
    }

    /// 按 SKILL.md URI 读取技能与文件清单。
    pub async fn get_skill_with_files(
        &self,
        uri_str: &str,
    ) -> Result<Option<(SkillRecord, Vec<SkillFile>)>, ToolError> {
        self.ensure_fresh().await?;
        let uri_owned = uri_str.to_string();
        Ok(self
            .inner
            .conn
            .call(move |conn| {
                let Some(skill) = index::load_skill_by_uri(conn, &uri_owned)? else {
                    return Ok(None);
                };
                let files = index::load_files(conn, skill.id)?;
                Ok(Some((skill, files)))
            })
            .await?)
    }

    /// 按资源 URI 找所属技能（不含文件清单）。
    pub async fn find_skill_for_resource(
        &self,
        uri_str: &str,
    ) -> Result<Option<SkillRecord>, ToolError> {
        self.ensure_fresh().await?;
        let uri_owned = uri_str.to_string();
        Ok(self
            .inner
            .conn
            .call(move |conn| Ok(index::find_skill_for_resource_uri(conn, &uri_owned)?))
            .await?)
    }

    /// 读取某个技能的文件清单。
    pub async fn load_files(&self, skill_id: i64) -> Result<Vec<SkillFile>, ToolError> {
        Ok(self
            .inner
            .conn
            .call(move |conn| Ok(index::load_files(conn, skill_id)?))
            .await?)
    }

    /// 按 uri 或 name 解析技能；重名时返回候选列表。
    pub async fn load_skill(
        &self,
        uri_opt: Option<&str>,
        name_opt: Option<&str>,
    ) -> Result<(SkillRecord, Vec<SkillFile>), ToolError> {
        self.ensure_fresh().await?;
        let uri_owned = uri_opt.map(str::to_string);
        let name_owned = name_opt.map(str::to_string);
        // 解析与文件清单在同一个连接调用里完成：并发写入替换技能会换 id，
        // 分成两次查询会读到孤立的空文件清单。
        self.inner
            .conn
            .call(move |conn| {
                let skill = match resolve_skill_in_conn(
                    conn,
                    uri_owned.as_deref(),
                    name_owned.as_deref(),
                ) {
                    Ok(skill) => skill,
                    Err(error) => return Ok(Err(error)),
                };
                let files = index::load_files(conn, skill.id)?;
                Ok(Ok((skill, files)))
            })
            .await?
    }

    /// 按 uri 或 name 解析技能（单个连接调用）。
    async fn resolve_skill(
        &self,
        uri_opt: Option<&str>,
        name_opt: Option<&str>,
    ) -> Result<SkillRecord, ToolError> {
        let uri_owned = uri_opt.map(str::to_string);
        let name_owned = name_opt.map(str::to_string);
        self.inner
            .conn
            .call(move |conn| {
                Ok(resolve_skill_in_conn(
                    conn,
                    uri_owned.as_deref(),
                    name_owned.as_deref(),
                ))
            })
            .await?
    }

    /// 读取 `SKILL.md` 正文（已去掉 frontmatter）；正文不存库，直接读磁盘。
    pub async fn load_skill_body(&self, skill: &SkillRecord) -> Result<String, ToolError> {
        let (_root_cfg, root_path) = self.skill_root(skill)?;
        let dir_rel = skill.dir_rel.clone();
        let path_display = skill.dir_path.join(SKILL_MD).display().to_string();
        let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, ToolError> {
            let root = dir_ops::open_root(&root_path).map_err(|error| {
                ToolError::new("not_found", format!("读取 {path_display} 失败：{error}"))
            })?;
            let dir = open_skill_dir_nofollow(&root, &dir_rel).map_err(|error| match error {
                DirError::Symlink => ToolError::new(
                    "symlink_not_allowed",
                    format!("技能目录 {dir_rel} 是 symlink，拒绝读取"),
                ),
                DirError::Escape => {
                    ToolError::new("path_escape", format!("技能目录 {dir_rel} 超出根目录范围"))
                }
                other => ToolError::new("not_found", format!("读取 {path_display} 失败：{other}")),
            })?;
            let mut file =
                dir_ops::open_file_read(&dir, SKILL_MD).map_err(|error| match error {
                    DirError::IsDir | DirError::NotRegular => {
                        ToolError::new("not_regular_file", "SKILL.md 不是普通文件")
                    }
                    DirError::Escape => ToolError::new(
                        "path_escape",
                        format!("读取 {path_display} 失败：SKILL.md 指向技能目录外"),
                    ),
                    other => {
                        ToolError::new("not_found", format!("读取 {path_display} 失败：{other}"))
                    }
                })?;
            let meta = file.metadata().map_err(|error| {
                ToolError::new("not_found", format!("读取 {path_display} 失败：{error}"))
            })?;
            if !meta.is_file() {
                return Err(ToolError::new("not_regular_file", "SKILL.md 不是普通文件"));
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|error| ToolError::new("io_error", error.to_string()))?;
            Ok(bytes)
        })
        .await
        .map_err(|error| ToolError::new("internal_error", format!("读取任务失败：{error}")))??;
        let text = String::from_utf8_lossy(&bytes);
        let split = frontmatter::split_frontmatter(&text);
        Ok(split.body.to_string())
    }

    /// 读取技能目录内的文件；限制在技能目录内并拒绝 symlink 逃逸与特殊文件。
    pub async fn read_skill_file(
        &self,
        skill: &SkillRecord,
        rel_path: &str,
    ) -> Result<FileData, ToolError> {
        let rel = uri::validate_relative_path(rel_path)?;
        let (_root_cfg, root_path) = self.skill_root(skill)?;
        let dir_rel = skill.dir_rel.clone();
        let rel_for_task = rel.clone();
        tokio::task::spawn_blocking(move || read_file_blocking(&root_path, &dir_rel, &rel_for_task))
            .await
            .map_err(|error| ToolError::new("internal_error", format!("读取任务失败：{error}")))?
    }

    /// 列出技能目录（或子目录）的直接子项。
    pub async fn list_directory(
        &self,
        skill: &SkillRecord,
        files: &[SkillFile],
        rel_dir: &str,
    ) -> Result<Vec<DirEntry>, ToolError> {
        let rel_dir = uri::validate_relative_dir(rel_dir)?;
        let (_root_cfg, root_path) = self.skill_root(skill)?;
        let dir_rel = skill.dir_rel.clone();
        let skill_dir_display = skill.dir_path.display().to_string();
        let base_uri = skill.base_uri.clone();
        let include_hidden = skill.include_hidden;
        let digest_map: HashMap<String, String> = files
            .iter()
            .map(|file| (file.path.clone(), file.digest.clone()))
            .collect();
        tokio::task::spawn_blocking(move || -> Result<Vec<DirEntry>, ToolError> {
            let root = dir_ops::open_root(&root_path).map_err(|error| {
                ToolError::new(
                    "not_found",
                    format!("无法解析技能目录 {skill_dir_display}：{error}"),
                )
            })?;
            let skill_dir_fd =
                open_skill_dir_nofollow(&root, &dir_rel).map_err(|error| match error {
                    DirError::Symlink => ToolError::new(
                        "symlink_not_allowed",
                        format!("技能目录 {dir_rel} 是 symlink，拒绝列出目录"),
                    ),
                    DirError::Escape => {
                        ToolError::new("path_escape", format!("技能目录 {dir_rel} 超出根目录范围"))
                    }
                    other => ToolError::new(
                        "not_found",
                        format!("无法解析技能目录 {skill_dir_display}：{other}"),
                    ),
                })?;
            let dir_fd = if rel_dir.is_empty() {
                skill_dir_fd
            } else {
                dir_ops::open_dir(&skill_dir_fd, &rel_dir).map_err(|error| match error {
                    DirError::NotFound => {
                        ToolError::new("not_found", format!("无法解析目录 {rel_dir}：不存在"))
                    }
                    DirError::Escape | DirError::Symlink => {
                        ToolError::new("path_escape", format!("目录 {rel_dir} 超出技能目录范围"))
                    }
                    DirError::NotDir | DirError::IsDir => {
                        ToolError::new("not_directory", format!("{rel_dir} 不是目录"))
                    }
                    other => ToolError::new("io_error", other.to_string()),
                })?
            };
            let children = dir_ops::list_children(&dir_fd)
                .map_err(|error| ToolError::new("io_error", error.to_string()))?;
            let mut entries = Vec::new();
            for child in children {
                let name = child.name;
                if name == ".git"
                    || name == "node_modules"
                    || (name.starts_with('.') && !include_hidden)
                {
                    continue;
                }
                let rel_path = if rel_dir.is_empty() {
                    name.clone()
                } else {
                    format!("{rel_dir}/{name}")
                };
                let entry_uri = format!("{base_uri}/{}", uri::encode_rel_path(&rel_path));
                match child.kind {
                    EntryKind::Dir => entries.push(DirEntry {
                        name,
                        rel_path,
                        is_dir: true,
                        size: 0,
                        digest: None,
                        mime_type: Some(rmcp::model::DIRECTORY_MIME_TYPE.to_string()),
                        uri: entry_uri,
                    }),
                    EntryKind::File => {
                        let mime = mime_guess::from_path(&name)
                            .first_or_octet_stream()
                            .essence_str()
                            .to_string();
                        entries.push(DirEntry {
                            name,
                            rel_path: rel_path.clone(),
                            is_dir: false,
                            size: child.size,
                            digest: digest_map.get(&rel_path).cloned(),
                            mime_type: Some(mime),
                            uri: entry_uri,
                        });
                    }
                    _ => {}
                }
            }
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(entries)
        })
        .await
        .map_err(|error| ToolError::new("internal_error", format!("列目录任务失败：{error}")))?
    }

    /// 全局扫描诊断。
    pub async fn global_diagnostics(&self) -> Result<Vec<Diagnostic>, ToolError> {
        self.ensure_fresh().await?;
        Ok(self
            .inner
            .conn
            .call(|conn| Ok(index::load_global_diagnostics(conn)?))
            .await?)
    }

    /// 所有技能（含禁用与嵌套），供校验汇总。
    pub async fn all_skills(&self) -> Result<Vec<SkillRecord>, ToolError> {
        self.ensure_fresh().await?;
        Ok(self
            .inner
            .conn
            .call(|conn| Ok(index::load_all_skills(conn)?))
            .await?)
    }

    /// 校验时解析技能并读取其诊断。
    pub async fn validate_skill(
        &self,
        uri_opt: Option<&str>,
        name_opt: Option<&str>,
    ) -> Result<SkillRecord, ToolError> {
        self.ensure_fresh().await?;
        self.resolve_skill(uri_opt, name_opt).await
    }

    // ---------- 写入接口 ----------

    /// 检查目标技能所在根可写且技能目录不在可写根之外（基于目录 FD 的安全检查）。
    async fn writable_target(
        &self,
        skill: &SkillRecord,
    ) -> Result<(Root, PathBuf, PathBuf), ToolError> {
        let root = self
            .inner
            .config
            .root(&skill.root_alias)
            .map(|(_, root)| root.clone())
            .ok_or_else(|| {
                ToolError::new("unknown_root", format!("未知根 {:?}", skill.root_alias))
            })?;
        if !root.writable {
            return Err(ToolError::new(
                "read_only_root",
                format!("根 {} 是只读根，不能写入", root.alias),
            ));
        }
        let root_path = root.path.clone();
        let skill_dir = skill.dir_path.clone();
        let dir_rel = skill.dir_rel.clone();
        let root_for_check = root_path.clone();
        let skill_for_display = skill_dir.display().to_string();
        let root_for_display = root_path.display().to_string();
        tokio::task::spawn_blocking(move || -> Result<(), ToolError> {
            let root_fd = dir_ops::open_root(&root_for_check).map_err(|error| {
                ToolError::new(
                    "io_error",
                    format!("无法解析可写根 {root_for_display}：{error}"),
                )
            })?;
            open_skill_dir_nofollow(&root_fd, &dir_rel).map_err(|error| match error {
                DirError::Symlink => ToolError::new(
                    "symlink_not_allowed",
                    format!("技能目录 {dir_rel} 是 symlink，拒绝写入"),
                ),
                DirError::Escape => ToolError::new(
                    "symlink_escape",
                    format!(
                        "技能目录 {skill_for_display} 不在可写根 {root_for_display} 内，拒绝写入"
                    ),
                ),
                DirError::NotFound | DirError::NotDir => ToolError::new(
                    "not_found",
                    format!("无法解析技能目录 {skill_for_display}：{error}"),
                ),
                other => ToolError::new("io_error", other.to_string()),
            })?;
            Ok(())
        })
        .await
        .map_err(|error| ToolError::new("internal_error", format!("路径检查失败：{error}")))??;
        Ok((root, root_path, skill_dir))
    }

    /// 技能所属根、根序号与重扫该技能用的优先级。
    fn root_rank(&self, skill: &SkillRecord) -> Result<(usize, Root, usize), ToolError> {
        let (root_index, root) = self
            .inner
            .config
            .root(&skill.root_alias)
            .map(|(index, root)| (index, root.clone()))
            .ok_or_else(|| ToolError::new("unknown_root", "根配置不存在"))?;
        let rank = scanner::root_priority_rank(&root, root_index, self.inner.config.roots.len());
        Ok((root_index, root, rank))
    }

    async fn reindex_record(
        &self,
        root: Root,
        root_index: usize,
        rank: usize,
        old: &SkillRecord,
        canonical_skill_dir: PathBuf,
    ) -> Result<SkillRecord, ToolError> {
        let dir_rel = old.dir_rel.clone();
        let nested = old.nested;
        let scope = scanner::RootScope::from_roots(&self.inner.config.roots);
        let scanned = tokio::task::spawn_blocking(move || {
            scanner::scan_single(
                &root,
                root_index,
                rank,
                &scope,
                &dir_rel,
                &canonical_skill_dir,
                nested,
            )
        })
        .await
        .map_err(|error| ToolError::new("internal_error", format!("重扫任务失败：{error}")))?
        .map_err(|message| {
            ToolError::new("invalid_skill_md", format!("写入后校验失败：{message}"))
        })?;
        Ok(self
            .inner
            .conn
            .call(move |conn| Ok(index::replace_skill(conn, &scanned)?))
            .await?)
    }

    /// 在可写根创建新技能。
    pub async fn create_skill(&self, args: CreateSkillArgs) -> Result<SkillRecord, ToolError> {
        let name = args.name.trim().to_string();
        if !frontmatter::is_valid_skill_name(&name) {
            return Err(ToolError::new(
                "invalid_name",
                format!(
                    "技能名 {name:?} 不符合规范：仅小写字母/数字/连字符，1-64 字符，不能以连字符开头结尾或出现连续连字符"
                ),
            ));
        }
        let description = args.description.trim().to_string();
        if description.is_empty() {
            return Err(ToolError::new("invalid_arguments", "description 不能为空"));
        }
        if args.extras.contains_key("name") || args.extras.contains_key("description") {
            return Err(ToolError::new(
                "invalid_arguments",
                "frontmatter 额外字段不能包含 name 或 description",
            ));
        }
        let content = frontmatter::render_skill_md(&name, &description, &args.extras, &args.body)
            .map_err(|error| {
            ToolError::new("invalid_skill_md", format!("生成 SKILL.md 失败：{error}"))
        })?;
        frontmatter::validate_written_skill(content.as_bytes(), &name, &name)
            .map_err(|error| ToolError::new("invalid_skill_md", error))?;

        let (root_index, root) = match &args.source {
            Some(alias) => self
                .inner
                .config
                .root(alias)
                .map(|(index, root)| (index, root.clone()))
                .ok_or_else(|| ToolError::new("unknown_root", format!("未知根 {alias:?}")))?,
            None => self
                .inner
                .config
                .first_writable_root()
                .map(|(index, root)| (index, root.clone()))
                .ok_or_else(|| ToolError::new("read_only", "没有配置可写根"))?,
        };
        if !root.writable {
            return Err(ToolError::new(
                "read_only_root",
                format!("根 {} 是只读根，不能写入", root.alias),
            ));
        }

        let _guard = self.inner.lock.lock().await;
        self.ensure_fresh_locked().await?;

        let base_uri = uri::build_base_uri(&root.alias, &name, &name);
        let base_uri_check = base_uri.clone();
        let existing = self
            .inner
            .conn
            .call(move |conn| Ok(index::uri_conflict(conn, &base_uri_check)?))
            .await?;
        if let Some(existing_uri) = existing {
            return Err(ToolError::new(
                "already_exists",
                format!("技能 URI {existing_uri} 已存在"),
            )
            .with_details(json!({"uri": existing_uri})));
        }

        let rank = scanner::root_priority_rank(&root, root_index, self.inner.config.roots.len());
        let root_path = root.path.clone();
        let content_for_write = content.clone();
        let name_for_dir = name.clone();
        let canonical_skill_dir =
            tokio::task::spawn_blocking(move || -> Result<PathBuf, ToolError> {
                fs::create_dir_all(&root_path).map_err(|error| {
                    ToolError::new(
                        "io_error",
                        format!("创建可写根 {} 失败：{error}", root_path.display()),
                    )
                })?;
                let root_fd = open_root_for_tool(&root_path)?;
                match dir_ops::stat_named_nofollow(&root_fd, &name_for_dir) {
                    Ok(_) => {
                        return Err(ToolError::new(
                            "already_exists",
                            format!(
                                "技能目录 {} 已存在",
                                root_path.join(&name_for_dir).display()
                            ),
                        ));
                    }
                    Err(DirError::NotFound) => {}
                    Err(error) => return Err(ToolError::new("io_error", error.to_string())),
                }
                let dir_fd =
                    dir_ops::create_dir_new(&root_fd, &name_for_dir).map_err(
                        |error| match error {
                            DirError::Exists => ToolError::new(
                                "already_exists",
                                format!(
                                    "技能目录 {} 已存在",
                                    root_path.join(&name_for_dir).display()
                                ),
                            ),
                            other => {
                                ToolError::new("io_error", format!("创建技能目录失败：{other}"))
                            }
                        },
                    )?;
                if let Err(error) =
                    dir_ops::write_atomic_at(&dir_fd, SKILL_MD, content_for_write.as_bytes())
                {
                    let _ = dir_ops::remove_dir_tree_under(&root_fd, &name_for_dir);
                    return Err(ToolError::new(
                        "io_error",
                        format!("写入 SKILL.md 失败：{error}"),
                    ));
                }
                let canonical_root = fs::canonicalize(&root_path).map_err(|error| {
                    ToolError::new(
                        "io_error",
                        format!("无法解析可写根 {}：{error}", root_path.display()),
                    )
                })?;
                Ok(canonical_root.join(&name_for_dir))
            })
            .await
            .map_err(|error| {
                ToolError::new("internal_error", format!("创建任务失败：{error}"))
            })??;

        let root_for_scan = root.clone();
        let name_for_scan = name.clone();
        let dir_for_scan = canonical_skill_dir.clone();
        let scope = scanner::RootScope::from_roots(&self.inner.config.roots);
        let scanned = tokio::task::spawn_blocking(move || {
            scanner::scan_single(
                &root_for_scan,
                root_index,
                rank,
                &scope,
                &name_for_scan,
                &dir_for_scan,
                false,
            )
        })
        .await
        .map_err(|error| ToolError::new("internal_error", format!("扫描任务失败：{error}")))?
        .map_err(|message| {
            ToolError::new("invalid_skill_md", format!("写入后校验失败：{message}"))
        })?;

        let record = self
            .inner
            .conn
            .call(move |conn| Ok(index::replace_skill(conn, &scanned)?))
            .await?;
        Ok(record)
    }

    /// 原子替换或局部修改 `SKILL.md`，带 `expected_digest` 乐观并发校验。
    pub async fn write_skill(&self, args: WriteSkillArgs) -> Result<SkillRecord, ToolError> {
        match (&args.content, &args.body, &args.frontmatter_patch) {
            (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
                return Err(ToolError::new(
                    "invalid_arguments",
                    "content 不能与 body 或 frontmatter_patch 同时提供",
                ));
            }
            (None, None, None) => {
                return Err(ToolError::new(
                    "invalid_arguments",
                    "需要提供 content，或 body/frontmatter_patch 至少之一",
                ));
            }
            _ => {}
        }
        if args.expected_digest.trim().is_empty() {
            return Err(ToolError::new("invalid_arguments", "expected_digest 必填"));
        }

        let _guard = self.inner.lock.lock().await;
        self.ensure_fresh_locked().await?;
        let skill = self
            .resolve_skill(args.uri.as_deref(), args.name.as_deref())
            .await?;
        let (_root, root_path, skill_dir_path) = self.writable_target(&skill).await?;
        let dir_rel = skill.dir_rel.clone();

        let expected = args.expected_digest.clone();
        let content_opt = args.content.clone();
        let body_opt = args.body.clone();
        let patch_opt = args.frontmatter_patch.clone();
        let current_name = skill.name.clone();
        let current_desc = skill.description.clone();
        let current_fm = skill.frontmatter.clone();
        let dir_basename = skill
            .dir_rel
            .rsplit('/')
            .next()
            .unwrap_or(&skill.dir_rel)
            .to_string();

        tokio::task::spawn_blocking(move || -> Result<(), ToolError> {
            let root_fd = open_root_for_tool(&root_path)?;
            let dir_fd = open_skill_dir_for_change(&root_fd, &dir_rel, "写入")?;
            let mut file =
                dir_ops::open_file_nofollow(&dir_fd, SKILL_MD).map_err(|error| match error {
                    DirError::Symlink => {
                        ToolError::new("symlink_not_allowed", "SKILL.md 是 symlink，拒绝写入")
                    }
                    DirError::NotFound => {
                        ToolError::new("not_found", "无法访问 SKILL.md：文件不存在")
                    }
                    DirError::IsDir | DirError::NotRegular => {
                        ToolError::new("not_regular_file", "SKILL.md 不是普通文件")
                    }
                    DirError::Escape => {
                        ToolError::new("symlink_not_allowed", "SKILL.md 指向技能目录外，拒绝写入")
                    }
                    other => ToolError::new("io_error", other.to_string()),
                })?;
            let meta = file
                .metadata()
                .map_err(|error| ToolError::new("io_error", error.to_string()))?;
            if !meta.is_file() {
                return Err(ToolError::new("not_regular_file", "SKILL.md 不是普通文件"));
            }
            let mut current_bytes = Vec::new();
            file.read_to_end(&mut current_bytes)
                .map_err(|error| ToolError::new("io_error", error.to_string()))?;
            let current_digest = sha256_digest(&current_bytes);
            if current_digest != expected {
                return Err(ToolError::new(
                    "digest_mismatch",
                    "SKILL.md 已被其他人修改，expected_digest 不一致",
                )
                .with_details(json!({
                    "expected": expected,
                    "actual": current_digest,
                })));
            }
            let new_content = if let Some(content) = content_opt {
                content
            } else {
                let current_text = std::str::from_utf8(&current_bytes).map_err(|_| {
                    ToolError::new("invalid_utf8", "当前 SKILL.md 不是合法 UTF-8，无法局部修改")
                })?;
                let split = frontmatter::split_frontmatter(current_text);
                let base_raw = match split.raw {
                    Some(raw) if split.closed => raw.to_string(),
                    _ => frontmatter::render_skill_frontmatter(
                        &current_name,
                        &current_desc,
                        &current_fm.extra,
                    )
                    .map_err(|error| ToolError::new("invalid_frontmatter", error))?,
                };
                let raw_text = match patch_opt {
                    Some(patch) => frontmatter::patch_frontmatter_text(&base_raw, &patch)
                        .map_err(|error| ToolError::new("invalid_skill_md", error))?,
                    None => base_raw,
                };
                let new_body = body_opt.unwrap_or_else(|| split.body.to_string());
                let mut out = String::from("---\n");
                out.push_str(&raw_text);
                if !raw_text.is_empty() && !raw_text.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("---\n");
                out.push_str(&new_body);
                out
            };
            frontmatter::validate_written_skill(
                new_content.as_bytes(),
                &dir_basename,
                &current_name,
            )
            .map_err(|error| ToolError::new("invalid_skill_md", error))?;
            dir_ops::write_atomic_at(&dir_fd, SKILL_MD, new_content.as_bytes()).map_err(
                |error| ToolError::new("io_error", format!("写入 SKILL.md 失败：{error}")),
            )?;
            Ok(())
        })
        .await
        .map_err(|error| ToolError::new("internal_error", format!("写入任务失败：{error}")))??;

        let (root_index, root, rank) = self.root_rank(&skill)?;
        self.reindex_record(root, root_index, rank, &skill, skill_dir_path)
            .await
    }

    /// 写入技能内的支持文件，路径逐段校验 symlink 与特殊文件。
    pub async fn write_file(&self, args: WriteFileArgs) -> Result<FileWriteResult, ToolError> {
        let rel = uri::validate_relative_path(&args.path)?;
        if rel == SKILL_MD {
            return Err(ToolError::new(
                "invalid_arguments",
                "请用 skill_write 修改 SKILL.md",
            ));
        }
        if rel
            .split('/')
            .any(|part| part == ".git" || part == "node_modules")
        {
            return Err(ToolError::new(
                "invalid_arguments",
                "不能写入 .git 或 node_modules",
            ));
        }
        let _guard = self.inner.lock.lock().await;
        self.ensure_fresh_locked().await?;
        let skill = self
            .resolve_skill(args.uri.as_deref(), args.name.as_deref())
            .await?;
        let (_root, root_path, skill_dir_path) = self.writable_target(&skill).await?;
        let dir_rel = skill.dir_rel.clone();

        let rel_for_task = rel.clone();
        let content = args.content.clone();
        let size = content.len() as u64;
        let expected = args.expected_digest.clone();
        let new_digest = tokio::task::spawn_blocking(move || -> Result<String, ToolError> {
            let root_fd = open_root_for_tool(&root_path)?;
            let dir_fd = open_skill_dir_for_change(&root_fd, &dir_rel, "写入")?;
            let parts: Vec<&str> = rel_for_task.split('/').collect();
            let mut current = dir_fd;
            for (index, part) in parts.iter().enumerate() {
                let is_last = index + 1 == parts.len();
                if !is_last {
                    current =
                        dir_ops::open_child_dir_create(&current, part).map_err(
                            |error| match error {
                                DirError::Symlink | DirError::Escape => ToolError::new(
                                    "symlink_not_allowed",
                                    format!("路径 {rel_for_task} 包含 symlink，拒绝写入"),
                                ),
                                DirError::NotDir => ToolError::new(
                                    "invalid_path",
                                    format!("路径 {rel_for_task} 的父级不是目录"),
                                ),
                                other => {
                                    ToolError::new("io_error", format!("创建目录失败：{other}"))
                                }
                            },
                        )?;
                } else {
                    match dir_ops::stat_named_nofollow(&current, part) {
                        Ok((EntryKind::Symlink, _)) => {
                            return Err(ToolError::new(
                                "symlink_not_allowed",
                                format!("路径 {rel_for_task} 包含 symlink，拒绝写入"),
                            ));
                        }
                        Ok((EntryKind::Dir, _)) => {
                            return Err(ToolError::new(
                                "invalid_path",
                                format!("{rel_for_task} 是目录"),
                            ));
                        }
                        Ok((EntryKind::Other, _)) => {
                            return Err(ToolError::new(
                                "not_regular_file",
                                format!("{rel_for_task} 不是普通文件"),
                            ));
                        }
                        Ok((EntryKind::File, _)) => {
                            if let Some(expected_digest) = &expected {
                                let mut file = dir_ops::open_file_nofollow(&current, part)
                                    .map_err(|error| {
                                        ToolError::new("io_error", error.to_string())
                                    })?;
                                let mut bytes = Vec::new();
                                file.read_to_end(&mut bytes).map_err(|error| {
                                    ToolError::new("io_error", error.to_string())
                                })?;
                                let actual = sha256_digest(&bytes);
                                if &actual != expected_digest {
                                    return Err(ToolError::new(
                                        "digest_mismatch",
                                        "目标文件摘要与 expected_digest 不一致",
                                    )
                                    .with_details(json!({
                                        "expected": expected_digest,
                                        "actual": actual,
                                    })));
                                }
                            }
                        }
                        Err(DirError::NotFound) => {
                            if let Some(expected_digest) = &expected {
                                return Err(ToolError::new(
                                    "digest_mismatch",
                                    "目标文件不存在，但提供了 expected_digest",
                                )
                                .with_details(json!({
                                    "expected": expected_digest,
                                    "actual": Value::Null,
                                })));
                            }
                        }
                        Err(error) => {
                            return Err(ToolError::new("io_error", error.to_string()));
                        }
                    }
                }
            }
            let name = *parts.last().expect("non-empty path");
            dir_ops::write_atomic_at(&current, name, &content)
                .map_err(|error| ToolError::new("io_error", format!("写入文件失败：{error}")))?;
            Ok(sha256_digest(&content))
        })
        .await
        .map_err(|error| ToolError::new("internal_error", format!("写入任务失败：{error}")))??;

        let (root_index, root, rank) = self.root_rank(&skill)?;
        let record = self
            .reindex_record(root, root_index, rank, &skill, skill_dir_path)
            .await?;
        Ok(FileWriteResult {
            skill_uri: record.uri.clone(),
            file_uri: uri::file_uri(&record.base_uri, &rel),
            path: rel,
            size,
            digest: new_digest,
        })
    }

    /// 删除技能目录（连同嵌套子技能索引）；需要匹配的 `expected_digest`。
    pub async fn delete_skill(&self, args: DeleteSkillArgs) -> Result<SkillRecord, ToolError> {
        if args.expected_digest.trim().is_empty() {
            return Err(ToolError::new("invalid_arguments", "expected_digest 必填"));
        }
        let _guard = self.inner.lock.lock().await;
        self.ensure_fresh_locked().await?;
        let skill = self
            .resolve_skill(args.uri.as_deref(), args.name.as_deref())
            .await?;
        let (_root, root_path, _skill_dir_path) = self.writable_target(&skill).await?;
        let expected = args.expected_digest.clone();
        let dir_rel = skill.dir_rel.clone();
        if dir_rel.trim().is_empty() {
            return Err(ToolError::new("invalid_arguments", "拒绝删除根目录"));
        }
        let dir_rel_for_task = dir_rel.clone();
        tokio::task::spawn_blocking(move || -> Result<(), ToolError> {
            let root_fd = open_root_for_tool(&root_path)?;
            let dir_fd = open_skill_dir_for_change(&root_fd, &dir_rel_for_task, "删除")?;
            let mut file =
                dir_ops::open_file_read(&dir_fd, SKILL_MD).map_err(|error| match error {
                    DirError::NotFound => {
                        ToolError::new("not_found", format!("读取 SKILL.md 失败：{error}"))
                    }
                    DirError::Escape => {
                        ToolError::new("path_escape", format!("读取 SKILL.md 失败：{error}"))
                    }
                    other => ToolError::new("io_error", other.to_string()),
                })?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|error| ToolError::new("io_error", error.to_string()))?;
            drop(file);
            let actual = sha256_digest(&bytes);
            if actual != expected {
                return Err(ToolError::new(
                    "digest_mismatch",
                    "SKILL.md 已修改，expected_digest 不一致",
                )
                .with_details(json!({"expected": expected, "actual": actual})));
            }
            drop(dir_fd);
            dir_ops::remove_dir_tree_under(&root_fd, &dir_rel_for_task).map_err(
                |error| match error {
                    DirError::Symlink => {
                        ToolError::new("symlink_not_allowed", "技能目录是 symlink，拒绝删除")
                    }
                    DirError::NotDir => ToolError::new("not_directory", "技能路径不是目录"),
                    DirError::Escape => ToolError::new(
                        "path_escape",
                        format!("技能目录 {dir_rel_for_task} 超出可写根范围，拒绝删除"),
                    ),
                    other => ToolError::new("io_error", format!("删除技能目录失败：{other}")),
                },
            )?;
            Ok(())
        })
        .await
        .map_err(|error| ToolError::new("internal_error", format!("删除任务失败：{error}")))??;

        let root_alias = skill.root_alias.clone();
        let dir_rel = skill.dir_rel.clone();
        self.inner
            .conn
            .call(move |conn| Ok(index::delete_skill_tree(conn, &root_alias, &dir_rel)?))
            .await?;
        Ok(skill)
    }
}

fn mtime_ns(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// 从根 FD 逐段打开技能目录，拒绝任何 symlink 组件。
///
/// 扫描器允许根下指向已配置根的 symlink 技能；但读写工具一律不跟随
/// 技能目录本身的 symlink，避免经由符号链接触写/读错目标。
fn open_skill_dir_nofollow(
    root: &core::dir_ops::DirHandle,
    dir_rel: &str,
) -> Result<core::dir_ops::DirHandle, DirError> {
    let mut current = dir_ops::open_dir(root, "")?;
    for part in dir_rel.split('/').filter(|part| !part.is_empty()) {
        current = dir_ops::open_child_dir(&current, part)?;
    }
    Ok(current)
}

/// 打开可信根目录的 FD；打不开就是可写根不可用。
fn open_root_for_tool(root_path: &Path) -> Result<core::dir_ops::DirHandle, ToolError> {
    dir_ops::open_root(root_path).map_err(|error| {
        ToolError::new(
            "io_error",
            format!("无法解析可写根 {}：{error}", root_path.display()),
        )
    })
}

/// 改技能内容前打开技能目录 FD：symlink 与越界分别映射成对应错误。
///
/// `action` 只用来拼文案（「写入」或「删除」），判断与映射规则三个写工具一致。
fn open_skill_dir_for_change(
    root: &core::dir_ops::DirHandle,
    dir_rel: &str,
    action: &str,
) -> Result<core::dir_ops::DirHandle, ToolError> {
    open_skill_dir_nofollow(root, dir_rel).map_err(|error| match error {
        DirError::Symlink => ToolError::new(
            "symlink_not_allowed",
            format!("技能目录 {dir_rel} 是 symlink，拒绝{action}"),
        ),
        DirError::Escape => ToolError::new(
            "symlink_escape",
            format!("技能目录 {dir_rel} 超出可写根范围，拒绝{action}"),
        ),
        other => ToolError::new("not_found", format!("无法解析技能目录：{other}")),
    })
}

/// 在已打开连接上按 uri 或 name 解析技能；重名时返回候选列表。
///
/// 不依赖调用方的锁：读写路径共用，调用方只负责把整个解析放进一次
/// `conn.call` 里。
fn resolve_skill_in_conn(
    conn: &rusqlite::Connection,
    uri_opt: Option<&str>,
    name_opt: Option<&str>,
) -> Result<SkillRecord, ToolError> {
    if let Some(uri_str) = uri_opt.map(str::trim).filter(|uri| !uri.is_empty()) {
        if let Some(skill) = index::load_skill_by_uri(conn, uri_str)? {
            return Ok(skill);
        }
        let suffix = format!("/{SKILL_MD}");
        if !uri_str.ends_with(&suffix) {
            let with_md = uri::skill_md_uri(uri_str.trim_end_matches('/'));
            if let Some(skill) = index::load_skill_by_uri(conn, &with_md)? {
                return Ok(skill);
            }
        }
        return Err(ToolError::new("not_found", format!("未找到技能 {uri_str}")));
    }
    if let Some(name) = name_opt.map(str::trim).filter(|name| !name.is_empty()) {
        let matches = index::load_skills_by_name(conn, name)?;
        return match matches.len() {
            0 => Err(ToolError::new(
                "not_found",
                format!("未找到名为 {name:?} 的技能"),
            )),
            1 => Ok(matches.into_iter().next().expect("one skill")),
            _ => {
                let candidates: Vec<Value> = matches
                    .iter()
                    .map(|skill| {
                        json!({
                            "name": skill.name,
                            "uri": skill.uri,
                            "source": skill.root_alias,
                        })
                    })
                    .collect();
                Err(ToolError::new(
                    "ambiguous_name",
                    format!("有多个名为 {name:?} 的技能，请改用 uri"),
                )
                .with_details(json!({
                    "name": name,
                    "candidates": candidates,
                })))
            }
        };
    }
    Err(ToolError::new("invalid_arguments", "需要提供 uri 或 name"))
}

fn read_file_blocking(root_path: &Path, dir_rel: &str, rel: &str) -> Result<FileData, ToolError> {
    let root = dir_ops::open_root(root_path).map_err(|error| {
        ToolError::new(
            "not_found",
            format!("无法解析技能目录 {}：{error}", root_path.display()),
        )
    })?;
    let dir = open_skill_dir_nofollow(&root, dir_rel).map_err(|error| match error {
        DirError::Symlink => ToolError::new(
            "symlink_not_allowed",
            format!("技能目录 {dir_rel} 是 symlink，拒绝读取"),
        ),
        DirError::Escape => {
            ToolError::new("path_escape", format!("技能目录 {dir_rel} 超出根目录范围"))
        }
        other => ToolError::new(
            "not_found",
            format!("无法解析技能目录 {}：{other}", root_path.display()),
        ),
    })?;
    let mut file = dir_ops::open_file_read(&dir, rel).map_err(|error| match error {
        DirError::NotFound => ToolError::new("not_found", format!("文件 {rel} 不存在")),
        DirError::IsDir => ToolError::new("not_regular_file", format!("{rel} 是目录")),
        DirError::NotRegular => ToolError::new("not_regular_file", format!("{rel} 不是普通文件")),
        DirError::Escape | DirError::Symlink => ToolError::new(
            "path_escape",
            format!("文件 {rel} 指向技能目录外，拒绝读取"),
        ),
        other => ToolError::new("io_error", other.to_string()),
    })?;
    let meta = file
        .metadata()
        .map_err(|error| ToolError::new("io_error", error.to_string()))?;
    if meta.is_dir() {
        return Err(ToolError::new("not_regular_file", format!("{rel} 是目录")));
    }
    if !meta.is_file() {
        return Err(ToolError::new(
            "not_regular_file",
            format!("{rel} 不是普通文件"),
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| ToolError::new("io_error", error.to_string()))?;
    let digest = sha256_digest(&bytes);
    let mime_type = mime_guess::from_path(rel)
        .first_or_octet_stream()
        .essence_str()
        .to_string();
    Ok(FileData {
        path: rel.to_string(),
        size: bytes.len() as u64,
        bytes,
        digest,
        mime_type,
    })
}
