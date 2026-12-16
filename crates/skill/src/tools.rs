//! 兼容性工具面：所有只接工具的 MCP 客户端（例如当前 irish）都能用。
//!
//! 工具按端点分成三个工具面（[`ToolSurface`]）：读端点只注册读工具；
//! 写端点额外注册创建/改写工具；`skill_delete` 只在 dangerous 端点注册。
//! 工具失败返回结构化错误 JSON（经 `CallToolResult::error` 文本），
//! 不抛 JSON-RPC 协议错误；写入工具只允许可写根。

use std::sync::Arc;

use base64::Engine as _;
use rmcp::model::Tool;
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

/// 一次工具调用的结果。
#[derive(Debug, Clone)]
pub struct ToolOutput {
    /// 返回给客户端的 JSON。
    pub value: Value,
    /// 是否修改了磁盘/索引（用于发送 list_changed 通知）。
    pub mutated: bool,
}

/// 工具面：一个 MCP 端点注册并允许哪些工具。
///
/// 默认的 `skill mcp` 接读端点；写工具要显式走写端点，`skill_delete` 只在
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

fn schema(value: Value) -> Arc<Map<String, Value>> {
    Arc::new(value.as_object().cloned().unwrap_or_default())
}

/// 所有工具的定义（全部工具面）。
pub fn tool_definitions() -> Vec<Tool> {
    all_tool_definitions()
}

/// 某个工具面注册的工具定义。
pub fn tool_definitions_for(surface: ToolSurface) -> Vec<Tool> {
    all_tool_definitions()
        .into_iter()
        .filter(|tool| surface.allows(tool.name.as_ref()))
        .collect()
}

