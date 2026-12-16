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

use std::io::SeekFrom;
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::backend::WORKSPACE_MOUNT;
use crate::service::TenantState;
use core::safe_fs::{self, EntryKind, SafeError};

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
    /// 递归深度；不给就遍历全部层级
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
/// `truncated` 表示还有更多内容没返回。
pub async fn read(state: &TenantState, args: ReadArgs) -> Result<String, String> {
    let rel = normalize_relative(&args.path)?;
    if rel.as_os_str().is_empty() {
        return Err("fs_read 需要文件路径，不能是工作目录".to_string());
    }
    let workspace = state.workspace().to_path_buf();
    let original = args.path.clone();
    // openat2 是同步系统调用，放进阻塞线程池，不占 Tokio worker。
    let file = tokio::task::spawn_blocking(move || -> Result<std::fs::File, String> {
        let root = open_root(&workspace)?;
        safe_fs::open_file_read(&root, &rel).map_err(|error| resolve_error(error, &original))
    })
    .await
    .map_err(blocking_error)??;
    let mut file = tokio::fs::File::from_std(file);
    let size = file
        .metadata()
        .await
        .map_err(|error| format!("读取文件信息失败: {error}"))?
        .len();
    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .await
        .map_err(|error| format!("读取文件失败: {error}"))?;

    let text = if data.contains(&0) {
        None
    } else {
        std::str::from_utf8(&data).ok()
    };
    let want_text = match args.encoding {
        ReadEncoding::Base64 => false,
        ReadEncoding::Auto => text.is_some(),
        ReadEncoding::Text => true,
    };
    if want_text {
        let Some(text) = text else {
            return Err(format!(
                "文件不是 UTF-8 文本（含 NUL 字节或不是合法 UTF-8），请用 encoding=base64: {}",
                args.path
            ));
        };
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        let start = usize::try_from(args.offset.unwrap_or(0))
            .unwrap_or(usize::MAX)
            .min(total);
        let end = match args.limit {
            Some(limit) => start.saturating_add(limit).min(total),
            None => total,
        };
        return pretty(json!({
            "path": args.path,
            "encoding": "utf8",
            "content": lines[start..end].join("\n"),
            "offset": start,
            "limit": end - start,
            "total_lines": total,
            "size": size,
            "truncated": end < total,
        }));
    }
    let start = usize::try_from(args.offset.unwrap_or(0))
        .unwrap_or(usize::MAX)
        .min(data.len());
    let end = match args.limit {
        Some(limit) => start.saturating_add(limit).min(data.len()),
        None => data.len(),
    };
    pretty(json!({
        "path": args.path,
        "encoding": "base64",
        "content": STANDARD.encode(&data[start..end]),
        "offset": start,
        "limit": end - start,
        "size": size,
        "truncated": end < data.len(),
    }))
}

/// `fs_write` 实现。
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
    let file = tokio::task::spawn_blocking(move || -> Result<std::fs::File, String> {
        let root = open_root(&workspace)?;
        safe_fs::open_file_write(&root, &rel).map_err(|error| write_error(error, &original))
    })
    .await
    .map_err(blocking_error)??;
    let mut file = tokio::fs::File::from_std(file);
    file.write_all(&data)
        .await
        .map_err(|error| format!("写入文件失败: {error}"))?;
    file.sync_all()
        .await
        .map_err(|error| format!("同步文件失败: {error}"))?;
    pretty(json!({
        "path": args.path,
        "bytes_written": data.len(),
    }))
}

/// `fs_edit` 实现。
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
    let file = tokio::task::spawn_blocking(move || -> Result<std::fs::File, String> {
        let root = open_root(&workspace)?;
        safe_fs::open_file_edit(&root, &rel).map_err(|error| write_error(error, &original))
    })
    .await
    .map_err(blocking_error)??;
    let mut file = tokio::fs::File::from_std(file);
    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .await
        .map_err(|error| format!("读取文件失败: {error}"))?;
    let text =
        String::from_utf8(data).map_err(|_| format!("只能编辑 UTF-8 文本文件: {}", args.path))?;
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
    file.seek(SeekFrom::Start(0))
        .await
        .map_err(|error| format!("写入文件失败: {error}"))?;
    file.set_len(0)
        .await
        .map_err(|error| format!("写入文件失败: {error}"))?;
    file.write_all(new_text.as_bytes())
        .await
        .map_err(|error| format!("写入文件失败: {error}"))?;
    file.sync_all()
        .await
        .map_err(|error| format!("同步文件失败: {error}"))?;
    pretty(json!({
        "path": args.path,
        "replaced": replaced,
        "bytes_written": new_text.len(),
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
    let depth = if args.recursive {
        args.max_depth
    } else {
        Some(1)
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
                Some(left) => left > 1,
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
        assert_eq!(value["content"], "world");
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
        // 全量返回，没有字节上限。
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
        assert_eq!(after_block["content"], "line-15\nline-16");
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
    async fn 默认不截断读取与递归列举() {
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
        assert_eq!(paths, vec!["a", "a/b"], "max_depth 应截断到该层");
    }
}
