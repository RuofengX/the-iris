//! 多根目录扫描：发现技能目录、跟随 symlink、宽松解析 frontmatter、
//! 生成文件清单（含摘要）并跨根去重。
//!
//! 这层是自研的：`rmcp::SkillCatalog` 是单根、跳过隐藏目录、拒绝 symlink、
//! 有 512 文件 / 16 MiB 硬限且把全部内容加载进内存，与多根真实语料不兼容。
//!
//! 扫描全程从可信根目录 FD 出发（经 [`core::dir_ops`]）：目录与文件都用
//! `openat2` 相对已打开的 FD 解析，实际读取都作用在 FD 上，不在检查后按路径
//! 重开。根级别允许 symlink 指向别的已配置根（真实语料里 `~/.pi/agent/skills`
//! 的 symlink 指向其它根或仓库），但解析后的真实路径必须落在所有已配置根的
//! 规范路径集合（[`RootScope`]）内，否则记 `symlink_outside_roots` 后跳过、
//! 不跟随。技能目录内部一律用 `RESOLVE_BENEATH` 限定在该技能目录里：逃逸的
//! symlink 记 `symlink_escape` 后跳过，不跟随。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rmcp::model::{SKILL_MD, SkillFrontmatter, sha256_digest};
use sha2::{Digest, Sha256};

use crate::config::Root;
use crate::frontmatter::parse_skill_md;
use crate::model::{Diagnostic, RootRow, SkillDir, SkillFile};
use crate::uri::{build_base_uri, skill_md_uri};
use core::dir_ops::{self, DirError, EntryKind};

/// 同一扫描内按 `(设备号, inode)` 缓存文件摘要。
type DigestCache = HashMap<(u64, u64), (u64, i64, String)>;

/// 扫描得到的技能。
#[derive(Debug, Clone)]
pub struct ScannedSkill {
    pub root_alias: String,
    pub root_index: usize,
    pub root_priority: usize,
    pub writable: bool,
    pub include_hidden: bool,
    pub dir_rel: String,
    pub dir_path: PathBuf,
    /// 技能目录的 `(设备号, inode)`：同一真实目录经不同路径/symlink 进入也相同。
    pub dir_id: (u64, u64),
    pub base_uri: String,
    pub uri: String,
    pub name: String,
    pub description: String,
    pub frontmatter: SkillFrontmatter,
    pub raw_frontmatter: Option<String>,
    pub digest: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub dir_mtime_ns: i64,
    pub nested: bool,
    pub disabled: bool,
    pub diagnostics: Vec<Diagnostic>,
    pub files: Vec<SkillFile>,
    /// 已扫描到的目录（含技能目录自身）及其 mtime，供后续刷新判定用。
    pub dirs: Vec<SkillDir>,
}

/// 一次全量扫描的结果。
#[derive(Debug, Clone)]
pub struct ScanOutput {
    pub roots: Vec<RootRow>,
    pub skills: Vec<ScannedSkill>,
    pub diagnostics: Vec<Diagnostic>,
}

struct RootScan {
    row: RootRow,
    skills: Vec<ScannedSkill>,
    diagnostics: Vec<Diagnostic>,
}

/// 根的排序优先级：可写根在前，其余按配置顺序。
pub fn root_priority_rank(root: &Root, index: usize, total: usize) -> usize {
    if root.writable { index } else { total + index }
}

/// 已配置根的规范路径集合：根级 symlink 的解析结果必须落在这个集合内。
///
/// 根不存在或打不开时跳过（扫描时会各自记 `root_missing` 等诊断）。
#[derive(Debug, Clone, Default)]
pub struct RootScope {
    canonical_roots: Vec<PathBuf>,
}

impl RootScope {
    /// 计算所有已配置根的规范路径。
    pub fn from_roots(roots: &[Root]) -> Self {
        let mut canonical_roots: Vec<PathBuf> = Vec::new();
        for root in roots {
            let canonical = dir_ops::open_root(&root.path)
                .ok()
                .and_then(|fd| dir_ops::fd_path(&fd))
                .or_else(|| fs::canonicalize(&root.path).ok());
            if let Some(path) = canonical
                && !canonical_roots.contains(&path)
            {
                canonical_roots.push(path);
            }
        }
        Self { canonical_roots }
    }

    /// 路径是否等于某个已配置根的规范路径或在其之下。
    pub fn contains(&self, path: &Path) -> bool {
        self.canonical_roots
            .iter()
            .any(|root| path.starts_with(root))
    }

    /// 已打开目录 FD 的真实路径是否落在集合内；读不到真实路径时按集合外处理。
    pub fn contains_fd(&self, fd: &core::dir_ops::DirHandle) -> bool {
        dir_ops::fd_path(fd).is_some_and(|path| self.contains(&path))
    }
}

/// 扫描所有配置根并完成去重。
pub fn scan_all_roots(roots: &[Root]) -> ScanOutput {
    let scope = RootScope::from_roots(roots);
    let mut cache: DigestCache = HashMap::new();
    let mut scans = Vec::with_capacity(roots.len());
    for (index, root) in roots.iter().enumerate() {
        let rank = root_priority_rank(root, index, roots.len());
        scans.push(scan_root(root, index, rank, &scope, &mut cache));
    }
    finalize(scans)
}