fn all_tool_definitions() -> Vec<Tool> {
    vec![
        Tool::new(
            TOOL_SKILLS_LIST,
            "列出技能元数据（第 1 层渐进披露：只返回 name/description/uri/source/nested）。\n\
             默认只列顶层技能；可选 query 做名称/描述子串过滤，source 按根别名过滤，\
             nested=true 按需列出嵌套子技能。disable-model-invocation 的技能不返回。",
            schema(json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "在 name/description 中做不区分大小写的子串匹配" },
                    "source": { "type": "string", "description": "根别名（例如 agents、claude、pi、codex）" },
                    "nested": { "type": "boolean", "description": "是否列出嵌套子技能，默认取配置 include_nested（默认 false）" }
                }
            })),
        ),
        Tool::new(
            TOOL_SKILL_LOAD,
            "按 uri 或 name 加载一个技能：返回 SKILL.md 正文（去掉 frontmatter）、元数据与支持文件清单，\
             不预读支持文件内容。name 重名时会返回候选列表并要求改用 uri。",
            schema(json!({
                "type": "object",
                "properties": {
                    "uri": { "type": "string", "description": "技能的 SKILL.md URI，例如 skill://agents/archify/SKILL.md" },
                    "name": { "type": "string", "description": "技能名（唯一时可用）" }
                }
            })),
        ),
        Tool::new(
            TOOL_SKILL_READ,
            "读取技能目录内的一个支持文件（第 3 层按需读取）。\n\
             路径必须相对技能目录，拒绝 ..、绝对路径与 symlink 逃逸；\
             超过大小上限报错；文本以 utf8 返回，二进制以 base64 返回。",
            schema(json!({
                "type": "object",
                "properties": {
                    "uri": { "type": "string", "description": "技能的 URI（SKILL.md 或根 URI 均可）" },
                    "path": { "type": "string", "description": "相对技能目录的路径，例如 references/guide.md" }
                },
                "required": ["uri", "path"]
            })),
        ),
        Tool::new(
            TOOL_SKILL_VALIDATE,
            "返回诊断：规范违规、YAML 解析问题、名称不一致、symlink/特殊文件/大小问题等。\n\
             规范违规只作为诊断，不阻断读取。指定 uri/name 校验单个技能；都不给时返回全局扫描诊断\
             以及有诊断的技能汇总。",
            schema(json!({
                "type": "object",
                "properties": {
                    "uri": { "type": "string", "description": "技能的 SKILL.md URI" },
                    "name": { "type": "string", "description": "技能名（唯一时可用）" }
                }
            })),
        ),
        Tool::new(
            TOOL_SKILL_CREATE,
            "在可写根（默认 ~/.agents/skills）创建新技能目录与 SKILL.md。\n\
             需要 name 与 description；body 为 Markdown 正文；其余顶层参数或 frontmatter 对象\
             作为额外 frontmatter 字段保留。name 必须符合规范（小写字母/数字/连字符，1-64 字符）。",
            schema(json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "技能名，同时是目录名" },
                    "description": { "type": "string", "description": "技能描述" },
                    "body": { "type": "string", "description": "Markdown 正文，默认空" },
                    "source": { "type": "string", "description": "可写根别名，默认第一个可写根" },
                    "frontmatter": { "type": "object", "description": "额外 frontmatter 字段（不能含 name/description）" }
                },
                "required": ["name", "description"]
            })),
        ),
        Tool::new(
            TOOL_SKILL_WRITE,
            "原子替换 SKILL.md，或修改正文与 frontmatter 补丁。\n\
             必须提供 expected_digest（来自 skill_load/skill_validate 的当前摘要）做乐观并发校验，\
             不一致时拒绝。content 为完整 SKILL.md 文本；只给 body/frontmatter_patch 时保留原有\
             frontmatter 未修改部分的原始文本与排版。frontmatter_patch 中值为 null 表示删除该键。\n\
             只允许写可写根中的技能；不支持改名。",
            schema(json!({
                "type": "object",
                "properties": {
                    "uri": { "type": "string", "description": "技能的 SKILL.md URI" },
                    "name": { "type": "string", "description": "技能名（唯一时可用）" },
                    "content": { "type": "string", "description": "完整 SKILL.md 文本（替换）" },
                    "body": { "type": "string", "description": "只替换正文，保留原 frontmatter 文本" },
                    "frontmatter_patch": { "type": "object", "description": "顶层 frontmatter 字段补丁；null 删除" },
                    "expected_digest": { "type": "string", "description": "当前 SKILL.md 的 sha256: 摘要" }
                },
                "required": ["expected_digest"]
            })),
        ),
        Tool::new(
            TOOL_SKILL_WRITE_FILE,
            "向可写根中的技能写入支持文件（自动创建父目录，临时文件 + rename 原子替换）。\n\
             路径必须相对技能目录，不能是 SKILL.md，拒绝 ..、绝对路径、symlink 与特殊文件；\
             encoding 可选 utf8（默认）或 base64；提供 expected_digest 时校验目标文件当前摘要。",
            schema(json!({
                "type": "object",
                "properties": {
                    "uri": { "type": "string", "description": "技能的 SKILL.md URI" },
                    "name": { "type": "string", "description": "技能名（唯一时可用）" },
                    "path": { "type": "string", "description": "相对技能目录的路径，例如 scripts/run.sh" },
                    "content": { "type": "string", "description": "文件内容（encoding=utf8 时为文本，base64 时为编码文本）" },
                    "encoding": { "type": "string", "enum": ["utf8", "base64"], "description": "内容编码，默认 utf8" },
                    "expected_digest": { "type": "string", "description": "目标文件当前摘要（可选）" }
                },
                "required": ["path", "content"]
            })),
        ),
        Tool::new(
            TOOL_SKILL_DELETE,
            "删除一个可写根中的技能目录（含嵌套子技能索引）。\n\
             必须提供 expected_digest 匹配当前 SKILL.md 摘要；拒绝只读根与 symlink 技能目录。",
            schema(json!({
                "type": "object",
                "properties": {
                    "uri": { "type": "string", "description": "技能的 SKILL.md URI" },
                    "name": { "type": "string", "description": "技能名（唯一时可用）" },
                    "expected_digest": { "type": "string", "description": "当前 SKILL.md 的 sha256: 摘要" }
                },
                "required": ["expected_digest"]
            })),
        ),
    ]
}

fn optional_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(ToolError::new(
            "invalid_arguments",
            format!("参数 {key} 必须是字符串"),
        )),
    }
}

fn required_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, ToolError> {
    optional_str(args, key)?
        .ok_or_else(|| ToolError::new("invalid_arguments", format!("缺少必填参数 {key}")))
}

fn optional_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ToolError::new(
            "invalid_arguments",
            format!("参数 {key} 必须是布尔值"),
        )),
    }
}

