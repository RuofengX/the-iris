//! 兼容性工具面：所有只接工具的 MCP 客户端（例如当前 irish）都能用。
//!
//! 工具按端点分成三个工具面（[`ToolSurface`]）：读端点只注册读工具；
//! 写端点额外注册创建/改写工具；`skill_delete` 只在 dangerous 端点注册。
//! 参数结构体与 `JsonSchema` 在这里定义，工具定义与路由由 `daemon::mcp` 里的
//! rmcp 宏生成；工具失败返回结构化错误 JSON，不抛 JSON-RPC 协议错误。

use base64::Engine as _;
use rmcp::model::{JsonObject, SKILL_MD};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::library::{
    CreateSkillArgs, DeleteSkillArgs, Library, WriteFileArgs, WriteSkillArgs, decode_base64_content,
};
use crate::model::ToolError;
use crate::uri;

/// 工具名常量。
pub const TOOL_SKILLS_LIST: &str = "skills_list";
pub const TOOL_SKILL_LOAD: &str = "skill_load";
pub const TOOL_SKILL_READ: &str = "skill_read";
pub const TOOL_SKILL_VALIDATE: &str = "skill_validate";
pub const TOOL_SKILL_CREATE: &str = "skill_create";
pub const TOOL_SKILL_WRITE: &str = "skill_write";
pub const TOOL_SKILL_WRITE_FILE: &str = "skill_write_file";
pub const TOOL_SKILL_DELETE: &str = "skill_delete";

/// 工具面：一个 MCP 端点注册并允许哪些工具。
///
/// 读/写/dangerous 三个端点的工具面：写工具只在写端点，`skill_delete` 只在
/// dangerous 端点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolSurface {
    /// 只读：`skills_list`/`skill_load`/`skill_read`/`skill_validate`。
    Read,
    /// 读写：只读工具加 `skill_create`/`skill_write`/`skill_write_file`，不含 `skill_delete`。
    Write,
    /// 全部：读写工具加 `skill_delete`。
    Dangerous,
}

impl ToolSurface {
    /// 工具名是否属于这个工具面。
    pub fn allows(self, name: &str) -> bool {
        match name {
            TOOL_SKILLS_LIST | TOOL_SKILL_LOAD | TOOL_SKILL_READ | TOOL_SKILL_VALIDATE => true,
            TOOL_SKILL_CREATE | TOOL_SKILL_WRITE | TOOL_SKILL_WRITE_FILE => {
                matches!(self, Self::Write | Self::Dangerous)
            }
            TOOL_SKILL_DELETE => self == Self::Dangerous,
            _ => false,
        }
    }
}

/// `skills_list` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SkillsListParams {
    /// 在 name/description 中做不区分大小写的子串匹配
    #[serde(default)]
    pub query: Option<String>,
    /// 根别名（例如 agents、claude、pi、codex）
    #[serde(default)]
    pub source: Option<String>,
    /// 是否列出嵌套子技能，默认取配置 include_nested（默认 false）
    #[serde(default)]
    pub nested: Option<bool>,
}

/// `skill_load` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SkillLoadParams {
    /// 技能的 SKILL.md URI，例如 skill://agents/archify/SKILL.md
    #[serde(default)]
    pub uri: Option<String>,
    /// 技能名（唯一时可用）
    #[serde(default)]
    pub name: Option<String>,
}

/// `skill_read` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SkillReadParams {
    /// 技能的 URI（SKILL.md 或根 URI 均可）
    pub uri: String,
    /// 相对技能目录的路径，例如 references/guide.md
    pub path: String,
}

/// `skill_validate` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SkillValidateParams {
    /// 技能的 SKILL.md URI
    #[serde(default)]
    pub uri: Option<String>,
    /// 技能名（唯一时可用）
    #[serde(default)]
    pub name: Option<String>,
}

/// `skill_create` 参数；其余顶层字段作为额外 frontmatter 字段保留。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SkillCreateParams {
    /// 技能名，同时是目录名
    pub name: String,
    /// 技能描述
    pub description: String,
    /// Markdown 正文，默认空
    #[serde(default)]
    pub body: Option<String>,
    /// 可写根别名，默认第一个可写根
    #[serde(default)]
    pub source: Option<String>,
    /// 额外 frontmatter 字段（不能含 name/description）
    #[serde(default)]
    pub frontmatter: Option<Map<String, Value>>,
    /// 其余顶层参数也作为额外 frontmatter 字段
    #[serde(flatten)]
    pub extras: JsonObject,
}

