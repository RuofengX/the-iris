//! 基于目录 FD 的安全文件操作：从可信工作目录 FD 出发用 `openat2` 逐段打开。
//!
//! 所有实际 I/O 都作用在已经打开的 FD 上，不在「检查路径」之后再按路径
//! 打开，从而避免符号链接被并发替换的竞态。`RESOLVE_BENEATH` 保证不会
//! 解析到工作目录外；写入/创建/删除时再加 `RESOLVE_NO_SYMLINKS` / `O_NOFOLLOW`。
//! 本模块只在 Linux 上使用（`openat2` 需要 Linux 5.6+；工作区目标平台是
//! irisOS/Fedora）。

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, fstat, mkdirat, openat2, statat, unlinkat,
};
use rustix::io::Errno;

use crate::backend::FileKind;

/// 安全文件操作的错误分类；由 fs 层转换成面向用户的中文错误。
#[derive(Debug)]
pub enum FsError {
    /// 路径不存在。
    NotFound,
    /// 解析到工作目录之外（符号链接逃逸等）。
    Escape,
    /// 遇到禁止的符号链接。
    Symlink,
    /// 路径的某一段不是目录。
    NotDir,
    /// 目标是目录。
    IsDir,
    /// 不是普通文件。
    NotRegular,
    /// 目录非空。
    NotEmpty,
    /// 其他 IO 错误。
    Io(io::Error),
}

impl From<io::Error> for FsError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn classify(errno: Errno) -> FsError {
    match errno {
        Errno::NOENT => FsError::NotFound,
        Errno::XDEV => FsError::Escape,
        Errno::LOOP => FsError::Symlink,
        Errno::NOTDIR => FsError::NotDir,
        Errno::ISDIR => FsError::IsDir,
        Errno::NOTEMPTY => FsError::NotEmpty,
        other => FsError::Io(io::Error::from_raw_os_error(other.raw_os_error())),
    }
}

fn file_kind(ty: FileType) -> FileKind {
    match ty {
        FileType::RegularFile => FileKind::File,
        FileType::Directory => FileKind::Dir,
        FileType::Symlink => FileKind::Symlink,
        _ => FileKind::Other,
    }
}

/// 打开可信的工作目录根，返回目录 FD。
///
/// 根路径由服务端配置与租户目录派生，不来自模型或容器内容，因此这里允许
/// 跟随根路径上的符号链接（例如系统临时目录本身）。
pub fn open_root(path: &Path) -> Result<OwnedFd, FsError> {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(classify)
}

fn components(rel: &Path) -> Vec<&OsStr> {
    rel.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect()
}

fn open_beneath(
    dir: &OwnedFd,
    path: &OsStr,
    oflags: OFlags,
    mode: Mode,
    resolve: ResolveFlags,
) -> Result<OwnedFd, FsError> {
    openat2(
        dir,
        path,
        oflags | OFlags::CLOEXEC,
        mode,
        resolve | ResolveFlags::NO_MAGICLINKS,
    )
    .map_err(classify)
}

fn dup(fd: &OwnedFd) -> Result<OwnedFd, FsError> {
    fd.try_clone().map_err(FsError::Io)
}

fn open_dir_component(dir: &OwnedFd, part: &OsStr) -> Result<OwnedFd, FsError> {
    match open_beneath(
        dir,
        part,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(fd) => Ok(fd),
        Err(FsError::NotDir) => {
            if let Ok(stat) = statat(dir, part, AtFlags::SYMLINK_NOFOLLOW)
                && file_kind(FileType::from_raw_mode(stat.st_mode)) == FileKind::Symlink
            {
                return Err(FsError::Symlink);
            }
            Err(FsError::NotDir)
        }
        Err(error) => Err(error),
    }
}