/// 只重新扫描一个已知技能（用于 mtime 刷新与写入后更新索引）。
///
/// `dir_path` 是上次扫描记录的规范路径，只在读不到 FD 真实路径时作回退；
/// 目录本身从根 FD 按 `dir_rel` 打开，不按路径重开。根级 symlink 与全量扫描
/// 同一规则：解析结果必须在 `scope`（所有已配置根的规范路径）内。
pub fn scan_single(
    root: &Root,
    root_index: usize,
    root_priority: usize,
    scope: &RootScope,
    dir_rel: &str,
    dir_path: &Path,
    nested: bool,
) -> Result<ScannedSkill, String> {
    let mut cache: DigestCache = HashMap::new();
    let root_fd = dir_ops::open_root(&root.path)
        .map_err(|error| format!("无法打开根目录 {}：{error}", root.path.display()))?;
    let dir_fd = open_skill_dir(&root_fd, dir_rel, scope)?;
    let resolved = dir_ops::fd_path(&dir_fd).unwrap_or_else(|| dir_path.to_path_buf());
    build_skill_at(
        root,
        root_index,
        root_priority,
        dir_rel,
        &dir_fd,
        resolved,
        nested,
        &mut cache,
    )
}

/// 从根 FD 按相对路径打开一个已索引的技能目录。
///
/// 与全量扫描同一规则：技能目录内的组件用 `RESOLVE_BENEATH` 限定；根下指向
/// 另一个已配置根的 symlink（例如 `~/.pi/agent/skills/x -> ~/.agents/skills/x`）
/// 照旧跟随，但跟随后的真实路径必须落在 `scope` 内，否则拒绝。
fn open_skill_dir(
    root_fd: &core::dir_ops::DirHandle,
    dir_rel: &str,
    scope: &RootScope,
) -> Result<core::dir_ops::DirHandle, String> {
    let mut current =
        dir_ops::open_dir(root_fd, "").map_err(|error| format!("无法打开根目录：{error}"))?;
    for part in dir_rel.split('/').filter(|part| !part.is_empty()) {
        current = match dir_ops::open_dir(&current, part) {
            Ok(fd) => fd,
            Err(DirError::Escape | DirError::Symlink | DirError::NotDir) => {
                let fd = dir_ops::open_child_dir_follow(&current, part)
                    .map_err(|error| format!("无法打开技能目录 {dir_rel}：{error}"))?;
                if !scope.contains_fd(&fd) {
                    return Err(format!(
                        "无法打开技能目录 {dir_rel}：symlink 指向已配置根之外"
                    ));
                }
                fd
            }
            Err(error) => return Err(format!("无法打开技能目录 {dir_rel}：{error}")),
        };
    }
    Ok(current)
}

fn scan_root(
    root: &Root,
    root_index: usize,
    rank: usize,
    scope: &RootScope,
    cache: &mut DigestCache,
) -> RootScan {
    let mut diagnostics = Vec::new();
    let mut row = RootRow {
        alias: root.alias.clone(),
        path: root.path.clone(),
        canonical_path: None,
        writable: root.writable,
        include_hidden: root.include_hidden,
        root_index,
        priority: rank,
        dir_mtime_ns: None,
    };
    let mut skills = Vec::new();

    let root_fd = match dir_ops::open_root(&root.path) {
        Ok(fd) => fd,
        Err(DirError::NotFound) => {
            diagnostics.push(
                Diagnostic::warning(
                    "root_missing",
                    format!("根目录 {} 不存在，已跳过", root.path.display()),
                )
                .with_root(&root.alias)
                .with_path(root.path.display().to_string()),
            );
            return RootScan {
                row,
                skills,
                diagnostics,
            };
        }
        Err(DirError::NotDir) => {
            diagnostics.push(
                Diagnostic::warning(
                    "root_not_dir",
                    format!("根路径 {} 不是目录，已跳过", root.path.display()),
                )
                .with_root(&root.alias)
                .with_path(root.path.display().to_string()),
            );
            return RootScan {
                row,
                skills,
                diagnostics,
            };
        }
        Err(error) => {
            diagnostics.push(
                Diagnostic::warning(
                    "root_unreadable",
                    format!("无法访问根目录 {}：{error}", root.path.display()),
                )
                .with_root(&root.alias)
                .with_path(root.path.display().to_string()),
            );
            return RootScan {
                row,
                skills,
                diagnostics,
            };
        }
    };
    let meta = match dir_ops::fd_meta(&root_fd) {
        Ok(meta) => meta,
        Err(error) => {
            diagnostics.push(
                Diagnostic::warning(
                    "root_unreadable",
                    format!("无法访问根目录 {}：{error}", root.path.display()),
                )
                .with_root(&root.alias)
                .with_path(root.path.display().to_string()),
            );
            return RootScan {
                row,
                skills,
                diagnostics,
            };
        }
    };
    row.dir_mtime_ns = Some(meta.mtime_ns);
    let canonical_root = dir_ops::fd_path(&root_fd)
        .or_else(|| fs::canonicalize(&root.path).ok())
        .unwrap_or_else(|| root.path.clone());
    row.canonical_path = Some(canonical_root.clone());

    let mut ctx = WalkCtx {
        root,
        root_index,
        rank,
        include_hidden: root.include_hidden,
        canonical_root,
        root_scope: scope,
        cache,
        skills: &mut skills,
        diagnostics: &mut diagnostics,
        visited: HashSet::new(),
    };
    ctx.visited.insert((meta.dev, meta.ino));
    ctx.visit_dir(&root_fd, "", false, None);
    RootScan {
        row,
        skills,
        diagnostics,
    }
}

