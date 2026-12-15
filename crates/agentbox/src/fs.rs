//! fs 工具：限制在租户工作目录（容器内 `/workspace`）内读写文件。
//!
//! 宿主上的租户工作目录以 bind 方式挂到容器 `/workspace`，两边看到同一份
//! 文件；文件操作直接作用于该宿主目录，无需经过 Podman archive API。安全
//! 边界靠严格路径校验：拒绝 `..`、工作目录外的绝对路径、符号链接逃逸（对
//! 已存在路径做 canonicalize 后必须在工作目录内），并限制单次读写大小。
//! 这不是任意容器系统文件访问工具。

use std::path::{Component, Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::json;

use crate::backend::{FileKind, WORKSPACE_MOUNT};
use crate::service::{Service, TenantState, is_not_found_error};

/// 单次列举最大深度。
const MAX_LIST_DEPTH: usize = 16;

/// 读编码。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadEncoding {
    /// 自动：合法 UTF-8 且不含 NUL 按文本，否则 base64。
    #[default]
    Auto,
    /// 强制按 UTF-8 文本。
    Text,
    /// 强制按 base64。
    Base64,
}

/// 写编码。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteEncoding {
    /// UTF-8 文本。
    #[default]
    Utf8,
    /// base64 二进制。
    Base64,
}

/// `fs_read` 参数。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    /// 相对工作目录的路径（也接受 `/workspace/...`）。
    pub path: String,
    /// 文本为行偏移（默认 0），base64 为字节偏移。
    #[serde(default)]
    pub offset: Option<u64>,
    /// 文本为行数（默认 200），base64 为字节数（默认单次读取上限）。
    #[serde(default)]
    pub limit: Option<usize>,
    /// 编码。
    #[serde(default)]
    pub encoding: ReadEncoding,
}

/// `fs_write` 参数。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteArgs {
    /// 相对工作目录的路径。
    pub path: String,
    /// 内容。
    pub content: String,
    /// 内容编码。
    #[serde(default)]
    pub encoding: WriteEncoding,
}

fn default_list_path() -> String {
    ".".to_string()
}

/// `fs_list` 参数。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListArgs {
    /// 相对工作目录的目录路径，默认当前根目录。
    #[serde(default = "default_list_path")]
    pub path: String,
    /// 是否递归列举。
    #[serde(default)]
    pub recursive: bool,
    /// 最大深度；默认不递归 1、递归 3。
    #[serde(default)]
    pub max_depth: Option<usize>,
}

/// `fs_stat` 参数。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatArgs {
    /// 相对工作目录的路径。
    pub path: String,
}

/// `fs_mkdir` 参数。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MkdirArgs {
    /// 相对工作目录的目录路径（自动建父目录）。
    pub path: String,
}

/// `fs_remove` 参数。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveArgs {
    /// 相对工作目录的路径。
    pub path: String,
    /// 删除非空目录时必须为 true。
    #[serde(default)]
    pub recursive: bool,
}

/// `fs_edit` 参数。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditArgs {
    /// 相对工作目录的文件路径。
    pub path: String,
    /// 要被替换的文本。
    pub old_string: String,
    /// 替换后的文本。
    pub new_string: String,
    /// 替换全部出现，默认只允许唯一匹配。
    #[serde(default)]
    pub replace_all: bool,
}

/// 把模型传入的路径规范化成工作目录内的相对路径。
///
/// 拒绝空路径、NUL、`..`、工作目录外的绝对路径；接受 `/workspace` 与
/// `/workspace/...` 前缀并转为相对路径。
pub fn normalize_relative(input: &str) -> Result<PathBuf, String> {
    if input.is_empty() {
        return Err("路径不能为空".to_string());
    }
    if input.contains('\0') {
        return Err("路径不能包含 NUL 字符".to_string());
    }
    let rest = if input == WORKSPACE_MOUNT {
        ""
    } else if let Some(rest) = input.strip_prefix("/workspace/") {
        rest
    } else if input.starts_with('/') {
        return Err(format!(
            "路径 `{input}` 超出工作目录 {WORKSPACE_MOUNT}：只允许相对路径或 {WORKSPACE_MOUNT}/ 下的路径"
        ));
    } else {
        input
    };
    let mut relative = PathBuf::new();
    for component in Path::new(rest).components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!("路径 `{input}` 不能包含 `..`"));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("路径 `{input}` 不是工作目录内的相对路径"));
            }
        }
    }
    Ok(relative)
}

