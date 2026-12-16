//! 技能库的 MCP 服务端：SEP-2640 标准方法 + 兼容性工具面。
//!
//! 工具调用失败返回 `CallToolResult::error`（结构化错误 JSON 文本），
//! 不抛 JSON-RPC 协议错误。

use std::future::Future;
use std::sync::Arc;

use base64::Engine as _;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    GetSkillRequestParams, GetSkillResult, Implementation, ListResourcesResult, ListSkillsResult,
    ListToolsResult, MetaObject, PaginatedRequestParams, ReadResourceDirectoryRequestParams,
    ReadResourceDirectoryResult, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, ServerCapabilities, ServerConfig, Skill,
    SkillResource, SkillResources,
};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler};
use serde_json::{Map, Value};

use crate::library::{DirEntry, FileData, Library};
use crate::model::{SkillFile, SkillRecord, ToolError};
use crate::tools::{self, ToolSurface};
use crate::uri;

/// 技能库 MCP 服务端，持有共享的技能库。
///
/// `surface` 决定这个端点注册并允许哪些工具：守护进程按端点（读/写/
/// dangerous）给不同的 surface；[`SkillHandler::new`] 保留全部工具供嵌入与
/// 测试使用，限制工具面请用 [`SkillHandler::with_surface`]。
#[derive(Clone)]
pub struct SkillHandler {
    lib: Arc<Library>,
    surface: ToolSurface,
}

impl SkillHandler {
    /// 用共享技能库建服务端（全部工具，含 `skill_delete`）；每个连接会克隆一份。
    pub fn new(lib: Arc<Library>) -> Self {
        Self::with_surface(lib, ToolSurface::Dangerous)
    }

    /// 用共享技能库建服务端，并限定端点暴露的工具面。
    pub fn with_surface(lib: Arc<Library>, surface: ToolSurface) -> Self {
        Self { lib, surface }
    }

    /// 共享的技能库。
    pub fn library(&self) -> &Arc<Library> {
        &self.lib
    }

    /// 这个端点的工具面。
    pub fn surface(&self) -> ToolSurface {
        self.surface
    }
}

fn format_value(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn meta_for(skill: &SkillRecord) -> MetaObject {
    let mut map = Map::new();
    map.insert("source".into(), Value::String(skill.root_alias.clone()));
    map.insert("nested".into(), Value::Bool(skill.nested));
    MetaObject(map)
}

fn meta_with_digest(skill: &SkillRecord, digest: Option<&str>) -> MetaObject {
    let mut meta = meta_for(skill);
    if let Some(digest) = digest {
        meta.0
            .insert("digest".into(), Value::String(digest.to_string()));
    }
    meta
}

fn mcp_skill(skill: &SkillRecord, files: &[SkillFile]) -> Skill {
    let mut resources: Vec<SkillResource> = files
        .iter()
        .map(|file| {
            SkillResource::new(
                uri::file_uri(&skill.base_uri, &file.path),
                file.digest.clone(),
                file.size,
            )
        })
        .collect();
    resources.sort_by(|a, b| a.uri.cmp(&b.uri));
    Skill::new(
        skill.uri.clone(),
        skill.frontmatter.clone(),
        SkillResources::Files(resources),
    )
    .with_meta(meta_for(skill))
}

fn resource_for_skill(skill: &SkillRecord) -> Resource {
    Resource::new(skill.uri.clone(), skill.name.clone())
        .with_description(skill.description.clone())
        .with_mime_type("text/markdown")
        .with_size(skill.size)
        .with_meta(meta_for(skill))
}

fn resource_for_entry(skill: &SkillRecord, entry: &DirEntry) -> Resource {
    let mime = entry
        .mime_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let mut resource = Resource::new(entry.uri.clone(), entry.name.clone()).with_mime_type(mime);
    if !entry.is_dir {
        resource = resource.with_size(entry.size);
    }
    resource = resource.with_meta(meta_with_digest(skill, entry.digest.as_deref()));
    resource
}

fn is_textual_mime(mime: &str) -> bool {
    mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "image/svg+xml"
                | "application/x-yaml"
                | "application/toml"
                | "application/x-sh"
        )
}

