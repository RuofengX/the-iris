//! 技能库的 MCP 服务端：SEP-2640 标准方法 + 兼容性工具面。
//!
//! 工具调用失败返回 `CallToolResult::error`（结构化错误 JSON 文本），
//! 不抛 JSON-RPC 协议错误。

use std::future::Future;
use std::sync::Arc;

use base64::Engine as _;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    GetSkillRequestParams, GetSkillResult, Implementation, ListResourcesResult, ListSkillsResult,
    MetaObject, PaginatedRequestParams, ReadResourceDirectoryRequestParams,
    ReadResourceDirectoryResult, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, SKILL_MD, ServerCapabilities, ServerConfig,
    Skill, SkillResource, SkillResources,
};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler, tool, tool_handler, tool_router};
use serde_json::{Map, Value};

use crate::library::{DirEntry, FileData, Library};
use crate::model::{SkillFile, SkillRecord, ToolError};
use crate::tools::{self, ToolSurface};
use crate::uri;

/// 技能库 MCP 服务端，持有共享的技能库与按工具面裁剪好的工具路由。
///
/// `surface` 决定这个端点注册并允许哪些工具：守护进程按端点（读/写/
/// dangerous）给不同的 surface；[`SkillHandler::new`] 保留全部工具供嵌入与
/// 测试使用，限制工具面请用 [`SkillHandler::with_surface`]。
#[derive(Clone)]
pub struct SkillHandler {
    lib: Arc<Library>,
    surface: ToolSurface,
    /// 构建一次后复用；`#[tool_handler]` 与 `call_tool` 都读它，不再每次重建。
    tool_router: ToolRouter<Self>,
}

impl SkillHandler {
    /// 用共享技能库建服务端（全部工具，含 `skill_delete`）；每个连接会克隆一份。
    pub fn new(lib: Arc<Library>) -> Self {
        Self::with_surface(lib, ToolSurface::Dangerous)
    }

    /// 用共享技能库建服务端，并限定端点暴露的工具面。
    pub fn with_surface(lib: Arc<Library>, surface: ToolSurface) -> Self {
        Self {
            lib,
            surface,
            tool_router: Self::router_for_surface(surface),
        }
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

/// 按偏移游标切一页；`next_cursor` 非空表示还有更多。
fn paginate<T: Clone>(
    items: &[T],
    cursor: Option<&str>,
    page_size: usize,
) -> Result<(Vec<T>, Option<String>), ErrorData> {
    let start = parse_cursor(cursor)?.min(items.len());
    let end = start.saturating_add(page_size).min(items.len());
    let next_cursor = (end < items.len()).then(|| end.to_string());
    Ok((items[start..end].to_vec(), next_cursor))
}

fn tool_error_response(error: &ToolError) -> CallToolResponse {
    CallToolResponse::Complete(CallToolResult::error(vec![ContentBlock::text(
        format_value(&error.to_json()),
    )]))
}

/// 把 rmcp 的参数反序列化错误换回原来的 `invalid_arguments` 工具错误 JSON。
fn normalize_deserialize_error(response: CallToolResponse) -> CallToolResponse {
    let Some(detail) = deserialize_detail(&response) else {
        return response;
    };
    tool_error_response(&ToolError::new("invalid_arguments", detail))
}

fn deserialize_detail(response: &CallToolResponse) -> Option<String> {
    let CallToolResponse::Complete(result) = response else {
        return None;
    };
    if result.is_error != Some(true) {
        return None;
    }
    let text = result.content.first().and_then(ContentBlock::as_text)?;
    text.text
        .strip_prefix("failed to deserialize parameters: ")
        .map(str::to_string)
}

fn value_response(result: Result<Value, ToolError>) -> CallToolResponse {
    match result {
        Ok(value) => CallToolResponse::Complete(CallToolResult::success(vec![ContentBlock::text(
            format_value(&value),
        )])),
        Err(error) => tool_error_response(&error),
    }
}

async fn notify_changed(context: &RequestContext<RoleServer>) {
    if let Err(error) = context.peer.notify_resource_list_changed().await {
        eprintln!("skill：发送 resources/list_changed 通知失败：{error}");
    }
}

fn internal(error: ToolError) -> ErrorData {
    ErrorData::internal_error(error.message, error.details)
}

fn read_error(error: ToolError) -> ErrorData {
    match error.code.as_str() {
        "not_found" => ErrorData::resource_not_found(error.message, error.details),
        "invalid_path"
        | "path_escape"
        | "invalid_arguments"
        | "not_directory"
        | "not_regular_file"
        | "symlink_not_allowed" => ErrorData::invalid_params(error.message, error.details),
        _ => ErrorData::internal_error(error.message, error.details),
    }
}

impl SkillHandler {
    /// 按 `surface` 裁剪后的工具路由：从全量路由出发，隐藏不允许的工具。
    fn router_for_surface(surface: ToolSurface) -> ToolRouter<Self> {
        let mut router = Self::all_router();
        let disabled: Vec<String> = router
            .list_all()
            .iter()
            .filter(|tool| !surface.allows(tool.name.as_ref()))
            .map(|tool| tool.name.to_string())
            .collect();
        for name in disabled {
            router.disable_route(name);
        }
        router
    }
}

#[tool_router(router = all_router, vis = "pub(crate)")]
impl SkillHandler {
    #[tool(
        name = "skills_list",
        description = "列出技能元数据（第 1 层渐进披露：只返回 name/description/uri/source/nested）。\n默认只列顶层技能；可选 query 做名称/描述子串过滤，source 按根别名过滤，nested=true 按需列出嵌套子技能。disable-model-invocation 的技能不返回。"
    )]
    async fn skills_list(
        &self,
        Parameters(params): Parameters<tools::SkillsListParams>,
    ) -> CallToolResponse {
        value_response(tools::skills_list(&self.lib, params).await)
    }

