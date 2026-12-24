//! 统一文件保存目录空间命名法（宿主与任意沙箱共用一套路径表达）。
//!
//! 命名空间只有两类前缀，所有保存工具共用本模块解析与写入：
//! - `local/<相对路径>`：宿主本机工作目录下的 `<相对路径>`；
//! - `sandbox/<沙箱名>/<相对路径>`：名为 `<沙箱名>` 的沙箱容器 `/workspace` 下的 `<相对路径>`。
//!
//! 宿主侧根目录：
//! - `local/` 映射 [`SaveSpace::local_root`]；
//! - `sandbox/<沙箱名>/` 映射 [`SaveSpace::sandbox_workspaces_root`]/<沙箱名>
//!   （即沙箱容器 `/workspace` 的 bind 挂载目录；宿主直接写这里，沙箱断网也不受影响）。
//!
//! 权限：[`SaveSpace`] 带 `allow_local` 与 `allow_sandbox` 开关；权限关闭时对应前缀一律拒绝。
//! 文件安全：落盘统一走 [`crate::safe_fs`]（目录 FD + `openat2` 的 `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`），
//! 拒绝 `..`、绝对路径越界与符号链接逃逸，保证不会跨出目标工作目录或跨租户串写。

use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// 映射到宿主本机工作目录的前缀。
pub const LOCAL_PREFIX: &str = "local/";
/// 映射到指定沙箱 `/workspace` 的前缀（形如 `sandbox/<沙箱名>/...`）。
pub const SANDBOX_PREFIX: &str = "sandbox/";
/// 沙箱名最大长度（与 `boxes::tenant::MAX_TENANT_LEN` 保持一致；core 不依赖 boxes）。
pub const MAX_TENANT_LEN: usize = 64;

/// 沙箱名合法性校验：与 `boxes::tenant::validate_tenant` 同一规则。
pub fn validate_tenant_name(value: &str) -> Result<(), String> {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return Err("沙箱名不能为空".to_string());
    };
    if value.chars().count() > MAX_TENANT_LEN {
        return Err(format!("沙箱名过长：最多 {MAX_TENANT_LEN} 个字符"));
    }
    if !first.is_ascii_alphanumeric() {
        return Err(
            "沙箱名必须以 ASCII 字母或数字开头，只能含字母、数字、下划线和连字符".to_string(),
        );
    }
    if let Some(bad) = chars.find(|c| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '-')) {
        return Err(format!("沙箱名含非法字符 `{bad}`"));
    }
    Ok(())
}

/// 解析后的保存目标（`rel` 为对应空间根下的相对路径；目录语义下可为空表示根目录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveTarget {
    /// 宿主本机工作目录下的相对路径。
    Local { rel: PathBuf },
    /// 指定沙箱 `/workspace` 下的相对路径。
    Sandbox { tenant: String, rel: PathBuf },
}

impl SaveTarget {
    /// 目标空间类别：`"local"` 或 `"sandbox"`。
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Local { .. } => "local",
            Self::Sandbox { .. } => "sandbox",
        }
    }

    /// 目标沙箱名（仅 `sandbox` 目标有）。
    pub fn tenant(&self) -> Option<&str> {
        match self {
            Self::Local { .. } => None,
            Self::Sandbox { tenant, .. } => Some(tenant.as_str()),
        }
    }

    /// 规范化后的逻辑路径。
    pub fn logical_path(&self) -> String {
        match self {
            Self::Local { rel } => join_logical("local", rel),
            Self::Sandbox { tenant, rel } => join_logical(&format!("sandbox/{tenant}"), rel),
        }
    }
}

/// 一次保存的结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedFile {
    /// 拉平命名空间中的规范路径。
    pub logical_path: String,
    /// `local` 或 `sandbox`。
    pub target: &'static str,
    /// 沙箱名（仅沙箱目标）。
    pub tenant: Option<String>,
    /// 宿主侧实际落盘路径。
    pub host_path: PathBuf,
    /// 字节数。
    pub size: usize,
}

