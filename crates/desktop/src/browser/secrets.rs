//! 宿主密码库：`<数据目录>/browser/secrets.json`（0600，临时文件原子 rename）。
//!
//! 条目含 `id` / `label` / `origin` / `username` 与明文 `password`，仅宿主进程
//! 读写。所有对外列表接口都走 [`SecretEntry::public`]，绝不带 password。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 密码库错误。
#[derive(Debug, Error)]
#[error("{0}")]
pub struct SecretError(pub String);

/// 一条密码条目（内部含明文）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretEntry {
    /// 条目 id。
    pub id: String,
    /// 给人看的标签。
    pub label: String,
    /// 精确 origin（如 `https://example.com`）。
    pub origin: String,
    /// 用户名。
    pub username: String,
    /// 明文密码。只在宿主进程内部使用。
    pub password: String,
}

/// 对外展示用的条目（不含密码）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicSecret {
    /// 条目 id。
    pub id: String,
    /// 标签。
    pub label: String,
    /// 精确 origin。
    pub origin: String,
    /// 用户名。
    pub username: String,
}

impl SecretEntry {
    /// 投影成对外视图（绝不含明文）。
    pub fn public(&self) -> PublicSecret {
        PublicSecret {
            id: self.id.clone(),
            label: self.label.clone(),
            origin: self.origin.clone(),
            username: self.username.clone(),
        }
    }
}

/// 密码库：文件 + 内存副本。
pub struct SecretStore {
    path: PathBuf,
    entries: Mutex<Vec<SecretEntry>>,
}

impl std::fmt::Debug for SecretStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SecretStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl SecretStore {
    /// 打开密码库：文件不存在时为空，不主动创建文件。
    pub fn open(data_dir: &Path) -> Self {
        let dir = data_dir.join("browser");
        let path = dir.join("secrets.json");
        let entries = load(&path).unwrap_or_default();
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    /// 列出全部条目（不含密码）。
    pub fn list(&self) -> Vec<PublicSecret> {
        self.lock().iter().map(SecretEntry::public).collect()
    }

    /// 新增一条；空字段或非法 origin 报错。
    pub fn add(
        &self,
        label: &str,
        origin: &str,
        username: &str,
        password: &str,
    ) -> Result<PublicSecret, SecretError> {
        let label = label.trim();
        let origin = normalize_origin(origin)?;
        if label.is_empty() {
            return Err(SecretError("label 不能为空".into()));
        }
        if password.is_empty() {
            return Err(SecretError("password 不能为空".into()));
        }
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes)
            .map_err(|error| SecretError(format!("生成 id 失败：{error}")))?;
        let id = format!("sec_{}", hex::encode(bytes));
        let entry = SecretEntry {
            id,
            label: label.to_string(),
            origin,
            username: username.trim().to_string(),
            password: password.to_string(),
        };
        let public = entry.public();
        {
            let mut entries = self.lock();
            entries.push(entry);
            self.persist(&entries)?;
        }
        Ok(public)
    }

    /// 按 id 删除；找不到报错。
    pub fn remove(&self, id: &str) -> Result<(), SecretError> {
        let mut entries = self.lock();
        let before = entries.len();
        entries.retain(|entry| entry.id != id);
        if entries.len() == before {
            return Err(SecretError(format!("没有这个密码条目：{id}")));
        }
        self.persist(&entries)
    }

    /// 按 origin 精确匹配（完全相等，不做子域匹配）。
    pub fn match_origin(&self, origin: &str) -> Vec<SecretEntry> {
        self.lock()
            .iter()
            .filter(|entry| entry.origin == origin)
            .cloned()
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<SecretEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn persist(&self, entries: &[SecretEntry]) -> Result<(), SecretError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| SecretError(format!("创建密码库目录失败：{error}")))?;
            set_mode(parent, 0o700);
        }
        let text = serde_json::to_string_pretty(&serde_json::json!({ "entries": entries }))
            .map_err(|error| SecretError(format!("序列化密码库失败：{error}")))?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, text)
            .map_err(|error| SecretError(format!("写密码库失败：{error}")))?;
        set_mode(&tmp, 0o600);
        std::fs::rename(&tmp, &self.path)
            .map_err(|error| SecretError(format!("原子替换密码库失败：{error}")))?;
        Ok(())
    }
}

fn load(path: &Path) -> Result<Vec<SecretEntry>, SecretError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(SecretError(format!("读密码库失败：{error}"))),
    };
    #[derive(Deserialize)]
    struct File {
        #[serde(default)]
        entries: Vec<SecretEntry>,
    }
    let file: File = serde_json::from_str(&text)
        .map_err(|error| SecretError(format!("密码库格式错：{error}")))?;
    Ok(file.entries)
}

/// origin 归一化：只接受 `http://` / `https://` 开头的精确 origin（scheme://host[:port]）。
pub fn normalize_origin(raw: &str) -> Result<String, SecretError> {
    let parsed = url::Url::parse(raw.trim())
        .map_err(|error| SecretError(format!("origin 不合法：{error}")))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(SecretError("origin 只支持 http / https".into()));
    }
    if parsed.host_str().is_none() {
        return Err(SecretError("origin 缺少 host".into()));
    }
    Ok(parsed.origin().ascii_serialization())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}