async fn canonical_root(root: &Path) -> Result<PathBuf, String> {
    tokio::fs::canonicalize(root)
        .await
        .map_err(|error| format!("工作目录不可用（{}）: {error}", root.display()))
}

/// 解析已存在路径：canonicalize 后必须仍在工作目录内。
async fn resolve_existing(root: &Path, rel: &Path, original: &str) -> Result<PathBuf, String> {
    let base = canonical_root(root).await?;
    let joined = base.join(rel);
    let canonical = match tokio::fs::canonicalize(&joined).await {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("路径不存在: {original}"));
        }
        Err(error) => return Err(format!("解析路径 {original} 失败: {error}")),
    };
    if !canonical.starts_with(&base) {
        return Err(format!(
            "路径 {original} 超出工作目录 {WORKSPACE_MOUNT}（符号链接或路径逃逸被拒绝）"
        ));
    }
    Ok(canonical)
}

/// 解析待创建/写入路径：目标不能是符号链接，已存在祖先的真实路径必须在
/// 工作目录内。
async fn resolve_for_create(root: &Path, rel: &Path, original: &str) -> Result<PathBuf, String> {
    let base = canonical_root(root).await?;
    let target = base.join(rel);
    match tokio::fs::symlink_metadata(&target).await {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!("不允许通过符号链接写入或修改: {original}"));
        }
        Ok(_) => {
            let canonical = tokio::fs::canonicalize(&target)
                .await
                .map_err(|error| format!("解析路径 {original} 失败: {error}"))?;
            if !canonical.starts_with(&base) {
                return Err(format!(
                    "路径 {original} 超出工作目录 {WORKSPACE_MOUNT}（符号链接或路径逃逸被拒绝）"
                ));
            }
            return Ok(canonical);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("检查路径 {original} 失败: {error}")),
    }

    let mut cursor = target.parent();
    let mut ancestor = None;
    while let Some(path) = cursor {
        match tokio::fs::symlink_metadata(path).await {
            Ok(_) => {
                ancestor = Some(path.to_path_buf());
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => cursor = path.parent(),
            Err(error) => return Err(format!("检查路径 {original} 失败: {error}")),
        }
    }
    let Some(ancestor) = ancestor else {
        return Err(format!("解析路径 {original} 失败：工作目录不存在"));
    };
    let canonical_ancestor = tokio::fs::canonicalize(&ancestor)
        .await
        .map_err(|error| format!("解析路径 {original} 失败: {error}"))?;
    if !canonical_ancestor.starts_with(&base) {
        return Err(format!(
            "路径 {original} 超出工作目录 {WORKSPACE_MOUNT}（符号链接或路径逃逸被拒绝）"
        ));
    }
    Ok(target)
}

/// 解析待删除路径：符号链接只删链接本身，但父目录必须在工作目录内。
async fn resolve_for_remove(root: &Path, rel: &Path, original: &str) -> Result<PathBuf, String> {
    let base = canonical_root(root).await?;
    let target = base.join(rel);
    let meta = tokio::fs::symlink_metadata(&target)
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                format!("路径不存在: {original}")
            } else {
                format!("检查路径 {original} 失败: {error}")
            }
        })?;
    if meta.file_type().is_symlink() {
        let parent = target
            .parent()
            .ok_or_else(|| format!("解析路径 {original} 失败"))?;
        let canonical_parent = tokio::fs::canonicalize(parent)
            .await
            .map_err(|error| format!("解析路径 {original} 失败: {error}"))?;
        if !canonical_parent.starts_with(&base) {
            return Err(format!(
                "路径 {original} 超出工作目录 {WORKSPACE_MOUNT}（符号链接或路径逃逸被拒绝）"
            ));
        }
        let name = target
            .file_name()
            .ok_or_else(|| format!("解析路径 {original} 失败"))?;
        return Ok(canonical_parent.join(name));
    }
    let canonical = tokio::fs::canonicalize(&target)
        .await
        .map_err(|error| format!("解析路径 {original} 失败: {error}"))?;
    if !canonical.starts_with(&base) {
        return Err(format!(
            "路径 {original} 超出工作目录 {WORKSPACE_MOUNT}（符号链接或路径逃逸被拒绝）"
        ));
    }
    Ok(canonical)
}