/// 已通过权限检查、可直接落盘的目录位置。
#[derive(Debug, Clone)]
pub struct ResolvedDir {
    target: SaveTarget,
    root: PathBuf,
}

impl ResolvedDir {
    /// 目标类别：`local` 或 `sandbox`。
    pub fn kind(&self) -> &'static str {
        self.target.kind()
    }

    /// 目标沙箱名（仅沙箱目标）。
    pub fn tenant(&self) -> Option<&str> {
        self.target.tenant()
    }

    /// 把该位置当目录，以 `file_name`（纯文件名，不能带路径分隔或 `..`）保存字节。
    pub fn write_file(&self, file_name: &str, bytes: &[u8]) -> Result<SavedFile, String> {
        let name = pure_file_name(file_name)?;
        let mut rel = match &self.target {
            SaveTarget::Local { rel } | SaveTarget::Sandbox { rel, .. } => rel.clone(),
        };
        rel.push(&name);
        let target = self.target.with_rel(rel.clone());
        write_under_root(&self.root, &rel, target, bytes)
    }
}

/// 纯文件名检查：拒绝路径分隔、`.`、`..`、控制字符与空串。
pub fn pure_file_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err(format!("无效的文件名：{raw}"));
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.chars().any(char::is_control) {
        return Err(format!("文件名不能包含路径分隔符或控制字符：{raw}"));
    }
    Ok(trimmed.to_string())
}

/// 统一文件目录空间配置与权限。
#[derive(Debug, Clone)]
pub struct SaveSpace {
    /// 宿主本机工作目录根（`local/` 前缀映射到这里）。
    pub local_root: PathBuf,
    /// 宿主侧沙箱 workspace 根目录（其下 `<沙箱名>/` 对应各沙箱容器的 `/workspace`）。
    pub sandbox_workspaces_root: PathBuf,
    /// 权限开关：是否允许写入宿主本机工作目录。
    pub allow_local: bool,
    /// 权限开关：是否允许写入沙箱目录。
    pub allow_sandbox: bool,
}

impl SaveSpace {
    /// 新建目录空间（默认两个目标权限都放开，具体工具再叠自身策略/审批）。
    pub fn new(
        local_root: impl Into<PathBuf>,
        sandbox_workspaces_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            local_root: local_root.into(),
            sandbox_workspaces_root: sandbox_workspaces_root.into(),
            allow_local: true,
            allow_sandbox: true,
        }
    }

    /// 设置权限开关（宿主写权限、沙箱写权限）。
    pub fn with_permissions(mut self, allow_local: bool, allow_sandbox: bool) -> Self {
        self.allow_local = allow_local;
        self.allow_sandbox = allow_sandbox;
        self
    }

    /// 解析文件保存路径（必须指向具体文件），并做权限检查。
    pub fn resolve_file(&self, path: &str) -> Result<ResolvedFile, String> {
        let target = parse_target(path, false)?;
        self.check_permission(&target)?;
        Ok(ResolvedFile {
            root: self.host_root_for(&target),
            target,
        })
    }

    /// 解析目录保存路径（可为 `local/<目录>`、`sandbox/<沙箱名>/<目录>` 或空间根 `local`/`sandbox/<沙箱名>`），并做权限检查。
    pub fn resolve_dir(&self, path: &str) -> Result<ResolvedDir, String> {
        let target = parse_target(path, true)?;
        self.check_permission(&target)?;
        Ok(ResolvedDir {
            root: self.host_root_for(&target),
            target,
        })
    }

    /// 一步解析并写入文件字节。
    pub fn write_file(&self, path: &str, bytes: &[u8]) -> Result<SavedFile, String> {
        self.resolve_file(path)?.write(bytes)
    }

    fn host_root_for(&self, target: &SaveTarget) -> PathBuf {
        match target {
            SaveTarget::Local { .. } => self.local_root.clone(),
            SaveTarget::Sandbox { tenant, .. } => self.sandbox_workspaces_root.join(tenant),
        }
    }

    fn check_permission(&self, target: &SaveTarget) -> Result<(), String> {
        match target {
            SaveTarget::Local { .. } if !self.allow_local => {
                Err("当前权限不允许写入宿主工作目录（local/）".to_string())
            }
            SaveTarget::Sandbox { .. } if !self.allow_sandbox => {
                Err("当前权限不允许写入沙箱目录（sandbox/）".to_string())
            }
            _ => Ok(()),
        }
    }
}

