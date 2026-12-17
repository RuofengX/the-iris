//! fs 工具：限制在租户工作目录（容器内 `/workspace`）内读写文件。
//!
//! 宿主上的租户工作目录以 bind 方式挂到容器 `/workspace`，两边看到同一份
//! 文件；文件操作直接作用于该宿主目录，无需经过 Podman archive API。
//!
//! 安全边界靠目录 FD + `openat2`（见 [`core::safe_fs`]）：语法层拒绝 `..`、
//! 工作目录外的绝对路径与 NUL，再从可信工作目录 FD 出发逐段打开（`RESOLVE_BENEATH`
//! 拒绝符号链接逃逸，写入/创建加 `NO_SYMLINKS`/`O_NOFOLLOW`），实际 I/O 都作用
//! 在已打开的 FD 上。这不是任意容器系统文件访问工具。
//!
//! 为什么不用 `tokio::fs` 做路径解析：`openat2` 是 FD 相对的，`tokio::fs` 只有
//! 按路径的 API，给不了 `RESOLVE_BENEATH`/`O_NOFOLLOW` 的边界，也做不到「先按
//! FD 打开、再在同一个 FD 上读写」的防竞态做法。所以路径解析用 `rustix` 的
//! `openat2` 同步做完，文件内容读写交给 `tokio::fs::File::from_std`（它内部也是
//! `spawn_blocking`）；目录遍历与递归删除同样是 FD 相对的系统调用，放进
//! `spawn_blocking` 跑。

use std::ffi::CString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rustix::fs::{AtFlags, Mode, OFlags};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::backend::WORKSPACE_MOUNT;
use crate::service::TenantState;
use core::safe_fs::{self, EntryKind, SafeError};

/// 单次 `fs_read` 响应的内容内存上限（按返回的原始字节估算）。
///
/// 这是给共享 boxes 守护进程的固定内存上界，防止一次读 1T 稀疏文件或超大
/// 文件把守护进程 OOM；不是推理类限制：`offset`/`limit` 本来就支持分页，
/// 超过上限时只返回这部分并置 `truncated=true`，调用方接着翻页即可。
const READ_MEMORY_LIMIT_BYTES: usize = 1024 * 1024;
/// 流式读写块大小。
const IO_CHUNK_BYTES: usize = 64 * 1024;
/// 临时文件名计数器，避免同一进程同一时刻并发写冲突。
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 读编码。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WriteEncoding {
    /// UTF-8 文本。
    #[default]
    Utf8,
    /// base64 二进制。
    Base64,
}

/// `fs_read` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    /// 工作目录内的相对路径
    pub path: String,
    /// 文本为行偏移，base64 为字节偏移，默认 0
    #[serde(default)]
    pub offset: Option<u64>,
    /// 文本为行数，base64 为字节数；不给就读到文件末尾
    #[serde(default)]
    pub limit: Option<usize>,
    /// 输出编码，默认 auto
    #[serde(default)]
    pub encoding: ReadEncoding,
}

/// `fs_write` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteArgs {
    /// 工作目录内的相对路径
    pub path: String,
    /// 要写入的内容
    pub content: String,
    /// content 编码，默认 utf8
    #[serde(default)]
    pub encoding: WriteEncoding,
}

fn default_list_path() -> String {
    ".".to_string()
}

/// `fs_list` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListArgs {
    /// 目录相对路径，默认 .
    #[serde(default = "default_list_path")]
    pub path: String,
    /// 是否递归列举，默认 false
    #[serde(default)]
    pub recursive: bool,
    /// 递归时最多进入的子目录层数：0 只列目标目录自身一层（等价 recursive=false），
    /// 1 再进入一层子目录，不给就遍历全部层级
    #[serde(default)]
    pub max_depth: Option<usize>,
}

/// `fs_stat` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatArgs {
    /// 工作目录内的相对路径
    pub path: String,
}

/// `fs_mkdir` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MkdirArgs {
    /// 目录相对路径
    pub path: String,
}

/// `fs_remove` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveArgs {
    /// 要删除的相对路径
    pub path: String,
    /// 递归删除目录，默认 false
    #[serde(default)]
    pub recursive: bool,
}

/// `fs_edit` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditArgs {
    /// 文件相对路径
    pub path: String,
    /// 要替换的文本
    pub old_string: String,
    /// 替换后的文本
    pub new_string: String,
    /// 替换全部出现，默认 false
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

fn kind_str(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::File => "file",
        EntryKind::Dir => "dir",
        EntryKind::Symlink => "symlink",
        EntryKind::Other => "other",
    }
}

fn resolve_error(error: SafeError, original: &str) -> String {
    match error {
        SafeError::NotFound => not_found(original),
        SafeError::Escape | SafeError::Symlink => escape_message(original),
        SafeError::NotDir => format!("解析路径 {original} 失败: 不是目录"),
        SafeError::IsDir => format!("目标是目录，请用 fs_list: {original}"),
        SafeError::NotRegular => format!("不是普通文件: {original}"),
        SafeError::Exists => format!("目标已存在: {original}"),
        SafeError::NotEmpty => format!("目录非空，需要 recursive=true 才能删除: {original}"),
        SafeError::Io(error) => format!("解析路径 {original} 失败: {error}"),
    }
}

fn write_error(error: SafeError, original: &str) -> String {
    match error {
        SafeError::NotFound => not_found(original),
        SafeError::Escape | SafeError::Symlink => symlink_write_message(original),
        SafeError::IsDir => format!("目标是目录，不能写入: {original}"),
        SafeError::NotDir => format!("路径 {original} 的父级不是目录"),
        SafeError::NotRegular => format!("不是普通文件: {original}"),
        SafeError::Exists => format!("目标已存在: {original}"),
        SafeError::NotEmpty => format!("目录非空，需要 recursive=true 才能删除: {original}"),
        SafeError::Io(error) => format!("操作路径 {original} 失败: {error}"),
    }
}

