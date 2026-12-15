//! agentbox 的 MCP 服务端：`shell` 与 `fs_*` 工具。
//!
//! 处理器在构造时绑定租户；工具参数里没有也不可能选租户，模型只能操作
//! 绑定租户的容器与工作目录。工具失败返回 `CallToolResult::error` 文本，不抛
//! JSON-RPC 协议错误。

use std::future::Future;
use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::fs;
use crate::service::Service;
use crate::shell;
use crate::tenant::validate_tenant;

/// `shell` 工具名。
pub const TOOL_SHELL: &str = "shell";
/// `fs_read` 工具名。
pub const TOOL_FS_READ: &str = "fs_read";
/// `fs_write` 工具名。
pub const TOOL_FS_WRITE: &str = "fs_write";
/// `fs_list` 工具名。
pub const TOOL_FS_LIST: &str = "fs_list";
/// `fs_stat` 工具名。
pub const TOOL_FS_STAT: &str = "fs_stat";
/// `fs_mkdir` 工具名。
pub const TOOL_FS_MKDIR: &str = "fs_mkdir";
/// `fs_remove` 工具名。
pub const TOOL_FS_REMOVE: &str = "fs_remove";
/// `fs_edit` 工具名。
pub const TOOL_FS_EDIT: &str = "fs_edit";

/// 绑定租户的 MCP 服务端处理器。
#[derive(Clone)]
pub struct AgentBoxHandler {
    service: Arc<Service>,
    tenant: String,
}

impl AgentBoxHandler {
    /// 为指定租户创建处理器；租户 id 不合法时拒绝。
    pub fn new(service: Arc<Service>, tenant: impl Into<String>) -> Result<Self, String> {
        let tenant = tenant.into();
        validate_tenant(&tenant)?;
        Ok(Self { service, tenant })
    }

    /// 绑定的租户 id。
    pub fn tenant(&self) -> &str {
        &self.tenant
    }

    /// 共享服务状态。
    pub fn service(&self) -> &Arc<Service> {
        &self.service
    }
}

fn schema(value: Value) -> Arc<serde_json::Map<String, Value>> {
    Arc::new(value.as_object().cloned().unwrap_or_default())
}