/// `skill_write` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SkillWriteParams {
    /// 技能的 SKILL.md URI
    #[serde(default)]
    pub uri: Option<String>,
    /// 技能名（唯一时可用）
    #[serde(default)]
    pub name: Option<String>,
    /// 完整 SKILL.md 文本（替换）
    #[serde(default)]
    pub content: Option<String>,
    /// 只替换正文，保留原 frontmatter 文本
    #[serde(default)]
    pub body: Option<String>,
    /// 顶层 frontmatter 字段补丁；null 删除
    #[serde(default)]
    pub frontmatter_patch: Option<Map<String, Value>>,
    /// 当前 SKILL.md 的 sha256: 摘要
    pub expected_digest: String,
}

/// `skill_write_file` 的内容编码。
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileEncoding {
    /// UTF-8 文本。
    #[default]
    Utf8,
    /// base64 编码的二进制。
    Base64,
}

/// `skill_write_file` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SkillWriteFileParams {
    /// 技能的 SKILL.md URI
    #[serde(default)]
    pub uri: Option<String>,
    /// 技能名（唯一时可用）
    #[serde(default)]
    pub name: Option<String>,
    /// 相对技能目录的路径，例如 scripts/run.sh
    pub path: String,
    /// 文件内容（encoding=utf8 时为文本，base64 时为编码文本）
    pub content: String,
    /// 内容编码，默认 utf8
    #[serde(default)]
    pub encoding: Option<FileEncoding>,
    /// 目标文件当前摘要（可选）
    #[serde(default)]
    pub expected_digest: Option<String>,
}

/// `skill_delete` 参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SkillDeleteParams {
    /// 技能的 SKILL.md URI
    #[serde(default)]
    pub uri: Option<String>,
    /// 技能名（唯一时可用）
    #[serde(default)]
    pub name: Option<String>,
    /// 当前 SKILL.md 的 sha256: 摘要
    pub expected_digest: String,
}

pub(crate) async fn skills_list(
    lib: &Library,
    params: SkillsListParams,
) -> Result<Value, ToolError> {
    let nested = params.nested.unwrap_or(lib.config().include_nested);
    let skills = lib
        .list_visible_skills(nested, params.query.as_deref(), params.source.as_deref())
        .await?;
    let items: Vec<Value> = skills
        .iter()
        .map(|skill| {
            json!({
                "name": skill.name,
                "description": skill.description,
                "uri": skill.uri,
                "source": skill.root_alias,
                "nested": skill.nested,
            })
        })
        .collect();
    Ok(json!({
        "count": items.len(),
        "skills": items,
    }))
}

pub(crate) async fn skill_load(lib: &Library, params: SkillLoadParams) -> Result<Value, ToolError> {
    let (skill, files) = lib
        .load_skill(params.uri.as_deref(), params.name.as_deref())
        .await?;
    let body = lib.load_skill_body(&skill).await?;
    let support_files: Vec<Value> = files
        .iter()
        .filter(|file| file.path != SKILL_MD)
        .map(|file| {
            json!({
                "path": file.path,
                "uri": uri::file_uri(&skill.base_uri, &file.path),
                "size": file.size,
                "digest": file.digest,
            })
        })
        .collect();
    let frontmatter = serde_json::to_value(&skill.frontmatter)?;
    Ok(json!({
        "name": skill.name,
        "description": skill.description,
        "uri": skill.uri,
        "source": skill.root_alias,
        "nested": skill.nested,
        "disabled": skill.disabled,
        "digest": skill.digest,
        "size": skill.size,
        "frontmatter": frontmatter,
        "body": body,
        "files": support_files,
        "diagnostics": skill.diagnostics,
    }))
}

pub(crate) async fn skill_read(lib: &Library, params: SkillReadParams) -> Result<Value, ToolError> {
    let skill = lib
        .find_skill_for_resource(&params.uri)
        .await?
        .ok_or_else(|| ToolError::new("not_found", format!("未找到技能 {}", params.uri)))?;
    let data = lib.read_skill_file(&skill, &params.path).await?;
    let (encoding, content) = match std::str::from_utf8(&data.bytes) {
        Ok(text) if !data.bytes.contains(&0) => ("utf8", text.to_string()),
        _ => (
            "base64",
            base64::engine::general_purpose::STANDARD.encode(&data.bytes),
        ),
    };
    Ok(json!({
        "uri": uri::file_uri(&skill.base_uri, &data.path),
        "path": data.path,
        "size": data.size,
        "digest": data.digest,
        "mime_type": data.mime_type,
        "encoding": encoding,
        "content": content,
    }))
}