fn open_root(workspace: &Path) -> Result<OwnedFd, String> {
    safe_fs::open_root(workspace).map_err(|error| match error {
        SafeError::Io(error) => format!("工作目录不可用（{}）: {error}", workspace.display()),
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
///
/// `offset`/`limit` 是分页能力：文本按行、base64 按字节；不给 `limit` 读到末尾，
/// `truncated` 表示还有更多内容没返回。读取是在已打开的 FD 上定位后按区间读，
/// 文本逐块扫描边读边数行，不把整份大文件读进内存；单次返回的内存上界见
/// [`READ_MEMORY_LIMIT_BYTES`]（保护共享守护进程，不是推理类限制）。
pub async fn read(state: &TenantState, args: ReadArgs) -> Result<String, String> {
    let rel = normalize_relative(&args.path)?;
    if rel.as_os_str().is_empty() {
        return Err("fs_read 需要文件路径，不能是工作目录".to_string());
    }
    let workspace = state.workspace().to_path_buf();
    let original = args.path.clone();
    let path_field = args.path.clone();
    let encoding = args.encoding;
    let offset = args.offset;
    let limit = args.limit;
    // openat2 是同步系统调用，放进阻塞线程池，不占 Tokio worker。
    tokio::task::spawn_blocking(move || -> Result<String, String> {
        let root = open_root(&workspace)?;
        let mut file = safe_fs::open_file_read(&root, &rel)
            .map_err(|error| resolve_error(error, &original))?;
        let size = file
            .metadata()
            .map_err(|error| format!("读取文件信息失败: {error}"))?
            .len();
        let not_text = || {
            format!(
                "文件不是 UTF-8 文本（含 NUL 字节或不是合法 UTF-8），请用 encoding=base64: {original}"
            )
        };
        match encoding {
            ReadEncoding::Base64 => read_base64(&mut file, size, offset, limit, &path_field),
            ReadEncoding::Text => {
                file.seek(SeekFrom::Start(0))
                    .map_err(|error| format!("读取文件失败: {error}"))?;
                match scan_text(&mut file, offset, limit, &original)? {
                    TextScan::Text {
                        content,
                        total_lines,
                        start,
                        end,
                    } => pretty(json!({
                        "path": path_field,
                        "encoding": "utf8",
                        "content": content,
                        "offset": start,
                        "limit": end - start,
                        "total_lines": total_lines,
                        "size": size,
                        "truncated": end < total_lines,
                    })),
                    TextScan::NotText => Err(not_text()),
                }
            }
            ReadEncoding::Auto => {
                file.seek(SeekFrom::Start(0))
                    .map_err(|error| format!("读取文件失败: {error}"))?;
                match scan_text(&mut file, offset, limit, &original)? {
                    TextScan::Text {
                        content,
                        total_lines,
                        start,
                        end,
                    } => pretty(json!({
                        "path": path_field,
                        "encoding": "utf8",
                        "content": content,
                        "offset": start,
                        "limit": end - start,
                        "total_lines": total_lines,
                        "size": size,
                        "truncated": end < total_lines,
                    })),
                    // 不是文本：自动回落成 base64 字节分页。
                    TextScan::NotText => read_base64(&mut file, size, offset, limit, &path_field),
                }
            }
        }
    })
    .await
    .map_err(blocking_error)?
}

/// 文本扫描结果。
enum TextScan {
    Text {
        content: String,
        total_lines: usize,
        start: usize,
        end: usize,
    },
    NotText,
}

/// 增量 UTF-8 校验：把跨块的不完整尾字节留到下一块一起校验。
struct Utf8Check {
    tail: Vec<u8>,
}

impl Utf8Check {
    fn new() -> Self {
        Self { tail: Vec::new() }
    }

    fn feed(&mut self, bytes: &[u8]) -> bool {
        if self.tail.is_empty() {
            match std::str::from_utf8(bytes) {
                Ok(_) => true,
                Err(error) if error.error_len().is_some() => false,
                Err(error) => {
                    self.tail.extend_from_slice(&bytes[error.valid_up_to()..]);
                    true
                }
            }
        } else {
            self.tail.extend_from_slice(bytes);
            match std::str::from_utf8(&self.tail) {
                Ok(_) => {
                    self.tail.clear();
                    true
                }
                Err(error) if error.error_len().is_some() => false,
                Err(error) => {
                    let rest = self.tail.split_off(error.valid_up_to());
                    self.tail = rest;
                    true
                }
            }
        }
    }

    fn finish(&self) -> bool {
        self.tail.is_empty()
    }
}

/// 从当前文件位置逐块扫描文本，按“行以 `\n` 结尾，最后一行可以没有 `\n`”分行。
///
/// `offset`/`limit`/`total_lines` 仍按行计（空文件 0 行；末尾换行不额外产生空行），
/// 但选中的行原样保留（包括 `\n` 与 `\r\n`），所以各页按 `offset` 拼接后与文件
/// 内容逐字节一致。只累积要返回的行（受 [`READ_MEMORY_LIMIT_BYTES`] 限制），
/// 跳过的行与用于计算 `total_lines` 的剩余部分只计数不存字节。
fn scan_text(
    file: &mut std::fs::File,
    offset: Option<u64>,
    limit: Option<usize>,
    original: &str,
) -> Result<TextScan, String> {
    let start_req = usize::try_from(offset.unwrap_or(0)).unwrap_or(usize::MAX);
    let mut chunk = vec![0u8; IO_CHUNK_BYTES];
    let mut utf8 = Utf8Check::new();
    let mut content: Vec<u8> = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut total_lines = 0usize;
    let mut selected_lines = 0usize;
    let mut line_index = 0usize;
    let mut has_pending = false;
    let mut storing = wants_line(line_index, start_req, limit, selected_lines, false);
    let mut stopped_by_cap = false;

    loop {
        let read = file
            .read(&mut chunk)
            .map_err(|error| format!("读取文件失败: {error}"))?;
        let eof = read == 0;
        if read > 0 {
            let bytes = &chunk[..read];
            if bytes.contains(&0) || !utf8.feed(bytes) {
                return Ok(TextScan::NotText);
            }
            for &byte in bytes {
                if byte == b'\n' {
                    if storing && content.len() + current.len() + 1 > READ_MEMORY_LIMIT_BYTES {
                        if content.is_empty() {
                            return Err(line_too_big(original));
                        }
                        current.clear();
                        storing = false;
                        stopped_by_cap = true;
                    }
                    if storing {
                        content.extend_from_slice(&current);
                        content.push(b'\n');
                        selected_lines += 1;
                    }
                    current.clear();
                    total_lines += 1;
                    line_index += 1;
                    has_pending = false;
                    storing =
                        wants_line(line_index, start_req, limit, selected_lines, stopped_by_cap);
                } else {
                    has_pending = true;
                    if storing {
                        if content.len() + current.len() >= READ_MEMORY_LIMIT_BYTES {
                            if content.is_empty() {
                                return Err(line_too_big(original));
                            }
                            current.clear();
                            storing = false;
                            stopped_by_cap = true;
                        } else {
                            current.push(byte);
                        }
                    }
                }
            }
        }
        if eof {
            if has_pending {
                // 最后一行没有换行：原样返回，不补也不丢换行。
                if storing {
                    content.extend_from_slice(&current);
                    selected_lines += 1;
                }
                total_lines += 1;
            }
            break;
        }
    }
    if !utf8.finish() {
        return Ok(TextScan::NotText);
    }
    let start = start_req.min(total_lines);
    let end = start + selected_lines;
    let content = String::from_utf8(content)
        .map_err(|_| "内部错误：已校验的文本不是合法 UTF-8".to_string())?;
    Ok(TextScan::Text {
        content,
        total_lines,
        start,
        end,
    })
}

fn line_too_big(original: &str) -> String {
    format!(
        "文件单行超过 fs_read 内存上限 {READ_MEMORY_LIMIT_BYTES} 字节，请用 encoding=base64 按字节 offset/limit 分页读取: {original}"
    )
}

fn wants_line(
    line_index: usize,
    start_req: usize,
    limit: Option<usize>,
    selected_lines: usize,
    stopped_by_cap: bool,
) -> bool {
    !stopped_by_cap && line_index >= start_req && limit.is_none_or(|limit| selected_lines < limit)
}

/// 按字节区间读并 base64 编码；超过 [`READ_MEMORY_LIMIT_BYTES`] 部分留给分页。
fn read_base64(
    file: &mut std::fs::File,
    size: u64,
    offset: Option<u64>,
    limit: Option<usize>,
    path: &str,
) -> Result<String, String> {
    let size_usize = usize::try_from(size).unwrap_or(usize::MAX);
    let start = usize::try_from(offset.unwrap_or(0))
        .unwrap_or(usize::MAX)
        .min(size_usize);
    let requested_end = match limit {
        Some(limit) => start.saturating_add(limit),
        None => size_usize,
    }
    .min(size_usize);
    let end = requested_end.min(start.saturating_add(READ_MEMORY_LIMIT_BYTES));
    let wanted = end - start;
    file.seek(SeekFrom::Start(start as u64))
        .map_err(|error| format!("读取文件失败: {error}"))?;
    let mut data = vec![0u8; wanted];
    let mut filled = 0usize;
    while filled < wanted {
        let read = file
            .read(&mut data[filled..])
            .map_err(|error| format!("读取文件失败: {error}"))?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    data.truncate(filled);
    let actual_end = start + filled;
    pretty(json!({
        "path": path,
        "encoding": "base64",
        "content": STANDARD.encode(&data),
        "offset": start,
        "limit": filled,
        "size": size,
        "truncated": actual_end < size_usize,
    }))
}

/// 把相对路径拆成（父目录相对路径，文件名），供原子替换使用。
fn split_parent<'a>(rel: &'a Path, original: &str) -> Result<(&'a Path, &'a str), String> {
    let Some(name) = rel.file_name().and_then(|name| name.to_str()) else {
        return Err(format!("路径不合法: {original}"));
    };
    if name.is_empty() || name == "." || name == ".." {
        return Err(format!("路径不合法: {original}"));
    }
    let parent = rel.parent().unwrap_or_else(|| Path::new(""));
    Ok((parent, name))
}

/// 创建并打开相对路径的父目录（逐段拒绝符号链接）。
fn open_parent_dir(root: &OwnedFd, parent: &Path, original: &str) -> Result<OwnedFd, String> {
    safe_fs::mkdir_all(root, parent).map_err(|error| write_error(error, original))?;
    safe_fs::open_dir(root, parent).map_err(|error| write_error(error, original))
}

fn write_chunk(file: &mut std::fs::File, bytes: &[u8], written: &mut usize) -> Result<(), String> {
    file.write_all(bytes)
        .map_err(|error| format!("写入文件失败: {error}"))?;
    *written += bytes.len();
    Ok(())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|win| win == needle)
}

fn next_temp_name(name: &str) -> String {
    let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(".{name}.tmp-{}-{id}", std::process::id())
}

/// `fs_write` 实现（原子替换：同目录临时文件 + renameat，失败不留半写文件）。
pub async fn write(state: &TenantState, args: WriteArgs) -> Result<String, String> {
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
    let workspace = state.workspace().to_path_buf();
    let original = args.path.clone();
    let path_field = args.path.clone();
    let bytes_written = data.len();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let root = open_root(&workspace)?;
        // 先拒绝写符号链接、目录与其他特殊文件（FIFO/设备等），保持旧语义。
        match safe_fs::stat(&root, &rel) {
            Ok(info) => {
                if info.symlink {
                    return Err(symlink_write_message(&original));
                }
                match info.kind {
                    EntryKind::File => {}
                    EntryKind::Dir => return Err(format!("目标是目录，不能写入: {original}")),
                    EntryKind::Other => return Err(format!("不是普通文件: {original}")),
                    EntryKind::Symlink => return Err(symlink_write_message(&original)),
                }
            }
            Err(SafeError::NotFound) => {}
            Err(error) => return Err(write_error(error, &original)),
        }
        let (parent, name) = split_parent(&rel, &original)?;
        let dir = open_parent_dir(&root, parent, &original)?;
        safe_fs::write_atomic_at(&dir, name, &data).map_err(|error| write_error(error, &original))
    })
    .await
    .map_err(blocking_error)??;
    pretty(json!({
        "path": path_field,
        "bytes_written": bytes_written,
    }))
}

