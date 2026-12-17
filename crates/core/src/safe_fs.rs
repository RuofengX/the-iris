//! 基于目录 FD 的安全文件操作：从可信目录 FD 出发用 `openat2` 打开。
//!
//! 所有实际 I/O 都作用在已经打开的 FD 上，不在「检查路径」之后再按路径
//! 打开，从而避开符号链接被并发替换的竞态。`RESOLVE_BENEATH` 保证解析不
//! 超出根目录；写入、创建与删除额外加 `RESOLVE_NO_SYMLINKS` / `O_NOFOLLOW`。
//! 本模块只在 Linux 上使用（`openat2` 需要 Linux 5.6+）。
//!
//! 这套操作原本在 skill 与 boxes 里各有一份（`safe_fs.rs` 与 `fs_safe.rs`），
//! 两边错误分类、打开方式与安全约束一致，合到 core 里共用：
//! - 读写都不按路径重新打开：拿到的 FD 就是权限边界；
//! - 逐段打开目录用 `open_dir_component`（拒绝符号链接）；
//! - 逃逸（XDEV / `..`）归 [`SafeError::Escape`]，禁止的符号链接归
//!   [`SafeError::Symlink`]。
//!
//! # 权限语义
//!
//! 新建目录用 0755、新建文件用 0644（见 [`DIR_MODE`] / [`FILE_MODE`]），不直接
//! 给 0777/0666 靠进程 umask 收紧：umask 宽松时结果也不会世界可写，umask 更严
//! 时只会在它基础上继续收紧。已有目录与文件的权限不主动改写。
//!
//! # 为什么自研而不是 cap-std
//!
//! 评估过 `cap-std`：它以能力目录为边界，策略粒度是对整个目录树统一限制路径
//! 解析方式，没法在同一次使用里区分「根级扫描需要跟随 symlink 到其它根」
//! （[`open_child_dir_follow`]）与「写入/删除必须拒绝一切 symlink」，也不能
//! 按操作切换 `openat2` 的 `RESOLVE_BENEATH` / `RESOLVE_NO_SYMLINKS`。本模块
//! 直接用 `rustix` 的 `openat2` 组合这几条语义，并且只做胶水，不重造文件系统
//! 抽象。

use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, fstat, mkdirat, openat2, statat, unlinkat,
};
use rustix::io::Errno;

/// 新建目录的权限位（实际结果受进程 umask 再收紧）。
pub const DIR_MODE: u32 = 0o755;
/// 新建文件的权限位（实际结果受进程 umask 再收紧）。
pub const FILE_MODE: u32 = 0o644;

/// 条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// 普通文件。
    File,
    /// 目录。
    Dir,
    /// 符号链接。
    Symlink,
    /// 其他类型。
    Other,
}

/// 安全文件操作的错误分类。
#[derive(Debug)]
pub enum SafeError {
    /// 不存在。
    NotFound,
    /// 路径逃逸出根目录。
    Escape,
    /// 遇到不允许的符号链接。
    Symlink,
    /// 某段不是目录。
    NotDir,
    /// 目标是目录。
    IsDir,
    /// 不是普通文件。
    NotRegular,
    /// 已存在。
    Exists,
    /// 目录非空。
    NotEmpty,
    /// 其他 IO 错误。
    Io(io::Error),
}

impl From<io::Error> for SafeError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl std::fmt::Display for SafeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(formatter, "路径不存在"),
            Self::Escape => write!(formatter, "路径超出允许目录"),
            Self::Symlink => write!(formatter, "路径包含不允许的符号链接"),
            Self::NotDir => write!(formatter, "不是目录"),
            Self::IsDir => write!(formatter, "是目录"),
            Self::NotRegular => write!(formatter, "不是普通文件"),
            Self::Exists => write!(formatter, "目标已存在"),
            Self::NotEmpty => write!(formatter, "目录非空"),
            Self::Io(error) => write!(formatter, "{error}"),
        }
    }
}

fn classify(errno: Errno) -> SafeError {
    match errno {
        Errno::NOENT => SafeError::NotFound,
        Errno::XDEV => SafeError::Escape,
        Errno::LOOP => SafeError::Symlink,
        Errno::NOTDIR => SafeError::NotDir,
        Errno::ISDIR => SafeError::IsDir,
        Errno::EXIST => SafeError::Exists,
        Errno::NOTEMPTY => SafeError::NotEmpty,
        other => SafeError::Io(io::Error::from_raw_os_error(other.raw_os_error())),
    }
}

fn file_kind(ty: FileType) -> EntryKind {
    match ty {
        FileType::RegularFile => EntryKind::File,
        FileType::Directory => EntryKind::Dir,
        FileType::Symlink => EntryKind::Symlink,
        _ => EntryKind::Other,
    }
}

