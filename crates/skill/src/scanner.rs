//! 多根目录扫描：发现技能目录、跟随 symlink、宽松解析 frontmatter、
//! 生成文件清单（含摘要）并跨根去重。
//!
//! 这层是自研的：`rmcp::SkillCatalog` 是单根、跳过隐藏目录、拒绝 symlink、
//! 有 512 文件 / 16 MiB 硬限且把全部内容加载进内存，与多根真实语料不兼容。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rmcp::model::{SkillFrontmatter, sha256_digest};
use sha2::{Digest, Sha256};

use crate::config::Root;
use crate::frontmatter::parse_skill_md;
use crate::model::{Diagnostic, RootRow, Severity, SkillFile};
use crate::uri::{build_base_uri, skill_md_uri};

type DigestCache = HashMap<PathBuf, (u64, i64, String)>;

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

/// 扫描所有配置根并完成去重。
pub fn scan_all_roots(roots: &[Root], max_depth: usize) -> ScanOutput {
    let mut cache: DigestCache = HashMap::new();
    let mut scans = Vec::with_capacity(roots.len());
    for (index, root) in roots.iter().enumerate() {
        let rank = root_priority_rank(root, index, roots.len());
        scans.push(scan_root(root, index, rank, max_depth, &mut cache));
    }
    finalize(scans)
}

/// 只重新扫描一个已知技能（用于 mtime 刷新与写入后更新索引）。
pub fn scan_single(
    root: &Root,
    root_index: usize,
    root_priority: usize,
    dir_rel: &str,
    dir_path: &Path,
    nested: bool,
) -> Result<ScannedSkill, String> {
    let mut cache: DigestCache = HashMap::new();
    build_skill(
        root,
        root_index,
        root_priority,
        dir_rel,
        dir_path,
        nested,
        &mut cache,
    )
}