/// `fs_edit` 实现。
///
/// 流式扫描原文件并写同目录临时文件（内存只保留块与匹配窗口，不受文件大小
/// 影响），成功后用 `renameat` 原子替换；任何失败都不动原文件并清理临时文件。
pub async fn edit(state: &TenantState, args: EditArgs) -> Result<String, String> {
    let rel = normalize_relative(&args.path)?;
    if rel.as_os_str().is_empty() {
        return Err("fs_edit 需要文件路径，不能是工作目录".to_string());
    }
    if args.old_string.is_empty() {
        return Err("old_string 不能为空".to_string());
    }
    let workspace = state.workspace().to_path_buf();
    let original = args.path.clone();
    let path_field = args.path.clone();
    let old_string = args.old_string;
    let new_string = args.new_string;
    let replace_all = args.replace_all;
    let (replaced, bytes_written) = tokio::task::spawn_blocking(
        move || -> Result<(usize, usize), String> {
            let root = open_root(&workspace)?;
            let mut source = safe_fs::open_file_edit(&root, &rel)
                .map_err(|error| write_error(error, &original))?;
            let (parent, name) = split_parent(&rel, &original)?;
            let dir = safe_fs::open_dir(&root, parent)
                .map_err(|error| write_error(error, &original))?;
            let temp_name = next_temp_name(name);
            let temp_c = CString::new(temp_name.clone())
                .map_err(|_| format!("路径不合法: {original}"))?;
            let fd = rustix::fs::openat(
                &dir,
                temp_name.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from(0o666),
            )
            .map_err(|errno| {
                format!("写入文件失败: {}", std::io::Error::from(errno))
            })?;
            let mut temp = std::fs::File::from(fd);
            if let Ok(meta) = source.metadata() {
                use std::os::unix::fs::PermissionsExt;
                let mode = meta.permissions().mode() & 0o7777;
                let _ = rustix::fs::fchmod(&temp, Mode::from(mode));
            }
            let outcome = (|| -> Result<(usize, usize), String> {
                let old = old_string.as_bytes();
                let new = new_string.as_bytes();
                let mut chunk = vec![0u8; IO_CHUNK_BYTES];
                let mut pending: Vec<u8> = Vec::new();
                let mut cursor = 0usize;
                let mut utf8 = Utf8Check::new();
                let mut replaced = 0usize;
                let mut written = 0usize;
                loop {
                    let read = source
                        .read(&mut chunk)
                        .map_err(|error| format!("读取文件失败: {error}"))?;
                    let eof = read == 0;
                    if read > 0 {
                        if !utf8.feed(&chunk[..read]) {
                            return Err(format!("只能编辑 UTF-8 文本文件: {original}"));
                        }
                        pending.extend_from_slice(&chunk[..read]);
                    }
                    loop {
                        if let Some(relative) = find_subslice(&pending[cursor..], old) {
                            let index = cursor + relative;
                            write_chunk(&mut temp, &pending[cursor..index], &mut written)?;
                            write_chunk(&mut temp, new, &mut written)?;
                            replaced += 1;
                            cursor = index + old.len();
                            continue;
                        }
                        if eof {
                            write_chunk(&mut temp, &pending[cursor..], &mut written)?;
                            pending.clear();
                            break;
                        }
                        // 保留尾部 old.len()-1 字节，免得跨块匹配被切断；前面的
                        // 字节只写一次并整体压缩，避免逐匹配 drain 的 O(n^2)。
                        let keep = old.len() - 1;
                        let flush_end = cursor.max(pending.len().saturating_sub(keep));
                        if flush_end > cursor {
                            write_chunk(&mut temp, &pending[cursor..flush_end], &mut written)?;
                        }
                        pending.drain(..flush_end);
                        cursor = 0;
                        break;
                    }
                    if eof {
                        break;
                    }
                }
                if !utf8.finish() {
                    return Err(format!("只能编辑 UTF-8 文本文件: {original}"));
                }
                if replaced == 0 {
                    return Err(format!("文件中没有找到 old_string: {original}"));
                }
                if !replace_all && replaced > 1 {
                    return Err(format!(
                        "old_string 在文件中出现 {replaced} 次，请提供更多上下文或设置 replace_all=true"
                    ));
                }
                temp.sync_all()
                    .map_err(|error| format!("同步文件失败: {error}"))?;
                Ok((replaced, written))
            })();
            match outcome {
                Ok(values) => {
                    drop(temp);
                    if let Err(errno) =
                        rustix::fs::renameat(&dir, temp_name.as_str(), &dir, name)
                    {
                        let _ = rustix::fs::unlinkat(&dir, &temp_c, AtFlags::empty());
                        return Err(format!(
                            "写入文件失败: {}",
                            std::io::Error::from(errno)
                        ));
                    }
                    Ok(values)
                }
                Err(error) => {
                    drop(temp);
                    let _ = rustix::fs::unlinkat(&dir, &temp_c, AtFlags::empty());
                    Err(error)
                }
            }
        },
    )
    .await
    .map_err(blocking_error)??;
    pretty(json!({
        "path": path_field,
        "replaced": replaced,
        "bytes_written": bytes_written,
    }))
}