fn optional_object(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<Map<String, Value>>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map.clone())),
        Some(_) => Err(ToolError::new(
            "invalid_arguments",
            format!("参数 {key} 必须是对象"),
        )),
    }
}

/// 分发一次工具调用（全部工具面）。
pub async fn call(
    lib: &Library,
    name: &str,
    args: &Map<String, Value>,
) -> Result<ToolOutput, ToolError> {
    call_for(ToolSurface::Dangerous, lib, name, args).await
}

/// 在指定工具面上分发一次工具调用；不在面上的工具当作未知工具拒绝。
pub async fn call_for(
    surface: ToolSurface,
    lib: &Library,
    name: &str,
    args: &Map<String, Value>,
) -> Result<ToolOutput, ToolError> {
    if !surface.allows(name) {
        return Err(ToolError::new("unknown_tool", format!("未知工具 {name}")));
    }
    match name {
        TOOL_SKILLS_LIST => skills_list(lib, args).await,
        TOOL_SKILL_LOAD => skill_load(lib, args).await,
        TOOL_SKILL_READ => skill_read(lib, args).await,
        TOOL_SKILL_VALIDATE => skill_validate(lib, args).await,
        TOOL_SKILL_CREATE => skill_create(lib, args).await,
        TOOL_SKILL_WRITE => skill_write(lib, args).await,
        TOOL_SKILL_WRITE_FILE => skill_write_file(lib, args).await,
        TOOL_SKILL_DELETE => skill_delete(lib, args).await,
        other => Err(ToolError::new("unknown_tool", format!("未知工具 {other}"))),
    }
}

async fn skills_list(lib: &Library, args: &Map<String, Value>) -> Result<ToolOutput, ToolError> {
    let query = optional_str(args, "query")?;
    let source = optional_str(args, "source")?;
    let nested = optional_bool(args, "nested")?.unwrap_or(lib.config().include_nested);
    let skills = lib.list_visible_skills(nested, query, source).await?;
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
    Ok(ToolOutput {
        value: json!({
            "count": items.len(),
            "skills": items,
        }),
        mutated: false,
    })
}

async fn skill_load(lib: &Library, args: &Map<String, Value>) -> Result<ToolOutput, ToolError> {
    let uri = optional_str(args, "uri")?;
    let name = optional_str(args, "name")?;
    let (skill, files) = lib.load_skill(uri, name).await?;
    let body = lib.load_skill_body(&skill).await?;
    let support_files: Vec<Value> = files
        .iter()
        .filter(|file| file.path != "SKILL.md")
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
    Ok(ToolOutput {
        value: json!({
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
        }),
        mutated: false,
    })
}

async fn skill_read(lib: &Library, args: &Map<String, Value>) -> Result<ToolOutput, ToolError> {
    let uri_str = required_str(args, "uri")?;
    let path = required_str(args, "path")?;
    let skill = lib
        .find_skill_for_resource(uri_str)
        .await?
        .ok_or_else(|| ToolError::new("not_found", format!("未找到技能 {uri_str}")))?;
    let data = lib.read_skill_file(&skill, path).await?;
    let (encoding, content) = match std::str::from_utf8(&data.bytes) {
        Ok(text) if !data.bytes.contains(&0) => ("utf8", text.to_string()),
        _ => (
            "base64",
            base64::engine::general_purpose::STANDARD.encode(&data.bytes),
        ),
    };
    Ok(ToolOutput {
        value: json!({
            "uri": uri::file_uri(&skill.base_uri, &data.path),
            "path": data.path,
            "size": data.size,
            "digest": data.digest,
            "mime_type": data.mime_type,
            "encoding": encoding,
            "content": content,
        }),
        mutated: false,
    })
}

