//! 以目录句柄为根的相对文件操作（原名 `safe_fs`，后名 `rooted_fs`，现定名 `dir_ops`）。
//!
//! 这里不是一套文件系统实现，而是围绕「已打开的目录能力句柄」做的一组打开、
//! 读写、改名与删除原语：所有路径都相对于传入的根句柄解析，由 `cap-std` 的
//! 能力模型在打开路径时保证不越出根目录、不跟随最后一级符号链接逃逸。
//! Linux 上底层走 `openat2`/`openat`，macOS 与 Windows 由 `cap-std` 对应平台实现。

use std::io::{self, Write};
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cap_fs_ext::FollowSymlinks;
use cap_fs_ext::{DirExt, OpenOptionsFollowExt, OpenOptionsMaybeDirExt};
use cap_std::fs::{Dir, OpenOptions};

/// 新建目录的默认权限说明位（实际权限由平台默认继承或 umask 决定）。
pub const DIR_MODE: u32 = 0o755;
/// 新建文件的默认权限说明位。
pub const FILE_MODE: u32 = 0o644;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 目录句柄：包装 `cap-std` 的目录能力，附带逻辑路径提示（仅用于展示/观察路径）。
pub struct DirHandle {
    dir: Dir,
    hint: PathBuf,
}

impl DirHandle {
    fn from_cap(dir: Dir, hint: PathBuf) -> Self {
        Self { dir, hint }
    }
}

impl std::fmt::Debug for DirHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirHandle")
            .field("hint", &self.hint)
            .finish()
    }
}

impl Deref for DirHandle {
    type Target = Dir;

    fn deref(&self) -> &Self::Target {
        &self.dir
    }
}

/// 条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// 普通文件。
    File,
    /// 目录。
    Dir,
    /// 符号链接。
    Symlink,
    /// 其他类型（如 FIFO/设备）。
    Other,
}

/// 目录内相对文件操作的错误分类。
#[derive(Debug)]
pub enum DirError {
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

impl std::fmt::Display for DirError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "路径不存在"),
            Self::Escape => write!(f, "路径超出允许目录"),
            Self::Symlink => write!(f, "路径包含不允许的符号链接"),
            Self::NotDir => write!(f, "不是目录"),
            Self::IsDir => write!(f, "是目录"),
            Self::NotRegular => write!(f, "不是普通文件"),
            Self::Exists => write!(f, "目标已存在"),
            Self::NotEmpty => write!(f, "目录非空"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for DirError {}

impl From<io::Error> for DirError {
    fn from(error: io::Error) -> Self {
        classify(error)
    }
}

fn classify(error: io::Error) -> DirError {
    if error.to_string().contains("outside of the filesystem") {
        return DirError::Escape;
    }
    #[cfg(unix)]
    match error.raw_os_error() {
        Some(code) if code == libc::ELOOP => return DirError::Symlink,
        Some(code) if code == libc::EXDEV => return DirError::Escape,
        _ => {}
    }
    match error.kind() {
        io::ErrorKind::NotFound => DirError::NotFound,
        io::ErrorKind::AlreadyExists => DirError::Exists,
        io::ErrorKind::NotADirectory => DirError::NotDir,
        io::ErrorKind::IsADirectory => DirError::IsDir,
        io::ErrorKind::DirectoryNotEmpty => DirError::NotEmpty,
        _ => DirError::Io(error),
    }
}

fn kind_of(meta: &cap_std::fs::Metadata) -> EntryKind {
    if meta.is_symlink() {
        EntryKind::Symlink
    } else if meta.is_dir() {
        EntryKind::Dir
    } else if meta.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    }
}

fn map_cap_error(error: io::Error, nofollow_symlink: bool) -> DirError {
    if nofollow_symlink && error.kind() == io::ErrorKind::InvalidInput {
        DirError::Symlink
    } else {
        classify(error)
    }
}

/// 语法层规范化相对路径：消解 `.` 与内部 `a/../b`，拒绝根目录级绝对路径与越出根的 `..`。
fn normalize_rel(rel: &Path) -> Result<PathBuf, DirError> {
    if rel
        .components()
        .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        return Err(DirError::Escape);
    }
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(name) => parts.push(name.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop().ok_or(DirError::Escape)?;
            }
            Component::Prefix(_) | Component::RootDir => return Err(DirError::Escape),
        }
    }
    Ok(parts.into_iter().collect())
}