fn scan_root(
    root: &Root,
    root_index: usize,
    rank: usize,
    max_depth: usize,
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

    let meta = match fs::metadata(&root.path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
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
    if !meta.is_dir() {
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
    row.dir_mtime_ns = Some(mtime_ns(&meta));
    let canonical_root = match fs::canonicalize(&root.path) {
        Ok(path) => path,
        Err(error) => {
            diagnostics.push(
                Diagnostic::warning(
                    "root_unreadable",
                    format!("无法解析根目录 {}：{error}", root.path.display()),
                )
                .with_root(&root.alias),
            );
            return RootScan {
                row,
                skills,
                diagnostics,
            };
        }
    };
    row.canonical_path = Some(canonical_root.clone());

    let mut ctx = WalkCtx {
        root,
        root_index,
        rank,
        max_depth,
        include_hidden: root.include_hidden,
        cache,
        skills: &mut skills,
        diagnostics: &mut diagnostics,
        visited: HashSet::new(),
    };
    ctx.visited.insert(canonical_root.clone());
    ctx.visit_dir(&canonical_root, "", 0, false, None);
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
    max_depth: usize,
    include_hidden: bool,
    cache: &'a mut DigestCache,
    skills: &'a mut Vec<ScannedSkill>,
    diagnostics: &'a mut Vec<Diagnostic>,
    visited: HashSet<PathBuf>,
}

impl WalkCtx<'_> {
    fn visit_dir(
        &mut self,
        canonical_dir: &Path,
        dir_rel: &str,
        depth: usize,
        inside_skill: bool,
        containment: Option<&Path>,
    ) {
        let mut is_skill = false;
        let skill_md = canonical_dir.join("SKILL.md");
        let has_skill_md = matches!(fs::metadata(&skill_md), Ok(meta) if meta.is_file());
        if has_skill_md && dir_rel.is_empty() {
            self.diagnostics.push(
                Diagnostic::warning(
                    "root_skill_md_ignored",
                    "根目录下的 SKILL.md 不作为技能，技能需要放在子目录里",
                )
                .with_root(&self.root.alias)
                .with_path("SKILL.md"),
            );
        } else if has_skill_md {
            match build_skill(
                self.root,
                self.root_index,
                self.rank,
                dir_rel,
                canonical_dir,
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

        let next_inside = inside_skill || is_skill;
        let next_containment: Option<PathBuf> = if is_skill {
            Some(canonical_dir.to_path_buf())
        } else {
            containment.map(Path::to_path_buf)
        };

        let read_dir = match fs::read_dir(canonical_dir) {
            Ok(entries) => entries,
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
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        for entry in read_dir {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    self.diagnostics.push(
                        Diagnostic::warning(
                            "read_dir_error",
                            format!("读取目录 {dir_rel} 的条目失败：{error}"),
                        )
                        .with_root(&self.root.alias)
                        .with_path(dir_rel),
                    );
                    continue;
                }
            };
            let name = entry.file_name();
            match name.to_str() {
                Some(name) => entries.push((name.to_string(), entry.path())),
                None => self.diagnostics.push(
                    Diagnostic::warning("non_utf8_name", "跳过非 UTF-8 名称的条目")
                        .with_root(&self.root.alias)
                        .with_path(dir_rel),
                ),
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, entry_path) in entries {
            if skip_name(&name, self.include_hidden) {
                continue;
            }
            let rel = join_rel(dir_rel, &name);
            let meta = match fs::metadata(&entry_path) {
                Ok(meta) => meta,
                Err(_) => {
                    let is_symlink = fs::symlink_metadata(&entry_path)
                        .map(|meta| meta.file_type().is_symlink())
                        .unwrap_or(false);
                    let (code, message) = if is_symlink {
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
            };
            if !meta.is_dir() {
                // 根下的普通文件不参与技能发现；支持文件在 build_skill 里扫描。
                continue;
            }
            let canonical_child = match fs::canonicalize(&entry_path) {
                Ok(path) => path,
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
            if let Some(containment) = next_containment.as_deref()
                && !canonical_child.starts_with(containment)
            {
                self.diagnostics.push(
                    Diagnostic::warning(
                        "symlink_escape",
                        format!("跳过指向技能目录外的 symlink {rel}"),
                    )
                    .with_root(&self.root.alias)
                    .with_path(&rel),
                );
                continue;
            }
            if depth + 1 > self.max_depth {
                self.diagnostics.push(
                    Diagnostic::warning(
                        "too_deep",
                        format!("目录 {rel} 超过最大扫描深度 {}", self.max_depth),
                    )
                    .with_root(&self.root.alias)
                    .with_path(&rel),
                );
                continue;
            }
            if !self.visited.insert(canonical_child.clone()) {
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
            self.visit_dir(
                &canonical_child,
                &rel,
                depth + 1,
                next_inside,
                next_containment.as_deref(),
            );
        }
    }
}

/// 读取并完整扫描一个技能目录。
pub fn build_skill(
    root: &Root,
    root_index: usize,
    root_priority: usize,
    dir_rel: &str,
    canonical_dir: &Path,
    nested: bool,
    cache: &mut DigestCache,
) -> Result<ScannedSkill, String> {
    let skill_md_path = canonical_dir.join("SKILL.md");
    let symlink_meta = fs::symlink_metadata(&skill_md_path)
        .map_err(|error| format!("无法访问 SKILL.md：{error}"))?;
    let canonical_skill_md = if symlink_meta.file_type().is_symlink() {
        let resolved = fs::canonicalize(&skill_md_path)
            .map_err(|error| format!("SKILL.md symlink 无法解析：{error}"))?;
        if !resolved.starts_with(canonical_dir) {
            return Err("SKILL.md symlink 指向技能目录外".into());
        }
        resolved
    } else {
        skill_md_path.clone()
    };
    let file_meta = fs::metadata(&canonical_skill_md)
        .map_err(|error| format!("无法读取 SKILL.md：{error}"))?;
    if !file_meta.is_file() {
        return Err("SKILL.md 不是普通文件".into());
    }
    let bytes =
        fs::read(&canonical_skill_md).map_err(|error| format!("无法读取 SKILL.md：{error}"))?;
    let dir_mtime = match fs::metadata(canonical_dir) {
        Ok(meta) => mtime_ns(&meta),
        Err(_) => 0,
    };
    let dir_name = dir_rel.rsplit('/').next().unwrap_or(dir_rel).to_string();
    let parsed = parse_skill_md(&bytes, &dir_name);
    let digest = sha256_digest(&bytes);
    let mtime = mtime_ns(&file_meta);
    let size = bytes.len() as u64;
    cache.insert(canonical_skill_md.clone(), (size, mtime, digest.clone()));

    let (files, file_diagnostics) = scan_skill_files(canonical_dir, root.include_hidden, cache);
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
        dir_path: canonical_dir.to_path_buf(),
        base_uri,
        uri,
        name: parsed.name,
        description: parsed.description,
        frontmatter: parsed.frontmatter,
        raw_frontmatter: parsed.raw_frontmatter,
        digest,
        size,
        mtime_ns: mtime,
        dir_mtime_ns: dir_mtime,
        nested,
        disabled: parsed.disabled,
        diagnostics,
        files,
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
fn scan_skill_files(
    canonical_dir: &Path,
    include_hidden: bool,
    cache: &mut DigestCache,
) -> (Vec<SkillFile>, Vec<Diagnostic>) {
    let mut files = Vec::new();
    let mut diagnostics = Vec::new();
    let mut visited = HashSet::new();
    visited.insert(canonical_dir.to_path_buf());
    walk_files(
        canonical_dir,
        "",
        canonical_dir,
        include_hidden,
        &mut visited,
        &mut files,
        &mut diagnostics,
        cache,
    );
    files.sort_by(|a, b| a.path.cmp(&b.path));
    (files, diagnostics)
}

#[allow(clippy::too_many_arguments)]
fn walk_files(
    dir: &Path,
    prefix: &str,
    root: &Path,
    include_hidden: bool,
    visited: &mut HashSet<PathBuf>,
    files: &mut Vec<SkillFile>,
    diagnostics: &mut Vec<Diagnostic>,
    cache: &mut DigestCache,
) {
    let read_dir = match fs::read_dir(dir) {
        Ok(entries) => entries,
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
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in read_dir {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                diagnostics.push(
                    Diagnostic::warning("read_dir_error", format!("读取目录条目失败：{error}"))
                        .with_path(prefix),
                );
                continue;
            }
        };
        let name = entry.file_name();
        match name.to_str() {
            Some(name) => entries.push((name.to_string(), entry.path())),
            None => diagnostics.push(
                Diagnostic::warning("non_utf8_name", "跳过非 UTF-8 名称的支持文件")
                    .with_path(prefix),
            ),
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, entry_path) in entries {
        if skip_name(&name, include_hidden) {
            continue;
        }
        let rel = join_rel(prefix, &name);
        let meta = match fs::metadata(&entry_path) {
            Ok(meta) => meta,
            Err(_) => {
                let is_symlink = fs::symlink_metadata(&entry_path)
                    .map(|meta| meta.file_type().is_symlink())
                    .unwrap_or(false);
                let (code, message) = if is_symlink {
                    ("dangling_symlink", format!("跳过断链 {rel}"))
                } else {
                    ("unreadable_entry", format!("无法访问 {rel}"))
                };
                diagnostics.push(Diagnostic::warning(code, message).with_path(&rel));
                continue;
            }
        };
        if meta.is_dir() {
            let canonical = match fs::canonicalize(&entry_path) {
                Ok(path) => path,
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
            if !canonical.starts_with(root) {
                diagnostics.push(
                    Diagnostic::warning(
                        "symlink_escape",
                        format!("跳过指向技能目录外的 symlink {rel}"),
                    )
                    .with_path(&rel),
                );
                continue;
            }
            if !visited.insert(canonical.clone()) {
                diagnostics.push(
                    Diagnostic::info(
                        "symlink_cycle",
                        format!("目录 {rel} 与已扫描目录重复或形成环，已跳过"),
                    )
                    .with_path(&rel),
                );
                continue;
            }
            walk_files(
                &canonical,
                &rel,
                root,
                include_hidden,
                visited,
                files,
                diagnostics,
                cache,
            );
        } else if meta.is_file() {
            let canonical = match fs::canonicalize(&entry_path) {
                Ok(path) => path,
                Err(error) => {
                    diagnostics.push(
                        Diagnostic::warning(
                            "unreadable_file",
                            format!("无法解析文件 {rel}：{error}"),
                        )
                        .with_path(&rel),
                    );
                    continue;
                }
            };
            if !canonical.starts_with(root) {
                diagnostics.push(
                    Diagnostic::warning(
                        "symlink_escape",
                        format!("跳过指向技能目录外的 symlink {rel}"),
                    )
                    .with_path(&rel),
                );
                continue;
            }
            let size = meta.len();
            let mtime = mtime_ns(&meta);
            match file_digest(&canonical, size, mtime, cache) {
                Ok(digest) => files.push(SkillFile {
                    path: rel,
                    size,
                    mtime_ns: mtime,
                    digest,
                }),
                Err(error) => diagnostics.push(
                    Diagnostic::warning(
                        "unreadable_file",
                        format!("无法读取文件 {rel}：{error}"),
                    )
                    .with_path(&rel),
                ),
            }
        } else {
            diagnostics.push(
                Diagnostic::warning("unsupported_file", format!("跳过特殊文件 {rel}"))
                    .with_path(&rel),
            );
        }
    }
}

/// 流式计算文件摘要；同一扫描内按规范路径缓存。
pub fn file_digest(
    canonical: &Path,
    size: u64,
    mtime: i64,
    cache: &mut DigestCache,
) -> std::io::Result<String> {
    if let Some((cached_size, cached_mtime, digest)) = cache.get(canonical)
        && *cached_size == size
        && *cached_mtime == mtime
    {
        return Ok(digest.clone());
    }
    let mut file = fs::File::open(canonical)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "不是普通文件",
        ));
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = format_digest(hasher.finalize());
    cache.insert(canonical.to_path_buf(), (size, mtime, digest.clone()));
    Ok(digest)
}

/// 把字节格式化为 `sha256:<64 位小写十六进制>`。
pub fn format_digest(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write as _;

    let bytes = bytes.as_ref();
    let mut digest = String::with_capacity(7 + bytes.len() * 2);
    digest.push_str("sha256:");
    for byte in bytes {
        let _ = write!(digest, "{byte:02x}");
    }
    digest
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
    let mut seen_dirs: HashMap<PathBuf, String> = HashMap::new();
    let mut kept: Vec<ScannedSkill> = Vec::new();
    for skill in candidates {
        if let Some(winner_uri) = seen_dirs.get(&skill.dir_path) {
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
        seen_dirs.insert(skill.dir_path.clone(), skill.uri.clone());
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

/// 诊断列表里是否包含错误级别项。
pub fn has_errors(diagnostics: &[Diagnostic]) -> bool {
    diagnostics
        .iter()
        .any(|diagnostic| diagnostic.severity == Severity::Error)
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
        let output = scan_all_roots(&roots, 8);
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
        let output = scan_all_roots(&roots, 8);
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
            format!(
                "---\nname: long\ndescription: {long}\nallowed-tools: [Read]\n---\nbody"
            ),
        )
        .unwrap();
        let roots = vec![root("r", root_dir, true, false)];
        let output = scan_all_roots(&roots, 8);
        let bad = output.skills.iter().find(|s| s.dir_rel == "bad").unwrap();
        assert_eq!(bad.name, "bad");
        assert_eq!(bad.description, "");
        assert!(bad
            .diagnostics
            .iter()
            .any(|d| d.code == "invalid_frontmatter"));
        let long_skill = output
            .skills
            .iter()
            .find(|s| s.dir_rel == "long")
            .unwrap();
        assert_eq!(long_skill.description.chars().count(), 1100);
        assert!(long_skill
            .diagnostics
            .iter()
            .any(|d| d.code == "description_too_long"));
        assert!(long_skill
            .diagnostics
            .iter()
            .any(|d| d.code == "allowed_tools_not_string"));
    }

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
        let output = scan_all_roots(&[root("r", root_dir, true, false)], 8);
        let skill = &output.skills[0];
        assert!(!skill.files.iter().any(|f| f.path == "leak.txt"));
        assert!(skill
            .diagnostics
            .iter()
            .any(|d| d.code == "symlink_escape"));
    }
}