async fn skill_validate(lib: &Library, args: &Map<String, Value>) -> Result<ToolOutput, ToolError> {
    let uri = optional_str(args, "uri")?;
    let name = optional_str(args, "name")?;
    if uri.is_some() || name.is_some() {
        let skill = lib.validate_skill(uri, name).await?;
        let ok = skill.diagnostics.is_empty();
        return Ok(ToolOutput {
            value: json!({
                "ok": ok,
                "name": skill.name,
                "uri": skill.uri,
                "source": skill.root_alias,
                "diagnostics": skill.diagnostics,
            }),
            mutated: false,
        });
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
    Ok(ToolOutput {
        value: json!({
            "ok": ok,
            "skill_count": all.len(),
            "diagnostics": global,
            "skills_with_diagnostics": skills_with_diagnostics,
        }),
        mutated: false,
    })
}

async fn skill_create(lib: &Library, args: &Map<String, Value>) -> Result<ToolOutput, ToolError> {
    let name = required_str(args, "name")?.to_string();
    let description = required_str(args, "description")?.to_string();
    let body = optional_str(args, "body")?.unwrap_or("").to_string();
    let source = optional_str(args, "source")?.map(str::to_string);
    let mut extras = Map::new();
    if let Some(frontmatter) = optional_object(args, "frontmatter")? {
        for (key, value) in frontmatter {
            if value.is_null() {
                continue;
            }
            extras.insert(key, value);
        }
    }
    for (key, value) in args {
        if matches!(
            key.as_str(),
            "name" | "description" | "body" | "source" | "frontmatter"
        ) || value.is_null()
        {
            continue;
        }
        extras.insert(key.clone(), value.clone());
    }
    let record = lib
        .create_skill(CreateSkillArgs {
            name,
            description,
            body,
            extras,
            source,
        })
        .await?;
    Ok(ToolOutput {
        value: json!({
            "created": true,
            "name": record.name,
            "uri": record.uri,
            "source": record.root_alias,
            "digest": record.digest,
            "size": record.size,
        }),
        mutated: true,
    })
}

async fn skill_write(lib: &Library, args: &Map<String, Value>) -> Result<ToolOutput, ToolError> {
    let uri = optional_str(args, "uri")?.map(str::to_string);
    let name = optional_str(args, "name")?.map(str::to_string);
    let content = optional_str(args, "content")?.map(str::to_string);
    let body = optional_str(args, "body")?.map(str::to_string);
    let frontmatter_patch = optional_object(args, "frontmatter_patch")?;
    let expected_digest = required_str(args, "expected_digest")?.to_string();
    let record = lib
        .write_skill(WriteSkillArgs {
            uri,
            name,
            content,
            body,
            frontmatter_patch,
            expected_digest,
        })
        .await?;
    Ok(ToolOutput {
        value: json!({
            "updated": true,
            "name": record.name,
            "uri": record.uri,
            "source": record.root_alias,
            "digest": record.digest,
            "size": record.size,
        }),
        mutated: true,
    })
}

async fn skill_write_file(
    lib: &Library,
    args: &Map<String, Value>,
) -> Result<ToolOutput, ToolError> {
    let uri = optional_str(args, "uri")?.map(str::to_string);
    let name = optional_str(args, "name")?.map(str::to_string);
    let path = required_str(args, "path")?.to_string();
    let content_raw = required_str(args, "content")?;
    let encoding = optional_str(args, "encoding")?.unwrap_or("utf8");
    let content = match encoding {
        "utf8" => content_raw.as_bytes().to_vec(),
        "base64" => decode_base64_content(content_raw)?,
        other => {
            return Err(ToolError::new(
                "invalid_arguments",
                format!("encoding 只能是 utf8 或 base64，实得 {other:?}"),
            ));
        }
    };
    let expected_digest = optional_str(args, "expected_digest")?.map(str::to_string);
    let result = lib
        .write_file(WriteFileArgs {
            uri,
            name,
            path,
            content,
            expected_digest,
        })
        .await?;
    Ok(ToolOutput {
        value: json!({
            "written": true,
            "skill_uri": result.skill_uri,
            "uri": result.file_uri,
            "path": result.path,
            "size": result.size,
            "digest": result.digest,
        }),
        mutated: true,
    })
}

async fn skill_delete(lib: &Library, args: &Map<String, Value>) -> Result<ToolOutput, ToolError> {
    let uri = optional_str(args, "uri")?.map(str::to_string);
    let name = optional_str(args, "name")?.map(str::to_string);
    let expected_digest = required_str(args, "expected_digest")?.to_string();
    let record = lib
        .delete_skill(DeleteSkillArgs {
            uri,
            name,
            expected_digest,
        })
        .await?;
    Ok(ToolOutput {
        value: json!({
            "deleted": true,
            "name": record.name,
            "uri": record.uri,
            "source": record.root_alias,
        }),
        mutated: true,
    })
}