fn resource_contents(uri: &str, data: &FileData) -> ResourceContents {
    let text = if !data.bytes.contains(&0) {
        std::str::from_utf8(&data.bytes).ok()
    } else {
        None
    };
    match (text, is_textual_mime(&data.mime_type)) {
        (Some(text), true) => {
            ResourceContents::text(text, uri).with_mime_type(data.mime_type.clone())
        }
        _ => ResourceContents::blob(
            base64::engine::general_purpose::STANDARD.encode(&data.bytes),
            uri,
        )
        .with_mime_type(data.mime_type.clone()),
    }
}

fn parse_cursor(cursor: Option<&str>) -> Result<usize, ErrorData> {
    match cursor {
        None => Ok(0),
        Some(text) => text
            .parse::<usize>()
            .map_err(|_| ErrorData::invalid_params(format!("无效游标 {text:?}"), None)),
    }
}

fn paginate<T: Clone>(
    items: Vec<T>,
    cursor: Option<&str>,
    page_size: usize,
    max_bytes: usize,
    measure: impl Fn(&T) -> usize,
) -> Result<(Vec<T>, Option<String>), ErrorData> {
    let offset = parse_cursor(cursor)?;
    let total = items.len();
    let mut out = Vec::new();
    let mut bytes = 0usize;
    let mut index = offset.min(total);
    while index < total && out.len() < page_size {
        let size = measure(&items[index]) + 1;
        if !out.is_empty() && bytes + size > max_bytes {
            break;
        }
        bytes += size;
        out.push(items[index].clone());
        index += 1;
    }
    let next_cursor = if index < total {
        Some(index.to_string())
    } else {
        None
    };
    Ok((out, next_cursor))
}

fn measure_json<T: serde::Serialize>(item: &T) -> usize {
    serde_json::to_vec(item)
        .map(|bytes| bytes.len())
        .unwrap_or(0)
}

fn internal(error: ToolError) -> ErrorData {
    ErrorData::internal_error(error.message, error.details)
}

fn read_error(error: ToolError) -> ErrorData {
    match error.code.as_str() {
        "not_found" => ErrorData::resource_not_found(error.message, error.details),
        "invalid_path"
        | "path_escape"
        | "too_large"
        | "invalid_arguments"
        | "not_directory"
        | "not_regular_file"
        | "symlink_not_allowed" => ErrorData::invalid_params(error.message, error.details),
        _ => ErrorData::internal_error(error.message, error.details),
    }
}