/// 已通过权限检查的文件落盘位置。
#[derive(Debug, Clone)]
pub struct ResolvedFile {
    target: SaveTarget,
    root: PathBuf,
}

impl ResolvedFile {
    /// 写入字节并返回摘要。
    pub fn write(&self, bytes: &[u8]) -> Result<SavedFile, String> {
        write_under_root(&self.root, self.rel(), self.target.clone(), bytes)
    }

    fn rel(&self) -> &Path {
        match &self.target {
            SaveTarget::Local { rel } | SaveTarget::Sandbox { rel, .. } => rel,
        }
    }
}

impl SaveTarget {
    fn with_rel(&self, rel: PathBuf) -> Self {
        match self {
            Self::Local { .. } => Self::Local { rel },
            Self::Sandbox { tenant, .. } => Self::Sandbox {
                tenant: tenant.clone(),
                rel,
            },
        }
    }
}

/// 解析统一路径：`must_be_file` 为真时要求 `rel` 指向具体文件而非目录/根。
fn parse_target(raw: &str, allow_root_dir: bool) -> Result<SaveTarget, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("路径不能为空".to_string());
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') || trimmed.contains('\\') {
        return Err(format!(
            "只接受 `local/...` 或 `sandbox/<沙箱名>/...` 形式的相对路径（实得 `{raw}`）"
        ));
    }
    if trimmed.contains(':') {
        return Err(format!("路径不支持盘符或冒号：{raw}"));
    }
    let (is_local, rel_str, tenant_opt) = if trimmed == "local" {
        (true, "", None)
    } else if let Some(rest) = trimmed.strip_prefix(LOCAL_PREFIX) {
        (true, rest, None)
    } else if let Some(rest) = trimmed.strip_prefix(SANDBOX_PREFIX) {
        // 第一段是沙箱名，后面才是容器 /workspace 内的相对路径。
        let (tenant, after) = rest.split_once('/').unwrap_or((rest, ""));
        validate_tenant_name(tenant).map_err(|e| format!("非法沙箱名 `{tenant}`：{e}"))?;
        (false, after, Some(tenant.to_string()))
    } else {
        return Err(format!(
            "路径缺少统一空间前缀：宿主工作目录用 `local/<路径>`，沙箱 /workspace 用 `sandbox/<沙箱名>/<路径>`（实得 `{raw}`）"
        ));
    };

    let rel = PathBuf::from(rel_str);
    let rel = strip_curdir(&rel)?;
    let is_empty = rel.as_os_str().is_empty();
    if is_empty && !allow_root_dir {
        return Err(format!("路径必须包含具体文件名：{raw}"));
    }
    if !allow_root_dir && (raw.ends_with('/') || raw.ends_with("/.")) {
        return Err(format!("路径必须指向具体文件而不是目录：{raw}"));
    }
    Ok(if is_local {
        SaveTarget::Local { rel }
    } else {
        SaveTarget::Sandbox {
            tenant: tenant_opt.unwrap_or_default(),
            rel,
        }
    })
}

fn strip_curdir(rel: &Path) -> Result<PathBuf, String> {
    let mut out = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(s) => out.push(s),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("路径包含不允许的越界段：`{}`", rel.display()));
            }
        }
    }
    Ok(out)
}

fn join_logical(prefix: &str, rel: &Path) -> String {
    if rel.as_os_str().is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}/{}", rel.to_string_lossy())
    }
}