pub(crate) async fn skill_validate(
    lib: &Library,
    params: SkillValidateParams,
) -> Result<Value, ToolError> {
    if params.uri.is_some() || params.name.is_some() {
        let skill = lib
            .validate_skill(params.uri.as_deref(), params.name.as_deref())
            .await?;
        let ok = skill.diagnostics.is_empty();
        return Ok(json!({
            "ok": ok,
            "name": skill.name,
            "uri": skill.uri,
            "source": skill.root_alias,
            "diagnostics": skill.diagnostics,
        }));
    }
    let global = lib.global_diagnostics().await?;
    let all = lib.all_skills().await?;
    let skills_with_diagnostics: Vec<Value> = all
        .iter()
        .filter(|skill| !skill.diagnostics.is_empty())
        .map(|skill| {
            json!({
                "name": skill.name,
                "uri": skill.uri,
                "source": skill.root_alias,
                "diagnostics": skill.diagnostics,
            })
        })
        .collect();
    let ok = global.is_empty() && skills_with_diagnostics.is_empty();
    Ok(json!({
        "ok": ok,
        "skill_count": all.len(),
        "diagnostics": global,
        "skills_with_diagnostics": skills_with_diagnostics,
    }))
}

pub(crate) async fn skill_create(
    lib: &Library,
    params: SkillCreateParams,
) -> Result<Value, ToolError> {
    let mut extras = Map::new();
    if let Some(frontmatter) = params.frontmatter {
        for (key, value) in frontmatter {
            if value.is_null() {
                continue;
            }
            extras.insert(key, value);
        }
    }
    for (key, value) in params.extras {
        if value.is_null() {
            continue;
        }
        extras.insert(key, value);
    }
    let record = lib
        .create_skill(CreateSkillArgs {
            name: params.name,
            description: params.description,
            body: params.body.unwrap_or_default(),
            extras,
            source: params.source,
        })
        .await?;
    Ok(json!({
        "created": true,
        "name": record.name,
        "uri": record.uri,
        "source": record.root_alias,
        "digest": record.digest,
        "size": record.size,
    }))
}

pub(crate) async fn skill_write(
    lib: &Library,
    params: SkillWriteParams,
) -> Result<Value, ToolError> {
    let record = lib
        .write_skill(WriteSkillArgs {
            uri: params.uri,
            name: params.name,
            content: params.content,
            body: params.body,
            frontmatter_patch: params.frontmatter_patch,
            expected_digest: params.expected_digest,
        })
        .await?;
    Ok(json!({
        "updated": true,
        "name": record.name,
        "uri": record.uri,
        "source": record.root_alias,
        "digest": record.digest,
        "size": record.size,
    }))
}

pub(crate) async fn skill_write_file(
    lib: &Library,
    params: SkillWriteFileParams,
) -> Result<Value, ToolError> {
    let content = match params.encoding.unwrap_or_default() {
        FileEncoding::Utf8 => params.content.as_bytes().to_vec(),
        FileEncoding::Base64 => decode_base64_content(&params.content)?,
    };
    let result = lib
        .write_file(WriteFileArgs {
            uri: params.uri,
            name: params.name,
            path: params.path,
            content,
            expected_digest: params.expected_digest,
        })
        .await?;
    Ok(json!({
        "written": true,
        "skill_uri": result.skill_uri,
        "uri": result.file_uri,
        "path": result.path,
        "size": result.size,
        "digest": result.digest,
    }))
}

pub(crate) async fn skill_delete(
    lib: &Library,
    params: SkillDeleteParams,
) -> Result<Value, ToolError> {
    let record = lib
        .delete_skill(DeleteSkillArgs {
            uri: params.uri,
            name: params.name,
            expected_digest: params.expected_digest,
        })
        .await?;
    Ok(json!({
        "deleted": true,
        "name": record.name,
        "uri": record.uri,
        "source": record.root_alias,
    }))
}
