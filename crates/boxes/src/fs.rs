//! fs 工具：限制在租户工作目录（容器内 `/workspace`）内读写文件。
//!
//! 宿主上的租户工作目录以 bind 方式挂到容器 `/workspace`，两边看到同一份
//! 文件；文件操作直接作用于该宿主目录，无需经过 Podman archive API。安全
//! 边界靠目录 FD + `openat2`：语法层拒绝 `..`、工作目录外的绝对路径与 NUL，
//! 再从可信工作目录 FD 出发逐段打开并在已打开 FD 上做 I/O（`RESOLVE_BENEATH`
//! 拒绝符号链接逃逸，写入/创建加 `NO_SYMLINKS`/`O_NOFOLLOW`），并限制单次
//! 读写大小。这不是任意容器系统文件访问工具。

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::json;

use crate::backend::{FileKind, WORKSPACE_MOUNT};
use crate::fs_safe::{self, FsError};
use crate::service::{Service, TenantState};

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

fn not_found(original: &str) -> String {
    format!("路径不存在: {original}")
}

fn escape_message(original: &str) -> String {
    format!("路径 {original} 超出工作目录 {WORKSPACE_MOUNT}（符号链接或路径逃逸被拒绝）")
}

fn symlink_write_message(original: &str) -> String {
    format!("不允许通过符号链接写入或修改: {original}")
}

fn resolve_error(error: FsError, original: &str) -> String {
    match error {
        FsError::NotFound => not_found(original),
        FsError::Escape | FsError::Symlink => escape_message(original),
        FsError::NotDir => format!("解析路径 {original} 失败: 不是目录"),
        FsError::IsDir => format!("目标是目录，请用 fs_list: {original}"),
        FsError::NotRegular => format!("不是普通文件: {original}"),
        FsError::NotEmpty => format!("目录非空，需要 recursive=true 才能删除: {original}"),
        FsError::Io(error) => format!("解析路径 {original} 失败: {error}"),
    }
}

fn write_error(error: FsError, original: &str) -> String {
    match error {
        FsError::NotFound => not_found(original),
        FsError::Escape | FsError::Symlink => symlink_write_message(original),
        FsError::IsDir => format!("目标是目录，不能写入: {original}"),
        FsError::NotDir => format!("路径 {original} 的父级不是目录"),
        FsError::NotRegular => format!("不是普通文件: {original}"),
        FsError::NotEmpty => format!("目录非空，需要 recursive=true 才能删除: {original}"),
        FsError::Io(error) => format!("操作路径 {original} 失败: {error}"),
    }
}

fn open_root(workspace: &Path) -> Result<OwnedFd, String> {
    fs_safe::open_root(workspace).map_err(|error| match error {
        FsError::Io(error) => format!("工作目录不可用（{}）: {error}", workspace.display()),
        other => format!(
            "工作目录不可用（{}）: {}",
            workspace.display(),
            resolve_error(other, &workspace.display().to_string())
        ),
    })
}

fn blocking_error(error: tokio::task::JoinError) -> String {
    format!("内部错误: {error}")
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
    let workspace = state.workspace().to_path_buf();
    let max_read = service.config().fs.max_read_bytes;
    let max_lines = service.config().fs.max_read_lines;
    tokio::task::spawn_blocking(move || read_blocking(&workspace, &rel, args, max_read, max_lines))
        .await
        .map_err(blocking_error)?
}