    #[tool(
        name = "skill_load",
        description = "按 uri 或 name 加载一个技能：返回 SKILL.md 正文（去掉 frontmatter）、元数据与支持文件清单，不预读支持文件内容。name 重名时会返回候选列表并要求改用 uri。"
    )]
    async fn skill_load(
        &self,
        Parameters(params): Parameters<tools::SkillLoadParams>,
    ) -> CallToolResponse {
        value_response(tools::skill_load(&self.lib, params).await)
    }

    #[tool(
        name = "skill_read",
        description = "读取技能目录内的一个支持文件（第 3 层按需读取）。\n路径必须相对技能目录，拒绝 ..、绝对路径与 symlink 逃逸；文本以 utf8 返回，二进制以 base64 返回。"
    )]
    async fn skill_read(
        &self,
        Parameters(params): Parameters<tools::SkillReadParams>,
    ) -> CallToolResponse {
        value_response(tools::skill_read(&self.lib, params).await)
    }

    #[tool(
        name = "skill_validate",
        description = "返回诊断：规范违规、YAML 解析问题、名称不一致、symlink/特殊文件问题等。\n规范违规只作为诊断，不阻断读取。指定 uri/name 校验单个技能；都不给时返回全局扫描诊断以及有诊断的技能汇总。"
    )]
    async fn skill_validate(
        &self,
        Parameters(params): Parameters<tools::SkillValidateParams>,
    ) -> CallToolResponse {
        value_response(tools::skill_validate(&self.lib, params).await)
    }

    #[tool(
        name = "skill_create",
        description = "在可写根（默认 ~/.agents/skills）创建新技能目录与 SKILL.md。\n需要 name 与 description；body 为 Markdown 正文；其余顶层参数或 frontmatter 对象作为额外 frontmatter 字段保留。name 必须符合规范（小写字母/数字/连字符，1-64 字符）。"
    )]
    async fn skill_create(
        &self,
        Parameters(params): Parameters<tools::SkillCreateParams>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResponse {
        let result = tools::skill_create(&self.lib, params).await;
        if result.is_ok() {
            notify_changed(&context).await;
        }
        value_response(result)
    }

    #[tool(
        name = "skill_write",
        description = "原子替换 SKILL.md，或修改正文与 frontmatter 补丁。\n必须提供 expected_digest（来自 skill_load/skill_validate 的当前摘要）做乐观并发校验，不一致时拒绝。content 为完整 SKILL.md 文本；只给 body/frontmatter_patch 时保留原有 frontmatter 未修改部分的原始文本与排版。frontmatter_patch 中值为 null 表示删除该键。\n只允许写可写根中的技能；不支持改名。"
    )]
    async fn skill_write(
        &self,
        Parameters(params): Parameters<tools::SkillWriteParams>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResponse {
        let result = tools::skill_write(&self.lib, params).await;
        if result.is_ok() {
            notify_changed(&context).await;
        }
        value_response(result)
    }

    #[tool(
        name = "skill_write_file",
        description = "向可写根中的技能写入支持文件（自动创建父目录，临时文件 + rename 原子替换）。\n路径必须相对技能目录，不能是 SKILL.md，拒绝 ..、绝对路径、symlink 与特殊文件；encoding 可选 utf8（默认）或 base64；提供 expected_digest 时校验目标文件当前摘要。"
    )]
    async fn skill_write_file(
        &self,
        Parameters(params): Parameters<tools::SkillWriteFileParams>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResponse {
        let result = tools::skill_write_file(&self.lib, params).await;
        if result.is_ok() {
            notify_changed(&context).await;
        }
        value_response(result)
    }

    #[tool(
        name = "skill_delete",
        description = "删除一个可写根中的技能目录（含嵌套子技能索引）。\n必须提供 expected_digest 匹配当前 SKILL.md 摘要；拒绝只读根与 symlink 技能目录。"
    )]
    async fn skill_delete(
        &self,
        Parameters(params): Parameters<tools::SkillDeleteParams>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResponse {
        let result = tools::skill_delete(&self.lib, params).await;
        if result.is_ok() {
            notify_changed(&context).await;
        }
        value_response(result)
    }
}