/// 工具定义。
pub fn tool_definitions() -> Vec<Tool> {
    vec![
        Tool::new(
            TOOL_SHELL,
            "在租户沙盒容器内执行 shell 命令并管理会话，工作目录 /workspace。\
action=run 启动命令，默认后台运行并立即返回会话名；mode=foreground 等待结束（timeout_secs，默认 120），返回退出码与 stdout/stderr。\
action=output 读会话输出尾部（lines 默认 200）；action=send 写标准输入（raw=true 不自动补换行）；action=kill 结束会话；action=list 列出会话。",
            schema(json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["run", "output", "send", "kill", "list"],
                        "description": "动作"
                    },
                    "command": {
                        "type": "string",
                        "description": "action=run 时要执行的命令"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["background", "foreground"],
                        "description": "运行模式，默认 background（立即返回）"
                    },
                    "session": {
                        "type": "string",
                        "description": "后台会话名，默认 default；只允许字母、数字、下划线、连字符和点"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "foreground 等待上限，秒"
                    },
                    "input": {
                        "type": "string",
                        "description": "action=send 要写入标准输入的内容"
                    },
                    "raw": {
                        "type": "boolean",
                        "description": "action=send 时按原样写入，不自动补换行"
                    },
                    "lines": {
                        "type": "integer",
                        "description": "action=output 取最后多少行，默认 200"
                    }
                },
                "required": ["action"]
            })),
        ),
        Tool::new(
            TOOL_FS_READ,
            "读取工作目录 /workspace 内的文件（path 为相对路径，也接受 /workspace/...）。\
文本按行返回（offset 行偏移，默认 0；limit 行数，默认 200）；二进制内容自动用 base64 返回（offset/limit 为字节），也可显式指定 encoding。\
单次读取有字节上限；不能读工作目录外的路径，符号链接逃逸会被拒绝。",
            schema(json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "工作目录内的相对路径"},
                    "offset": {"type": "integer", "description": "文本为行偏移，base64 为字节偏移，默认 0"},
                    "limit": {"type": "integer", "description": "文本为行数（默认 200），base64 为字节数"},
                    "encoding": {
                        "type": "string",
                        "enum": ["auto", "text", "base64"],
                        "description": "输出编码，默认 auto"
                    }
                },
                "required": ["path"]
            })),
        ),
        Tool::new(
            TOOL_FS_WRITE,
            "写入工作目录 /workspace 内的文件（path 为相对路径，自动创建父目录）。\
content 默认按 UTF-8 文本写入；encoding=base64 时写入 base64 解码后的二进制。\
单次写入有字节上限；不能写符号链接或工作目录外路径。",
            schema(json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "工作目录内的相对路径"},
                    "content": {"type": "string", "description": "要写入的内容"},
                    "encoding": {
                        "type": "string",
                        "enum": ["utf8", "base64"],
                        "description": "content 编码，默认 utf8"
                    }
                },
                "required": ["path", "content"]
            })),
        ),
        Tool::new(
            TOOL_FS_LIST,
            "列出工作目录 /workspace 内的目录内容（path 默认根目录）。\
recursive=false 只列一层；recursive=true 默认深度 3，可用 max_depth 指定（1..=16）。\
不跟随符号链接。",
            schema(json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "目录相对路径，默认 ."},
                    "recursive": {"type": "boolean", "description": "是否递归列举，默认 false"},
                    "max_depth": {"type": "integer", "description": "最大深度；递归时默认 3"}
                }
            })),
        ),
        Tool::new(
            TOOL_FS_STAT,
            "查看工作目录 /workspace 内路径的元数据（类型、大小、是否符号链接）。\
不能访问工作目录外的路径。",
            schema(json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "工作目录内的相对路径"}
                },
                "required": ["path"]
            })),
        ),
        Tool::new(
            TOOL_FS_MKDIR,
            "在工作目录 /workspace 内创建目录（自动创建父目录，已存在时返回 created=false）。",
            schema(json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "目录相对路径"}
                },
                "required": ["path"]
            })),
        ),
        Tool::new(
            TOOL_FS_REMOVE,
            "删除工作目录 /workspace 内的文件或目录。\
删除非空目录需要 recursive=true；不能删除工作目录本身，符号链接只删链接本身。",
            schema(json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "要删除的相对路径"},
                    "recursive": {"type": "boolean", "description": "递归删除目录，默认 false"}
                },
                "required": ["path"]
            })),
        ),
        Tool::new(
            TOOL_FS_EDIT,
            "编辑工作目录 /workspace 内的 UTF-8 文本文件：把 old_string 替换为 new_string。\
默认要求 old_string 恰好出现一次，否则报错；replace_all=true 时替换全部。",
            schema(json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "文件相对路径"},
                    "old_string": {"type": "string", "description": "要替换的文本"},
                    "new_string": {"type": "string", "description": "替换后的文本"},
                    "replace_all": {"type": "boolean", "description": "替换全部出现，默认 false"}
                },
                "required": ["path", "old_string", "new_string"]
            })),
        ),
    ]
}

fn parse_args<T: DeserializeOwned>(value: &Value) -> Result<T, String> {
    serde_json::from_value(value.clone()).map_err(|error| error.to_string())
}

async fn dispatch(
    service: &Arc<Service>,
    tenant: &str,
    name: &str,
    arguments: Value,
) -> Result<String, String> {
    match name {
        TOOL_SHELL => {
            let args: shell::ShellArgs =
                parse_args(&arguments).map_err(|error| format!("shell 参数不合法: {error}"))?;
            let state = service.ensure_ready(tenant).await?;
            shell::execute(service, &state, args).await
        }
        TOOL_FS_READ => {
            let args: fs::ReadArgs =
                parse_args(&arguments).map_err(|error| format!("fs_read 参数不合法: {error}"))?;
            let state = service.ensure_ready(tenant).await?;
            fs::read(service, &state, args).await
        }
        TOOL_FS_WRITE => {
            let args: fs::WriteArgs =
                parse_args(&arguments).map_err(|error| format!("fs_write 参数不合法: {error}"))?;
            let state = service.ensure_ready(tenant).await?;
            fs::write(service, &state, args).await
        }
        TOOL_FS_LIST => {
            let args: fs::ListArgs =
                parse_args(&arguments).map_err(|error| format!("fs_list 参数不合法: {error}"))?;
            let state = service.ensure_ready(tenant).await?;
            fs::list(service, &state, args).await
        }
        TOOL_FS_STAT => {
            let args: fs::StatArgs =
                parse_args(&arguments).map_err(|error| format!("fs_stat 参数不合法: {error}"))?;
            let state = service.ensure_ready(tenant).await?;
            fs::stat(service, &state, args).await
        }
        TOOL_FS_MKDIR => {
            let args: fs::MkdirArgs =
                parse_args(&arguments).map_err(|error| format!("fs_mkdir 参数不合法: {error}"))?;
            let state = service.ensure_ready(tenant).await?;
            fs::mkdir(service, &state, args).await
        }
        TOOL_FS_REMOVE => {
            let args: fs::RemoveArgs =
                parse_args(&arguments).map_err(|error| format!("fs_remove 参数不合法: {error}"))?;
            let state = service.ensure_ready(tenant).await?;
            fs::remove(service, &state, args).await
        }
        TOOL_FS_EDIT => {
            let args: fs::EditArgs =
                parse_args(&arguments).map_err(|error| format!("fs_edit 参数不合法: {error}"))?;
            let state = service.ensure_ready(tenant).await?;
            fs::edit(service, &state, args).await
        }
        other => Err(format!("未知工具: {other}")),
    }
}