struct WalkCtx<'a> {
    root: &'a Root,
    root_index: usize,
    rank: usize,
    include_hidden: bool,
    /// 根的规范真实路径，给读不到 FD 路径时拼回退路径用。
    canonical_root: PathBuf,
    /// 所有已配置根的规范路径集合，限定根级 symlink 的解析结果。
    root_scope: &'a RootScope,
    cache: &'a mut DigestCache,
    skills: &'a mut Vec<ScannedSkill>,
    diagnostics: &'a mut Vec<Diagnostic>,
    /// 已访问目录的 `(设备号, inode)`，防止目录环重复扫描。
    visited: HashSet<(u64, u64)>,
}

impl WalkCtx<'_> {
    /// 访问一个目录（从已打开的目录 FD 出发）。
    ///
    /// `containment` 是所在技能目录的 FD 与当前目录相对该技能目录的路径；
    /// 不在技能里时为 `None`。在技能里时子项一律相对技能目录 FD 用
    /// `RESOLVE_BENEATH` 解析，逃不出技能目录。
    fn visit_dir(
        &mut self,
        dir: &core::dir_ops::DirHandle,
        dir_rel: &str,
        inside_skill: bool,
        containment: Option<(&core::dir_ops::DirHandle, &str)>,
    ) {
        let mut is_skill = false;
        if has_skill_md(dir) {
            if dir_rel.is_empty() {
                self.diagnostics.push(
                    Diagnostic::warning(
                        "root_skill_md_ignored",
                        "根目录下的 SKILL.md 不作为技能，技能需要放在子目录里",
                    )
                    .with_root(&self.root.alias)
                    .with_path(SKILL_MD),
                );
            } else {
                let dir_path =
                    dir_ops::fd_path(dir).unwrap_or_else(|| self.canonical_root.join(dir_rel));
                match build_skill_at(
                    self.root,
                    self.root_index,
                    self.rank,
                    dir_rel,
                    dir,
                    dir_path,
                    inside_skill,
                    self.cache,
                ) {
                    Ok(skill) => {
                        self.skills.push(skill);
                        is_skill = true;
                    }
                    Err(message) => self.diagnostics.push(
                        Diagnostic::error(
                            "unreadable_skill_md",
                            format!("无法加载 {dir_rel}/SKILL.md：{message}"),
                        )
                        .with_root(&self.root.alias)
                        .with_path(format!("{dir_rel}/SKILL.md")),
                    ),
                }
            }
        }

        let next_inside = inside_skill || is_skill;
        let next_containment = if is_skill {
            Some((dir, ""))
        } else {
            containment
        };

        let names = match dir_ops::dir_entry_names(dir) {
            Ok(names) => names,
            Err(error) => {
                self.diagnostics.push(
                    Diagnostic::warning(
                        "unreadable_directory",
                        format!("无法读取目录 {dir_rel}：{error}"),
                    )
                    .with_root(&self.root.alias)
                    .with_path(dir_rel),
                );
                return;
            }
        };

        for name in names {
            let Some(name_str) = name.to_str() else {
                self.diagnostics.push(
                    Diagnostic::warning("non_utf8_name", "跳过非 UTF-8 名称的条目")
                        .with_root(&self.root.alias)
                        .with_path(dir_rel),
                );
                continue;
            };
            if skip_name(name_str, self.include_hidden) {
                continue;
            }
            let rel = join_rel(dir_rel, name_str);
            let kind = match dir_ops::stat_named_nofollow(dir, name_str) {
                Ok((kind, _)) => kind,
                Err(error) => {
                    self.diagnostics.push(
                        Diagnostic::warning("unreadable_entry", format!("无法访问 {rel}：{error}"))
                            .with_root(&self.root.alias)
                            .with_path(&rel),
                    );
                    continue;
                }
            };
            let opened = match (kind, next_containment) {
                // 真实子目录：相对当前目录 FD 打开（不跟随 symlink）。
                (EntryKind::Dir, _) => dir_ops::open_dir(dir, name_str),
                // 技能内的 symlink：相对技能目录 FD 解析，逃不出去。
                (EntryKind::Symlink, Some((skill_dir, prefix))) => {
                    let child_rel = join_rel(prefix, name_str);
                    dir_ops::open_dir(skill_dir, &child_rel)
                }
                // 根级别的 symlink：允许指向别的已配置根；解析结果在下面校验。
                (EntryKind::Symlink, None) => dir_ops::open_child_dir_follow(dir, name_str),
                // 根下的普通文件与特殊文件不参与技能发现；支持文件在 build_skill_at 里扫描。
                _ => continue,
            };
            let child = match opened {
                Ok(child) => child,
                Err(DirError::NotDir) => continue,
                Err(DirError::Escape) => {
                    self.diagnostics.push(
                        Diagnostic::warning(
                            "symlink_escape",
                            format!("跳过指向当前目录外的 symlink {rel}"),
                        )
                        .with_root(&self.root.alias)
                        .with_path(&rel),
                    );
                    continue;
                }
                Err(DirError::NotFound) => {
                    let (code, message) = if kind == EntryKind::Symlink {
                        ("dangling_symlink", format!("跳过断链 {rel}"))
                    } else {
                        ("unreadable_entry", format!("无法访问 {rel}"))
                    };
                    self.diagnostics.push(
                        Diagnostic::warning(code, message)
                            .with_root(&self.root.alias)
                            .with_path(&rel),
                    );
                    continue;
                }
                Err(error) => {
                    self.diagnostics.push(
                        Diagnostic::warning(
                            "unreadable_entry",
                            format!("无法解析路径 {rel}：{error}"),
                        )
                        .with_root(&self.root.alias)
                        .with_path(&rel),
                    );
                    continue;
                }
            };
            // 根级 symlink 的解析结果必须落在已配置根的规范路径集合内。
            if kind == EntryKind::Symlink
                && next_containment.is_none()
                && !self.root_scope.contains_fd(&child)
            {
                self.diagnostics.push(
                    Diagnostic::warning(
                        "symlink_outside_roots",
                        format!("跳过指向已配置根之外的 symlink {rel}"),
                    )
                    .with_root(&self.root.alias)
                    .with_path(&rel),
                );
                continue;
            }
            let meta = match dir_ops::fd_meta(&child) {
                Ok(meta) => meta,
                Err(error) => {
                    self.diagnostics.push(
                        Diagnostic::warning("unreadable_entry", format!("无法访问 {rel}：{error}"))
                            .with_root(&self.root.alias)
                            .with_path(&rel),
                    );
                    continue;
                }
            };
            if !self.visited.insert((meta.dev, meta.ino)) {
                self.diagnostics.push(
                    Diagnostic::info(
                        "duplicate_directory",
                        format!("目录 {rel} 与已扫描目录相同（重复或 symlink 循环），已跳过"),
                    )
                    .with_root(&self.root.alias)
                    .with_path(&rel),
                );
                continue;
            }
            let child_prefix = next_containment.map(|(_, prefix)| join_rel(prefix, name_str));
            let child_containment = next_containment
                .map(|(skill_dir, _)| (skill_dir, child_prefix.as_deref().unwrap_or("")));
            self.visit_dir(&child, &rel, next_inside, child_containment);
        }
    }
}

