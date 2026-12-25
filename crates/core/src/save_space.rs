//! 统一文件寻址规则（`local/` 与 `sandbox/<沙箱名>/`）与权限开关。
//!
//! `SaveSpace` 只是一套**寻址规则**，不是一块实际存在的磁盘空间：它负责解析
//! `local/<相对路径>`（指向宿主工作目录 `local_root`）与 `sandbox/<沙箱名>/<相对路径>`
//! （指向目标沙箱的默认工作目录下的相对路径，由注入的 [`SandboxWriter`] 执行写入）。
//! 它不保存也不创建任何「沙箱宿主目录」，沙箱内没有对应的宿主路径。

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::dir_ops;

/// 映射到宿主本机工作目录的前缀。
pub const LOCAL_PREFIX: &str = "local/";
/// 映射到指定沙箱工作目录的前缀（形如 `sandbox/<沙箱名>/...`）。
pub const SANDBOX_PREFIX: &str = "sandbox/";
/// 沙箱名最大长度（与 `boxes::tenant::MAX_TENANT_LEN` 保持一致；core 不依赖 boxes）。
pub const MAX_TENANT_LEN: usize = 64;

/// 沙箱名合法性校验。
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

/// 解析后的寻址目标（`rel` 为对应空间根下的相对路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveTarget {
    /// 宿主本机工作目录下的相对路径。
    Local { rel: PathBuf },
    /// 目标沙箱默认工作目录下的相对路径。
    Sandbox { tenant: String, rel: PathBuf },
}

impl SaveTarget {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Local { .. } => "local",
            Self::Sandbox { .. } => "sandbox",
        }
    }

    pub fn tenant(&self) -> Option<&str> {
        match self {
            Self::Local { .. } => None,
            Self::Sandbox { tenant, .. } => Some(tenant.as_str()),
        }
    }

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
    /// 统一寻址命名空间中的逻辑路径（如 `sandbox/alice/out/a.png`）。
    pub logical_path: String,
    /// `local` 或 `sandbox`。
    pub target: &'static str,
    /// 沙箱名（仅沙箱目标）。
    pub tenant: Option<String>,
    /// 目标内实际路径（本机目标为宿主绝对路径字符串；沙箱目标为目标内的真实路径）。
    pub target_path: Option<String>,
    /// 字节数。
    pub size: usize,
}

/// 沙箱写入器：由 boxes 实现并通过连接器写进目标沙箱文件系统。
#[async_trait::async_trait]
pub trait SandboxWriter: Send + Sync {
    /// 把字节写入 `name` 沙箱默认工作目录下的 `rel` 路径（`rel` 已做寻址校验），返回目标内实际路径。
    async fn write_sandbox_file(
        &self,
        name: &str,
        rel: &Path,
        bytes: &[u8],
    ) -> Result<String, String>;
}

struct SaveSpaceInner {
    local_root: PathBuf,
    allow_local: bool,
    allow_sandbox: bool,
    sandbox_writer: Option<Arc<dyn SandboxWriter>>,
}

/// 统一文件寻址规则与权限开关。
#[derive(Clone)]
pub struct SaveSpace {
    inner: Arc<SaveSpaceInner>,
}

impl std::fmt::Debug for SaveSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveSpace")
            .field("local_root", &self.inner.local_root)
            .field("allow_local", &self.inner.allow_local)
            .field("allow_sandbox", &self.inner.allow_sandbox)
            .finish()
    }
}