/// 从根 FD 出发沿 `parts` 打开目录；`create` 为真时逐段创建缺失目录。
fn open_dir_parts(root: &OwnedFd, parts: &[&OsStr], create: bool) -> Result<OwnedFd, FsError> {
    let mut current = dup(root)?;
    for part in parts {
        match open_dir_component(&current, part) {
            Ok(fd) => current = fd,
            Err(FsError::NotFound) if create => {
                match mkdirat(&current, *part, Mode::from(0o777)) {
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

/// 打开一个已存在目录（相对根）。`rel` 为空表示根目录本身。
pub fn open_dir(root: &OwnedFd, rel: &Path) -> Result<OwnedFd, FsError> {
    let parts = components(rel);
    if parts.is_empty() {
        return dup(root);
    }
    open_beneath(
        root,
        rel.as_os_str(),
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
        ResolveFlags::BENEATH,
    )
}

/// 目录项（不跟随符号链接）。
pub struct DirItem {
    /// 文件名。
    pub name: String,
    /// 类型。
    pub kind: FileKind,
    /// 大小（lstat 的 st_size）。
    pub size: u64,
}

/// 列出目录 FD 的直接子项（不跟随符号链接，跳过 `.` / `..`）。
pub fn list_dir(fd: &OwnedFd) -> Result<Vec<DirItem>, FsError> {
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
        items.push(DirItem {
            name: String::from_utf8_lossy(bytes).into_owned(),
            kind,
            size,
        });
    }
    items.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(items)
}

/// 从已打开的父目录 FD 打开子目录（不跟随符号链接，相对单段名）。
pub fn open_child_dir(parent: &OwnedFd, name: &str) -> Result<OwnedFd, FsError> {
    open_dir_component(parent, OsStr::new(name))
}

/// 元数据（跟随内部符号链接，并报告最终项是否符号链接）。
pub struct StatInfo {
    /// 类型（跟随最终符号链接后的目标类型）。
    pub kind: FileKind,
    /// 大小。
    pub size: u64,
    /// 最终项本身是否符号链接。
    pub symlink: bool,
}

/// 查看相对路径元数据：目标必须在根内（符号链接逃逸被拒绝）。
pub fn stat(root: &OwnedFd, rel: &Path) -> Result<StatInfo, FsError> {
    let parts = components(rel);
    if parts.is_empty() {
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

/// 只读打开已存在文件，返回文件句柄（跟随根内符号链接，拒绝逃逸）。
pub fn open_file_read(root: &OwnedFd, rel: &Path) -> Result<File, FsError> {
    let fd = open_beneath(
        root,
        rel.as_os_str(),
        OFlags::RDONLY | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH,
    )?;
    let stat = fstat(&fd).map_err(classify)?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => Err(FsError::IsDir),
        FileType::RegularFile => Ok(File::from(fd)),
        _ => Err(FsError::NotRegular),
    }
}

/// 以读写方式打开已存在文件（不跟随任何符号链接），用于 `fs_edit`。
pub fn open_file_edit(root: &OwnedFd, rel: &Path) -> Result<File, FsError> {
    let fd = open_beneath(
        root,
        rel.as_os_str(),
        OFlags::RDWR | OFlags::NOFOLLOW,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?;
    let stat = fstat(&fd).map_err(classify)?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => Err(FsError::IsDir),
        FileType::RegularFile => Ok(File::from(fd)),
        _ => Err(FsError::NotRegular),
    }
}

/// 创建或覆盖写入文件：逐段拒绝符号链接，自动创建父目录。
///
/// 返回文件句柄与写入路径的最后一段；实际写作用在句柄上，不按路径重开。
/// `NONBLOCK` 保证打开 FIFO 一类特殊文件时立刻返回而不是等读者，再用 `fstat`
/// 确认句柄确实是普通文件。
pub fn open_file_write(root: &OwnedFd, rel: &Path) -> Result<File, FsError> {
    let parts = components(rel);
    let Some((name, parent_parts)) = parts.split_last() else {
        return Err(FsError::IsDir);
    };
    let parent = open_dir_parts(root, parent_parts, true)?;
    let fd = match open_beneath(
        &parent,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::from(0o666),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(fd) => fd,
        // 非阻塞打开没有读者的 FIFO 会立刻返回 NXIO；按「不是普通文件」报。
        Err(FsError::Io(error)) if error.raw_os_error() == Some(Errno::NXIO.raw_os_error()) => {
            return Err(FsError::NotRegular);
        }
        Err(error) => return Err(error),
    };
    let stat = fstat(&fd).map_err(classify)?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => Err(FsError::IsDir),
        FileType::RegularFile => Ok(File::from(fd)),
        _ => Err(FsError::NotRegular),
    }
}

/// 递归创建目录；返回是否新建了目标目录（已存在的目录返回 `false`）。
///
/// 任何一段是符号链接都会被拒绝。
pub fn mkdir_all(root: &OwnedFd, rel: &Path) -> Result<bool, FsError> {
    let parts = components(rel);
    if parts.is_empty() {
        return Ok(false);
    }
    let mut current = dup(root)?;
    let last_index = parts.len() - 1;
    let mut created_last = false;
    for (index, part) in parts.iter().enumerate() {
        match open_dir_component(&current, part) {
            Ok(fd) => current = fd,
            Err(FsError::NotFound) => {
                match mkdirat(&current, *part, Mode::from(0o777)) {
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

/// 删除文件/目录；符号链接只删链接本身。
pub fn remove(root: &OwnedFd, rel: &Path, recursive: bool) -> Result<(), FsError> {
    let parts = components(rel);
    let Some((name, parent_parts)) = parts.split_last() else {
        return Err(FsError::IsDir);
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
                    Err(Errno::NOTEMPTY) => return Err(FsError::NotEmpty),
                    Err(errno) => return Err(classify(errno)),
                }
            }
        }
        _ => unlinkat(&parent, *name, AtFlags::empty()).map_err(classify)?,
    }
    Ok(())
}

fn remove_tree_at(parent: &OwnedFd, name: &OsStr) -> Result<(), FsError> {
    let dir_fd = open_dir_component(parent, name)?;
    let mut names = Vec::new();
    {
        let mut dir = Dir::read_from(&dir_fd).map_err(classify)?;
        while let Some(entry) = dir.read() {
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
            FileType::Directory => {
                let child_os = OsStr::from_bytes(child.as_bytes());
                remove_tree_at(&dir_fd, child_os)?
            }
            _ => unlinkat(&dir_fd, &child, AtFlags::empty()).map_err(classify)?,
        }
    }
    drop(dir_fd);
    unlinkat(parent, name, AtFlags::REMOVEDIR).map_err(classify)?;
    Ok(())
}