/// 已打开 FD 的元数据（从 `fstat` 来，不经路径）。
#[derive(Debug, Clone, Copy)]
pub struct Meta {
    /// 修改时间（纳秒，自 Unix 纪元）。
    pub mtime_ns: i64,
    /// 所在设备号；与 inode 一起标识同一真实文件/目录。
    pub dev: u64,
    /// inode 号。
    pub ino: u64,
}

/// 取已打开 FD 的元数据。
pub fn fd_meta(fd: &OwnedFd) -> Result<Meta, SafeError> {
    let stat = fstat(fd).map_err(classify)?;
    Ok(Meta {
        mtime_ns: stat
            .st_mtime
            .saturating_mul(1_000_000_000)
            .saturating_add(stat.st_mtime_nsec.min(i64::MAX as u64) as i64),
        dev: stat.st_dev,
        ino: stat.st_ino,
    })
}

/// 已打开 FD 的规范真实路径（读 `/proc/self/fd` 链接；读不到返回 `None`）。
///
/// 只是观察已经打开的 FD，不按路径重开。
pub fn fd_path(fd: &OwnedFd) -> Option<PathBuf> {
    let link = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).ok()?;
    // 文件被删后内核会在路径后加 ` (deleted)`。
    let text = link.to_string_lossy();
    let stripped = text.strip_suffix(" (deleted)").unwrap_or(&text);
    Some(PathBuf::from(stripped))
}

/// 读取目录中的原始条目名（除 `.`/`..`，按字节排序）；非 UTF-8 名字原样返回。
pub fn dir_entry_names(dir: &OwnedFd) -> Result<Vec<OsString>, SafeError> {
    let mut reader = Dir::read_from(dir).map_err(classify)?;
    let mut names = Vec::new();
    while let Some(entry) = reader.read() {
        let entry = entry.map_err(classify)?;
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(OsString::from_vec(bytes.to_vec()));
    }
    names.sort();
    Ok(names)
}

/// 打开可信的根目录（根路径由配置与服务端派生，允许跟随根路径上的符号链接）。
pub fn open_root(path: &Path) -> Result<OwnedFd, SafeError> {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(classify)
}

fn open_beneath(
    dir: &OwnedFd,
    path: &OsStr,
    oflags: OFlags,
    mode: Mode,
    resolve: ResolveFlags,
) -> Result<OwnedFd, SafeError> {
    openat2(
        dir,
        path,
        oflags | OFlags::CLOEXEC,
        mode,
        resolve | ResolveFlags::NO_MAGICLINKS,
    )
    .map_err(classify)
}

fn dup(fd: &OwnedFd) -> Result<OwnedFd, SafeError> {
    fd.try_clone().map_err(SafeError::Io)
}

/// 把相对路径拆成若干普通段；含 `..` 或绝对路径段时按逃逸拒绝。
fn components(rel: &Path) -> Result<Vec<&OsStr>, SafeError> {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            Component::CurDir => {}
            _ => return Err(SafeError::Escape),
        }
    }
    Ok(parts)
}

fn open_dir_component(dir: &OwnedFd, part: &OsStr) -> Result<OwnedFd, SafeError> {
    match open_beneath(
        dir,
        part,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(fd) => Ok(fd),
        // O_NOFOLLOW|O_DIRECTORY 遇到符号链接时报 ENOTDIR；再 lstat 区分一下。
        Err(SafeError::NotDir) => {
            if let Ok(stat) = statat(dir, part, AtFlags::SYMLINK_NOFOLLOW)
                && FileType::from_raw_mode(stat.st_mode) == FileType::Symlink
            {
                return Err(SafeError::Symlink);
            }
            Err(SafeError::NotDir)
        }
        Err(error) => Err(error),
    }
}

/// 打开根下的相对目录（`rel` 为空表示根）；允许根内的中间符号链接，但拒绝逃逸。
pub fn open_dir(base: &OwnedFd, rel: impl AsRef<Path>) -> Result<OwnedFd, SafeError> {
    let rel = rel.as_ref();
    if rel.as_os_str().is_empty() {
        return dup(base);
    }
    open_beneath(
        base,
        rel.as_os_str(),
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
        ResolveFlags::BENEATH,
    )
}

/// 按单层名字打开子目录，跟随 symlink（可指向目录外）。
///
/// 只用于根级别扫描：真实语料里根下的 symlink 指向其它根或仓库，必须能
/// 跟进去。名字必须是单个目录项（不含 `/`、不是 `.`/`..`）。
pub fn open_child_dir_follow(dir: &OwnedFd, name: &str) -> Result<OwnedFd, SafeError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(SafeError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("不是单层目录项名字：{name:?}"),
        )));
    }
    openat2(
        dir,
        OsStr::new(name),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_MAGICLINKS,
    )
    .map_err(classify)
}

/// 从已打开的父目录 FD 打开子目录（不跟随符号链接，相对单层名）。
pub fn open_child_dir(parent: &OwnedFd, name: &str) -> Result<OwnedFd, SafeError> {
    open_dir_component(parent, OsStr::new(name))
}