impl SaveSpace {
    /// 新建寻址规则（默认允许 local 与 sandbox，沙箱写入器随后用 `with_sandbox_writer` 注入）。
    pub fn new(local_root: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(SaveSpaceInner {
                local_root: local_root.into(),
                allow_local: true,
                allow_sandbox: true,
                sandbox_writer: None,
            }),
        }
    }

    /// 设置权限开关。
    pub fn with_permissions(self, allow_local: bool, allow_sandbox: bool) -> Self {
        Self {
            inner: Arc::new(SaveSpaceInner {
                local_root: self.inner.local_root.clone(),
                allow_local,
                allow_sandbox,
                sandbox_writer: self.inner.sandbox_writer.clone(),
            }),
        }
    }

    /// 注入沙箱写入器（宿主生产环境必须注入）。
    pub fn with_sandbox_writer(mut self, writer: Arc<dyn SandboxWriter>) -> Self {
        self.inner = Arc::new(SaveSpaceInner {
            local_root: self.inner.local_root.clone(),
            allow_local: self.inner.allow_local,
            allow_sandbox: self.inner.allow_sandbox,
            sandbox_writer: Some(writer),
        });
        self
    }

    /// 本机工作目录根。
    pub fn local_root(&self) -> PathBuf {
        self.inner.local_root.clone()
    }

    /// 是否允许写宿主本机工作目录。
    pub fn allow_local(&self) -> bool {
        self.inner.allow_local
    }

    /// 是否允许写沙箱目录。
    pub fn allow_sandbox(&self) -> bool {
        self.inner.allow_sandbox
    }

    pub fn resolve_file(&self, path: &str) -> Result<ResolvedFile, String> {
        let target = parse_target(path, false)?;
        self.check_permission(&target)?;
        Ok(ResolvedFile {
            inner: Arc::clone(&self.inner),
            target,
        })
    }

    pub fn resolve_dir(&self, path: &str) -> Result<ResolvedDir, String> {
        let target = parse_target(path, true)?;
        self.check_permission(&target)?;
        Ok(ResolvedDir {
            inner: Arc::clone(&self.inner),
            target,
        })
    }

    pub async fn write_file(&self, path: &str, bytes: &[u8]) -> Result<SavedFile, String> {
        self.resolve_file(path)?.write(bytes).await
    }

    fn check_permission(&self, target: &SaveTarget) -> Result<(), String> {
        match target {
            SaveTarget::Local { .. } if !self.inner.allow_local => {
                Err("当前权限不允许写入宿主工作目录（local/）".to_string())
            }
            SaveTarget::Sandbox { .. } if !self.inner.allow_sandbox => {
                Err("当前权限不允许写入沙箱目录（sandbox/）".to_string())
            }
            _ => Ok(()),
        }
    }
}

/// 已通过权限检查的文件寻址结果。
pub struct ResolvedFile {
    inner: Arc<SaveSpaceInner>,
    target: SaveTarget,
}

impl ResolvedFile {
    pub fn logical_path(&self) -> String {
        self.target.logical_path()
    }

    pub async fn write(&self, bytes: &[u8]) -> Result<SavedFile, String> {
        write_target(&self.inner, &self.target, None, bytes).await
    }
}

/// 已通过权限检查的目录寻址结果。
pub struct ResolvedDir {
    inner: Arc<SaveSpaceInner>,
    target: SaveTarget,
}

impl ResolvedDir {
    pub fn kind(&self) -> &'static str {
        self.target.kind()
    }

    pub fn tenant(&self) -> Option<&str> {
        self.target.tenant()
    }

    pub async fn write_file(&self, file_name: &str, bytes: &[u8]) -> Result<SavedFile, String> {
        let name = pure_file_name(file_name)?;
        write_target(&self.inner, &self.target, Some(name), bytes).await
    }
}

async fn write_target(
    inner: &Arc<SaveSpaceInner>,
    base_target: &SaveTarget,
    file_name: Option<String>,
    bytes: &[u8],
) -> Result<SavedFile, String> {
    let target = match (base_target, file_name) {
        (SaveTarget::Local { rel }, Some(name)) => SaveTarget::Local {
            rel: rel.join(name),
        },
        (SaveTarget::Sandbox { tenant, rel }, Some(name)) => SaveTarget::Sandbox {
            tenant: tenant.clone(),
            rel: rel.join(name),
        },
        (other, None) => other.clone(),
    };
    match &target {
        SaveTarget::Local { rel } => {
            let root = inner.local_root.clone();
            let rel_owned = rel.clone();
            let target_clone = target.clone();
            let bytes_owned = bytes.to_vec();
            let path_str = tokio::task::spawn_blocking(move || -> Result<String, String> {
                if !root.exists() {
                    std::fs::create_dir_all(&root)
                        .map_err(|e| format!("创建宿主工作目录失败：{e}"))?;
                }
                let root_dir =
                    dir_ops::open_root(&root).map_err(|e| format!("打开宿主工作目录失败：{e}"))?;
                if let Some(parent) = rel_owned.parent().filter(|p| !p.as_os_str().is_empty()) {
                    dir_ops::mkdir_all(&root_dir, parent)
                        .map_err(|e| format!("创建子目录失败：{e}"))?;
                    let pdir = dir_ops::open_dir(&root_dir, parent)
                        .map_err(|e| format!("打开父目录失败：{e}"))?;
                    let name = rel_owned.file_name().unwrap().to_string_lossy();
                    dir_ops::write_atomic_at(&pdir, &name, &bytes_owned)
                        .map_err(|e| format!("写入失败（路径越界或含符号链接会被拒绝）：{e}"))?;
                } else {
                    let name = rel_owned.file_name().unwrap().to_string_lossy();
                    dir_ops::write_atomic_at(&root_dir, &name, &bytes_owned)
                        .map_err(|e| format!("写入失败（路径越界或含符号链接会被拒绝）：{e}"))?;
                }
                Ok(root.join(&rel_owned).to_string_lossy().into_owned())
            })
            .await
            .map_err(|e| format!("写入任务异常：{e}"))??;
            Ok(SavedFile {
                logical_path: target_clone.logical_path(),
                target: "local",
                tenant: None,
                target_path: Some(path_str),
                size: bytes.len(),
            })
        }
        SaveTarget::Sandbox { tenant, rel } => {
            let writer = inner.sandbox_writer.as_ref().ok_or_else(|| {
                "未配置沙箱写入器（SaveSpace 只是寻址规则，需由 boxes 提供写入能力）".to_string()
            })?;
            let target_path = writer.write_sandbox_file(tenant, rel, bytes).await?;
            Ok(SavedFile {
                logical_path: target.logical_path(),
                target: "sandbox",
                tenant: Some(tenant.clone()),
                target_path: Some(target_path),
                size: bytes.len(),
            })
        }
    }
}