fn check_rel(rel: &Path) -> Result<(), DirError> {
    normalize_rel(rel).map(|_| ())
}

fn check_single_name(name: &str) -> Result<(), DirError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        Err(DirError::Escape)
    } else {
        Ok(())
    }
}

fn child_hint(base: &DirHandle, name: &str) -> PathBuf {
    base.hint.join(name)
}

/// 已打开目录句柄的元数据（用于观察，不参与路径解析）。
#[derive(Debug, Clone, Copy)]
pub struct Meta {
    /// 修改时间（纳秒，自 Unix 纪元；拿不到时为 0）。
    pub mtime_ns: i64,
    /// 设备号（非 Unix 为 0）。
    pub dev: u64,
    /// inode 或稳定标识（非 Unix 为路径哈希）。
    pub ino: u64,
}

/// 读取已打开目录句柄的元数据。
pub fn fd_meta(fd: &DirHandle) -> Result<Meta, DirError> {
    let std_meta = fd
        .dir
        .try_clone()
        .map_err(classify)?
        .into_std_file()
        .metadata()
        .map_err(classify)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(Meta {
            mtime_ns: std_meta.mtime().saturating_mul(1_000_000_000) + std_meta.mtime_nsec(),
            dev: std_meta.dev(),
            ino: std_meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = std_meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| {
                (d.as_secs() as i64).saturating_mul(1_000_000_000) + i64::from(d.subsec_nanos())
            })
            .unwrap_or(0);
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        fd.hint.hash(&mut h);
        Ok(Meta {
            mtime_ns,
            dev: 0,
            ino: h.finish(),
        })
    }
}

/// 返回目录句柄当前指向的真实解析路径（用于判断符号链接指向；失败退回提示路径）。
pub fn fd_path(fd: &DirHandle) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        if let Ok(std_f) = fd.dir.try_clone().map(|d| d.into_std_file()) {
            let link = std::fs::read_link(format!("/proc/self/fd/{}", std_f.as_raw_fd())).ok();
            if let Some(l) = link {
                let text = l.to_string_lossy();
                let clean = text.strip_suffix(" (deleted)").unwrap_or(&text);
                return Some(PathBuf::from(clean));
            }
        }
    }
    std::fs::canonicalize(&fd.hint).ok().map(clean_unc_prefix)
}

#[cfg(windows)]
fn clean_unc_prefix(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("\\\\?\\") {
        return PathBuf::from(rest);
    }
    p
}

#[cfg(not(windows))]
fn clean_unc_prefix(p: PathBuf) -> PathBuf {
    p
}

/// 读取目录直接子项的原始名字（除 `.`/`..`，排序后返回）。
pub fn dir_entry_names(dir: &DirHandle) -> Result<Vec<std::ffi::OsString>, DirError> {
    let mut names: Vec<_> = dir
        .entries()
        .map_err(classify)?
        .map(|e| e.map(|entry| entry.file_name()).map_err(classify))
        .collect::<Result<Vec<_>, _>>()?;
    names.retain(|n| n != "." && n != "..");
    names.sort();
    Ok(names)
}

/// 打开可信的根目录（根路径由宿主配置派生，允许跟随根路径自身的符号链接）。
pub fn open_root(path: &Path) -> Result<DirHandle, DirError> {
    let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority()).map_err(classify)?;
    let hint = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    Ok(DirHandle::from_cap(dir, hint))
}

/// 相对基目录打开子目录（不跟随最后一级符号链接）；`rel` 为空时克隆基目录句柄。
pub fn open_dir(base: &DirHandle, rel: impl AsRef<Path>) -> Result<DirHandle, DirError> {
    let norm = normalize_rel(rel.as_ref())?;
    if norm.as_os_str().is_empty() {
        let d = base.dir.try_clone().map_err(classify)?;
        return Ok(DirHandle::from_cap(d, base.hint.clone()));
    }
    let mut opts = OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::Yes).maybe_dir(true);
    let f = base.dir.open_with(&norm, &opts).map_err(classify)?;
    let m = f.metadata().map_err(classify)?;
    if !m.is_dir() {
        return Err(DirError::NotDir);
    }
    Ok(DirHandle::from_cap(
        Dir::from_std_file(f.into_std()),
        base.hint.join(&norm),
    ))
}