fn pretty(value: serde_json::Value) -> Result<String, String> {
    serde_json::to_string_pretty(&value).map_err(|error| format!("序列化结果失败: {error}"))
}

/// `fs_read` 实现。
pub async fn read(
    service: &Service,
    state: &TenantState,
    args: ReadArgs,
) -> Result<String, String> {
    let rel = normalize_relative(&args.path)?;
    if rel.as_os_str().is_empty() {
        return Err("fs_read 需要文件路径，不能是工作目录".to_string());
    }
    let resolved = resolve_existing(state.workspace(), &rel, &args.path).await?;
    let backend = service.backend();
    let stat = backend
        .stat_path(&resolved)
        .await
        .map_err(|error| error.to_string())?;
    if stat.kind == FileKind::Dir {
        return Err(format!("目标是目录，请用 fs_list: {}", args.path));
    }

    let max_read = service.config().fs.max_read_bytes;
    let read = backend
        .read_file(&resolved, max_read)
        .await
        .map_err(|error| error.to_string())?;
    let looks_text = std::str::from_utf8(&read.data).is_ok() && !read.data.contains(&0);
    let use_text = match args.encoding {
        ReadEncoding::Auto => looks_text,
        ReadEncoding::Text => {
            if std::str::from_utf8(&read.data).is_err() {
                return Err(format!(
                    "文件不是合法 UTF-8 文本，请用 encoding=base64: {}",
                    args.path
                ));
            }
            true
        }
        ReadEncoding::Base64 => false,
    };

    if use_text {
        let text = std::str::from_utf8(&read.data)
            .map_err(|_| format!("文件不是合法 UTF-8 文本: {}", args.path))?;
        let lines: Vec<&str> = text.lines().collect();
        let total_lines = lines.len();
        let offset = args.offset.unwrap_or(0) as usize;
        let limit = args.limit.unwrap_or(200);
        if limit == 0 {
            return Err("limit 必须大于 0".to_string());
        }
        let max_lines = service.config().fs.max_read_lines;
        if limit > max_lines {
            return Err(format!("limit 不能超过 {max_lines} 行"));
        }
        let selected: Vec<&str> = lines.iter().skip(offset).take(limit).copied().collect();
        let content = selected.join("\n");
        let more_lines = offset.saturating_add(selected.len()) < total_lines;
        pretty(json!({
            "path": args.path,
            "encoding": "utf8",
            "content": content,
            "offset": offset,
            "limit": limit,
            "total_lines": total_lines,
            "size": read.size,
            "truncated": read.truncated || more_lines,
            "truncated_by_size": read.truncated,
        }))
    } else {
        let offset = args.offset.unwrap_or(0) as usize;
        let limit = args.limit.unwrap_or(max_read);
        if limit == 0 {
            return Err("limit 必须大于 0".to_string());
        }
        if limit > max_read {
            return Err(format!("limit 不能超过单次读取上限 {max_read} 字节"));
        }
        let start = offset.min(read.data.len());
        let end = start.saturating_add(limit).min(read.data.len());
        let encoded = STANDARD.encode(&read.data[start..end]);
        pretty(json!({
            "path": args.path,
            "encoding": "base64",
            "content": encoded,
            "offset": start,
            "limit": limit,
            "size": read.size,
            "truncated": read.truncated || (end as u64) < read.size,
            "truncated_by_size": read.truncated,
        }))
    }
}

/// `fs_write` 实现。
pub async fn write(
    service: &Service,
    state: &TenantState,
    args: WriteArgs,
) -> Result<String, String> {
    let rel = normalize_relative(&args.path)?;
    if rel.as_os_str().is_empty() {
        return Err("fs_write 需要文件路径，不能是工作目录".to_string());
    }
    let data = match args.encoding {
        WriteEncoding::Utf8 => args.content.into_bytes(),
        WriteEncoding::Base64 => STANDARD
            .decode(args.content.as_bytes())
            .map_err(|error| format!("content 不是合法 base64: {error}"))?,
    };
    let max_write = service.config().fs.max_write_bytes;
    if data.len() > max_write {
        return Err(format!(
            "写入内容 {} 字节超过上限 {max_write} 字节",
            data.len()
        ));
    }
    let target = resolve_for_create(state.workspace(), &rel, &args.path).await?;
    let backend = service.backend();
    if let Some(parent) = target.parent() {
        backend
            .create_dir_all(parent)
            .await
            .map_err(|error| format!("创建父目录失败: {error}"))?;
    }
    backend
        .write_file(&target, &data)
        .await
        .map_err(|error| error.to_string())?;
    pretty(json!({
        "path": args.path,
        "bytes_written": data.len(),
    }))
}