fn write_under_root(
    root: &Path,
    rel: &Path,
    target: SaveTarget,
    bytes: &[u8],
) -> Result<SavedFile, String> {
    std::fs::create_dir_all(root).map_err(|error| format!("创建目标目录失败：{error}"))?;
    let root_fd =
        crate::safe_fs::open_root(root).map_err(|error| format!("打开目标目录失败：{error}"))?;
    if let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) {
        crate::safe_fs::mkdir_all(&root_fd, parent)
            .map_err(|error| format!("创建子目录失败：{error}"))?;
    }
    let mut file = crate::safe_fs::open_file_write(&root_fd, rel)
        .map_err(|error| format!("写入失败（路径越界或含符号链接会被拒绝）：{error}"))?;
    file.write_all(bytes)
        .map_err(|error| format!("写入文件内容失败：{error}"))?;
    file.flush()
        .map_err(|error| format!("刷新文件失败：{error}"))?;
    let tenant = target.tenant().map(str::to_string);
    let kind = target.kind();
    Ok(SavedFile {
        logical_path: target.logical_path(),
        target: kind,
        tenant,
        host_path: root.join(rel),
        size: bytes.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "iris-save-space-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn maps_local_and_any_named_sandbox() {
        let base = temp_dir("map");
        let space = SaveSpace::new(base.join("local"), base.join("boxes/workspaces"));
        let f1 = space.write_file("local/pics/a.png", b"12345").unwrap();
        assert_eq!(f1.target, "local");
        assert_eq!(f1.logical_path, "local/pics/a.png");
        assert_eq!(
            std::fs::read(base.join("local/pics/a.png")).unwrap(),
            b"12345"
        );

        // 任意沙箱（不止 default）
        for tenant in ["default", "alice", "team-sbx2"] {
            let logical = format!("sandbox/{tenant}/out/b.txt");
            let f = space.write_file(&logical, b"hi sandbox").unwrap();
            assert_eq!(f.tenant.as_deref(), Some(tenant));
            // 容器内对应 /workspace/out/b.txt
            let expected = base.join(format!("boxes/workspaces/{tenant}/out/b.txt"));
            assert_eq!(std::fs::read(&expected).unwrap(), b"hi sandbox");
        }
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn rejects_escape_and_invalid_names() {
        let base = temp_dir("guard");
        let space = SaveSpace::new(base.join("local"), base.join("boxes/workspaces"));
        for bad in [
            "",
            "a.png",
            "/etc/passwd",
            "local/",
            "sandbox/",
            "sandbox/../../etc/passwd",
            "local/../escape.png",
            "sandbox/bad tenant/x.png",
            "sandbox/.hidden/x.png",
            "sandbox/default/../../other_tenant/x.png",
            "local/C:/x",
        ] {
            assert!(space.write_file(bad, b"x").is_err(), "必须拒绝：{bad}");
        }
        // 目录解析器允许空间根，但不允许 `..`
        assert!(space.resolve_dir("local").is_ok());
        assert!(space.resolve_dir("sandbox/default").is_ok());
        assert!(space.resolve_dir("local/../other").is_err());
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn permission_switches_block_each_target() {
        let base = temp_dir("perm");
        let space = SaveSpace::new(base.join("local"), base.join("boxes/workspaces"))
            .with_permissions(false, true);
        assert!(space.write_file("local/a.txt", b"x").is_err());
        assert!(space.write_file("sandbox/default/a.txt", b"x").is_ok());
        let space2 = SaveSpace::new(base.join("local"), base.join("boxes/workspaces"))
            .with_permissions(true, false);
        assert!(space2.write_file("local/a.txt", b"x").is_ok());
        assert!(space2.write_file("sandbox/default/a.txt", b"x").is_err());
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn rejects_symlink_escape() {
        let base = temp_dir("symlink");
        let local = base.join("local");
        let outside = base.join("outside");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, local.join("link")).unwrap();
        let space = SaveSpace::new(&local, base.join("boxes/workspaces"));
        assert!(space.write_file("local/link/evil.png", b"bad").is_err());
        std::fs::write(outside.join("target.png"), b"orig").unwrap();
        symlink(outside.join("target.png"), local.join("pass.png")).unwrap();
        assert!(space.write_file("local/pass.png", b"bad").is_err());
        assert_eq!(std::fs::read(outside.join("target.png")).unwrap(), b"orig");
        assert!(!outside.join("evil.png").exists());
        std::fs::remove_dir_all(base).ok();
    }
}