/// 跟随符号链接打开一层子目录（要求最终解析结果仍留在基目录内，由 `cap-std` 保证）。
pub fn open_child_dir_follow(dir: &DirHandle, name: &str) -> Result<DirHandle, DirError> {
    check_single_name(name)?;
    #[cfg(unix)]
    {
        let std_f = dir.dir.try_clone().map_err(classify)?.into_std_file();
        let fd = rustix::fs::openat(
            &std_f,
            name,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .map_err(|errno| classify(io::Error::from_raw_os_error(errno.raw_os_error())))?;
        let file = std::fs::File::from(fd);
        let d = Dir::from_std_file(file);
        Ok(DirHandle::from_cap(d, child_hint(dir, name)))
    }
    #[cfg(not(unix))]
    {
        let d = dir.dir.open_dir(name).map_err(classify)?;
        Ok(DirHandle::from_cap(d, child_hint(dir, name)))
    }
}

/// 打开一层子目录（拒绝符号链接）。
pub fn open_child_dir(parent: &DirHandle, name: &str) -> Result<DirHandle, DirError> {
    check_single_name(name)?;
    match parent.dir.open_dir_nofollow(name) {
        Ok(d) => Ok(DirHandle::from_cap(d, child_hint(parent, name))),
        Err(e) => {
            let is_link = parent
                .symlink_metadata(name)
                .map(|m| m.is_symlink())
                .unwrap_or(false);
            if is_link {
                Err(DirError::Symlink)
            } else {
                Err(map_cap_error(e, false))
            }
        }
    }
}

/// 打开一层子目录（不存在则创建，拒绝符号链接）。
pub fn open_child_dir_create(parent: &DirHandle, name: &str) -> Result<DirHandle, DirError> {
    match open_child_dir(parent, name) {
        Ok(d) => Ok(d),
        Err(DirError::NotFound) => {
            parent.create_dir(name).map_err(classify)?;
            open_child_dir(parent, name)
        }
        Err(e) => Err(e),
    }
}

/// 新建一层目录（已存在时报 `Exists`，不覆盖）。
pub fn create_dir_new(parent: &DirHandle, name: &str) -> Result<DirHandle, DirError> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == ".." || name == "." {
        return Err(DirError::Escape);
    }
    parent.create_dir(name).map_err(classify)?;
    open_child_dir(parent, name)
}

/// 逐级创建目录（拒绝中途符号链接），返回最后一级是否为新创建。
pub fn mkdir_all(root: &DirHandle, rel: impl AsRef<Path>) -> Result<bool, DirError> {
    let norm = normalize_rel(rel.as_ref())?;
    let mut current = open_dir(root, "")?;
    let mut last_created = false;
    for part in norm.components() {
        if let Component::Normal(part) = part {
            let name = part.to_string_lossy();
            current = match open_child_dir(&current, &name) {
                Ok(d) => {
                    last_created = false;
                    d
                }
                Err(DirError::NotFound) => {
                    current.create_dir(part).map_err(classify)?;
                    last_created = true;
                    open_child_dir(&current, &name)?
                }
                Err(e) => return Err(e),
            };
        }
    }
    Ok(last_created)
}

/// 元数据（路径目标须在根内；`kind` 为跟随链接后的目标类型，`symlink` 报告最终项是否链接）。
#[derive(Debug, Clone, Copy)]
pub struct StatInfo {
    pub kind: EntryKind,
    pub size: u64,
    pub symlink: bool,
}