/// `fs_list` 实现。
pub async fn list(state: &TenantState, args: ListArgs) -> Result<String, String> {
    let path_input = if args.path.trim().is_empty() {
        ".".to_string()
    } else {
        args.path.clone()
    };
    let rel = normalize_relative(&path_input)?;
    // max_depth 表示递归时最多进入的子目录层数：0 只列目标目录自身一层，
    // 1 再进入一层子目录；recursive=false 等价于 0，忽略 max_depth。
    let depth = if args.recursive {
        args.max_depth
    } else {
        Some(0)
    };
    let workspace = state.workspace().to_path_buf();
    tokio::task::spawn_blocking(move || list_blocking(&workspace, &rel, &path_input, depth))
        .await
        .map_err(blocking_error)?
}

fn list_blocking(
    workspace: &Path,
    rel: &Path,
    path_input: &str,
    depth: Option<usize>,
) -> Result<String, String> {
    let root = open_root(workspace)?;
    let start = safe_fs::open_dir(&root, rel).map_err(|error| match error {
        SafeError::NotDir => format!("不是目录: {path_input}"),
        other => resolve_error(other, path_input),
    })?;

    struct Pending {
        dir: OwnedFd,
        rel: PathBuf,
        depth_left: Option<usize>,
    }

    let mut stack = vec![Pending {
        dir: start,
        rel: rel.to_path_buf(),
        depth_left: depth,
    }];
    let mut entries = Vec::new();

    while let Some(dir) = stack.pop() {
        let children = safe_fs::list_dir(&dir.dir).map_err(|error| {
            format!(
                "列举目录 {} 失败: {}",
                dir.rel.display(),
                resolve_error(error, path_input)
            )
        })?;
        for child in children {
            let child_rel = if dir.rel.as_os_str().is_empty() {
                PathBuf::from(&child.name)
            } else {
                dir.rel.join(&child.name)
            };
            let child_rel_text = child_rel.to_string_lossy().into_owned();
            entries.push(json!({
                "path": child_rel_text,
                "name": child.name,
                "kind": kind_str(child.kind),
                "size": child.size,
            }));
            let descend = match dir.depth_left {
                Some(left) => left > 0,
                None => true,
            };
            if child.kind == EntryKind::Dir && descend {
                match safe_fs::open_child_dir(&dir.dir, &child.name) {
                    Ok(fd) => stack.push(Pending {
                        dir: fd,
                        rel: child_rel,
                        depth_left: dir.depth_left.map(|left| left - 1),
                    }),
                    Err(SafeError::NotFound) | Err(SafeError::Symlink) | Err(SafeError::Escape) => {
                    }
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
    }))
}

/// `fs_stat` 实现。
pub async fn stat(state: &TenantState, args: StatArgs) -> Result<String, String> {
    let rel = normalize_relative(&args.path)?;
    let workspace = state.workspace().to_path_buf();
    let original = args.path.clone();
    tokio::task::spawn_blocking(move || -> Result<String, String> {
        let root = open_root(&workspace)?;
        let info = safe_fs::stat(&root, &rel).map_err(|error| resolve_error(error, &original))?;
        pretty(json!({
            "path": original,
            "kind": kind_str(info.kind),
            "size": info.size,
            "symlink": info.symlink,
        }))
    })
    .await
    .map_err(blocking_error)?
}

/// `fs_mkdir` 实现。
pub async fn mkdir(state: &TenantState, args: MkdirArgs) -> Result<String, String> {
    let rel = normalize_relative(&args.path)?;
    if rel.as_os_str().is_empty() {
        return pretty(json!({"path": args.path, "created": false}));
    }
    let workspace = state.workspace().to_path_buf();
    let original = args.path.clone();
    let created = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        let root = open_root(&workspace)?;
        safe_fs::mkdir_all(&root, &rel).map_err(|error| match error {
            SafeError::NotDir => format!("路径已存在且不是目录: {original}"),
            SafeError::Symlink | SafeError::Escape => symlink_write_message(&original),
            other => write_error(other, &original),
        })
    })
    .await
    .map_err(blocking_error)??;
    pretty(json!({"path": args.path, "created": created}))
}

