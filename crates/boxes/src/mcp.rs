//! boxes 连接器 MCP 服务端：`shell`、7 个 `fs_*` 与 `fs_push`/`fs_pull` 共 10 个工具。
//!
//! 处理器构造时绑定沙箱名；工具参数里没有沙箱选择，模型看到的工具描述与
//! `shell` 的 `command` 参数说明会明确写出当前沙箱的 shell 方言（Bash/POSIX sh、
//! Fish 或 PowerShell），避免模型拿错 shell 语法。

use std::sync::Arc;

use rmcp::model::{
    Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};

use crate::fs_tools;
use crate::probe::DialectFamily;
use crate::service::Service;
use crate::shell;
use crate::tenant::validate_tenant;

/// `shell` 工具名。
pub const TOOL_SHELL: &str = "shell";
pub const TOOL_FS_READ: &str = "fs_read";
pub const TOOL_FS_WRITE: &str = "fs_write";
pub const TOOL_FS_LIST: &str = "fs_list";
pub const TOOL_FS_STAT: &str = "fs_stat";
pub const TOOL_FS_MKDIR: &str = "fs_mkdir";
pub const TOOL_FS_REMOVE: &str = "fs_remove";
pub const TOOL_FS_EDIT: &str = "fs_edit";

pub(crate) fn tool_error(error: impl std::fmt::Display) -> String {
    format!("错误: {error}")
}

fn dialect_guidance(family: DialectFamily, label: &str) -> (String, String) {
    match family {
        DialectFamily::PowerShell => (
            format!("当前沙箱的 shell 是 {label}（PowerShell 语法，不是 Bash）：请使用 PowerShell cmdlet 与语法，例如 `Get-ChildItem -Force`、`Get-Content file.txt`、环境变量 `$env:NAME`；不要写 bash 的 `export A=1`、heredoc 或 GNU 专用参数。"),
            "在 PowerShell 中执行的命令。请使用 PowerShell 语法（如 `Get-ChildItem`、`$env:VAR`），不要写 bash 语法。".to_string(),
        ),
        DialectFamily::Fish => (
            format!("当前沙箱的 shell 是 Fish（{label}）：Fish 不是 POSIX sh！设置环境变量用 `set -x NAME VALUE`（不要用 `export` 或 `NAME=value cmd`），其他语法请遵循 Fish 规则。"),
            "在 Fish shell 中执行的命令。注意 Fish 语法与 bash 不同：用 `set -x VAR value` 设环境变量，不要写 `export`。".to_string(),
        ),
        DialectFamily::Cmd => (
            format!("当前沙箱的 shell 是 Windows cmd 批处理（{label}）：请使用 cmd 命令与语法（如 `dir`、`type`、`set VAR=value`），不要写 bash 或 PowerShell 语法。"),
            "在 Windows cmd 批处理中执行的命令（使用 cmd 语法，非 PowerShell/bash）。".to_string(),
        ),
        DialectFamily::Posix => (
            format!("当前沙箱的 shell 是 {label}（POSIX/Bash 类 shell）：可使用标准 POSIX shell 语法与命令、管道和重定向。"),
            format!("在 {label} 中执行的命令（使用 Bash/POSIX shell 语法）。"),
        ),
    }
}

#[derive(Clone)]
pub struct BoxesHandler {
    service: Arc<Service>,
    tenant: String,
}

impl BoxesHandler {
    pub fn new(service: Arc<Service>, tenant: impl Into<String>) -> Result<Self, String> {
        let tenant = tenant.into();
        validate_tenant(&tenant)?;
        Ok(Self { service, tenant })
    }

    pub fn tenant(&self) -> &str {
        &self.tenant
    }
    pub fn service(&self) -> &Arc<Service> {
        &self.service
    }

    pub fn tool_definitions() -> Vec<Tool> {
        Self::tool_router().list_all()
    }

    async fn tenant_state(&self) -> Result<Arc<crate::service::SandboxInstance>, String> {
        self.service
            .ensure_ready(&self.tenant)
            .await
            .map_err(tool_error)
    }

    fn dialect_block(&self) -> (DialectFamily, String, String, String) {
        let (fam, label) = self.service.sandbox_dialect_info(&self.tenant);
        let (g, cmd_d) = dialect_guidance(fam, &label);
        (fam, label, g, cmd_d)
    }