fn parse_target(raw: &str, allow_root_dir: bool) -> Result<SaveTarget, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("路径不能为空".to_string());
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') || trimmed.contains('\\') {
        return Err(format!(
            "只接受 `local/<路径>` 或 `sandbox/<沙箱名>/<路径>` 形式的相对路径（实得 `{raw}`）"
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
        let (tenant, after) = rest.split_once('/').unwrap_or((rest, ""));
        validate_tenant_name(tenant).map_err(|e| format!("非法沙箱名 `{tenant}`：{e}"))?;
        (false, after, Some(tenant.to_string()))
    } else {
        return Err(format!(
            "路径缺少统一寻址前缀：宿主工作目录用 `local/<路径>`，沙箱工作目录用 `sandbox/<沙箱名>/<路径>`（实得 `{raw}`）"
        ));
    };

    let rel = PathBuf::from(rel_str);
    let rel = strip_curdir(&rel)?;
    if rel.as_os_str().is_empty() && !allow_root_dir {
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

fn join_logical(prefix: &str, rel: &Path) -> String {
    if rel.as_os_str().is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}/{}", rel.to_string_lossy())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MemWriter {
        seen: std::sync::Mutex<Vec<(String, PathBuf, Vec<u8>)>>,
    }

    #[async_trait::async_trait]
    impl SandboxWriter for MemWriter {
        async fn write_sandbox_file(
            &self,
            name: &str,
            rel: &Path,
            bytes: &[u8],
        ) -> Result<String, String> {
            self.seen
                .lock()
                .unwrap()
                .push((name.to_string(), rel.to_path_buf(), bytes.to_vec()));
            Ok(format!("/target/work/{}/{}", name, rel.display()))
        }
    }

    #[tokio::test]
    async fn 沙箱写入走_writer_不创建宿主沙箱目录() {
        let base = std::env::temp_dir().join(format!("save-space-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let writer = Arc::new(MemWriter {
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let space = SaveSpace::new(base.join("local")).with_sandbox_writer(writer.clone());
        let f = space
            .write_file("sandbox/alice/out/b.txt", b"hi")
            .await
            .unwrap();
        assert_eq!(f.logical_path, "sandbox/alice/out/b.txt");
        assert!(f.target_path.is_some());
        assert!(!base.join("workspaces").exists());
        assert_eq!(writer.seen.lock().unwrap().len(), 1);

        let local = space.write_file("local/a/c.txt", b"loc").await.unwrap();
        assert_eq!(std::fs::read(base.join("local/a/c.txt")).unwrap(), b"loc");
        assert_eq!(local.target, "local");

        let space2 = space.with_permissions(true, false);
        assert!(
            space2
                .write_file("sandbox/alice/x.txt", b"x")
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn 路径解析拒绝越界与前缀缺失() {
        let space = SaveSpace::new("/tmp");
        for bad in [
            "",
            "a.png",
            "/etc/passwd",
            "sandbox/../../x",
            "sandbox/bad name/x",
        ] {
            assert!(space.resolve_file(bad).is_err(), "应拒绝 {bad}");
        }
        assert!(space.resolve_dir("sandbox/alice").is_ok());
        assert!(space.resolve_dir("sandbox/alice/../bob").is_err());
    }
}