/// 打开或创建目录内的子目录（不跟随符号链接）。
pub fn open_child_dir_create(parent: &OwnedFd, name: &str) -> Result<OwnedFd, SafeError> {
    match open_dir_component(parent, OsStr::new(name)) {
        Ok(fd) => Ok(fd),
        Err(SafeError::NotFound) => {
            match mkdirat(parent, OsStr::new(name), Mode::from(DIR_MODE)) {
                Ok(()) => {}
                Err(Errno::EXIST) => {}
                Err(errno) => return Err(classify(errno)),
            }
            open_dir_component(parent, OsStr::new(name))
        }
        Err(error) => Err(error),
    }
}

/// 新建目录并返回目录 FD；已存在返回 [`SafeError::Exists`]。
pub fn create_dir_new(parent: &OwnedFd, name: &str) -> Result<OwnedFd, SafeError> {
    match mkdirat(parent, OsStr::new(name), Mode::from(DIR_MODE)) {
        Ok(()) => {}
        Err(Errno::EXIST) => return Err(SafeError::Exists),
        Err(errno) => return Err(classify(errno)),
    }
    open_dir_component(parent, OsStr::new(name))
}

/// 从根 FD 出发沿 `parts` 打开目录；`create` 为真时逐段创建缺失目录。
fn open_dir_parts(root: &OwnedFd, parts: &[&OsStr], create: bool) -> Result<OwnedFd, SafeError> {
    let mut current = dup(root)?;
    for part in parts {
        match open_dir_component(&current, part) {
            Ok(fd) => current = fd,
            Err(SafeError::NotFound) if create => {
                match mkdirat(&current, *part, Mode::from(DIR_MODE)) {
                    Ok(()) => {}
                    Err(Errno::EXIST) => {}
                    Err(errno) => return Err(classify(errno)),
                }
                // 再打开一次；若并发被换成符号链接，O_NOFOLLOW/NO_SYMLINKS 会拒绝。
                current = open_dir_component(&current, part)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(current)
}

/// 递归创建目录；返回是否新建了目标目录（已存在的目录返回 `false`）。
///
/// 任何一段是符号链接都会被拒绝。
pub fn mkdir_all(root: &OwnedFd, rel: impl AsRef<Path>) -> Result<bool, SafeError> {
    let rel = rel.as_ref();
    let parts = components(rel)?;
    if parts.is_empty() {
        return Ok(false);
    }
    let mut current = dup(root)?;
    let last_index = parts.len() - 1;
    let mut created_last = false;
    for (index, part) in parts.iter().enumerate() {
        match open_dir_component(&current, part) {
            Ok(fd) => current = fd,
            Err(SafeError::NotFound) => {
                match mkdirat(&current, *part, Mode::from(DIR_MODE)) {
                    Ok(()) => {}
                    Err(Errno::EXIST) => {}
                    Err(errno) => return Err(classify(errno)),
                }
                current = open_dir_component(&current, part)?;
                if index == last_index {
                    created_last = true;
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(created_last)
}

/// 元数据（跟随路径上的符号链接，并报告最终项是否符号链接）。
#[derive(Debug, Clone, Copy)]
pub struct StatInfo {
    /// 类型（跟随最终符号链接后的目标类型）。
    pub kind: EntryKind,
    /// 大小。
    pub size: u64,
    /// 最终项本身是否符号链接。
    pub symlink: bool,
}

/// 查看相对路径元数据：目标必须在根内（符号链接逃逸被拒绝）。
pub fn stat(root: &OwnedFd, rel: impl AsRef<Path>) -> Result<StatInfo, SafeError> {
    let rel = rel.as_ref();
    if rel.as_os_str().is_empty() {
        let fd = dup(root)?;
        let stat = fstat(&fd).map_err(classify)?;
        return Ok(StatInfo {
            kind: file_kind(FileType::from_raw_mode(stat.st_mode)),
            size: stat.st_size.max(0) as u64,
            symlink: false,
        });
    }
    // 跟随目标：用 O_PATH 只检查解析结果，不会因 FIFO 阻塞，也会拒绝逃逸。
    let follow = open_beneath(
        root,
        rel.as_os_str(),
        OFlags::PATH,
        Mode::empty(),
        ResolveFlags::BENEATH,
    )?;
    let stat = fstat(&follow).map_err(classify)?;
    let kind = file_kind(FileType::from_raw_mode(stat.st_mode));
    let size = stat.st_size.max(0) as u64;
    // 再用 O_PATH|O_NOFOLLOW 看最终项自己是不是符号链接。
    let nofollow = open_beneath(
        root,
        rel.as_os_str(),
        OFlags::PATH | OFlags::NOFOLLOW,
        Mode::empty(),
        ResolveFlags::BENEATH,
    )?;
    let link_stat = fstat(&nofollow).map_err(classify)?;
    let symlink = FileType::from_raw_mode(link_stat.st_mode) == FileType::Symlink;
    Ok(StatInfo {
        kind,
        size,
        symlink,
    })
}

/// 查看目录内单层项的元数据（不跟随符号链接）。
pub fn stat_named_nofollow(dir: &OwnedFd, name: &str) -> Result<(EntryKind, u64), SafeError> {
    let stat = statat(dir, OsStr::new(name), AtFlags::SYMLINK_NOFOLLOW).map_err(classify)?;
    Ok((
        file_kind(FileType::from_raw_mode(stat.st_mode)),
        stat.st_size.max(0) as u64,
    ))
}

/// 目录项的轻量描述。
#[derive(Debug, Clone)]
pub struct DirEntry {
    /// 文件名。
    pub name: String,
    /// 类型。
    pub kind: EntryKind,
    /// 大小。
    pub size: u64,
}

/// 列出目录直接子项，不跟随符号链接（boxes 语义：`lstat`，名字非 UTF-8 用替换字节）。
pub fn list_dir(fd: &OwnedFd) -> Result<Vec<DirEntry>, SafeError> {
    let mut dir = Dir::read_from(fd).map_err(classify)?;
    let mut items = Vec::new();
    while let Some(entry) = dir.read() {
        let entry = entry.map_err(classify)?;
        let name_c = entry.file_name();
        let bytes = name_c.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let stat = statat(fd, name_c, AtFlags::SYMLINK_NOFOLLOW).map_err(classify)?;
        let kind = file_kind(FileType::from_raw_mode(stat.st_mode));
        let size = stat.st_size.max(0) as u64;
        items.push(DirEntry {
            name: String::from_utf8_lossy(bytes).into_owned(),
            kind,
            size,
        });
    }
    items.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(items)
}

/// 列出目录直接子项，跟随符号链接；逃逸或不可读的项被跳过（skill 语义）。
pub fn list_children(dir: &OwnedFd) -> Result<Vec<DirEntry>, SafeError> {
    let mut reader = Dir::read_from(dir).map_err(classify)?;
    let mut children = Vec::new();
    while let Some(entry) = reader.read() {
        let entry = entry.map_err(classify)?;
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let Ok(name) = std::str::from_utf8(bytes) else {
            continue;
        };
        let Ok(fd) = open_beneath(
            dir,
            OsStr::new(name),
            OFlags::PATH,
            Mode::empty(),
            ResolveFlags::BENEATH,
        ) else {
            continue;
        };
        let Ok(stat) = fstat(&fd) else {
            continue;
        };
        let kind = file_kind(FileType::from_raw_mode(stat.st_mode));
        children.push(DirEntry {
            name: name.to_string(),
            kind,
            size: stat.st_size.max(0) as u64,
        });
    }
    children.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(children)
}

fn open_regular(fd: OwnedFd) -> Result<File, SafeError> {
    let stat = fstat(&fd).map_err(classify)?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => Err(SafeError::IsDir),
        FileType::RegularFile => Ok(File::from(fd)),
        _ => Err(SafeError::NotRegular),
    }
}

/// 以只读方式打开目录内的文件，跟随目录内符号链接但拒绝逃逸。
pub fn open_file_read(base: &OwnedFd, rel: impl AsRef<Path>) -> Result<File, SafeError> {
    let rel = rel.as_ref();
    if rel.as_os_str().is_empty() {
        return Err(SafeError::IsDir);
    }
    let fd = open_beneath(
        base,
        rel.as_os_str(),
        OFlags::RDONLY | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH,
    )?;
    open_regular(fd)
}

/// 以只读方式打开目录内的单层文件名，不跟随符号链接。
pub fn open_file_nofollow(dir: &OwnedFd, name: &str) -> Result<File, SafeError> {
    let fd = open_beneath(
        dir,
        OsStr::new(name),
        OFlags::RDONLY | OFlags::NOFOLLOW,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?;
    open_regular(fd)
}

/// 以读写方式打开已存在文件（不跟随任何符号链接）。
pub fn open_file_edit(root: &OwnedFd, rel: impl AsRef<Path>) -> Result<File, SafeError> {
    let rel = rel.as_ref();
    if rel.as_os_str().is_empty() {
        return Err(SafeError::IsDir);
    }
    let fd = open_beneath(
        root,
        rel.as_os_str(),
        OFlags::RDWR | OFlags::NOFOLLOW,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?;
    open_regular(fd)
}

/// 创建或覆盖写入文件：逐段拒绝符号链接，自动创建父目录。
///
/// 返回文件句柄；实际写作用在句柄上，不按路径重开。`NONBLOCK` 保证打开 FIFO
/// 一类特殊文件时立刻返回而不是等读者，再用 `fstat` 确认句柄确实是普通文件。
pub fn open_file_write(root: &OwnedFd, rel: impl AsRef<Path>) -> Result<File, SafeError> {
    let rel = rel.as_ref();
    let parts = components(rel)?;
    let Some((name, parent_parts)) = parts.split_last() else {
        return Err(SafeError::IsDir);
    };
    let parent = open_dir_parts(root, parent_parts, true)?;
    let fd = match open_beneath(
        &parent,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::from(FILE_MODE),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(fd) => fd,
        // 非阻塞打开没有读者的 FIFO 会立刻返回 NXIO；按「不是普通文件」报。
        Err(SafeError::Io(error)) if error.raw_os_error() == Some(Errno::NXIO.raw_os_error()) => {
            return Err(SafeError::NotRegular);
        }
        Err(error) => return Err(error),
    };
    open_regular(fd)
}

/// 在目录 FD 内原子写文件（临时文件 + renameat）。
pub fn write_atomic_at(dir: &OwnedFd, file_name: &str, bytes: &[u8]) -> Result<(), SafeError> {
    use std::io::Write as _;

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let tmp = format!(".{file_name}.tmp-{}-{unique}", std::process::id());
    let tmp_c = CString::new(tmp.clone()).map_err(|error| {
        SafeError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            error.to_string(),
        ))
    })?;
    let result = (|| -> Result<(), SafeError> {
        let fd = open_beneath(
            dir,
            OsStr::new(&tmp),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW,
            Mode::from(FILE_MODE),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
        )?;
        let mut file = File::from(fd);
        file.write_all(bytes).map_err(SafeError::Io)?;
        file.sync_all().map_err(SafeError::Io)?;
        drop(file);
        rustix::fs::renameat(dir, &tmp_c, dir, file_name).map_err(classify)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = unlinkat(dir, &tmp_c, AtFlags::empty());
    }
    result
}

/// 删除文件/目录；符号链接只删链接本身。
///
/// 父路径逐段打开并拒绝中间符号链接（与 [`remove_dir_tree_under`] 一致）。
pub fn remove(root: &OwnedFd, rel: impl AsRef<Path>, recursive: bool) -> Result<(), SafeError> {
    let rel = rel.as_ref();
    let parts = components(rel)?;
    let Some((name, parent_parts)) = parts.split_last() else {
        return Err(SafeError::IsDir);
    };
    let parent = open_dir_parts(root, parent_parts, false)?;
    let stat = statat(&parent, *name, AtFlags::SYMLINK_NOFOLLOW).map_err(classify)?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => {
            if recursive {
                remove_tree_at(&parent, name)?;
            } else {
                match unlinkat(&parent, *name, AtFlags::REMOVEDIR) {
                    Ok(()) => {}
                    Err(Errno::NOTEMPTY) => return Err(SafeError::NotEmpty),
                    Err(errno) => return Err(classify(errno)),
                }
            }
        }
        _ => unlinkat(&parent, *name, AtFlags::empty()).map_err(classify)?,
    }
    Ok(())
}

/// 删除根下的目录树；目录本身是符号链接时拒绝，内部符号链接只删链接本身。
///
/// 父路径逐段用 [`open_dir_component`] 打开，与 [`remove`] 一致：中间出现
/// 符号链接就拒绝（[`SafeError::Symlink`]），不跟着它跑到根外去删。
pub fn remove_dir_tree_under(root: &OwnedFd, rel: impl AsRef<Path>) -> Result<(), SafeError> {
    let rel = rel.as_ref();
    let parts = components(rel)?;
    let Some((name, parent_parts)) = parts.split_last() else {
        return Err(SafeError::IsDir);
    };
    let parent = open_dir_parts(root, parent_parts, false)?;
    let stat = statat(&parent, *name, AtFlags::SYMLINK_NOFOLLOW).map_err(classify)?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Symlink => return Err(SafeError::Symlink),
        FileType::Directory => {}
        _ => return Err(SafeError::NotDir),
    }
    remove_tree_at(&parent, name)?;
    Ok(())
}

/// 删除 `parent` 下名为 `name` 的条目树，用显式栈而不递归（深目录不爆调用栈）。
///
/// 条目已不在（`NotFound`）视为已删除；不是目录（`ENOTDIR`，例如被换成文件或
/// 符号链接）按普通条目删掉链接/文件本身。
fn remove_tree_at(parent: &OwnedFd, name: &OsStr) -> Result<(), SafeError> {
    enum Step {
        /// 打开目录读条目，把它们压栈。
        Enter { parent: OwnedFd, name: OsString },
        /// 子项都删完后再删目录自身。
        Rmdir { parent: OwnedFd, name: OsString },
    }

    let mut stack = vec![Step::Enter {
        parent: dup(parent)?,
        name: name.to_os_string(),
    }];
    while let Some(step) = stack.pop() {
        match step {
            Step::Rmdir { parent, name } => match unlinkat(&parent, &name, AtFlags::REMOVEDIR) {
                Ok(()) => {}
                Err(Errno::NOENT) => {}
                Err(errno) => return Err(classify(errno)),
            },
            Step::Enter { parent, name } => {
                let dir = match open_dir_component(&parent, &name) {
                    Ok(dir) => dir,
                    Err(SafeError::NotFound) => continue,
                    // ENOTDIR / 符号链接：按普通条目删除，不跟进目录。
                    Err(SafeError::NotDir | SafeError::Symlink) => {
                        match unlinkat(&parent, &name, AtFlags::empty()) {
                            Ok(()) => {}
                            Err(Errno::NOENT) => {}
                            Err(errno) => return Err(classify(errno)),
                        }
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                stack.push(Step::Rmdir { parent, name });
                for child in dir_entry_names(&dir)? {
                    let stat = match statat(&dir, &child, AtFlags::SYMLINK_NOFOLLOW) {
                        Ok(stat) => stat,
                        Err(Errno::NOENT) => continue,
                        Err(errno) => return Err(classify(errno)),
                    };
                    if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
                        stack.push(Step::Enter {
                            parent: dup(&dir)?,
                            name: child,
                        });
                    } else {
                        match unlinkat(&dir, &child, AtFlags::empty()) {
                            Ok(()) => {}
                            Err(Errno::NOENT) => {}
                            Err(errno) => return Err(classify(errno)),
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "the-iris-core-safe-fs-{}-{label}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn 正常读写与目录操作() {
        let dir = TempDir::new("rw");
        let root = open_root(&dir.0).unwrap();

        // 建嵌套目录并写文件。
        assert!(mkdir_all(&root, "a/b").unwrap());
        assert!(!mkdir_all(&root, "a/b").unwrap());
        {
            let mut file = open_file_write(&root, "a/b/note.txt").unwrap();
            file.write_all(b"hello").unwrap();
        }
        let mut file = open_file_read(&root, "a/b/note.txt").unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "hello");

        // 读写打开后可以改写。
        {
            let mut file = open_file_edit(&root, "a/b/note.txt").unwrap();
            file.write_all(b"world").unwrap();
        }

        // 元数据与列表。
        let info = stat(&root, "a/b/note.txt").unwrap();
        assert_eq!(info.kind, EntryKind::File);
        assert!(!info.symlink);
        assert_eq!(info.size, 5);
        let entries = list_dir(&open_dir(&root, "a/b").unwrap()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "note.txt");
        let children = list_children(&open_dir(&root, "a/b").unwrap()).unwrap();
        assert_eq!(children[0].kind, EntryKind::File);

        // 原子写：目录 FD 内改名替换。
        let sub = open_dir(&root, "a/b").unwrap();
        write_atomic_at(&sub, "atom.txt", b"v1").unwrap();
        let mut file = open_file_read(&sub, "atom.txt").unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "v1");

        // 删除目录树。
        remove_dir_tree_under(&root, "a").unwrap();
        assert!(matches!(open_dir(&root, "a"), Err(SafeError::NotFound)));

        // create_dir_new：已存在报 Exists。
        let made = create_dir_new(&root, "fresh").unwrap();
        assert!(fd_meta(&made).unwrap().ino > 0);
        assert!(matches!(
            create_dir_new(&root, "fresh"),
            Err(SafeError::Exists)
        ));
        let child = open_child_dir(&root, "fresh").unwrap();
        write_atomic_at(&child, "x.txt", b"x").unwrap();
        assert!(matches!(
            remove(&root, "fresh", false),
            Err(SafeError::NotEmpty)
        ));
        remove(&root, "fresh", true).unwrap();
    }

    #[test]
    fn 逃逸被拒() {
        let outer = TempDir::new("escape");
        std::fs::write(outer.0.join("secret.txt"), "secret").unwrap();
        let root_dir = outer.0.join("root");
        std::fs::create_dir_all(&root_dir).unwrap();
        let root = open_root(&root_dir).unwrap();

        // 直接 `..` 逃逸。
        assert!(matches!(open_dir(&root, ".."), Err(SafeError::Escape)));
        assert!(matches!(
            open_file_read(&root, "../secret.txt"),
            Err(SafeError::Escape)
        ));
        // 符号链接指向根外：跟随解析会被 beneath 拒绝。
        symlink("../secret.txt", root_dir.join("leak.txt")).unwrap();
        assert!(matches!(
            open_file_read(&root, "leak.txt"),
            Err(SafeError::Escape)
        ));
        assert!(matches!(stat(&root, "leak.txt"), Err(SafeError::Escape)));
        // 带 `..` 的写入与删除路径同样拒绝。
        assert!(matches!(
            open_file_write(&root, "../out.txt"),
            Err(SafeError::Escape)
        ));
        assert!(matches!(
            remove(&root, "../secret.txt", false),
            Err(SafeError::Escape)
        ));
    }

    #[test]
    fn 符号链接被拒() {
        let dir = TempDir::new("symlink");
        std::fs::write(dir.0.join("real.txt"), "real").unwrap();
        std::fs::create_dir_all(dir.0.join("sub")).unwrap();
        // 用相对链接：根内的符号链接可以跟随，绝对链接会被 beneath 当成逃逸。
        symlink("real.txt", dir.0.join("link.txt")).unwrap();
        symlink("sub", dir.0.join("linkdir")).unwrap();
        let root = open_root(&dir.0).unwrap();

        // 写入与编辑不跟随符号链接。
        assert!(matches!(
            open_file_write(&root, "link.txt"),
            Err(SafeError::Symlink)
        ));
        assert!(matches!(
            open_file_edit(&root, "link.txt"),
            Err(SafeError::Symlink)
        ));
        assert!(matches!(
            open_file_nofollow(&root, "link.txt"),
            Err(SafeError::Symlink)
        ));
        assert!(matches!(
            open_child_dir(&root, "linkdir"),
            Err(SafeError::Symlink)
        ));
        assert!(matches!(
            remove_dir_tree_under(&root, "linkdir"),
            Err(SafeError::Symlink)
        ));

        // 根内符号链接的只读解析允许（beneath 内不逃逸）。
        let mut file = open_file_read(&root, "link.txt").unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "real");
        let followed = open_child_dir_follow(&root, "linkdir").unwrap();
        assert!(fd_meta(&followed).unwrap().ino > 0);

        // 删除符号链接只删链接本身，不碰目标。
        remove(&root, "link.txt", false).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.0.join("real.txt")).unwrap(),
            "real"
        );
        assert!(!dir.0.join("link.txt").exists());
    }

    #[test]
    fn 新建目录与文件不依赖宽松_umask() {
        let dir = TempDir::new("perm");
        let root = open_root(&dir.0).unwrap();

        mkdir_all(&root, "perm/sub").unwrap();
        let mode = std::fs::symlink_metadata(dir.0.join("perm"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode & !(DIR_MODE & 0o777),
            0,
            "目录只应有 0755 内的位: {mode:o}"
        );
        assert_eq!(mode & 0o022, 0, "目录不应组/其他可写: {mode:o}");
        assert_eq!(mode & 0o700, 0o700, "目录属主应可读写执行: {mode:o}");

        drop(open_file_write(&root, "perm/sub/f.txt").unwrap());
        let mode = std::fs::symlink_metadata(dir.0.join("perm/sub/f.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode & !(FILE_MODE & 0o777),
            0,
            "文件只应有 0644 内的位: {mode:o}"
        );
        assert_eq!(mode & 0o022, 0, "文件不应组/其他可写: {mode:o}");
        assert_eq!(mode & 0o600, 0o600, "文件属主应可读写: {mode:o}");

        let sub = open_dir(&root, "perm/sub").unwrap();
        write_atomic_at(&sub, "atom.txt", b"x").unwrap();
        let mode = std::fs::symlink_metadata(dir.0.join("perm/sub/atom.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode & !(FILE_MODE & 0o777),
            0,
            "原子写文件只应有 0644 内的位: {mode:o}"
        );
    }

    #[test]
    fn 删除目录树兼容缺失与普通文件条目() {
        let dir = TempDir::new("tree");
        let root = open_root(&dir.0).unwrap();

        // 深层嵌套：递归实现容易在深树上爆调用栈。
        let nested = (0..64)
            .map(|index| format!("d{index}"))
            .collect::<Vec<_>>()
            .join("/");
        mkdir_all(&root, &nested).unwrap();
        remove_dir_tree_under(&root, "d0").unwrap();
        assert!(matches!(open_dir(&root, "d0"), Err(SafeError::NotFound)));

        // 已经不存在的目录：视为已删除。
        remove_tree_at(&root, OsStr::new("missing")).unwrap();
        // ENOTDIR（普通文件）：按普通条目删除。
        write_atomic_at(&root, "plain.txt", b"x").unwrap();
        remove_tree_at(&root, OsStr::new("plain.txt")).unwrap();
        assert!(matches!(
            open_file_read(&root, "plain.txt"),
            Err(SafeError::NotFound)
        ));
    }

    #[test]
    fn 目录树删除的父路径也拒符号链接() {
        let dir = TempDir::new("tree-link");
        std::fs::create_dir_all(dir.0.join("real/inner")).unwrap();
        symlink("real", dir.0.join("link")).unwrap();
        let root = open_root(&dir.0).unwrap();

        assert!(matches!(
            remove_dir_tree_under(&root, "link/inner"),
            Err(SafeError::Symlink)
        ));
        assert!(dir.0.join("real/inner").exists(), "目标目录不能被删掉");
    }

    /// `remove` 与 `remove_dir_tree_under` 的父路径行为一致：中间有符号链接就拒绝。
    #[test]
    fn 删除的父路径拒符号链接且行为一致() {
        let dir = TempDir::new("remove-link");
        std::fs::create_dir_all(dir.0.join("real/inner")).unwrap();
        std::fs::write(dir.0.join("real/inner/file.txt"), "keep").unwrap();
        symlink("real", dir.0.join("link")).unwrap();
        let root = open_root(&dir.0).unwrap();

        for recursive in [false, true] {
            assert!(
                matches!(
                    remove(&root, "link/inner", recursive),
                    Err(SafeError::Symlink)
                ),
                "remove(recursive={recursive}) 应拒绝中间符号链接"
            );
        }
        assert!(matches!(
            remove_dir_tree_under(&root, "link/inner"),
            Err(SafeError::Symlink)
        ));
        assert!(
            dir.0.join("real/inner/file.txt").exists(),
            "目标目录与文件都不能被删掉"
        );
    }

    /// 递归删目录树时，树内的符号链接只删链接本身，不碰链接目标。
    #[test]
    fn 递归删除只删符号链接本身不碰目标() {
        let dir = TempDir::new("remove-symlink");
        let root_dir = dir.0.join("root");
        let outside = dir.0.join("outside");
        std::fs::create_dir_all(root_dir.join("tree")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        std::fs::write(dir.0.join("keep.txt"), "keep").unwrap();
        // 树内的链接分别指向树外的目录与文件。
        symlink("../../outside", root_dir.join("tree/out")).unwrap();
        symlink("../../keep.txt", root_dir.join("tree/keep-link")).unwrap();
        let root = open_root(&root_dir).unwrap();

        remove_dir_tree_under(&root, "tree").unwrap();
        assert!(matches!(open_dir(&root, "tree"), Err(SafeError::NotFound)));
        assert_eq!(
            std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
            "secret",
            "链接指向的目录内容不能被删"
        );
        assert_eq!(
            std::fs::read_to_string(dir.0.join("keep.txt")).unwrap(),
            "keep",
            "链接指向的文件不能被删"
        );
    }

    /// 写打开与读打开 FIFO 都不阻塞，并报「不是普通文件」。
    #[test]
    fn fifo_返回不是普通文件() {
        let dir = TempDir::new("fifo");
        let root = open_root(&dir.0).unwrap();
        rustix::fs::mknodat(
            &root,
            OsStr::new("pipe"),
            FileType::Fifo,
            Mode::from(0o600),
            rustix::fs::makedev(0, 0),
        )
        .unwrap();
        assert!(matches!(
            open_file_write(&root, "pipe"),
            Err(SafeError::NotRegular)
        ));
        assert!(matches!(
            open_file_read(&root, "pipe"),
            Err(SafeError::NotRegular)
        ));
    }

    /// 从 `/proc/self/status` 读当前 umask，不改全局 umask（不干扰并发测试）。
    fn current_umask() -> Option<u32> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|line| line.starts_with("Umask:"))?;
        u32::from_str_radix(line.trim_start_matches("Umask:").trim(), 8).ok()
    }

    /// 新建目录用 0755、新建文件用 0644（结果受进程 umask 再收紧）。
    #[test]
    fn 新建目录与文件权限符合文档的_0755_与_0644() {
        let dir = TempDir::new("perm-exact");
        let root = open_root(&dir.0).unwrap();
        let umask = current_umask();

        mkdir_all(&root, "a/b").unwrap();
        drop(create_dir_new(&root, "fresh").unwrap());
        drop(open_child_dir_create(&root, "made").unwrap());
        drop(open_file_write(&root, "a/b/f.txt").unwrap());

        for (rel, mode) in [
            ("a", DIR_MODE),
            ("a/b", DIR_MODE),
            ("fresh", DIR_MODE),
            ("made", DIR_MODE),
            ("a/b/f.txt", FILE_MODE),
        ] {
            let actual = std::fs::symlink_metadata(dir.0.join(rel))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            if let Some(umask) = umask {
                assert_eq!(
                    actual,
                    mode & !umask,
                    "{rel} 应为文档权限 {mode:o} 受 umask {umask:o} 收紧"
                );
            }
            assert_eq!(actual & !mode, 0, "{rel} 不应超出文档权限位: {actual:o}");
        }
    }

    /// `list_children` 跳过非 UTF-8 名字；`list_dir` 用替换字节保留它们。
    #[test]
    fn 列子项跳过非_utf8_名字() {
        let dir = TempDir::new("non-utf8");
        std::fs::write(dir.0.join("ok.txt"), "x").unwrap();
        let bad = OsString::from_vec(vec![b'b', 0xff, b'a', b'd']);
        std::fs::write(dir.0.join(&bad), "y").unwrap();
        let root = open_root(&dir.0).unwrap();

        let children = list_children(&root).unwrap();
        assert_eq!(children.len(), 1, "非 UTF-8 名字应被跳过");
        assert_eq!(children[0].name, "ok.txt");
        let listed = list_dir(&root).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(
            listed.iter().any(|entry| entry.name.contains('\u{fffd}')),
            "list_dir 应用替换字节保留非 UTF-8 名字: {listed:?}"
        );
    }
}