/// `fs_remove` 实现。
pub async fn remove(state: &TenantState, args: RemoveArgs) -> Result<String, String> {
    let rel = normalize_relative(&args.path)?;
    if rel.as_os_str().is_empty() {
        return Err("不能删除工作目录本身".to_string());
    }
    let workspace = state.workspace().to_path_buf();
    let original = args.path.clone();
    let recursive = args.recursive;
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let root = open_root(&workspace)?;
        safe_fs::remove(&root, &rel, recursive).map_err(|error| match error {
            SafeError::NotFound => not_found(&original),
            SafeError::NotEmpty => {
                format!("目录非空，需要 recursive=true 才能删除: {original}")
            }
            SafeError::Symlink | SafeError::Escape => escape_message(&original),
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
    use std::time::Duration;

    use super::*;
    use crate::backend::mock::MockBackend;
    use crate::config::Config;
    use crate::service::Service;
    use crate::test_util::TempDir;

    fn parse(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap()
    }

    async fn setup() -> (TempDir, Arc<TenantState>) {
        let dir = TempDir::new("fs");
        let config = Config {
            workspace_root: dir.0.join("workspaces").to_string_lossy().into_owned(),
            ..Config::default()
        };
        let service = Service::new(config, Arc::new(MockBackend::new())).unwrap();
        let state = service.ensure_ready("alice").await.unwrap();
        (dir, state)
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
        let (_dir, state) = setup().await;

        let created = write(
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
        assert_eq!(value["content"], "world\n");
        assert_eq!(value["total_lines"], 3);
        assert_eq!(value["truncated"], true);

        let stat_text = stat(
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

        let list_one = list(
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
        let (_dir, state) = setup().await;
        write(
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
        let (_dir, state) = setup().await;
        let raw = vec![0u8, 159, 146, 150, 255];
        let encoded = STANDARD.encode(&raw);
        write(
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
    async fn 错误路径与类型不匹配() {
        let (_dir, state) = setup().await;
        write(
            &state,
            WriteArgs {
                path: "big.txt".to_string(),
                content: "1234567890".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        // 小文件不给 limit：一次返回完整内容（内容大小仍在内存上界内）。
        let read_json = parse(
            &read(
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
        assert_eq!(read_json["content"], "1234567890");
        assert_eq!(read_json["size"], 10);
        assert_eq!(read_json["truncated"], false);

        // 不存在、目录、类型不匹配等错误。
        let error = read(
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
            &state,
            MkdirArgs {
                path: "adir".to_string(),
            },
        )
        .await
        .unwrap();
        let error = read(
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
            &state,
            MkdirArgs {
                path: "big.txt".to_string(),
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("不是目录"), "实际: {error}");

        let error = list(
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

        let stat_root = parse(
            &stat(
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
        let (dir, state) = setup().await;
        let outside = dir.0.join("outside.txt");
        std::fs::write(&outside, "secret").unwrap();
        let outside_dir = dir.0.join("outside-dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("x.txt"), "x").unwrap();

        let workspace = state.workspace().to_path_buf();
        symlink(&outside, workspace.join("escape.txt")).unwrap();
        symlink(&outside_dir, workspace.join("escape-dir")).unwrap();

        let error = write(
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
    async fn 大文件按偏移读取() {
        let (_dir, state) = setup().await;

        // 文本：按行偏移与行数分页。
        let mut lines = String::new();
        for index in 0..20 {
            lines.push_str(&format!("line-{index:02}\n"));
        }
        write(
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
        assert_eq!(after_block["content"], "line-15\nline-16\n");
        assert_eq!(after_block["total_lines"], 20);
        assert_eq!(after_block["truncated"], true);

        // base64：按字节偏移 seek 到首块之后。
        let raw: Vec<u8> = (0..100u8).collect();
        write(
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

    #[tokio::test]
    async fn 写入特殊文件立刻报错不挂起() {
        let (_dir, state) = setup().await;
        let fifo = state.workspace().join("pipe");
        rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, rustix::fs::Mode::from(0o644)).unwrap();
        let args = || WriteArgs {
            path: "pipe".to_string(),
            content: "x".to_string(),
            encoding: WriteEncoding::Utf8,
        };

        // 没有读者：非阻塞打开直接失败，不会卡在等读者上。
        let error = tokio::time::timeout(Duration::from_secs(5), write(&state, args()))
            .await
            .expect("写 FIFO 不应阻塞")
            .expect_err("写 FIFO 应报错");
        assert!(error.contains("不是普通文件"), "实际: {error}");

        // 有读者：打开会成功，但 fstat 发现不是普通文件，同样拒绝。
        let _reader = rustix::fs::open(
            &fifo,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        let error = tokio::time::timeout(Duration::from_secs(5), write(&state, args()))
            .await
            .expect("写 FIFO 不应阻塞")
            .expect_err("写 FIFO 应报错");
        assert!(error.contains("不是普通文件"), "实际: {error}");
    }

    #[tokio::test]
    async fn 稀疏大文件按区间读取不读整文件() {
        let (_dir, state) = setup().await;
        let sparse = state.workspace().join("sparse.bin");
        let file = std::fs::File::create(&sparse).unwrap();
        // 4 GiB 稀疏文件：旧实现 read_to_end 会直接拉爆内存。
        file.set_len(4 * 1024 * 1024 * 1024).unwrap();
        drop(file);
        let started = std::time::Instant::now();
        let text = tokio::time::timeout(
            Duration::from_secs(5),
            read(
                &state,
                ReadArgs {
                    path: "sparse.bin".to_string(),
                    offset: Some(1024 * 1024 * 1024),
                    limit: Some(4),
                    encoding: ReadEncoding::Base64,
                },
            ),
        )
        .await
        .expect("稀疏文件按区间读应快速返回")
        .unwrap();
        let value = parse(&text);
        assert_eq!(value["encoding"], "base64");
        assert_eq!(value["offset"], 1024 * 1024 * 1024u64);
        assert_eq!(value["limit"], 4);
        assert_eq!(value["truncated"], true);
        assert_eq!(
            STANDARD.decode(value["content"].as_str().unwrap()).unwrap(),
            vec![0u8; 4]
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn 读取超过内存上限时截断并可分页() {
        let (_dir, state) = setup().await;

        // base64：二进制大文件按字节分页。
        let raw = vec![0u8; READ_MEMORY_LIMIT_BYTES + 100];
        write(
            &state,
            WriteArgs {
                path: "big.bin".to_string(),
                content: STANDARD.encode(&raw),
                encoding: WriteEncoding::Base64,
            },
        )
        .await
        .unwrap();
        let first = parse(
            &read(
                &state,
                ReadArgs {
                    path: "big.bin".to_string(),
                    offset: None,
                    limit: None,
                    encoding: ReadEncoding::Auto,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(first["encoding"], "base64");
        assert_eq!(first["limit"], READ_MEMORY_LIMIT_BYTES);
        assert_eq!(first["truncated"], true);
        let second = parse(
            &read(
                &state,
                ReadArgs {
                    path: "big.bin".to_string(),
                    offset: Some(first["limit"].as_u64().unwrap()),
                    limit: None,
                    encoding: ReadEncoding::Base64,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(second["limit"], 100);
        assert_eq!(second["truncated"], false);

        // 文本：按行分页，超过内容上限的行留给下一页。
        let content = "a\n".repeat(600_000);
        write(
            &state,
            WriteArgs {
                path: "big.txt".to_string(),
                content,
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        let mut offset = 0u64;
        let mut total = 0usize;
        loop {
            let page = parse(
                &read(
                    &state,
                    ReadArgs {
                        path: "big.txt".to_string(),
                        offset: Some(offset),
                        limit: None,
                        encoding: ReadEncoding::Auto,
                    },
                )
                .await
                .unwrap(),
            );
            assert_eq!(page["encoding"], "utf8");
            assert_eq!(page["total_lines"], 600_000);
            let lines = page["limit"].as_u64().unwrap() as usize;
            assert!(lines > 0, "第一页应至少有内容");
            assert!((page["content"].as_str().unwrap().len()) <= READ_MEMORY_LIMIT_BYTES);
            total += lines;
            offset += lines as u64;
            if page["truncated"].as_bool() == Some(false) {
                break;
            }
        }
        assert_eq!(total, 600_000);
    }

    #[tokio::test]
    async fn 单行超过读取内存上限时报错并建议_base64() {
        let (_dir, state) = setup().await;
        let content = "x".repeat(READ_MEMORY_LIMIT_BYTES + 10);
        write(
            &state,
            WriteArgs {
                path: "oneline.txt".to_string(),
                content,
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        let error = read(
            &state,
            ReadArgs {
                path: "oneline.txt".to_string(),
                offset: None,
                limit: None,
                encoding: ReadEncoding::Text,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("encoding=base64"), "实际: {error}");
    }

    #[tokio::test]
    async fn 文本读取精确保留换行与原始字节() {
        let (_dir, state) = setup().await;
        let cases: &[(&str, &str, &str, usize)] = &[
            // 空文件：0 行，内容为空。
            ("empty.txt", "", "", 0),
            // 只有换行：1 个空行，保留换行本身。
            ("only-newline.txt", "\n", "\n", 1),
            // \r\n 原样保留，不归一成 \n。
            ("crlf.txt", "a\r\nb\r\n", "a\r\nb\r\n", 2),
            ("nl.txt", "a\r\nb\n", "a\r\nb\n", 2),
            // 末尾没有换行：最后一行原样返回，不补换行。
            ("no-trailing.txt", "a\nb", "a\nb", 2),
            // 开头空行与中间空行都保留。
            ("empty-line.txt", "\na\n\n", "\na\n\n", 3),
        ];
        for (name, content, expected, total_lines) in cases {
            write(
                &state,
                WriteArgs {
                    path: (*name).to_string(),
                    content: (*content).to_string(),
                    encoding: WriteEncoding::Utf8,
                },
            )
            .await
            .unwrap();
            let value = parse(
                &read(
                    &state,
                    ReadArgs {
                        path: (*name).to_string(),
                        offset: None,
                        limit: None,
                        encoding: ReadEncoding::Auto,
                    },
                )
                .await
                .unwrap(),
            );
            assert_eq!(value["content"], *expected, "文件 {name}");
            assert_eq!(value["total_lines"], *total_lines, "文件 {name}");
            assert_eq!(value["size"], content.len(), "文件 {name}");
            assert_eq!(value["truncated"], false, "文件 {name}");
        }

        // 按 offset/limit 分页：各页拼接后与原文逐字节一致（包含末尾换行与 \r\n）。
        let original = "a\r\nb\n\nc";
        write(
            &state,
            WriteArgs {
                path: "page.txt".to_string(),
                content: original.to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        let first = parse(
            &read(
                &state,
                ReadArgs {
                    path: "page.txt".to_string(),
                    offset: Some(0),
                    limit: Some(2),
                    encoding: ReadEncoding::Text,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(first["content"], "a\r\nb\n");
        assert_eq!(first["offset"], 0);
        assert_eq!(first["limit"], 2);
        assert_eq!(first["total_lines"], 4);
        assert_eq!(first["truncated"], true);
        let second = parse(
            &read(
                &state,
                ReadArgs {
                    path: "page.txt".to_string(),
                    offset: Some(2),
                    limit: Some(2),
                    encoding: ReadEncoding::Text,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(second["content"], "\nc");
        assert_eq!(second["offset"], 2);
        assert_eq!(second["limit"], 2);
        assert_eq!(second["truncated"], false);
        assert_eq!(
            format!(
                "{}{}",
                first["content"].as_str().unwrap(),
                second["content"].as_str().unwrap()
            ),
            original
        );
    }

    #[tokio::test]
    async fn 写与编辑失败不留半写文件或临时文件() {
        let (_dir, state) = setup().await;
        let workspace = state.workspace().to_path_buf();
        let no_temp = || {
            std::fs::read_dir(&workspace)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .all(|name| !name.contains(".tmp-"))
        };

        write(
            &state,
            WriteArgs {
                path: "e.txt".to_string(),
                content: "a a a".to_string(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        // 多重匹配失败：原文件保持不变，不留临时文件。
        let error = edit(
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
        assert_eq!(
            std::fs::read_to_string(workspace.join("e.txt")).unwrap(),
            "a a a"
        );
        assert!(no_temp());

        // 写入目录失败：目标状态不变、不留临时文件。
        mkdir(
            &state,
            MkdirArgs {
                path: "adir".to_string(),
            },
        )
        .await
        .unwrap();
        let error = write(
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
        assert!(no_temp());

        // 非 UTF-8：编辑拒绝且原文件不变。
        std::fs::write(workspace.join("bad.bin"), [0xff, 0xfe, b'a']).unwrap();
        let error = edit(
            &state,
            EditArgs {
                path: "bad.bin".to_string(),
                old_string: "a".to_string(),
                new_string: "b".to_string(),
                replace_all: false,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("UTF-8"), "实际: {error}");
        assert_eq!(
            std::fs::read(workspace.join("bad.bin")).unwrap(),
            [0xff, 0xfe, b'a']
        );
        assert!(no_temp());

        // 匹配窗口跨 64 KiB 块边界也能正确替换。
        let mut text = "x".repeat(IO_CHUNK_BYTES - 3);
        text.push_str("NEEDLE");
        text.push_str(&"y".repeat(100));
        write(
            &state,
            WriteArgs {
                path: "cross.txt".to_string(),
                content: text.clone(),
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        let edited = parse(
            &edit(
                &state,
                EditArgs {
                    path: "cross.txt".to_string(),
                    old_string: "NEEDLE".to_string(),
                    new_string: "REPLACED".to_string(),
                    replace_all: false,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(edited["replaced"], 1);
        let expected = text.replace("NEEDLE", "REPLACED");
        assert_eq!(
            std::fs::read_to_string(workspace.join("cross.txt")).unwrap(),
            expected
        );
        assert!(no_temp());
    }

    #[tokio::test]
    async fn fs_list_可跟随起点内部符号链接目录但不递归跟进() {
        let (_dir, state) = setup().await;
        let workspace = state.workspace().to_path_buf();
        std::fs::create_dir_all(workspace.join("real")).unwrap();
        std::fs::write(workspace.join("real/inner.txt"), "ok").unwrap();
        symlink("real", workspace.join("link-dir")).unwrap();

        // 起点路径是根内符号链接目录：跟随目标列出内容。
        let listed = parse(
            &list(
                &state,
                ListArgs {
                    path: "link-dir".to_string(),
                    recursive: false,
                    max_depth: None,
                },
            )
            .await
            .unwrap(),
        );
        let paths: Vec<&str> = listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, vec!["link-dir/inner.txt"]);

        // 递归列举不跟随子项里的符号链接目录。
        let all = parse(
            &list(
                &state,
                ListArgs {
                    path: ".".to_string(),
                    recursive: true,
                    max_depth: None,
                },
            )
            .await
            .unwrap(),
        );
        let entries = all["entries"].as_array().unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry["path"] == "link-dir" && entry["kind"] == "symlink"),
            "实际: {all}"
        );
        assert!(
            !entries
                .iter()
                .any(|entry| entry["path"] == "link-dir/inner.txt"),
            "递归不应跟随子项符号链接目录: {all}"
        );
    }

    #[tokio::test]
    async fn 小文件全量读取与递归列举() {
        let (_dir, state) = setup().await;
        let mut content = String::new();
        for index in 0..300 {
            content.push_str(&format!("line-{index}\n"));
        }
        write(
            &state,
            WriteArgs {
                path: "many.txt".to_string(),
                content,
                encoding: WriteEncoding::Utf8,
            },
        )
        .await
        .unwrap();
        let value = parse(
            &read(
                &state,
                ReadArgs {
                    path: "many.txt".to_string(),
                    offset: None,
                    limit: None,
                    encoding: ReadEncoding::Auto,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(value["total_lines"], 300);
        assert_eq!(value["limit"], 300);
        assert_eq!(value["truncated"], false);
        assert!(value["content"].as_str().unwrap().contains("line-299"));

        mkdir(
            &state,
            MkdirArgs {
                path: "a/b/c/d/e/f".to_string(),
            },
        )
        .await
        .unwrap();
        let all = parse(
            &list(
                &state,
                ListArgs {
                    path: ".".to_string(),
                    recursive: true,
                    max_depth: None,
                },
            )
            .await
            .unwrap(),
        );
        let deepest = all["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["path"] == "a/b/c/d/e/f");
        assert!(deepest, "不给 max_depth 应列到最深层: {all}");

        let shallow = parse(
            &list(
                &state,
                ListArgs {
                    path: ".".to_string(),
                    recursive: true,
                    max_depth: Some(2),
                },
            )
            .await
            .unwrap(),
        );
        let paths: Vec<&str> = shallow["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["path"] != "many.txt")
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            paths,
            vec!["a", "a/b", "a/b/c"],
            "max_depth=2 表示最多进入两层子目录（共三层条目）"
        );
    }

    #[tokio::test]
    async fn fs_list_max_depth_0_1_与未指定层数的语义() {
        let (_dir, state) = setup().await;
        mkdir(
            &state,
            MkdirArgs {
                path: "a/b/c".to_string(),
            },
        )
        .await
        .unwrap();
        for path in ["top.txt", "a/one.txt", "a/b/two.txt", "a/b/c/three.txt"] {
            write(
                &state,
                WriteArgs {
                    path: path.to_string(),
                    content: "x".to_string(),
                    encoding: WriteEncoding::Utf8,
                },
            )
            .await
            .unwrap();
        }
        let list_paths = |value: &serde_json::Value| -> Vec<String> {
            value["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["path"].as_str().unwrap().to_string())
                .collect()
        };

        // recursive=false 与 max_depth=0 相同：只列目标目录自身一层。
        let flat = parse(
            &list(
                &state,
                ListArgs {
                    path: ".".to_string(),
                    recursive: false,
                    max_depth: Some(9),
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(list_paths(&flat), vec!["a", "top.txt"]);

        let depth0 = parse(
            &list(
                &state,
                ListArgs {
                    path: ".".to_string(),
                    recursive: true,
                    max_depth: Some(0),
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(list_paths(&depth0), vec!["a", "top.txt"]);

        // max_depth=1：再进入一层子目录，列出 a 的直接子项。
        let depth1 = parse(
            &list(
                &state,
                ListArgs {
                    path: ".".to_string(),
                    recursive: true,
                    max_depth: Some(1),
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(
            list_paths(&depth1),
            vec!["a", "a/b", "a/one.txt", "top.txt"]
        );

        // max_depth=None：遍历全部层级。
        let all = parse(
            &list(
                &state,
                ListArgs {
                    path: ".".to_string(),
                    recursive: true,
                    max_depth: None,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(
            list_paths(&all),
            vec![
                "a",
                "a/b",
                "a/b/c",
                "a/b/c/three.txt",
                "a/b/two.txt",
                "a/one.txt",
                "top.txt"
            ]
        );
    }
}