/// 目录里有没有普通文件 `SKILL.md`（跟随技能目录内的 symlink）。
///
/// 断链、指向目录或特殊文件都不算技能；逃逸或成环留给 `build_skill_at`
/// 报 `unreadable_skill_md` 诊断。
fn has_skill_md(dir: &core::dir_ops::DirHandle) -> bool {
    match dir_ops::stat_named_nofollow(dir, SKILL_MD) {
        Ok((EntryKind::File, _)) => true,
        Ok((EntryKind::Symlink, _)) => match dir_ops::open_file_read(dir, SKILL_MD) {
            Ok(_) => true,
            Err(DirError::NotFound | DirError::IsDir | DirError::NotRegular) => false,
            Err(_) => true,
        },
        _ => false,
    }
}

/// 从已打开的技能目录 FD 读取并完整扫描一个技能。
#[allow(clippy::too_many_arguments)]
fn build_skill_at(
    root: &Root,
    root_index: usize,
    root_priority: usize,
    dir_rel: &str,
    dir: &core::dir_ops::DirHandle,
    dir_path: PathBuf,
    nested: bool,
    cache: &mut DigestCache,
) -> Result<ScannedSkill, String> {
    let dir_meta = dir_ops::fd_meta(dir).map_err(|error| format!("无法访问技能目录：{error}"))?;
    let mut file = dir_ops::open_file_read(dir, SKILL_MD).map_err(|error| match error {
        DirError::Escape | DirError::Symlink => "SKILL.md 指向技能目录外".to_string(),
        other => format!("无法读取 SKILL.md：{other}"),
    })?;
    let file_meta = file
        .metadata()
        .map_err(|error| format!("无法读取 SKILL.md：{error}"))?;
    if !file_meta.is_file() {
        return Err("SKILL.md 不是普通文件".into());
    }
    let mtime = mtime_ns(&file_meta);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| format!("无法读取 SKILL.md：{error}"))?;
    let digest = sha256_digest(&bytes);
    let size = bytes.len() as u64;
    cache.insert(dev_ino(&file_meta), (size, mtime, digest.clone()));

    let dir_name = dir_rel.rsplit('/').next().unwrap_or(dir_rel).to_string();
    let parsed = parse_skill_md(&bytes, &dir_name);

    let (files, dirs, file_diagnostics) = scan_skill_files(dir, root.include_hidden, cache);
    let mut diagnostics = parsed.diagnostics;
    diagnostics.extend(file_diagnostics);

    let base_uri = build_base_uri(&root.alias, dir_rel, &parsed.name);
    let uri = skill_md_uri(&base_uri);
    Ok(ScannedSkill {
        root_alias: root.alias.clone(),
        root_index,
        root_priority,
        writable: root.writable,
        include_hidden: root.include_hidden,
        dir_rel: dir_rel.to_string(),
        dir_path,
        dir_id: (dir_meta.dev, dir_meta.ino),
        base_uri,
        uri,
        name: parsed.name,
        description: parsed.description,
        frontmatter: parsed.frontmatter,
        raw_frontmatter: parsed.raw_frontmatter,
        digest,
        size,
        mtime_ns: mtime,
        dir_mtime_ns: dir_meta.mtime_ns,
        nested,
        disabled: parsed.disabled,
        diagnostics,
        files,
        dirs,
    })
}

fn skip_name(name: &str, include_hidden: bool) -> bool {
    name == ".git" || name == "node_modules" || (name.starts_with('.') && !include_hidden)
}