impl ServerHandler for AgentBoxHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("agentbox", env!("CARGO_PKG_VERSION")))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(tool_definitions())))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        let service = Arc::clone(&self.service);
        let tenant = self.tenant.clone();
        async move {
            let arguments = Value::Object(request.arguments.unwrap_or_default());
            let result = match dispatch(&service, &tenant, request.name.as_ref(), arguments).await {
                Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
                Err(error) => {
                    CallToolResult::error(vec![ContentBlock::text(format!("错误: {error}"))])
                }
            };
            Ok(CallToolResponse::Complete(result))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rmcp::model::{
        CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
        Implementation,
    };
    use rmcp::service::{RunningService, ServiceExt};
    use rmcp::transport::async_rw::AsyncRwTransport;
    use rmcp::{RoleClient, RoleServer};
    use serde_json::{Value, json};

    use super::*;
    use crate::backend::mock::{MockBackend, MockPlan};
    use crate::test_util::{TempDir, test_config};

    async fn setup() -> (TempDir, Arc<MockBackend>, Arc<Service>) {
        let dir = TempDir::new("mcp");
        let backend = Arc::new(MockBackend::new());
        let service = Arc::new(Service::new(test_config(&dir), backend.clone()).unwrap());
        (dir, backend, service)
    }

    async fn connect(
        service: Arc<Service>,
        tenant: &str,
    ) -> RunningService<RoleClient, ClientConfig> {
        let (server_io, client_io) = tokio::io::duplex(256 * 1024);
        let handler = AgentBoxHandler::new(service, tenant).unwrap();
        tokio::spawn(async move {
            let (read, write) = tokio::io::split(server_io);
            let transport = AsyncRwTransport::<RoleServer, _, _>::new(read, write);
            if let Ok(running) = handler.serve(transport).await {
                let _ = running.waiting().await;
            }
        });
        let (read, write) = tokio::io::split(client_io);
        let transport = AsyncRwTransport::<RoleClient, _, _>::new(read, write);
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("agentbox-test", "0.1.0"),
        );
        client.serve(transport).await.expect("握手失败")
    }

    async fn call(
        client: &RunningService<RoleClient, ClientConfig>,
        name: &str,
        arguments: Value,
    ) -> CallToolResult {
        let arguments = arguments.as_object().cloned().unwrap_or_default();
        client
            .peer()
            .call_tool(CallToolRequestParams::new(name.to_string()).with_arguments(arguments))
            .await
            .unwrap()
    }

    fn text(result: &CallToolResult) -> String {
        result
            .content
            .first()
            .and_then(ContentBlock::as_text)
            .map(|text| text.text.clone())
            .unwrap_or_default()
    }

    fn is_error(result: &CallToolResult) -> bool {
        result.is_error.unwrap_or(false)
    }

    #[tokio::test]
    async fn 工具列表包含_shell_与_fs_工具() {
        let (_dir, _backend, service) = setup().await;
        let client = connect(service, "alice").await;

        let info = client.peer().peer_info().expect("缺少握手信息");
        assert_eq!(
            info.server_info.as_ref().map(|info| info.name.as_str()),
            Some("agentbox")
        );
        let tools = client.peer().list_tools(None).await.unwrap();
        let mut names: Vec<String> = tools
            .tools
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "fs_edit",
                "fs_list",
                "fs_mkdir",
                "fs_read",
                "fs_remove",
                "fs_stat",
                "fs_write",
                "shell",
            ]
        );
        client.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn 通过_mcp_调用_fs_与_shell_工具() {
        let (_dir, backend, service) = setup().await;
        backend.add_plan("echo mcp", MockPlan::stdout("hi\n", 0));
        let client = connect(service, "alice").await;

        let result = call(
            &client,
            TOOL_FS_WRITE,
            json!({"path": "note.txt", "content": "hello mcp"}),
        )
        .await;
        assert!(!is_error(&result), "实际: {}", text(&result));
        assert!(text(&result).contains("bytes_written"));

        let result = call(&client, TOOL_FS_READ, json!({"path": "note.txt"})).await;
        assert!(!is_error(&result), "实际: {}", text(&result));
        let value: Value = serde_json::from_str(&text(&result)).unwrap();
        assert_eq!(value["content"], "hello mcp");

        let result = call(
            &client,
            TOOL_SHELL,
            json!({"action": "run", "command": "echo mcp", "mode": "foreground"}),
        )
        .await;
        assert!(!is_error(&result), "实际: {}", text(&result));
        let output = text(&result);
        assert!(output.contains("退出码: 0"), "实际: {output}");
        assert!(output.contains("hi"), "实际: {output}");

        let result = call(&client, "nope", json!({})).await;
        assert!(is_error(&result));
        assert!(
            text(&result).contains("未知工具"),
            "实际: {}",
            text(&result)
        );

        client.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn 参数非法与越权租户参数返回工具错误() {
        let (_dir, backend, service) = setup().await;
        let client = connect(service, "alice").await;

        let result = call(&client, TOOL_SHELL, json!({"action": "run"})).await;
        assert!(is_error(&result));
        assert!(text(&result).contains("command"), "实际: {}", text(&result));

        let result = call(
            &client,
            TOOL_SHELL,
            json!({"action": "list", "tenant": "bob"}),
        )
        .await;
        assert!(is_error(&result));
        assert!(
            text(&result).contains("tenant") || text(&result).contains("unknown field"),
            "实际: {}",
            text(&result)
        );
        assert!(
            !backend
                .container_names()
                .contains(&"agentbox-bob".to_string()),
            "不应访问其他租户容器"
        );

        let result = call(&client, TOOL_FS_READ, json!({"path": "../secret"})).await;
        assert!(is_error(&result));
        assert!(text(&result).contains(".."), "实际: {}", text(&result));

        let result = call(&client, TOOL_FS_READ, json!({"path": "missing.txt"})).await;
        assert!(is_error(&result));
        assert!(
            text(&result).contains("路径不存在"),
            "实际: {}",
            text(&result)
        );

        client.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn 租户隔离_文件与会话互不可见() {
        let (_dir, backend, service) = setup().await;
        backend.add_plan("sleep 99", MockPlan::hang());

        let alice = connect(service.clone(), "alice").await;
        let bob = connect(service, "bob").await;

        let result = call(
            &alice,
            TOOL_FS_WRITE,
            json!({"path": "alice.txt", "content": "only alice"}),
        )
        .await;
        assert!(!is_error(&result), "实际: {}", text(&result));

        let result = call(&bob, TOOL_FS_READ, json!({"path": "alice.txt"})).await;
        assert!(is_error(&result));
        assert!(
            text(&result).contains("路径不存在"),
            "实际: {}",
            text(&result)
        );
        assert_eq!(
            backend.container_names(),
            vec!["agentbox-alice", "agentbox-bob"]
        );

        let result = call(
            &alice,
            TOOL_SHELL,
            json!({"action": "run", "command": "sleep 99", "session": "s"}),
        )
        .await;
        assert!(!is_error(&result), "实际: {}", text(&result));
        let bob_list = call(&bob, TOOL_SHELL, json!({"action": "list"})).await;
        assert_eq!(text(&bob_list), "没有会话");
        let alice_list = call(&alice, TOOL_SHELL, json!({"action": "list"})).await;
        assert!(text(&alice_list).contains("s\tbackground\trunning"));

        alice.cancel().await.unwrap();
        bob.cancel().await.unwrap();
    }

    #[test]
    fn 处理器构造时校验租户() {
        let dir = TempDir::new("mcp-handler");
        let service =
            Arc::new(Service::new(test_config(&dir), Arc::new(MockBackend::new())).unwrap());
        assert!(AgentBoxHandler::new(service, "../bad").is_err());
    }
}
