//! 基于目录 FD 的安全文件操作：从可信根目录 FD 出发用 `openat2` 逐段打开。
//!
//! 技能库的读/写都通过这里完成：`RESOLVE_BENEATH` 保证解析不超出技能/根
//! 目录；写入与创建额外加 `RESOLVE_NO_SYMLINKS` / `O_NOFOLLOW`。所有实际
//! I/O 都作用于已打开的 FD，不在路径检查之后再按路径打开。

use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, fstat, mkdirat, openat2, statat, unlinkat,
};
use rustix::io::Errno;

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
    /// 路径逃逸出根/技能目录。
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

/// 按单层名字打开子目录，跟随 symlink（可指向目录外）。
///
/// 只用于根级别扫描：真实语料里 `~/.pi/agent/skills` 下的 symlink 指向其它
/// 根或仓库，必须能跟进去。名字必须是单个目录项（不含 `/`、不是 `.`/`..`）。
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

/// 打开可信的根目录。
pub fn open_root(path: &Path) -> Result<OwnedFd, SafeError> {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(classify)
}

fn split_rel(rel: &str) -> Vec<&str> {
    rel.split('/').filter(|part| !part.is_empty()).collect()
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
pub fn open_dir_under(root: &OwnedFd, rel: &str) -> Result<OwnedFd, SafeError> {
    let parts = split_rel(rel);
    if parts.is_empty() {
        return dup(root);
    }
    open_beneath(
        root,
        OsStr::new(&parts.join("/")),
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
        ResolveFlags::BENEATH,
    )
}

/// 在已打开目录 FD 下打开子目录（允许目录内内部符号链接，但拒绝逃逸）。
pub fn open_dir_path(dir: &OwnedFd, rel: &str) -> Result<OwnedFd, SafeError> {
    let parts = split_rel(rel);
    if parts.is_empty() {
        return dup(dir);
    }
    open_beneath(
        dir,
        OsStr::new(&parts.join("/")),
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
        ResolveFlags::BENEATH,
    )
}

/// 以只读方式打开目录内的文件，跟随目录内符号链接但拒绝逃逸。
pub fn open_file_follow(dir: &OwnedFd, rel: &str) -> Result<File, SafeError> {
    let parts = split_rel(rel);
    if parts.is_empty() {
        return Err(SafeError::IsDir);
    }
    let fd = open_beneath(
        dir,
        OsStr::new(&parts.join("/")),
        OFlags::RDONLY | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH,
    )?;
    let stat = fstat(&fd).map_err(classify)?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => Err(SafeError::IsDir),
        FileType::RegularFile => Ok(File::from(fd)),
        _ => Err(SafeError::NotRegular),
    }
}

/// 以只读方式打开目录内的单层文件名，不跟随符号链接。
pub fn open_named_nofollow(dir: &OwnedFd, name: &str) -> Result<File, SafeError> {
    let fd = open_beneath(
        dir,
        OsStr::new(name),
        OFlags::RDONLY | OFlags::NOFOLLOW,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?;
    let stat = fstat(&fd).map_err(classify)?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => Err(SafeError::IsDir),
        FileType::RegularFile => Ok(File::from(fd)),
        _ => Err(SafeError::NotRegular),
    }
}

/// 目录项信息（跟随符号链接后的目标类型与大小；逃逸或不可读的项被跳过）。
pub struct ChildInfo {
    /// 文件名（UTF-8）。
    pub name: String,
    /// 目标类型。
    pub kind: EntryKind,
    /// 目标大小。
    pub size: u64,
}

/// 列出目录直接子项；对每个子项用 `openat2` 安全解析并跳过逃逸/不可读项。
pub fn list_children(dir: &OwnedFd) -> Result<Vec<ChildInfo>, SafeError> {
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
        children.push(ChildInfo {
            name: name.to_string(),
            kind,
            size: stat.st_size.max(0) as u64,
        });
    }
    children.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(children)
}

/// 查看目录内单层项的元数据（不跟随符号链接）。
pub fn stat_named_nofollow(dir: &OwnedFd, name: &str) -> Result<(EntryKind, u64), SafeError> {
    let stat = statat(dir, OsStr::new(name), AtFlags::SYMLINK_NOFOLLOW).map_err(classify)?;
    Ok((
        file_kind(FileType::from_raw_mode(stat.st_mode)),
        stat.st_size.max(0) as u64,
    ))
}

/// 打开或创建目录内的子目录（不跟随符号链接）。
pub fn open_child_dir_create(parent: &OwnedFd, name: &str) -> Result<OwnedFd, SafeError> {
    match open_dir_component(parent, OsStr::new(name)) {
        Ok(fd) => Ok(fd),
        Err(SafeError::NotFound) => {
            match mkdirat(parent, OsStr::new(name), Mode::from(0o777)) {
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
    match mkdirat(parent, OsStr::new(name), Mode::from(0o777)) {
        Ok(()) => {}
        Err(Errno::EXIST) => return Err(SafeError::Exists),
        Err(errno) => return Err(classify(errno)),
    }
    open_dir_component(parent, OsStr::new(name))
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
            Mode::from(0o666),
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

/// 删除根下的目录树；目录本身是符号链接时拒绝，内部符号链接只删链接本身。
pub fn remove_dir_tree_under(root: &OwnedFd, rel: &str) -> Result<(), SafeError> {
    let parts = split_rel(rel);
    let Some((name, parent_parts)) = parts.split_last() else {
        return Err(SafeError::IsDir);
    };
    let mut parent = dup(root)?;
    for part in parent_parts {
        parent = open_beneath(
            &parent,
            OsStr::new(part),
            OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
            ResolveFlags::BENEATH,
        )?;
    }
    let stat = statat(&parent, OsStr::new(name), AtFlags::SYMLINK_NOFOLLOW).map_err(classify)?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Symlink => return Err(SafeError::Symlink),
        FileType::Directory => {}
        _ => return Err(SafeError::NotDir),
    }
    remove_tree_at(&parent, OsStr::new(name))?;
    Ok(())
}

fn remove_tree_at(parent: &OwnedFd, name: &OsStr) -> Result<(), SafeError> {
    let dir_fd = open_dir_component(parent, name)?;
    let mut names = Vec::new();
    {
        let mut reader = Dir::read_from(&dir_fd).map_err(classify)?;
        while let Some(entry) = reader.read() {
            let entry = entry.map_err(classify)?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            names.push(entry.file_name().to_owned());
        }
    }
    for child in names {
        let stat = statat(&dir_fd, &child, AtFlags::SYMLINK_NOFOLLOW).map_err(classify)?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => remove_tree_at(&dir_fd, OsStr::from_bytes(child.as_bytes()))?,
            _ => unlinkat(&dir_fd, &child, AtFlags::empty()).map_err(classify)?,
        }
    }
    drop(dir_fd);
    unlinkat(parent, name, AtFlags::REMOVEDIR).map_err(classify)?;
    Ok(())
}