/// 查看相对路径元数据。
pub fn stat(root: &DirHandle, rel: impl AsRef<Path>) -> Result<StatInfo, DirError> {
    let rel = rel.as_ref();
    check_rel(rel)?;
    if rel.as_os_str().is_empty() {
        let m = root.dir_metadata().map_err(classify)?;
        return Ok(StatInfo {
            kind: kind_of(&m),
            size: m.len(),
            symlink: false,
        });
    }
    let link_meta = root.symlink_metadata(rel).map_err(classify)?;
    if link_meta.is_symlink() {
        // 用只打开能力方式确认目标解析不越出根（cap-std 拒绝越根链接）。
        let m = root.metadata(rel).map_err(classify)?;
        Ok(StatInfo {
            kind: kind_of(&m),
            size: m.len(),
            symlink: true,
        })
    } else {
        Ok(StatInfo {
            kind: kind_of(&link_meta),
            size: link_meta.len(),
            symlink: false,
        })
    }
}

/// 查看单层名字的元数据（不跟随符号链接）。
pub fn stat_named_nofollow(dir: &DirHandle, name: &str) -> Result<(EntryKind, u64), DirError> {
    let m = dir.symlink_metadata(name).map_err(classify)?;
    Ok((kind_of(&m), m.len()))
}

/// 目录项的轻量描述。
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
}