/// `fs_edit` 实现。
pub async fn edit(
    service: &Service,
    state: &TenantState,
    args: EditArgs,
) -> Result<String, String> {
    let rel = normalize_relative(&args.path)?;
    if rel.as_os_str().is_empty() {
        return Err("fs_edit 需要文件路径，不能是工作目录".to_string());
    }
    if args.old_string.is_empty() {
        return Err("old_string 不能为空".to_string());
    }
    let resolved = resolve_existing(state.workspace(), &rel, &args.path).await?;
    let backend = service.backend();
    let max_write = service.config().fs.max_write_bytes;
    let read_limit = max_write.max(service.config().fs.max_read_bytes);
    let read = backend
        .read_file(&resolved, read_limit)
        .await
        .map_err(|error| error.to_string())?;
    if read.truncated {
        return Err(format!(
            "文件超过编辑大小上限 {read_limit} 字节: {}",
            args.path
        ));
    }
    let text = String::from_utf8(read.data)
        .map_err(|_| format!("只能编辑 UTF-8 文本文件: {}", args.path))?;
    let count = text.matches(&args.old_string).count();
    if count == 0 {
        return Err(format!("文件中没有找到 old_string: {}", args.path));
    }
    let (new_text, replaced) = if args.replace_all {
        (text.replace(&args.old_string, &args.new_string), count)
    } else {
        if count > 1 {
            return Err(format!(
                "old_string 在文件中出现 {count} 次，请提供更多上下文或设置 replace_all=true"
            ));
        }
        (text.replacen(&args.old_string, &args.new_string, 1), 1)
    };
    if new_text.len() > max_write {
        return Err(format!(
            "编辑后大小 {} 字节超过写入上限 {max_write} 字节",
            new_text.len()
        ));
    }
    backend
        .write_file(&resolved, new_text.as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    pretty(json!({
        "path": args.path,
        "replaced": replaced,
        "bytes_written": new_text.len(),
    }))
}

/// `fs_list` 实现。
pub async fn list(
    service: &Service,
    state: &TenantState,
    args: ListArgs,
) -> Result<String, String> {
    let path_input = if args.path.trim().is_empty() {
        ".".to_string()
    } else {
        args.path.clone()
    };
    let rel = normalize_relative(&path_input)?;
    let resolved = resolve_existing(state.workspace(), &rel, &path_input).await?;
    let backend = service.backend();
    let stat = backend
        .stat_path(&resolved)
        .await
        .map_err(|error| error.to_string())?;
    if stat.kind != FileKind::Dir {
        return Err(format!("不是目录: {path_input}"));
    }
    if let Some(requested) = args.max_depth {
        if requested == 0 || requested > MAX_LIST_DEPTH {
            return Err(format!("max_depth 必须在 1..={MAX_LIST_DEPTH} 之间"));
        }
        if !args.recursive && requested > 1 {
            return Err("max_depth 大于 1 时需要 recursive=true".to_string());
        }
    }
    let depth = if args.recursive {
        args.max_depth.unwrap_or(3)
    } else {
        1
    };
    let max_entries = service.config().fs.max_list_entries;

    struct Pending {
        abs: PathBuf,
        rel: PathBuf,
        depth_left: usize,
    }

    let mut stack = vec![Pending {
        abs: resolved,
        rel,
        depth_left: depth,
    }];
    let mut entries = Vec::new();
    let mut truncated = false;

    while let Some(dir) = stack.pop() {
        if truncated {
            break;
        }
        let children = backend
            .list_dir(&dir.abs)
            .await
            .map_err(|error| format!("列举目录 {} 失败: {error}", dir.rel.display()))?;
        for child in children {
            if entries.len() >= max_entries {
                truncated = true;
                break;
            }
            let child_rel = if dir.rel.as_os_str().is_empty() {
                PathBuf::from(&child.name)
            } else {
                dir.rel.join(&child.name)
            };
            let child_rel_text = child_rel.to_string_lossy().into_owned();
            entries.push(json!({
                "path": child_rel_text,
                "name": child.name,
                "kind": child.kind.as_str(),
                "size": child.size,
            }));
            if child.kind == FileKind::Dir && dir.depth_left > 1 {
                stack.push(Pending {
                    abs: dir.abs.join(&child.name),
                    rel: child_rel,
                    depth_left: dir.depth_left - 1,
                });
            }
        }
    }

    entries.sort_by(|left, right| {
        left["path"]
            .as_str()
            .unwrap_or_default()
            .cmp(right["path"].as_str().unwrap_or_default())
    });
    pretty(json!({
        "path": path_input,
        "entries": entries,
        "truncated": truncated,
    }))
}

/// `fs_stat` 实现。
pub async fn stat(
    service: &Service,
    state: &TenantState,
    args: StatArgs,
) -> Result<String, String> {
    let rel = normalize_relative(&args.path)?;
    let resolved = resolve_existing(state.workspace(), &rel, &args.path).await?;
    let backend = service.backend();
    let metadata = backend
        .stat_path(&resolved)
        .await
        .map_err(|error| error.to_string())?;
    let symlink = if rel.as_os_str().is_empty() {
        false
    } else {
        let base = canonical_root(state.workspace()).await?;
        backend
            .stat_path(&base.join(&rel))
            .await
            .map(|stat| stat.kind == FileKind::Symlink)
            .unwrap_or(false)
    };
    pretty(json!({
        "path": args.path,
        "kind": metadata.kind.as_str(),
        "size": metadata.size,
        "symlink": symlink,
    }))
}

/// `fs_mkdir` 实现。
pub async fn mkdir(
    service: &Service,
    state: &TenantState,
    args: MkdirArgs,
) -> Result<String, String> {
    let rel = normalize_relative(&args.path)?;
    if rel.as_os_str().is_empty() {
        return pretty(json!({"path": args.path, "created": false}));
    }
    let target = resolve_for_create(state.workspace(), &rel, &args.path).await?;
    let backend = service.backend();
    match backend.stat_path(&target).await {
        Ok(stat) if stat.kind == FileKind::Dir => {
            pretty(json!({"path": args.path, "created": false}))
        }
        Ok(_) => Err(format!("路径已存在且不是目录: {}", args.path)),
        Err(error) if is_not_found_error(&error) => {
            backend
                .create_dir_all(&target)
                .await
                .map_err(|error| format!("创建目录失败: {error}"))?;
            pretty(json!({"path": args.path, "created": true}))
        }
        Err(error) => Err(error.to_string()),
    }
}

/// `fs_remove` 实现。
pub async fn remove(
    service: &Service,
    state: &TenantState,
    args: RemoveArgs,
) -> Result<String, String> {
    let rel = normalize_relative(&args.path)?;
    if rel.as_os_str().is_empty() {
        return Err("不能删除工作目录本身".to_string());
    }
    let target = resolve_for_remove(state.workspace(), &rel, &args.path).await?;
    service
        .backend()
        .remove_path(&target, args.recursive)
        .await
        .map_err(|error| error.to_string())?;
    pretty(json!({"path": args.path, "removed": true}))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::backend::mock::MockBackend;
    use crate::config::Config;
    use crate::service::Service;
    use crate::test_util::TempDir;

    fn parse(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap()
    }

    async fn setup() -> (TempDir, Arc<MockBackend>, Service, Arc<TenantState>) {
        setup_with(Config::default()).await
    }

    async fn setup_with(config: Config) -> (TempDir, Arc<MockBackend>, Service, Arc<TenantState>) {
        let dir = TempDir::new("fs");
        let backend = Arc::new(MockBackend::new());
        let mut config = config;
        config.workspace_root = dir.0.join("workspaces").to_string_lossy().into_owned();
        let service = Service::new(config, backend.clone()).unwrap();
        let state = service.ensure_ready("alice").await.unwrap();
        (dir, backend, service, state)
    }

    #[test]
    fn 路径规范化拒绝穿越与出界() {
        assert_eq!(normalize_relative("a/b").unwrap(), PathBuf::from("a/b"));
        assert_eq!(normalize_relative("./a/./b").unwrap(), PathBuf::from("a/b"));
        assert_eq!(
            normalize_relative("/workspace/a/b").unwrap(),
            PathBuf::from("a/b")
        );
        assert_eq!(normalize_relative("/workspace").unwrap(), PathBuf::new());
        assert_eq!(normalize_relative(".").unwrap(), PathBuf::new());
        for bad in [
            "",
            "../x",
            "a/../b",
            "/etc/passwd",
            "/workspace/../etc",
            "/workspacex/a",
            "a\0b",
        ] {
            assert!(normalize_relative(bad).is_err(), "应拒绝 {bad:?}");
        }
    }

    #[tokio::test]
    async fn 读写编辑列举删除基本流程() {
        let (_dir, _backend, service, state) = setup().await;

        let created = write(
            &service,
            &state,
            WriteArgs {
                path: "dir/sub/a.txt".to_string(),
                content: "hello\nworld\nmore\n".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        assert_eq!(parse(&created)["bytes_written"], 17);
        let abs = state.workspace().join("dir/sub/a.txt");
        assert_eq!(
            std::fs::read_to_string(&abs).unwrap(),
            "hello\nworld\nmore\n"
        );

        let read_text = read(
            &service,
            &state,
            ReadArgs {
                path: "/workspace/dir/sub/a.txt".to_string(),
                offset: Some(1),
                limit: Some(1),
                encoding: ReadEncoding::Auto,
            },
        )
        .await
        .unwrap();
        let value = parse(&read_text);
        assert_eq!(value["encoding"], "utf8");
        assert_eq!(value["content"], "world");
        assert_eq!(value["total_lines"], 3);
        assert_eq!(value["truncated"], true);

        let stat_text = stat(
            &service,
            &state,
            StatArgs {
                path: "dir/sub/a.txt".to_string(),
            },
        )
        .await
        .unwrap();
        let value = parse(&stat_text);
        assert_eq!(value["kind"], "file");
        assert_eq!(value["size"], 17);
        assert_eq!(value["symlink"], false);

        let list_text = list(
            &service,
            &state,
            ListArgs {
                path: "dir".to_string(),
                recursive: true,
                max_depth: None,
            },
        )
        .await
        .unwrap();
        let value = parse(&list_text);
        let entries = value["entries"].as_array().unwrap();
        let paths: Vec<&str> = entries
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, vec!["dir/sub", "dir/sub/a.txt"]);
        assert_eq!(value["truncated"], false);

        let list_one = list(
            &service,
            &state,
            ListArgs {
                path: ".".to_string(),
                recursive: false,
                max_depth: None,
            },
        )
        .await
        .unwrap();
        let value = parse(&list_one);
        assert_eq!(value["entries"].as_array().unwrap().len(), 1);
        assert_eq!(value["entries"][0]["path"], "dir");

        let edited = edit(
            &service,
            &state,
            EditArgs {
                path: "dir/sub/a.txt".to_string(),
                old_string: "world".to_string(),
                new_string: "iris".to_string(),
                replace_all: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(parse(&edited)["replaced"], 1);
        let read_after = parse(
            &read(
                &service,
                &state,
                ReadArgs {
                    path: "dir/sub/a.txt".to_string(),
                    offset: None,
                    limit: None,
                    encoding: ReadEncoding::Auto,
                },
            )
            .await
            .unwrap(),
        );
        assert!(read_after["content"].as_str().unwrap().contains("iris"));

        let made = parse(
            &mkdir(
                &service,
                &state,
                MkdirArgs {
                    path: "empty/deep".to_string(),
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(made["created"], true);
        let made_again = parse(
            &mkdir(
                &service,
                &state,
                MkdirArgs {
                    path: "empty/deep".to_string(),
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(made_again["created"], false);

        let error = remove(
            &service,
            &state,
            RemoveArgs {
                path: "dir".to_string(),
                recursive: false,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("recursive=true"), "实际: {error}");

        remove(
            &service,
            &state,
            RemoveArgs {
                path: "dir".to_string(),
                recursive: true,
            },
        )
        .await
        .unwrap();
        assert!(!state.workspace().join("dir").exists());

        let error = remove(
            &service,
            &state,
            RemoveArgs {
                path: ".".to_string(),
                recursive: true,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("工作目录本身"), "实际: {error}");
    }

    #[tokio::test]
    async fn 编辑匹配次数与错误() {
        let (_dir, _backend, service, state) = setup().await;
        write(
            &service,
            &state,
            WriteArgs {
                path: "e.txt".to_string(),
                content: "a a a".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        let error = edit(
            &service,
            &state,
            EditArgs {
                path: "e.txt".to_string(),
                old_string: "a".to_string(),
                new_string: "b".to_string(),
                replace_all: false,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("出现 3 次"), "实际: {error}");

        let edited = parse(
            &edit(
                &service,
                &state,
                EditArgs {
                    path: "e.txt".to_string(),
                    old_string: "a".to_string(),
                    new_string: "b".to_string(),
                    replace_all: true,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(edited["replaced"], 3);
        assert_eq!(
            std::fs::read_to_string(state.workspace().join("e.txt")).unwrap(),
            "b b b"
        );

        let error = edit(
            &service,
            &state,
            EditArgs {
                path: "e.txt".to_string(),
                old_string: "zzz".to_string(),
                new_string: "x".to_string(),
                replace_all: false,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("没有找到"), "实际: {error}");
        let error = edit(
            &service,
            &state,
            EditArgs {
                path: "e.txt".to_string(),
                old_string: String::new(),
                new_string: "x".to_string(),
                replace_all: false,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("old_string 不能为空"), "实际: {error}");
    }

    #[tokio::test]
    async fn base64_二进制往返与字节切片() {
        let (_dir, _backend, service, state) = setup().await;
        let raw = vec![0u8, 159, 146, 150, 255];
        let encoded = STANDARD.encode(&raw);
        write(
            &service,
            &state,
            WriteArgs {
                path: "bin/data.bin".to_string(),
                content: encoded,
                encoding: WriteEncoding::Base64,
            },
        )
        .await
        .unwrap();

        let read_json = parse(
            &read(
                &service,
                &state,
                ReadArgs {
                    path: "bin/data.bin".to_string(),
                    offset: None,
                    limit: None,
                    encoding: ReadEncoding::Auto,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(read_json["encoding"], "base64");
        let decoded = STANDARD
            .decode(read_json["content"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded, raw);

        let part = parse(
            &read(
                &service,
                &state,
                ReadArgs {
                    path: "bin/data.bin".to_string(),
                    offset: Some(1),
                    limit: Some(2),
                    encoding: ReadEncoding::Base64,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(
            STANDARD.decode(part["content"].as_str().unwrap()).unwrap(),
            vec![159, 146]
        );
        assert_eq!(part["truncated"], true);

        let error = read(
            &service,
            &state,
            ReadArgs {
                path: "bin/data.bin".to_string(),
                offset: None,
                limit: None,
                encoding: ReadEncoding::Text,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("UTF-8"), "实际: {error}");
    }

    #[tokio::test]
    async fn 单次读写大小限制() {
        let mut config = Config::default();
        config.fs.max_write_bytes = 10;
        config.fs.max_read_bytes = 5;
        let (_dir, _backend, service, state) = setup_with(config).await;

        let error = write(
            &service,
            &state,
            WriteArgs {
                path: "big.txt".to_string(),
                content: "12345678901".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("超过上限"), "实际: {error}");

        write(
            &service,
            &state,
            WriteArgs {
                path: "big.txt".to_string(),
                content: "1234567890".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        let read_json = parse(
            &read(
                &service,
                &state,
                ReadArgs {
                    path: "big.txt".to_string(),
                    offset: None,
                    limit: None,
                    encoding: ReadEncoding::Auto,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(read_json["content"], "12345");
        assert_eq!(read_json["truncated_by_size"], true);
        assert_eq!(read_json["size"], 10);

        let error = read(
            &service,
            &state,
            ReadArgs {
                path: "big.txt".to_string(),
                offset: None,
                limit: Some(9999),
                encoding: ReadEncoding::Auto,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("limit 不能超过"), "实际: {error}");

        // 不存在、目录、类型不匹配等错误。
        let error = read(
            &service,
            &state,
            ReadArgs {
                path: "nope.txt".to_string(),
                offset: None,
                limit: None,
                encoding: ReadEncoding::Auto,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("路径不存在"), "实际: {error}");

        mkdir(
            &service,
            &state,
            MkdirArgs {
                path: "adir".to_string(),
            },
        )
        .await
        .unwrap();
        let error = read(
            &service,
            &state,
            ReadArgs {
                path: "adir".to_string(),
                offset: None,
                limit: None,
                encoding: ReadEncoding::Auto,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("目录"), "实际: {error}");

        let error = write(
            &service,
            &state,
            WriteArgs {
                path: "adir".to_string(),
                content: "x".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("目录"), "实际: {error}");

        let error = mkdir(
            &service,
            &state,
            MkdirArgs {
                path: "big.txt".to_string(),
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("不是目录"), "实际: {error}");

        let error = list(
            &service,
            &state,
            ListArgs {
                path: "big.txt".to_string(),
                recursive: false,
                max_depth: None,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("不是目录"), "实际: {error}");

        let error = list(
            &service,
            &state,
            ListArgs {
                path: ".".to_string(),
                recursive: false,
                max_depth: Some(3),
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("recursive=true"), "实际: {error}");

        let stat_root = parse(
            &stat(
                &service,
                &state,
                StatArgs {
                    path: ".".to_string(),
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(stat_root["kind"], "dir");
    }

    #[tokio::test]
    async fn 符号链接逃逸被拒绝_内部链接只读() {
        let (dir, _backend, service, state) = setup().await;
        let outside = dir.0.join("outside.txt");
        std::fs::write(&outside, "secret").unwrap();
        let outside_dir = dir.0.join("outside-dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("x.txt"), "x").unwrap();

        let workspace = state.workspace().to_path_buf();
        symlink(&outside, workspace.join("escape.txt")).unwrap();
        symlink(&outside_dir, workspace.join("escape-dir")).unwrap();

        let error = write(
            &service,
            &state,
            WriteArgs {
                path: "../outside.txt".to_string(),
                content: "hacked".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains(".."), "实际: {error}");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret");

        let error = write(
            &service,
            &state,
            WriteArgs {
                path: "/etc/passwd".to_string(),
                content: "x".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("超出工作目录"), "实际: {error}");

        let error = read(
            &service,
            &state,
            ReadArgs {
                path: "escape.txt".to_string(),
                offset: None,
                limit: None,
                encoding: ReadEncoding::Auto,
            },
        )
        .await
        .unwrap_err();
        assert!(
            error.contains("逃逸") || error.contains("超出工作目录"),
            "实际: {error}"
        );

        let error = write(
            &service,
            &state,
            WriteArgs {
                path: "escape.txt".to_string(),
                content: "x".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("符号链接"), "实际: {error}");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret");

        assert!(
            stat(
                &service,
                &state,
                StatArgs {
                    path: "escape.txt".to_string()
                }
            )
            .await
            .is_err()
        );
        assert!(
            list(
                &service,
                &state,
                ListArgs {
                    path: "escape-dir".to_string(),
                    recursive: false,
                    max_depth: None,
                }
            )
            .await
            .is_err()
        );

        // 删除符号链接只删链接本身，不碰外部目标。
        remove(
            &service,
            &state,
            RemoveArgs {
                path: "escape-dir".to_string(),
                recursive: true,
            },
        )
        .await
        .unwrap();
        assert!(!workspace.join("escape-dir").exists());
        assert!(outside_dir.exists());
        remove(
            &service,
            &state,
            RemoveArgs {
                path: "escape.txt".to_string(),
                recursive: false,
            },
        )
        .await
        .unwrap();
        assert!(!workspace.join("escape.txt").exists());
        assert!(outside.exists());

        // 工作目录内部符号链接：读允许，写拒绝，stat 标记 symlink。
        write(
            &service,
            &state,
            WriteArgs {
                path: "real.txt".to_string(),
                content: "inside".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        symlink("real.txt", workspace.join("inner-link.txt")).unwrap();
        let inner = parse(
            &read(
                &service,
                &state,
                ReadArgs {
                    path: "inner-link.txt".to_string(),
                    offset: None,
                    limit: None,
                    encoding: ReadEncoding::Auto,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(inner["content"], "inside");
        let error = write(
            &service,
            &state,
            WriteArgs {
                path: "inner-link.txt".to_string(),
                content: "x".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("符号链接"), "实际: {error}");
        let link_stat = parse(
            &stat(
                &service,
                &state,
                StatArgs {
                    path: "inner-link.txt".to_string(),
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(link_stat["symlink"], true);
        assert_eq!(link_stat["kind"], "file");
    }
}