impl ServerHandler for SkillHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_resources_list_changed()
                .enable_skills_with_directory_read()
                .build(),
        )
        .with_server_info(Implementation::new("skill", env!("CARGO_PKG_VERSION")))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(
            tools::tool_definitions_for(self.surface),
        )))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        let lib = self.lib.clone();
        let surface = self.surface;
        async move {
            let arguments = request.arguments.unwrap_or_default();
            let result = match tools::call_for(surface, &lib, request.name.as_ref(), &arguments)
                .await
            {
                Ok(output) => {
                    if output.mutated
                        && let Err(error) = context.peer.notify_resource_list_changed().await
                    {
                        eprintln!("skill：发送 resources/list_changed 通知失败：{error}");
                    }
                    CallToolResult::success(vec![ContentBlock::text(format_value(&output.value))])
                }
                Err(error) => {
                    CallToolResult::error(vec![ContentBlock::text(format_value(&error.to_json()))])
                }
            };
            Ok(CallToolResponse::Complete(result))
        }
    }

    fn list_skills(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListSkillsResult, ErrorData>> + Send + '_ {
        let lib = self.lib.clone();
        async move {
            let include_nested = lib.config().include_nested;
            let pairs = lib
                .list_visible_skills_with_files(include_nested)
                .await
                .map_err(internal)?;
            let skills: Vec<Skill> = pairs
                .iter()
                .map(|(skill, files)| mcp_skill(skill, files))
                .collect();
            let cursor = request.and_then(|params| params.cursor);
            let (page, next) = paginate(
                skills,
                cursor.as_deref(),
                lib.config().page_size,
                lib.config().max_response_bytes,
                measure_json,
            )?;
            let mut result = ListSkillsResult::with_all_items(page);
            result.next_cursor = next;
            Ok(result
                .with_ttl_ms(lib.config().cache_ttl_ms)
                .with_cache_scope(CacheScope::Private))
        }
    }

    fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<GetSkillResult, ErrorData>> + Send + '_ {
        let lib = self.lib.clone();
        async move {
            let Some((skill, files)) = lib
                .get_skill_with_files(&request.uri)
                .await
                .map_err(internal)?
            else {
                return Err(ErrorData::invalid_params(
                    format!("未知技能 {}", request.uri),
                    None,
                ));
            };
            let mcp = mcp_skill(&skill, &files);
            Ok(GetSkillResult::new(mcp)
                .with_ttl_ms(lib.config().cache_ttl_ms)
                .with_cache_scope(CacheScope::Private))
        }
    }

    fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourcesResult, ErrorData>> + Send + '_ {
        let lib = self.lib.clone();
        async move {
            let include_nested = lib.config().include_nested;
            let skills = lib
                .list_visible_skills(include_nested, None, None)
                .await
                .map_err(internal)?;
            let resources: Vec<Resource> = skills.iter().map(resource_for_skill).collect();
            let cursor = request.and_then(|params| params.cursor);
            let (page, next) = paginate(
                resources,
                cursor.as_deref(),
                lib.config().page_size,
                lib.config().max_response_bytes,
                measure_json,
            )?;
            let mut result = ListResourcesResult::with_all_items(page);
            result.next_cursor = next;
            Ok(result
                .with_ttl_ms(lib.config().cache_ttl_ms)
                .with_cache_scope(CacheScope::Private))
        }
    }

    fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ReadResourceResponse, ErrorData>> + Send + '_ {
        let lib = self.lib.clone();
        async move {
            let Some(skill) = lib
                .find_skill_for_resource(&request.uri)
                .await
                .map_err(internal)?
            else {
                return Err(ErrorData::resource_not_found(request.uri.clone(), None));
            };
            let rel = if request.uri == skill.uri {
                "SKILL.md".to_string()
            } else if let Some(suffix) = request.uri.strip_prefix(&format!("{}/", skill.base_uri)) {
                uri::decode_rel_path(suffix)
                    .map_err(|message| ErrorData::invalid_params(message, None))?
            } else {
                return Err(ErrorData::resource_not_found(request.uri.clone(), None));
            };
            let data = lib
                .read_skill_file(&skill, &rel)
                .await
                .map_err(read_error)?;
            let contents = resource_contents(&request.uri, &data);
            let result = ReadResourceResult::new(vec![contents])
                .with_ttl_ms(lib.config().cache_ttl_ms)
                .with_cache_scope(CacheScope::Private);
            Ok(ReadResourceResponse::Complete(result))
        }
    }

    fn read_resource_directory(
        &self,
        request: ReadResourceDirectoryRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ReadResourceDirectoryResult, ErrorData>> + Send + '_ {
        let lib = self.lib.clone();
        async move {
            let Some(skill) = lib
                .find_skill_for_resource(&request.uri)
                .await
                .map_err(internal)?
            else {
                return Err(ErrorData::invalid_params(
                    format!("不是技能目录：{}", request.uri),
                    None,
                ));
            };
            let base = skill.base_uri.as_str();
            let rel_dir = if request.uri == base || request.uri == format!("{base}/") {
                String::new()
            } else if let Some(suffix) = request.uri.strip_prefix(&format!("{base}/")) {
                let suffix = suffix.trim_end_matches('/');
                if suffix.is_empty() {
                    String::new()
                } else {
                    uri::decode_rel_path(suffix)
                        .map_err(|message| ErrorData::invalid_params(message, None))?
                }
            } else {
                return Err(ErrorData::invalid_params(
                    format!("不是技能目录：{}", request.uri),
                    None,
                ));
            };
            let files = lib.load_files(skill.id).await.map_err(internal)?;
            let entries = lib
                .list_directory(&skill, &files, &rel_dir)
                .await
                .map_err(read_error)?;
            let resources: Vec<Resource> = entries
                .iter()
                .map(|entry| resource_for_entry(&skill, entry))
                .collect();
            let (page, next) = paginate(
                resources,
                request.cursor.as_deref(),
                lib.config().page_size,
                lib.config().max_response_bytes,
                measure_json,
            )?;
            let mut result = ReadResourceDirectoryResult::with_all_items(page);
            result.next_cursor = next;
            Ok(result
                .with_ttl_ms(lib.config().cache_ttl_ms)
                .with_cache_scope(CacheScope::Private))
        }
    }
}