fn join_rel(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

/// 扫描技能目录下的所有支持文件（含嵌套技能的文件），不设 512/16MiB 拒绝规则。
///
/// 同时返回扫描到的目录及其 mtime：子目录里新增/删除/改名文件只改子目录 mtime，
/// 不改技能目录 mtime，刷新时靠这份记录发现变化。
fn scan_skill_files(
    dir: &core::dir_ops::DirHandle,
    include_hidden: bool,
    cache: &mut DigestCache,
) -> (Vec<SkillFile>, Vec<SkillDir>, Vec<Diagnostic>) {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let mut diagnostics = Vec::new();
    let mut visited = HashSet::new();
    if let Ok(meta) = dir_ops::fd_meta(dir) {
        visited.insert((meta.dev, meta.ino));
        dirs.push(SkillDir {
            path: String::new(),
            mtime_ns: meta.mtime_ns,
        });
    }
    walk_files(
        dir,
        dir,
        "",
        include_hidden,
        &mut visited,
        &mut files,
        &mut dirs,
        &mut diagnostics,
        cache,
    );
    files.sort_by(|a, b| a.path.cmp(&b.path));
    dirs.sort_by(|a, b| a.path.cmp(&b.path));
    (files, dirs, diagnostics)
}

/// 技能内 symlink 解析失败时的诊断码与说明。
fn link_failure(rel: &str, error: DirError) -> (&'static str, String) {
    match error {
        DirError::Escape => (
            "symlink_escape",
            format!("跳过指向技能目录外的 symlink {rel}"),
        ),
        DirError::Symlink => ("symlink_escape", format!("跳过成环或越界的 symlink {rel}")),
        DirError::NotFound => ("dangling_symlink", format!("跳过断链 {rel}")),
        DirError::NotRegular | DirError::IsDir => {
            ("unsupported_file", format!("跳过特殊文件 {rel}"))
        }
        other => ("unreadable_file", format!("无法解析文件 {rel}：{other}")),
    }
}

/// 走技能目录里的支持文件。
///
/// `dir` 是当前目录 FD，`skill_dir` 是技能目录 FD；`prefix` 是相对技能目录的
/// 路径。技能内的 symlink 相对 `skill_dir` 用 `RESOLVE_BENEATH` 解析，逃逸的
/// 记 `symlink_escape` 后跳过。
#[allow(clippy::too_many_arguments)]
fn walk_files(
    dir: &core::dir_ops::DirHandle,
    skill_dir: &core::dir_ops::DirHandle,
    prefix: &str,
    include_hidden: bool,
    visited: &mut HashSet<(u64, u64)>,
    files: &mut Vec<SkillFile>,
    dirs: &mut Vec<SkillDir>,
    diagnostics: &mut Vec<Diagnostic>,
    cache: &mut DigestCache,
) {
    let names = match dir_ops::dir_entry_names(dir) {
        Ok(names) => names,
        Err(error) => {
            diagnostics.push(
                Diagnostic::warning(
                    "unreadable_directory",
                    format!("无法读取支持文件目录 {prefix}：{error}"),
                )
                .with_path(prefix),
            );
            return;
        }
    };
    for name in names {
        let Some(name_str) = name.to_str() else {
            diagnostics.push(
                Diagnostic::warning("non_utf8_name", "跳过非 UTF-8 名称的支持文件")
                    .with_path(prefix),
            );
            continue;
        };
        if skip_name(name_str, include_hidden) {
            continue;
        }
        let rel = join_rel(prefix, name_str);
        let kind = match dir_ops::stat_named_nofollow(dir, name_str) {
            Ok((kind, _)) => kind,
            Err(error) => {
                diagnostics.push(
                    Diagnostic::warning("unreadable_entry", format!("无法访问 {rel}：{error}"))
                        .with_path(&rel),
                );
                continue;
            }
        };
        // 先当目录再当文件；symlink 一律相对技能目录 FD 解析（逃不出去）。
        let (child_dir, file) = match kind {
            EntryKind::Dir => match dir_ops::open_dir(dir, name_str) {
                Ok(child) => (Some(child), None),
                Err(error) => {
                    diagnostics.push(
                        Diagnostic::warning(
                            "unreadable_directory",
                            format!("无法解析目录 {rel}：{error}"),
                        )
                        .with_path(&rel),
                    );
                    continue;
                }
            },
            EntryKind::File => match dir_ops::open_file_nofollow(dir, name_str) {
                Ok(file) => (None, Some(file)),
                Err(error) => {
                    diagnostics.push(
                        Diagnostic::warning(
                            "unreadable_file",
                            format!("无法读取文件 {rel}：{error}"),
                        )
                        .with_path(&rel),
                    );
                    continue;
                }
            },
            EntryKind::Symlink => match dir_ops::open_dir(skill_dir, &rel) {
                Ok(child) => (Some(child), None),
                Err(DirError::NotDir) => match dir_ops::open_file_read(skill_dir, &rel) {
                    Ok(file) => (None, Some(file)),
                    Err(error) => {
                        let (code, message) = link_failure(&rel, error);
                        diagnostics.push(Diagnostic::warning(code, message).with_path(&rel));
                        continue;
                    }
                },
                Err(error) => {
                    let (code, message) = link_failure(&rel, error);
                    diagnostics.push(Diagnostic::warning(code, message).with_path(&rel));
                    continue;
                }
            },
            EntryKind::Other => {
                diagnostics.push(
                    Diagnostic::warning("unsupported_file", format!("跳过特殊文件 {rel}"))
                        .with_path(&rel),
                );
                continue;
            }
        };

        if let Some(child) = child_dir {
            let meta = match dir_ops::fd_meta(&child) {
                Ok(meta) => meta,
                Err(error) => {
                    diagnostics.push(
                        Diagnostic::warning(
                            "unreadable_directory",
                            format!("无法解析目录 {rel}：{error}"),
                        )
                        .with_path(&rel),
                    );
                    continue;
                }
            };
            if !visited.insert((meta.dev, meta.ino)) {
                diagnostics.push(
                    Diagnostic::info(
                        "symlink_cycle",
                        format!("目录 {rel} 与已扫描目录重复或形成环，已跳过"),
                    )
                    .with_path(&rel),
                );
                continue;
            }
            dirs.push(SkillDir {
                path: rel.clone(),
                mtime_ns: meta.mtime_ns,
            });
            walk_files(
                &child,
                skill_dir,
                &rel,
                include_hidden,
                visited,
                files,
                dirs,
                diagnostics,
                cache,
            );
            continue;
        }

        let Some(file) = file else {
            continue;
        };
        let meta = match file.metadata() {
            Ok(meta) => meta,
            Err(error) => {
                diagnostics.push(
                    Diagnostic::warning("unreadable_file", format!("无法读取文件 {rel}：{error}"))
                        .with_path(&rel),
                );
                continue;
            }
        };
        if !meta.is_file() {
            diagnostics.push(
                Diagnostic::warning("unsupported_file", format!("跳过特殊文件 {rel}"))
                    .with_path(&rel),
            );
            continue;
        }
        let size = meta.len();
        let mtime = mtime_ns(&meta);
        match file_digest(&file, dev_ino(&meta), size, mtime, cache) {
            Ok(digest) => files.push(SkillFile {
                path: rel,
                size,
                mtime_ns: mtime,
                digest,
            }),
            Err(error) => diagnostics.push(
                Diagnostic::warning("unreadable_file", format!("无法读取文件 {rel}：{error}"))
                    .with_path(&rel),
            ),
        }
    }
}

/// 流式计算已打开文件的摘要；同一扫描内按 `(设备号, inode)` 缓存。
pub fn file_digest(
    file: &File,
    identity: (u64, u64),
    size: u64,
    mtime: i64,
    cache: &mut DigestCache,
) -> std::io::Result<String> {
    if let Some((cached_size, cached_mtime, digest)) = cache.get(&identity)
        && *cached_size == size
        && *cached_mtime == mtime
    {
        return Ok(digest.clone());
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut reader = file;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = format_digest(hasher.finalize());
    cache.insert(identity, (size, mtime, digest.clone()));
    Ok(digest)
}

/// 把字节格式化为 `sha256:<64 位小写十六进制>`。
pub fn format_digest(bytes: impl AsRef<[u8]>) -> String {
    format!("sha256:{}", hex::encode(bytes))
}

fn mtime_ns(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn finalize(scans: Vec<RootScan>) -> ScanOutput {
    let mut diagnostics = Vec::new();
    let mut roots = Vec::new();
    let mut candidates: Vec<ScannedSkill> = Vec::new();
    for scan in scans {
        diagnostics.extend(scan.diagnostics);
        roots.push(scan.row);
        candidates.extend(scan.skills);
    }

    // 同一真实目录只保留一个：可写根优先、非嵌套优先、配置顺序、目录路径。
    candidates.sort_by(|a, b| {
        (
            a.root_priority,
            a.nested,
            a.dir_rel.as_str(),
            a.dir_path.as_path(),
        )
            .cmp(&(
                b.root_priority,
                b.nested,
                b.dir_rel.as_str(),
                b.dir_path.as_path(),
            ))
    });
    let mut seen_dirs: HashMap<(u64, u64), String> = HashMap::new();
    let mut kept: Vec<ScannedSkill> = Vec::new();
    for skill in candidates {
        if let Some(winner_uri) = seen_dirs.get(&skill.dir_id) {
            diagnostics.push(
                Diagnostic::info(
                    "duplicate_skill",
                    format!(
                        "来源 {} 的技能 {} 与 {} 指向同一真实目录，按优先级只保留 {}",
                        skill.root_alias, skill.uri, winner_uri, winner_uri
                    ),
                )
                .with_root(&skill.root_alias)
                .with_path(&skill.dir_rel),
            );
            continue;
        }
        seen_dirs.insert(skill.dir_id, skill.uri.clone());
        kept.push(skill);
    }

    // URI 唯一性：极少数名字与目录不一致的情况可能撞 URI。
    let mut seen_uris: HashSet<String> = HashSet::new();
    let mut unique: Vec<ScannedSkill> = Vec::new();
    for skill in kept {
        if !seen_uris.insert(skill.uri.clone()) {
            diagnostics.push(
                Diagnostic::warning(
                    "duplicate_uri",
                    format!("技能 URI {} 冲突，已跳过 {}", skill.uri, skill.root_alias),
                )
                .with_root(&skill.root_alias)
                .with_path(&skill.dir_rel),
            );
            continue;
        }
        unique.push(skill);
    }

    // 重名但不同目录：全部保留，按名加载时由调用方列出候选。
    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for skill in &unique {
        by_name
            .entry(skill.name.clone())
            .or_default()
            .push(skill.uri.clone());
    }
    for (name, uris) in by_name {
        if uris.len() > 1 {
            diagnostics.push(Diagnostic::warning(
                "duplicate_name",
                format!(
                    "技能名 {name:?} 对应多个来源：{}；按名加载需要改用 uri",
                    uris.join(", ")
                ),
            ));
        }
    }

    unique.sort_by(|a, b| {
        (a.root_priority, a.dir_rel.as_str()).cmp(&(b.root_priority, b.dir_rel.as_str()))
    });
    ScanOutput {
        roots,
        skills: unique,
        diagnostics,
    }
}

/// 文件摘要缓存的键：`(设备号, inode)`，同一文件经不同路径/symlink 进入也相同。
///
/// 目录环检测用的是 `core::dir_ops::fd_meta`；这里只管文件摘要缓存。
/// Unix 用真的 `dev`/`ino`；Windows 没有已稳定的等价 API（`file_index` 还属
/// unstable），改用「最后写入时间 + 创建时间」作近似键。它只影响缓存能否命中：
/// 键不同的文件各自重算摘要（不串内容），键相同但 size/mtime 不同也会重算，
/// 只有三者全同才会复用已算摘要。
fn dev_ino(meta: &std::fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        (meta.last_write_time(), meta.creation_time())
    }
    #[cfg(not(any(unix, windows)))]
    {
        (0, meta.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Root;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "the-iris-skill-scan-{}-{label}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[allow(dead_code)]
    fn write_skill(root: &Path, rel: &str, name: &str) {
        let dir = root.join(rel);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: 描述 {name}\n---\n正文 {name}\n"),
        )
        .unwrap();
    }

    fn root(alias: &str, path: PathBuf, writable: bool, include_hidden: bool) -> Root {
        Root {
            alias: alias.to_string(),
            path,
            writable,
            include_hidden,
        }
    }

    #[cfg(unix)]
    #[test]
    fn 多根扫描_去重_隐藏目录_嵌套与断链() {
        let tmp = TempDir::new("multi");
        let agents = tmp.0.join("agents");
        let pi = tmp.0.join("pi");
        let claude = tmp.0.join("claude");
        fs::create_dir_all(&agents).unwrap();
        fs::create_dir_all(&pi).unwrap();
        write_skill(&agents, "alpha", "alpha");
        write_skill(&agents, "nested-parent", "nested-parent");
        write_skill(&agents, "nested-parent/child", "child");
        fs::write(agents.join("nested-parent/notes.md"), "notes").unwrap();
        // pi 的 alpha 是指向 agents 的 symlink，应被规范路径去重，保留可写根。
        std::os::unix::fs::symlink(agents.join("alpha"), pi.join("alpha")).unwrap();
        std::os::unix::fs::symlink(pi.join("missing"), pi.join("broken")).unwrap();
        // 隐藏目录里的技能：include_hidden 打开时可见，未打开时不可见。
        write_skill(&claude, ".system/hidden-skill", "hidden-skill");
        write_skill(&claude, "visible", "visible");

        let roots = vec![
            root("agents", agents.clone(), true, false),
            root("pi", pi.clone(), false, false),
            root("claude", claude.clone(), false, false),
            root("missing", tmp.0.join("nope"), false, false),
        ];
        let output = scan_all_roots(&roots);
        let names: Vec<&str> = output.skills.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"alpha"));
        assert!(names.contains(&"nested-parent"));
        assert!(names.contains(&"child"));
        assert!(names.contains(&"visible"));
        assert!(!names.contains(&"hidden-skill"));
        // alpha 只出现一次，来源是可写根 agents。
        let alphas: Vec<&ScannedSkill> =
            output.skills.iter().filter(|s| s.name == "alpha").collect();
        assert_eq!(alphas.len(), 1);
        assert_eq!(alphas[0].root_alias, "agents");
        // 嵌套子技能标记 nested，父技能文件清单里包含子技能文件。
        let child = output.skills.iter().find(|s| s.name == "child").unwrap();
        assert!(child.nested);
        let parent = output
            .skills
            .iter()
            .find(|s| s.name == "nested-parent")
            .unwrap();
        assert!(!parent.nested);
        assert!(parent.files.iter().any(|f| f.path == "child/SKILL.md"));
        assert!(parent.files.iter().any(|f| f.path == "notes.md"));
        // 诊断里有断链、重复来源和缺失根。
        let codes: Vec<&str> = output.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"dangling_symlink"), "{codes:?}");
        assert!(codes.contains(&"duplicate_skill"), "{codes:?}");
        assert!(codes.contains(&"root_missing"), "{codes:?}");

        // 打开 include_hidden 后 .system 下的技能被发现，且不在技能内时视为顶层。
        let roots = vec![root("claude", claude.clone(), false, true)];
        let output = scan_all_roots(&roots);
        let hidden = output
            .skills
            .iter()
            .find(|s| s.name == "hidden-skill")
            .expect("hidden skill");
        assert!(!hidden.nested);
        assert_eq!(hidden.root_alias, "claude");
    }

    #[test]
    fn 宽松_frontmatter_坏文件只给诊断() {
        let tmp = TempDir::new("loose");
        let root_dir = tmp.0.join("root");
        fs::create_dir_all(root_dir.join("bad")).unwrap();
        fs::write(
            root_dir.join("bad/SKILL.md"),
            "---\nname: [oops\ndescription: x\n---\nbody",
        )
        .unwrap();
        fs::create_dir_all(root_dir.join("long")).unwrap();
        let long = "x".repeat(1100);
        fs::write(
            root_dir.join("long/SKILL.md"),
            format!("---\nname: long\ndescription: {long}\nallowed-tools: [Read]\n---\nbody"),
        )
        .unwrap();
        let roots = vec![root("r", root_dir, true, false)];
        let output = scan_all_roots(&roots);
        let bad = output.skills.iter().find(|s| s.dir_rel == "bad").unwrap();
        assert_eq!(bad.name, "bad");
        assert_eq!(bad.description, "");
        assert!(
            bad.diagnostics
                .iter()
                .any(|d| d.code == "invalid_frontmatter")
        );
        let long_skill = output.skills.iter().find(|s| s.dir_rel == "long").unwrap();
        assert_eq!(long_skill.description.chars().count(), 1100);
        assert!(
            long_skill
                .diagnostics
                .iter()
                .any(|d| d.code == "description_too_long")
        );
        assert!(
            long_skill
                .diagnostics
                .iter()
                .any(|d| d.code == "allowed_tools_not_string")
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_文件逃逸不会进入清单() {
        let tmp = TempDir::new("escape");
        let root_dir = tmp.0.join("root");
        let skill_dir = root_dir.join("demo");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: d\n---\nbody",
        )
        .unwrap();
        let outside = tmp.0.join("secret.txt");
        fs::write(&outside, "secret").unwrap();
        std::os::unix::fs::symlink(&outside, skill_dir.join("leak.txt")).unwrap();
        let output = scan_all_roots(&[root("r", root_dir, true, false)]);
        let skill = &output.skills[0];
        assert!(!skill.files.iter().any(|f| f.path == "leak.txt"));
        assert!(skill.diagnostics.iter().any(|d| d.code == "symlink_escape"));
    }

    #[cfg(unix)]
    #[test]
    fn 扫描不跟随逃逸的目录_symlink() {
        let tmp = TempDir::new("dir-escape");
        let root_dir = tmp.0.join("root");
        let skill_dir = root_dir.join("demo");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: d\n---\nbody",
        )
        .unwrap();
        // 技能外的目录：里面有 SKILL.md 和一份秘密文件，不能被扫进来。
        let outside = tmp.0.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            outside.join("SKILL.md"),
            "---\nname: outside\ndescription: o\n---\nbody",
        )
        .unwrap();
        fs::write(outside.join("secret.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(&outside, skill_dir.join("escape")).unwrap();

        let output = scan_all_roots(&[root("r", root_dir, true, false)]);
        assert_eq!(output.skills.len(), 1, "不应该扫出外面的技能");
        let skill = &output.skills[0];
        assert_eq!(skill.name, "demo");
        assert!(
            !skill.files.iter().any(|f| f.path.starts_with("escape")),
            "逃逸目录下的文件不应进清单：{:?}",
            skill.files
        );
        assert!(
            skill.diagnostics.iter().any(|d| d.code == "symlink_escape"),
            "应记 symlink_escape：{:?}",
            skill.diagnostics
        );
    }

    #[cfg(unix)]
    #[test]
    fn 技能目录的_skill_md_symlink_逃逸被拒绝() {
        let tmp = TempDir::new("skill-md-escape");
        let root_dir = tmp.0.join("root");
        let demo = root_dir.join("demo");
        fs::create_dir_all(&demo).unwrap();
        let outside = tmp.0.join("outside.md");
        fs::write(&outside, "---\nname: demo\ndescription: d\n---\nsecret").unwrap();
        std::os::unix::fs::symlink(&outside, demo.join("SKILL.md")).unwrap();

        let output = scan_all_roots(&[root("r", root_dir, true, false)]);
        assert!(output.skills.is_empty(), "逃逸的 SKILL.md 不应被读进来");
        let codes: Vec<&str> = output.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"unreadable_skill_md"), "{codes:?}");
    }

    #[cfg(unix)]
    #[test]
    fn 根下的_symlink_指向另一个已配置根时仍被跟随() {
        let tmp = TempDir::new("root-link");
        let root_dir = tmp.0.join("root");
        fs::create_dir_all(&root_dir).unwrap();
        // 模拟真实语料：根下的 symlink 指向另一个已配置根里的技能。
        let elsewhere = tmp.0.join("elsewhere");
        write_skill(&elsewhere, "linked", "linked");
        std::os::unix::fs::symlink(elsewhere.join("linked"), root_dir.join("linked")).unwrap();

        let root_cfg = root("r", root_dir, true, false);
        let other_cfg = root("other", elsewhere, false, false);
        let roots = vec![root_cfg.clone(), other_cfg];
        let output = scan_all_roots(&roots);
        let linked = output
            .skills
            .iter()
            .find(|skill| skill.name == "linked")
            .expect("指向已配置根的 symlink 技能应被发现");
        assert_eq!(linked.dir_rel, "linked");
        assert_eq!(linked.root_alias, "r");
        assert!(!linked.files.is_empty());

        // 这个技能也能从根 FD 重新扫描（指向已配置根的 symlink 照旧跟随）。
        let scope = RootScope::from_roots(&roots);
        let rescan = scan_single(&root_cfg, 0, 0, &scope, "linked", &linked.dir_path, false)
            .expect("重扫 symlink 技能");
        assert_eq!(rescan.uri, linked.uri);
        assert_eq!(rescan.dir_id, linked.dir_id);
    }

    #[cfg(unix)]
    #[test]
    fn 根下的_symlink_越出已配置根被拒绝() {
        let tmp = TempDir::new("root-link-outside");
        let root_dir = tmp.0.join("root");
        fs::create_dir_all(&root_dir).unwrap();
        // 指向根外目录：里面的技能不能被扫进来。
        let outside = tmp.0.join("outside");
        write_skill(&outside, "leaked", "leaked");
        std::os::unix::fs::symlink(&outside, root_dir.join("out")).unwrap();
        // 指向根目录：不能被当成技能根递归扫描。
        std::os::unix::fs::symlink("/", root_dir.join("slash")).unwrap();

        let root_cfg = root("r", root_dir, true, false);
        let roots = vec![root_cfg.clone()];
        let output = scan_all_roots(&roots);
        let names: Vec<&str> = output.skills.iter().map(|s| s.name.as_str()).collect();
        assert!(!names.contains(&"leaked"), "{names:?}");
        let diag_paths: Vec<&str> = output
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "symlink_outside_roots")
            .filter_map(|diagnostic| diagnostic.path.as_deref())
            .collect();
        assert!(diag_paths.contains(&"out"), "{diag_paths:?}");
        assert!(diag_paths.contains(&"slash"), "{diag_paths:?}");

        // 重扫同一路径也要拒绝。
        let scope = RootScope::from_roots(&roots);
        let error = scan_single(&root_cfg, 0, 0, &scope, "out", &outside, false)
            .expect_err("越界的 symlink 技能目录不应重扫成功");
        assert!(error.contains("已配置根之外"), "{error}");
    }
}
