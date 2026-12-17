//! 技能库共用的数据结构：诊断、文件清单、技能记录与扫描结果。

use std::path::PathBuf;

use rmcp::model::SkillFrontmatter;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 诊断级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// 结构性问题，例如无法解析 frontmatter。
    Error,
    /// 规范偏离或非致命问题。
    Warning,
    /// 仅供排查的信息。
    #[default]
    Info,
}

impl Severity {
    /// 落库与输出用的字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
        }
    }

    /// 从数据库字符串还原。
    pub fn parse(value: &str) -> Self {
        match value {
            "error" => Self::Error,
            "warning" => Self::Warning,
            _ => Self::Info,
        }
    }
}

/// 一条诊断。规范违规只作为诊断返回，不阻断读取。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    /// 稳定的诊断码，便于程序判断。
    pub code: String,
    /// 级别。
    pub severity: Severity,
    /// 给人看的说明。
    pub message: String,
    /// 相关路径（根内相对路径或根路径）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 相关根别名。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}

impl Diagnostic {
    pub fn new(code: impl Into<String>, severity: Severity, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            severity,
            message: message.into(),
            path: None,
            root: None,
        }
    }

    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(code, Severity::Error, message)
    }

    pub fn warning(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(code, Severity::Warning, message)
    }

    pub fn info(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(code, Severity::Info, message)
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    pub fn with_root(mut self, root: impl Into<String>) -> Self {
        self.root = Some(root.into());
        self
    }
}

/// 技能目录下的一个普通文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFile {
    /// 相对技能目录的路径，使用 `/` 分隔。
    pub path: String,
    /// 字节数。
    pub size: u64,
    /// 修改时间（Unix 纪元起的纳秒）。
    pub mtime_ns: i64,
    /// `sha256:` 加 64 位小写十六进制。
    pub digest: String,
}

/// 技能目录下的一个目录（含技能目录自身，路径为空串）。
///
/// 只记 mtime，用于刷新判定：子目录内新增/删除/改名文件会改子目录 mtime，
/// 但不动技能根目录 mtime。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDir {
    /// 相对技能目录的路径，使用 `/` 分隔；空串表示技能目录自身。
    pub path: String,
    /// 修改时间（Unix 纪元起的纳秒）。
    pub mtime_ns: i64,
}

/// 一个已索引技能的完整记录。正文不存入数据库，读取时直接读磁盘。
#[derive(Debug, Clone)]
pub struct SkillRecord {
    pub id: i64,
    pub root_alias: String,
    pub root_index: usize,
    pub root_priority: usize,
    pub writable: bool,
    pub include_hidden: bool,
    pub dir_rel: String,
    pub dir_path: PathBuf,
    pub base_uri: String,
    pub uri: String,
    pub name: String,
    pub description: String,
    pub frontmatter: SkillFrontmatter,
    pub raw_frontmatter: Option<String>,
    pub digest: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub dir_mtime_ns: i64,
    pub nested: bool,
    pub disabled: bool,
    pub diagnostics: Vec<Diagnostic>,
    pub files: Vec<SkillFile>,
}

/// 扫描后写入数据库的根元数据。
#[derive(Debug, Clone)]
pub struct RootRow {
    pub alias: String,
    pub path: PathBuf,
    pub canonical_path: Option<PathBuf>,
    pub writable: bool,
    pub include_hidden: bool,
    pub root_index: usize,
    pub priority: usize,
    pub dir_mtime_ns: Option<i64>,
}

/// 一次扫描的汇总。
#[derive(Debug, Clone, Default)]
pub struct ScanSummary {
    /// 索引到的技能数（含嵌套技能）。
    pub skill_count: usize,
    /// 扫描产生的全局诊断。
    pub diagnostics: Vec<Diagnostic>,
}

/// 工具失败的结构化错误，输出到 `CallToolResult::error`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct ToolError {
    /// 稳定的错误码。
    pub code: String,
    /// 给调用方的说明。
    pub message: String,
    /// 可选细节（候选列表、摘要等）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ToolError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// 工具错误返回的 JSON：`{ "error": { "code", "message", "details"? } }`。
    pub fn to_json(&self) -> Value {
        let mut error = serde_json::Map::new();
        error.insert("code".into(), Value::String(self.code.clone()));
        error.insert("message".into(), Value::String(self.message.clone()));
        if let Some(details) = &self.details {
            error.insert("details".into(), details.clone());
        }
        let mut wrapper = serde_json::Map::new();
        wrapper.insert("error".into(), Value::Object(error));
        Value::Object(wrapper)
    }
}

impl From<std::io::Error> for ToolError {
    fn from(error: std::io::Error) -> Self {
        Self::new("io_error", error.to_string())
    }
}

impl From<tokio_rusqlite::Error> for ToolError {
    fn from(error: tokio_rusqlite::Error) -> Self {
        Self::new("db_error", error.to_string())
    }
}

impl From<rusqlite::Error> for ToolError {
    fn from(error: rusqlite::Error) -> Self {
        Self::new("db_error", error.to_string())
    }
}

impl From<serde_json::Error> for ToolError {
    fn from(error: serde_json::Error) -> Self {
        Self::new("json_error", error.to_string())
    }
}