fn read_blocking(
    workspace: &Path,
    rel: &Path,
    args: ReadArgs,
    max_read: usize,
    max_read_lines: usize,
) -> Result<String, String> {
    let root = open_root(workspace)?;
    let mut file =
        fs_safe::open_file_read(&root, rel).map_err(|error| resolve_error(error, &args.path))?;
    let size = file
        .metadata()
        .map_err(|error| format!("读取文件信息失败: {error}"))?
        .len();

    // 自动判断编码只看最多 max_read 字节的前缀；流式文本读取不受首块限制。
    let prefix_len = size.min(max_read as u64) as usize;
    let mut prefix = vec![0u8; prefix_len];
    if prefix_len > 0 {
        file.seek(SeekFrom::Start(0))
            .map_err(|error| format!("读取文件失败: {error}"))?;
        let mut filled = 0usize;
        while filled < prefix_len {
            let read = file
                .read(&mut prefix[filled..])
                .map_err(|error| format!("读取文件失败: {error}"))?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        prefix.truncate(filled);
    }
    let contains_nul = prefix.contains(&0);
    let utf8_error = std::str::from_utf8(&prefix).err();
    let utf8_ok = utf8_error.is_none();
    // 前缀恰好在多字节字符中间截断时，文件后面还有内容，按文本处理。
    let incomplete_tail = matches!(
        &utf8_error,
        Some(error) if error.error_len().is_none() && prefix.len() == max_read && size > max_read as u64
    );
    let looks_text = !contains_nul && (utf8_ok || incomplete_tail);
    let use_text = match args.encoding {
        ReadEncoding::Auto => looks_text,
        ReadEncoding::Text => {
            if !utf8_ok && !incomplete_tail {
                return Err(format!(
                    "文件不是合法 UTF-8 文本，请用 encoding=base64: {}",
                    args.path
                ));
            }
            true
        }
        ReadEncoding::Base64 => false,
    };
    let truncated_by_size = size > max_read as u64;

    if use_text {
        let offset = usize::try_from(args.offset.unwrap_or(0)).unwrap_or(usize::MAX);
        let limit = args.limit.unwrap_or(200);
        if limit == 0 {
            return Err("limit 必须大于 0".to_string());
        }
        if limit > max_read_lines {
            return Err(format!("limit 不能超过 {max_read_lines} 行"));
        }
        file.seek(SeekFrom::Start(0))
            .map_err(|error| format!("读取文件失败: {error}"))?;
        let mut reader = BufReader::new(file);
        let mut total_lines = 0usize;
        let mut selected_count = 0usize;
        let mut content = String::new();
        let mut captured_bytes = 0usize;
        let mut capped = false;
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            let read = reader
                .read_until(b'\n', &mut buffer)
                .map_err(|error| format!("读取文件失败: {error}"))?;
            if read == 0 {
                break;
            }
            if buffer.last() == Some(&b'\n') {
                buffer.pop();
                if buffer.last() == Some(&b'\r') {
                    buffer.pop();
                }
            }
            let line = std::str::from_utf8(&buffer)
                .map_err(|_| format!("文件不是合法 UTF-8 文本: {}", args.path))?;
            if total_lines >= offset && selected_count < limit {
                selected_count += 1;
                if !capped {
                    if selected_count > 1 {
                        if captured_bytes >= max_read {
                            capped = true;
                        } else {
                            content.push('\n');
                            captured_bytes += 1;
                        }
                    }
                    if !capped {
                        let available = max_read.saturating_sub(captured_bytes);
                        let mut take = line.len().min(available);
                        while take > 0 && !line.is_char_boundary(take) {
                            take -= 1;
                        }
                        content.push_str(&line[..take]);
                        captured_bytes += take;
                        if take < line.len() {
                            capped = true;
                        }
                    }
                }
            }
            total_lines += 1;
        }
        let more_lines = offset.saturating_add(selected_count) < total_lines;
        pretty(json!({
            "path": args.path,
            "encoding": "utf8",
            "content": content,
            "offset": offset,
            "limit": limit,
            "total_lines": total_lines,
            "size": size,
            "truncated": truncated_by_size || more_lines || capped,
            "truncated_by_size": truncated_by_size,
        }))
    } else {
        let offset = args.offset.unwrap_or(0);
        let limit = args.limit.unwrap_or(max_read);
        if limit == 0 {
            return Err("limit 必须大于 0".to_string());
        }
        if limit > max_read {
            return Err(format!("limit 不能超过单次读取上限 {max_read} 字节"));
        }
        let start = offset.min(size);
        let mut data = Vec::new();
        if start < size {
            file.seek(SeekFrom::Start(start))
                .map_err(|error| format!("读取文件失败: {error}"))?;
            let remaining = (size - start).min(limit as u64) as usize;
            data.resize(remaining, 0);
            let mut filled = 0usize;
            while filled < remaining {
                let read = file
                    .read(&mut data[filled..])
                    .map_err(|error| format!("读取文件失败: {error}"))?;
                if read == 0 {
                    break;
                }
                filled += read;
            }
            data.truncate(filled);
        }
        let end = start.saturating_add(data.len() as u64);
        let encoded = STANDARD.encode(&data);
        pretty(json!({
            "path": args.path,
            "encoding": "base64",
            "content": encoded,
            "offset": start,
            "limit": limit,
            "size": size,
            "truncated": truncated_by_size || end < size,
            "truncated_by_size": truncated_by_size,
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
    let workspace = state.workspace().to_path_buf();
    let original = args.path.clone();
    let bytes_written = data.len();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let root = open_root(&workspace)?;
        let mut file =
            fs_safe::open_file_write(&root, &rel).map_err(|error| write_error(error, &original))?;
        file.write_all(&data)
            .map_err(|error| format!("写入文件失败: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("同步文件失败: {error}"))?;
        Ok(())
    })
    .await
    .map_err(blocking_error)??;
    pretty(json!({
        "path": args.path,
        "bytes_written": bytes_written,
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
    let workspace = state.workspace().to_path_buf();
    let max_write = service.config().fs.max_write_bytes;
    let read_limit = max_write.max(service.config().fs.max_read_bytes);
    let path_display = args.path.clone();
    let old_string = args.old_string.clone();
    let new_string = args.new_string.clone();
    let replace_all = args.replace_all;
    let (replaced, bytes_written) = tokio::task::spawn_blocking(move || -> Result<(usize, usize), String> {
        let root = open_root(&workspace)?;
        let mut file = fs_safe::open_file_edit(&root, &rel)
            .map_err(|error| write_error(error, &path_display))?;
        let meta = file
            .metadata()
            .map_err(|error| format!("读取文件信息失败: {error}"))?;
        if meta.len() > read_limit as u64 {
            return Err(format!(
                "文件超过编辑大小上限 {read_limit} 字节: {path_display}"
            ));
        }
        let mut data = Vec::new();
        file.seek(SeekFrom::Start(0))
            .map_err(|error| format!("读取文件失败: {error}"))?;
        file.read_to_end(&mut data)
            .map_err(|error| format!("读取文件失败: {error}"))?;
        let text = String::from_utf8(data)
            .map_err(|_| format!("只能编辑 UTF-8 文本文件: {path_display}"))?;
        let count = text.matches(&old_string).count();
        if count == 0 {
            return Err(format!("文件中没有找到 old_string: {path_display}"));
        }
        let (new_text, replaced) = if replace_all {
            (text.replace(&old_string, &new_string), count)
        } else {
            if count > 1 {
                return Err(format!(
                    "old_string 在文件中出现 {count} 次，请提供更多上下文或设置 replace_all=true"
                ));
            }
            (text.replacen(&old_string, &new_string, 1), 1)
        };
        if new_text.len() > max_write {
            return Err(format!(
                "编辑后大小 {} 字节超过写入上限 {max_write} 字节",
                new_text.len()
            ));
        }
        file.seek(SeekFrom::Start(0))
            .map_err(|error| format!("写入文件失败: {error}"))?;
        file.set_len(0)
            .map_err(|error| format!("写入文件失败: {error}"))?;
        file.write_all(new_text.as_bytes())
            .map_err(|error| format!("写入文件失败: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("同步文件失败: {error}"))?;
        Ok((replaced, new_text.len()))
    })
    .await
    .map_err(blocking_error)??;
    pretty(json!({
        "path": args.path,
        "replaced": replaced,
        "bytes_written": bytes_written,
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
    let workspace = state.workspace().to_path_buf();
    tokio::task::spawn_blocking(move || {
        list_blocking(&workspace, &rel, &path_input, depth, max_entries)
    })
    .await
    .map_err(blocking_error)?
}

fn list_blocking(
    workspace: &Path,
    rel: &Path,
    path_input: &str,
    depth: usize,
    max_entries: usize,
) -> Result<String, String> {
    let root = open_root(workspace)?;
    let start = fs_safe::open_dir(&root, rel).map_err(|error| match error {
        FsError::NotDir => format!("不是目录: {path_input}"),
        other => resolve_error(other, path_input),
    })?;

    struct Pending {
        dir: OwnedFd,
        rel: PathBuf,
        depth_left: usize,
    }

    let mut stack = vec![Pending {
        dir: start,
        rel: rel.to_path_buf(),
        depth_left: depth,
    }];
    let mut entries = Vec::new();
    let mut truncated = false;

    while let Some(dir) = stack.pop() {
        if truncated {
            break;
        }
        let children = fs_safe::list_dir(&dir.dir).map_err(|error| {
            format!(
                "列举目录 {} 失败: {}",
                dir.rel.display(),
                resolve_error(error, path_input)
            )
        })?;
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
                match fs_safe::open_child_dir(&dir.dir, &child.name) {
                    Ok(fd) => stack.push(Pending {
                        dir: fd,
                        rel: child_rel,
                        depth_left: dir.depth_left - 1,
                    }),
                    Err(FsError::NotFound) | Err(FsError::Symlink) | Err(FsError::Escape) => {}
                    Err(error) => {
                        return Err(format!(
                            "列举目录 {child_rel_text} 失败: {}",
                            resolve_error(error, path_input)
                        ));
                    }
                }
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
    let _ = service;
    let rel = normalize_relative(&args.path)?;
    let workspace = state.workspace().to_path_buf();
    let original = args.path.clone();
    tokio::task::spawn_blocking(move || -> Result<String, String> {
        let root = open_root(&workspace)?;
        let info = fs_safe::stat(&root, &rel).map_err(|error| resolve_error(error, &original))?;
        pretty(json!({
            "path": original,
            "kind": info.kind.as_str(),
            "size": info.size,
            "symlink": info.symlink,
        }))
    })
    .await
    .map_err(blocking_error)?
}

/// `fs_mkdir` 实现。
pub async fn mkdir(
    service: &Service,
    state: &TenantState,
    args: MkdirArgs,
) -> Result<String, String> {
    let _ = service;
    let rel = normalize_relative(&args.path)?;
    if rel.as_os_str().is_empty() {
        return pretty(json!({"path": args.path, "created": false}));
    }
    let workspace = state.workspace().to_path_buf();
    let original = args.path.clone();
    let created = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        let root = open_root(&workspace)?;
        fs_safe::mkdir_all(&root, &rel).map_err(|error| match error {
            FsError::NotDir => format!("路径已存在且不是目录: {original}"),
            FsError::Symlink | FsError::Escape => symlink_write_message(&original),
            other => write_error(other, &original),
        })
    })
    .await
    .map_err(blocking_error)??;
    pretty(json!({"path": args.path, "created": created}))
}

/// `fs_remove` 实现。
pub async fn remove(
    service: &Service,
    state: &TenantState,
    args: RemoveArgs,
) -> Result<String, String> {
    let _ = service;
    let rel = normalize_relative(&args.path)?;
    if rel.as_os_str().is_empty() {
        return Err("不能删除工作目录本身".to_string());
    }
    let workspace = state.workspace().to_path_buf();
    let original = args.path.clone();
    let recursive = args.recursive;
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let root = open_root(&workspace)?;
        fs_safe::remove(&root, &rel, recursive).map_err(|error| match error {
            FsError::NotFound => not_found(&original),
            FsError::NotEmpty => {
                format!("目录非空，需要 recursive=true 才能删除: {original}")
            }
            FsError::Symlink | FsError::Escape => escape_message(&original),
            other => resolve_error(other, &original),
        })
    })
    .await
    .map_err(blocking_error)??;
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

    #[tokio::test]
    async fn 大文件按偏移跨块读取() {
        let mut config = Config::default();
        config.fs.max_read_bytes = 32;
        config.fs.max_read_lines = 100;
        let (_dir, _backend, service, state) = setup_with(config).await;

        // 文本：文件远超 32 字节，偏移到首块之后的行仍能读到。
        let mut lines = String::new();
        for index in 0..20 {
            lines.push_str(&format!("line-{index:02}\n"));
        }
        write(
            &service,
            &state,
            WriteArgs {
                path: "long.txt".to_string(),
                content: lines,
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        let after_block = parse(
            &read(
                &service,
                &state,
                ReadArgs {
                    path: "long.txt".to_string(),
                    offset: Some(15),
                    limit: Some(2),
                    encoding: ReadEncoding::Auto,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(after_block["encoding"], "utf8");
        assert_eq!(after_block["content"], "line-15\nline-16");
        assert_eq!(after_block["total_lines"], 20);
        assert_eq!(after_block["truncated_by_size"], true);

        // base64：按字节偏移 seek 到首块之后。
        let raw: Vec<u8> = (0..100u8).collect();
        write(
            &service,
            &state,
            WriteArgs {
                path: "blob.bin".to_string(),
                content: STANDARD.encode(&raw),
                encoding: WriteEncoding::Base64,
            },
        )
        .await
        .unwrap();
        let slice = parse(
            &read(
                &service,
                &state,
                ReadArgs {
                    path: "blob.bin".to_string(),
                    offset: Some(70),
                    limit: Some(10),
                    encoding: ReadEncoding::Base64,
                },
            )
            .await
            .unwrap(),
        );
        let decoded = STANDARD.decode(slice["content"].as_str().unwrap()).unwrap();
        assert_eq!(decoded, raw[70..80]);
        assert_eq!(slice["offset"], 70);
        assert_eq!(slice["truncated"], true);
    }
}