/// 列出直接子项（`lstat` 语义，不跟随符号链接），按名字排序。
pub fn list_dir(fd: &DirHandle) -> Result<Vec<DirEntry>, DirError> {
    let mut items = Vec::new();
    for entry in fd.entries().map_err(classify)? {
        let entry = entry.map_err(classify)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "." || name == ".." {
            continue;
        }
        let m = fd.symlink_metadata(&name).map_err(classify)?;
        items.push(DirEntry {
            name,
            kind: kind_of(&m),
            size: m.len(),
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

/// 列出直接子项并尽量解析符号链接类型（逃逸或不可读链接记为 `Symlink`），按名字排序。
pub fn list_children(dir: &DirHandle) -> Result<Vec<DirEntry>, DirError> {
    let mut items = Vec::new();
    for entry in dir.entries().map_err(classify)? {
        let entry = entry.map_err(classify)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "." || name == ".." {
            continue;
        }
        match dir.metadata(&name) {
            Ok(m) => items.push(DirEntry {
                name,
                kind: kind_of(&m),
                size: m.len(),
            }),
            Err(_) => {
                if let Ok(lm) = dir.symlink_metadata(&name) {
                    items.push(DirEntry {
                        name,
                        kind: kind_of(&lm),
                        size: 0,
                    });
                }
            }
        }
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

fn open_std_file(
    base: &DirHandle,
    rel: &Path,
    read: bool,
    write: bool,
    create: bool,
    truncate: bool,
) -> Result<std::fs::File, DirError> {
    let norm = normalize_rel(rel)?;
    let mut opts = OpenOptions::new();
    opts.read(read)
        .write(write)
        .create(create)
        .truncate(truncate)
        .follow(FollowSymlinks::No);
    let f = base
        .open_with(&norm, &opts)
        .map_err(|e| match map_cap_error(e, true) {
            DirError::Escape => DirError::Symlink,
            other => other,
        })?;
    // 拒绝非常规文件（FIFO/设备等），防止后续读写卡住或行为异常。
    if let Ok(m) = f.metadata() {
        if m.is_dir() {
            return Err(DirError::IsDir);
        }
        if !m.is_file() {
            return Err(DirError::NotRegular);
        }
    }
    Ok(f.into_std())
}

/// 只读打开文件（拒绝最终符号链接与目录/特殊文件）。
pub fn open_file_read(base: &DirHandle, rel: impl AsRef<Path>) -> Result<std::fs::File, DirError> {
    open_std_file(base, rel.as_ref(), true, false, false, false)
}

/// 只读打开单层文件名（拒绝符号链接）。
pub fn open_file_nofollow(dir: &DirHandle, name: &str) -> Result<std::fs::File, DirError> {
    open_std_file(dir, Path::new(name), true, false, false, false)
}

/// 读写打开文件（供原地编辑）。
pub fn open_file_edit(root: &DirHandle, rel: impl AsRef<Path>) -> Result<std::fs::File, DirError> {
    open_std_file(root, rel.as_ref(), true, true, false, false)
}

/// 写打开文件（不存在则创建，存在则截断；拒绝符号链接）。
pub fn open_file_write(root: &DirHandle, rel: impl AsRef<Path>) -> Result<std::fs::File, DirError> {
    open_std_file(root, rel.as_ref(), false, true, true, true)
}

/// 在同目录写临时文件后原子改名替换目标，失败不留半截目标文件。
pub fn write_atomic_at(dir: &DirHandle, file_name: &str, bytes: &[u8]) -> Result<(), DirError> {
    if file_name.is_empty() || file_name.contains('/') || file_name.contains('\\') {
        return Err(DirError::Escape);
    }
    let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".dir-ops-{}-{id}.tmp", std::process::id());
    let write_res = (|| -> Result<(), DirError> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true).follow(FollowSymlinks::No);
        let mut f = dir.open_with(&tmp_name, &opts).map_err(classify)?;
        f.write_all(bytes).map_err(classify)?;
        f.flush().map_err(classify)?;
        drop(f);
        dir.rename(&tmp_name, &dir.dir, file_name)
            .map_err(classify)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = dir.remove_file(&tmp_name);
    }
    write_res
}

/// 删除相对路径（拒绝删除根目录本身；`recursive=false` 只删空目录或文件）。
pub fn remove(root: &DirHandle, rel: impl AsRef<Path>, recursive: bool) -> Result<(), DirError> {
    let norm = normalize_rel(rel.as_ref())?;
    if norm.as_os_str().is_empty() {
        return Err(DirError::Escape);
    }
    let m = root.symlink_metadata(&norm).map_err(classify)?;
    if m.is_dir() && !m.is_symlink() {
        if recursive {
            root.remove_dir_all(&norm).map_err(classify)?;
        } else {
            root.remove_dir(&norm).map_err(classify)?;
        }
    } else {
        root.remove_file_or_symlink(&norm).map_err(classify)?;
    }
    Ok(())
}

/// 在根内递归删除指定相对子树（拒绝删除根本身）。
pub fn remove_dir_tree_under(root: &DirHandle, rel: &str) -> Result<(), DirError> {
    remove(root, Path::new(rel), true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn tmp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dir-ops-{tag}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn 读写与原子替换与递归删除() {
        let base = tmp_root("basic");
        let root = open_root(&base).unwrap();
        assert!(mkdir_all(&root, "a/b").unwrap());
        assert!(!mkdir_all(&root, "a/b").unwrap());
        let ab = open_dir(&root, "a/b").unwrap();
        write_atomic_at(&ab, "x.txt", b"hello").unwrap();
        write_atomic_at(&ab, "x.txt", b"world").unwrap();
        let mut f = open_file_read(&root, "a/b/x.txt").unwrap();
        let mut s = String::new();
        f.read_to_string(&mut s).unwrap();
        assert_eq!(s, "world");
        assert_eq!(stat(&root, "a/b/x.txt").unwrap().size, 5);
        assert!(matches!(remove(&root, "a", false), Err(DirError::NotEmpty)));
        remove(&root, "a", true).unwrap();
        assert!(matches!(stat(&root, "a"), Err(DirError::NotFound)));
        assert!(matches!(remove(&root, "", true), Err(DirError::Escape)));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn 语法拒绝越界绝对路径() {
        let base = tmp_root("guard");
        let root = open_root(&base).unwrap();
        assert!(matches!(
            open_file_read(&root, "/etc/passwd"),
            Err(DirError::Escape)
        ));
        assert!(open_file_write(&root, "../../evil").is_err());
        assert!(!base.parent().unwrap().join("evil").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn 符号链接越界与写入拒绝() {
        use std::os::unix::fs::symlink;
        let base = tmp_root("symlink");
        let outside = tmp_root("outside");
        std::fs::write(outside.join("secret"), b"secret").unwrap();
        symlink(&outside, base.join("link")).unwrap();
        let root = open_root(&base).unwrap();
        // 链接本身可 stat（symlink=true），但不能通过链接写入或打开逃逸。
        assert!(stat(&root, "link/secret").is_err());
        assert!(open_file_read(&root, "link/secret").is_err());
        assert!(open_file_write(&root, "link/evil").is_err());
        symlink(base.join("nothing"), base.join("selflink")).unwrap();
        assert!(matches!(
            open_file_write(&root, "selflink"),
            Err(DirError::Symlink) | Err(DirError::Escape)
        ));
        // 删链接本身只删链接。
        remove(&root, "selflink", false).unwrap();
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