    fn customize_tool(&self, mut tool: Tool) -> Tool {
        let (_, _, guide, cmd_desc) = self.dialect_block();
        if tool.name == TOOL_SHELL {
            let base_desc = tool
                .description
                .as_deref()
                .unwrap_or("在目标沙箱内执行命令并管理会话。")
                .to_string();
            let clean_base = base_desc.split("可用 sandbox").next().unwrap_or(&base_desc);
            tool.description = Some(
                format!(
                    "{}。{}。可用 sandbox 参数指定沙箱名",
                    guide,
                    clean_base.trim_end_matches('。')
                )
                .into(),
            );
            let mut schema = (*tool.input_schema).clone();
            if let Some(props) = schema.get_mut("properties").and_then(|v| v.as_object_mut()) {
                props.insert(
                    "command".to_string(),
                    serde_json::json!({"type": "string", "description": cmd_desc}),
                );
            }
            tool.input_schema = Arc::new(schema);
        } else if tool.name.starts_with("fs_") {
            let d = tool.description.as_deref().unwrap_or("");
            let clean = d.replace("工作目录 /workspace", "沙箱默认工作目录");
            tool.description = Some(
                format!("{clean}（当前沙箱默认工作目录；可用 sandbox 参数指定其他沙箱）").into(),
            );
        }
        tool
    }
}

#[tool_router]
impl BoxesHandler {
    #[tool(
        name = "shell",
        description = "在沙箱目标环境中执行 shell 命令并管理会话。action=run 启动命令，默认后台运行并立即返回会话名；mode=foreground 等待结束（timeout_secs，默认不限，0 也不限），返回退出码与 stdout/stderr。action=output 读会话输出尾部（lines 不给则返回全部）；action=send 写标准输入（raw=true 不自动补换行）；action=kill 结束会话；action=list 列出会话。"
    )]
    async fn shell(
        &self,
        Parameters(args): Parameters<shell::ShellArgs>,
        cancel: core::Cancel,
    ) -> Result<String, String> {
        let instance = self.tenant_state().await?;
        let cache = instance
            .cached_caps()
            .ok_or_else(|| tool_error("目标探测未完成"))?;
        crate::shell::execute_cancellable(
            &instance,
            &cache,
            self.service.config().shell.default_timeout_secs,
            args,
            &cancel,
        )
        .await
        .map_err(tool_error)
    }

    #[tool(
        name = "fs_read",
        description = "读取沙箱默认工作目录内的文件（path 为相对路径或目标内绝对路径）。文本按行分页（offset 行偏移、limit 行数），内容保留原始换行；二进制自动用 base64 返回（offset/limit 为字节），也可显式指定 encoding。大二进制传输请用 fs_pull。"
    )]
    async fn fs_read(
        &self,
        Parameters(args): Parameters<fs_tools::ReadArgs>,
    ) -> Result<String, String> {
        let inst = self.tenant_state().await?;
        let cache = inst.cached_caps().unwrap();
        fs_tools::read(&inst, &cache, self.service.config().persistent_shell, args)
            .await
            .map_err(tool_error)
    }

    #[tool(
        name = "fs_write",
        description = "写入沙箱默认工作目录内的文件（自动创建父目录）。content 默认按 UTF-8 文本写入；encoding=base64 时写入 base64 解码后的二进制。大二进制请用 fs_push 避免 base64 经过对话。"
    )]
    async fn fs_write(
        &self,
        Parameters(args): Parameters<fs_tools::WriteArgs>,
    ) -> Result<String, String> {
        let inst = self.tenant_state().await?;
        let cache = inst.cached_caps().unwrap();
        fs_tools::write(&inst, &cache, args)
            .await
            .map_err(tool_error)
    }

    #[tool(
        name = "fs_list",
        description = "列出沙箱目录内容（path 默认当前工作目录）。recursive=false 只列一层；recursive=true 默认遍历全部，max_depth 指定最多深入子目录层数。"
    )]
    async fn fs_list(
        &self,
        Parameters(args): Parameters<fs_tools::ListArgs>,
    ) -> Result<String, String> {
        let inst = self.tenant_state().await?;
        let cache = inst.cached_caps().unwrap();
        fs_tools::list(&inst, &cache, self.service.config().persistent_shell, args)
            .await
            .map_err(tool_error)
    }

    #[tool(
        name = "fs_stat",
        description = "查看沙箱内路径的元数据（kind 类型、size 大小、symlink 是否符号链接）。"
    )]
    async fn fs_stat(
        &self,
        Parameters(args): Parameters<fs_tools::StatArgs>,
    ) -> Result<String, String> {
        let inst = self.tenant_state().await?;
        let cache = inst.cached_caps().unwrap();
        fs_tools::stat(&inst, &cache, self.service.config().persistent_shell, args)
            .await
            .map_err(tool_error)
    }

    #[tool(
        name = "fs_mkdir",
        description = "在沙箱内创建目录（自动创建父目录，已存在返回 created=false）。"
    )]
    async fn fs_mkdir(
        &self,
        Parameters(args): Parameters<fs_tools::MkdirArgs>,
    ) -> Result<String, String> {
        let inst = self.tenant_state().await?;
        let cache = inst.cached_caps().unwrap();
        fs_tools::mkdir(&inst, &cache, self.service.config().persistent_shell, args)
            .await
            .map_err(tool_error)
    }

    #[tool(
        name = "fs_remove",
        description = "删除沙箱内的文件或目录。删除非空目录需要 recursive=true；不能删除沙箱默认工作目录本身，符号链接只删链接本身。"
    )]
    async fn fs_remove(
        &self,
        Parameters(args): Parameters<fs_tools::RemoveArgs>,
    ) -> Result<String, String> {
        let inst = self.tenant_state().await?;
        let cache = inst.cached_caps().unwrap();
        fs_tools::remove(&inst, &cache, self.service.config().persistent_shell, args)
            .await
            .map_err(tool_error)
    }

    #[tool(
        name = "fs_edit",
        description = "编辑沙箱内的 UTF-8 文本文件：把 old_string 替换为 new_string。默认要求恰好出现一次，否则报错；replace_all=true 替换全部。"
    )]
    async fn fs_edit(
        &self,
        Parameters(args): Parameters<fs_tools::EditArgs>,
    ) -> Result<String, String> {
        let inst = self.tenant_state().await?;
        let cache = inst.cached_caps().unwrap();
        fs_tools::edit(&inst, &cache, self.service.config().persistent_shell, args)
            .await
            .map_err(tool_error)
    }

    #[tool(
        name = "fs_push",
        description = "把宿主本地文件直接流式复制到目标沙箱（二进制字节不经过对话上下文）。local_path 支持 `local/<路径>` 或宿主工作目录内相对路径；path 为目标内路径。自动使用本地直写/podman cp/docker cp/SFTP/流式传输，也可由沙箱高级 copy 模板自定义。"
    )]
    async fn fs_push(
        &self,
        Parameters(args): Parameters<fs_tools::PushArgs>,
    ) -> Result<String, String> {
        let inst = self.tenant_state().await?;
        let cache = inst.cached_caps().unwrap();
        let local_root = self.service.local_root();
        fs_tools::push(
            self.service.config(),
            &local_root,
            &cache,
            inst.profile.copy.as_ref(),
            args,
        )
        .await
        .map_err(tool_error)
    }

    #[tool(
        name = "fs_pull",
        description = "把目标沙箱内的文件直接流式拉回宿主本地（二进制字节不经过对话上下文）。path 为目标内路径；local_path 为 `local/<路径>` 或宿主工作目录内相对路径（写入宿主工作目录内）。"
    )]
    async fn fs_pull(
        &self,
        Parameters(args): Parameters<fs_tools::PullArgs>,
    ) -> Result<String, String> {
        let inst = self.tenant_state().await?;
        let cache = inst.cached_caps().unwrap();
        let local_root = self.service.local_root();
        fs_tools::pull(&local_root, &cache, inst.profile.copy.as_ref(), args)
            .await
            .map_err(tool_error)
    }
}