#[tool_handler(router = self.tool_router)]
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

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.to_string();
        if !self.tool_router.has_route(name.as_str()) {
            let error = ToolError::new("unknown_tool", format!("未知工具 {name}"));
            return Ok(tool_error_response(&error));
        }
        let tcc = ToolCallContext::new(self, request, context);
        let response = self.tool_router.call(tcc).await?;
        Ok(normalize_deserialize_error(response))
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
            let (page, next) = paginate(&skills, cursor.as_deref(), lib.config().page_size)?;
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
            let (page, next) = paginate(&resources, cursor.as_deref(), lib.config().page_size)?;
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
                SKILL_MD.to_string()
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
                &resources,
                request.cursor.as_deref(),
                lib.config().page_size,
            )?;
            let mut result = ReadResourceDirectoryResult::with_all_items(page);
            result.next_cursor = next;
            Ok(result
                .with_ttl_ms(lib.config().cache_ttl_ms)
                .with_cache_scope(CacheScope::Private))
        }
    }
}

#[cfg(test)]
mod tests {
    use rmcp::model::Tool;

    use super::*;

    fn tool<'a>(tools: &'a [Tool], name: &str) -> &'a Tool {
        tools
            .iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("缺少工具 {name}"))
    }

    fn required(tool: &Tool) -> Vec<&str> {
        let mut names: Vec<&str> = tool
            .input_schema
            .get("required")
            .and_then(|value| value.as_array())
            .map(|items| items.iter().filter_map(|item| item.as_str()).collect())
            .unwrap_or_default();
        names.sort_unstable();
        names
    }

    #[test]
    fn 工具面与参数_schema_由宏生成() {
        let tools = SkillHandler::all_router().list_all();
        let mut names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "skill_create",
                "skill_delete",
                "skill_load",
                "skill_read",
                "skill_validate",
                "skill_write",
                "skill_write_file",
                "skills_list",
            ]
        );

        assert_eq!(
            required(tool(&tools, "skill_read")),
            ["path", "uri"],
            "skill_read 必填项"
        );
        let write = &tool(&tools, "skill_write").input_schema;
        assert_eq!(required(tool(&tools, "skill_write")), ["expected_digest"]);
        assert!(write["properties"].get("frontmatter_patch").is_some());
        let create = &tool(&tools, "skill_create").input_schema;
        assert_eq!(
            required(tool(&tools, "skill_create")),
            ["description", "name"]
        );
        // 其余顶层字段作为额外 frontmatter 字段保留，所以 schema 允许额外属性。
        assert_eq!(create["additionalProperties"], true);
        let write_file = &tool(&tools, "skill_write_file").input_schema;
        assert_eq!(
            required(tool(&tools, "skill_write_file")),
            ["content", "path"]
        );
        assert!(write_file["properties"].get("encoding").is_some());
    }

    #[test]
    fn 工具面路由按_surface_缓存裁剪() {
        let names = |surface| {
            let mut names: Vec<String> = SkillHandler::router_for_surface(surface)
                .list_all()
                .iter()
                .map(|tool| tool.name.to_string())
                .collect();
            names.sort_unstable();
            names
        };
        assert_eq!(
            names(ToolSurface::Read),
            ["skill_load", "skill_read", "skill_validate", "skills_list"]
        );
        assert_eq!(
            names(ToolSurface::Write),
            [
                "skill_create",
                "skill_load",
                "skill_read",
                "skill_validate",
                "skill_write",
                "skill_write_file",
                "skills_list",
            ]
        );
        assert_eq!(names(ToolSurface::Dangerous).len(), 8);
    }
}