use rmcp::handler::server::wrapper::Parameters;

#[tool_handler(router = Self::tool_router())]
impl ServerHandler for BoxesHandler {
    fn get_info(&self) -> ServerConfig {
        let (_, _, guide, _) = self.dialect_block();
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("boxes", env!("CARGO_PKG_VERSION")))
            .with_instructions(format!("沙箱 `{}` 连接器：{}", self.tenant, guide))
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        rmcp::handler::server::common::reject_cursor(request.as_ref())?;
        let tools = Self::tool_router()
            .list_all()
            .into_iter()
            .map(|t| self.customize_tool(t))
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }
}

/// 对外 MCP 处理器：本地连接器沙箱或上游 boxes MCP 转发。
#[derive(Clone)]
pub enum Handler {
    Local(BoxesHandler),
    Upstream(Arc<crate::upstream::UpstreamHandler>),
}

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        match self {
            Handler::Local(h) => ServerHandler::get_info(h),
            Handler::Upstream(h) => ServerHandler::get_info(h.as_ref()),
        }
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        match self {
            Handler::Local(h) => ServerHandler::list_tools(h, request, context).await,
            Handler::Upstream(h) => h.fetch_tools().await,
        }
    }

    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        match self {
            Handler::Local(h) => ServerHandler::call_tool(h, request, context).await,
            Handler::Upstream(h) => h.forward_call_tool(request, &context).await,
        }
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        match self {
            Handler::Local(h) => ServerHandler::get_tool(h, name),
            Handler::Upstream(h) => h.get_tool(name),
        }
    }
}
