//! boxes 的 MCP 服务端：`shell` 与 `fs_*` 工具。
//!
//! 处理器在构造时绑定租户；工具参数里没有也不可能选租户，模型只能操作
//! 绑定租户的容器与工作目录。工具失败返回 `CallToolResult::error` 文本，不抛
//! JSON-RPC 协议错误。

use std::sync::Arc;

use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};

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
pub struct BoxesHandler {
    service: Arc<Service>,
    tenant: String,
}

impl BoxesHandler {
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

/// 工具错误统一前缀。
pub(crate) fn tool_error(error: impl std::fmt::Display) -> String {
    format!("错误: {error}")
}

/// 工具定义：直接取 rmcp 宏生成的工具路由。
pub fn tool_definitions() -> Vec<Tool> {
    BoxesHandler::tool_router().list_all()
}

#[tool_router]
impl BoxesHandler {
    async fn tenant_state(&self) -> Result<Arc<crate::service::TenantState>, String> {
        self.service
            .ensure_ready(&self.tenant)
            .await
            .map_err(tool_error)
    }

    #[tool(
        name = "shell",
        description = "在租户沙盒容器内执行 shell 命令并管理会话，工作目录 /workspace。action=run 启动命令，默认后台运行并立即返回会话名；mode=foreground 等待结束（timeout_secs，默认不限，0 也不限），返回退出码与 stdout/stderr。action=output 读会话输出尾部（lines 不给则返回全部）；action=send 写标准输入（raw=true 不自动补换行）；action=kill 结束会话；action=list 列出会话。"
    )]
    async fn shell(
        &self,
        Parameters(args): Parameters<shell::ShellArgs>,
        cancel: core::Cancel,
    ) -> Result<String, String> {
        // 等租户容器就绪期间也响应取消。
        let state = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(tool_error("命令已取消")),
            state = self.tenant_state() => state?,
        };
        crate::shell::execute_cancellable(&self.service, &state, args, &cancel)
            .await
            .map_err(tool_error)
    }

    #[tool(
        name = "fs_read",
        description = "读取工作目录 /workspace 内的文件（path 为相对路径，也接受 /workspace/...）。文本按行返回（offset 行偏移，默认 0；limit 行数，不给就读到文件末尾）；二进制内容自动用 base64 返回（offset/limit 为字节），也可显式指定 encoding。不能读工作目录外的路径，符号链接逃逸会被拒绝。"
    )]
    async fn fs_read(&self, Parameters(args): Parameters<fs::ReadArgs>) -> Result<String, String> {
        let state = self.tenant_state().await?;
        crate::fs::read(&state, args).await.map_err(tool_error)
    }

    #[tool(
        name = "fs_write",
        description = "写入工作目录 /workspace 内的文件（path 为相对路径，自动创建父目录）。content 默认按 UTF-8 文本写入；encoding=base64 时写入 base64 解码后的二进制。不能写符号链接或工作目录外路径。"
    )]
    async fn fs_write(
        &self,
        Parameters(args): Parameters<fs::WriteArgs>,
    ) -> Result<String, String> {
        let state = self.tenant_state().await?;
        crate::fs::write(&state, args).await.map_err(tool_error)
    }

    #[tool(
        name = "fs_list",
        description = "列出工作目录 /workspace 内的目录内容（path 默认根目录）。recursive=false 只列一层；recursive=true 默认遍历全部层级，可用 max_depth 指定。不跟随符号链接。"
    )]
    async fn fs_list(&self, Parameters(args): Parameters<fs::ListArgs>) -> Result<String, String> {
        let state = self.tenant_state().await?;
        crate::fs::list(&state, args).await.map_err(tool_error)
    }

    #[tool(
        name = "fs_stat",
        description = "查看工作目录 /workspace 内路径的元数据（类型、大小、是否符号链接）。不能访问工作目录外的路径。"
    )]
    async fn fs_stat(&self, Parameters(args): Parameters<fs::StatArgs>) -> Result<String, String> {
        let state = self.tenant_state().await?;
        crate::fs::stat(&state, args).await.map_err(tool_error)
    }

    #[tool(
        name = "fs_mkdir",
        description = "在工作目录 /workspace 内创建目录（自动创建父目录，已存在时返回 created=false）。"
    )]
    async fn fs_mkdir(
        &self,
        Parameters(args): Parameters<fs::MkdirArgs>,
    ) -> Result<String, String> {
        let state = self.tenant_state().await?;
        crate::fs::mkdir(&state, args).await.map_err(tool_error)
    }

    #[tool(
        name = "fs_remove",
        description = "删除工作目录 /workspace 内的文件或目录。删除非空目录需要 recursive=true；不能删除工作目录本身，符号链接只删链接本身。"
    )]
    async fn fs_remove(
        &self,
        Parameters(args): Parameters<fs::RemoveArgs>,
    ) -> Result<String, String> {
        let state = self.tenant_state().await?;
        crate::fs::remove(&state, args).await.map_err(tool_error)
    }

    #[tool(
        name = "fs_edit",
        description = "编辑工作目录 /workspace 内的 UTF-8 文本文件：把 old_string 替换为 new_string。默认要求 old_string 恰好出现一次，否则报错；replace_all=true 时替换全部。"
    )]
    async fn fs_edit(&self, Parameters(args): Parameters<fs::EditArgs>) -> Result<String, String> {
        let state = self.tenant_state().await?;
        crate::fs::edit(&state, args).await.map_err(tool_error)
    }
}

#[tool_handler(router = Self::tool_router())]
impl ServerHandler for BoxesHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("boxes", env!("CARGO_PKG_VERSION")))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.to_string();
        let router = Self::tool_router();
        if !router.has_route(name.as_str()) {
            let result = CallToolResult::error(vec![ContentBlock::text(tool_error(format!(
                "未知工具: {name}"
            )))]);
            return Ok(CallToolResponse::Complete(result));
        }
        let tcc = ToolCallContext::new(self, request, context);
        let response = router.call(tcc).await?;
        Ok(normalize_deserialize_error(&name, response))
    }
}

/// 把 rmcp 的参数反序列化错误换回本服务原来的「错误: <工具名> 参数不合法: ...」文本。
fn normalize_deserialize_error(tool: &str, response: CallToolResponse) -> CallToolResponse {
    let Some(detail) = deserialize_detail(&response) else {
        return response;
    };
    CallToolResponse::Complete(CallToolResult::error(vec![ContentBlock::text(format!(
        "错误: {tool} 参数不合法: {detail}"
    ))]))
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use rmcp::model::{
        CallToolRequest, CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig,
        ClientRequest, ContentBlock, Implementation,
    };
    use rmcp::service::{PeerRequestOptions, RunningService, ServiceExt};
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
        let handler = BoxesHandler::new(service, tenant).unwrap();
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
            Implementation::new("boxes-test", "0.1.0"),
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
            Some("boxes")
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
            !backend.container_names().contains(&"boxes-bob".to_string()),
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
        assert_eq!(backend.container_names(), vec!["boxes-alice", "boxes-bob"]);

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

    #[tokio::test]
    async fn 取消前台_shell_调用会结束进程组() {
        let (_dir, backend, service) = setup().await;
        backend.add_plan("sleep 99", MockPlan::hang());
        let client = connect(service, "alice").await;

        let arguments = json!({
            "action": "run",
            "command": "sleep 99",
            "mode": "foreground"
        });
        let params = CallToolRequestParams::new(TOOL_SHELL.to_string())
            .with_arguments(arguments.as_object().cloned().unwrap_or_default());
        let handle = client
            .peer()
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(params)),
                PeerRequestOptions::no_options(),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        handle.cancel(Some("测试取消".to_string())).await.unwrap();
        for _ in 0..200 {
            if !backend.kill_calls().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!backend.kill_calls().is_empty(), "取消应杀掉进程组");
        assert_eq!(backend.running_execs(), 0);

        backend.add_plan("echo ok", MockPlan::stdout("ok\n", 0));
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            call(
                &client,
                TOOL_SHELL,
                json!({"action": "run", "command": "echo ok", "mode": "foreground"}),
            ),
        )
        .await
        .expect("取消后下一条命令应能立即执行");
        assert!(!is_error(&result), "实际: {}", text(&result));
        assert!(text(&result).contains("ok"), "实际: {}", text(&result));
        client.cancel().await.unwrap();
    }

    #[test]
    fn 处理器构造时校验租户() {
        let dir = TempDir::new("mcp-handler");
        let service =
            Arc::new(Service::new(test_config(&dir), Arc::new(MockBackend::new())).unwrap());
        assert!(BoxesHandler::new(service, "../bad").is_err());
    }

    /// 真实 rootless Podman 的 MCP 端到端测试：经工具路由器跑一次 `shell` 与
    /// 一次 `fs_write` + `fs_read`。默认忽略；手工运行方式：
    ///
    /// ```sh
    /// podman pull docker.io/library/debian:12-slim
    /// cargo test -p boxes -- --ignored 真实_podman_mcp_端到端
    ///
    /// # 指定套接字或镜像：
    /// BOXES_TEST_PODMAN_SOCKET=unix:///run/user/1000/podman/podman.sock \
    /// BOXES_TEST_IMAGE=docker.io/library/debian:12-slim \
    /// cargo test -p boxes -- --ignored 真实_podman_mcp_端到端 --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "需要本机 rootless Podman socket 与本地镜像；用法见 crates/boxes/README.md"]
    async fn 真实_podman_mcp_端到端() {
        use crate::backend::ContainerBackend;
        use crate::backend::podman::PodmanBackend;
        use crate::config::{Config, default_podman_socket};
        use crate::tenant::container_name;

        let dir = TempDir::new("podman-mcp-it");
        let socket =
            std::env::var("BOXES_TEST_PODMAN_SOCKET").unwrap_or_else(|_| default_podman_socket());
        let image = std::env::var("BOXES_TEST_IMAGE")
            .unwrap_or_else(|_| "docker.io/library/debian:12-slim".to_string());
        let config = Config {
            podman_socket: socket,
            image,
            allow_image_pull: false,
            workspace_root: dir.0.join("workspaces").to_string_lossy().into_owned(),
            socket_path: dir.0.join("boxes.sock").to_string_lossy().into_owned(),
            idle_ttl_secs: 60,
            ..Config::default()
        };
        config.validate().unwrap();
        let backend = Arc::new(
            PodmanBackend::connect(config.podman_socket(), config.podman_timeout_secs)
                .await
                .expect("连接 rootless Podman 失败：请先启用 podman.socket 并预载镜像"),
        );
        let service = Arc::new(Service::new(config, backend.clone()).unwrap());
        let tenant = format!("it-{}", std::process::id());
        let client = connect(service, &tenant).await;

        let result = call(
            &client,
            TOOL_SHELL,
            json!({
                "action": "run",
                "command": "echo boxes-mcp-it",
                "mode": "foreground",
                "timeout_secs": 30
            }),
        )
        .await;
        assert!(!is_error(&result), "实际: {}", text(&result));
        let output = text(&result);
        assert!(output.contains("boxes-mcp-it"), "实际: {output}");
        assert!(output.contains("退出码: 0"), "实际: {output}");

        let result = call(
            &client,
            TOOL_FS_WRITE,
            json!({"path": "it/note.txt", "content": "hello podman mcp"}),
        )
        .await;
        assert!(!is_error(&result), "实际: {}", text(&result));

        let result = call(&client, TOOL_FS_READ, json!({"path": "it/note.txt"})).await;
        assert!(!is_error(&result), "实际: {}", text(&result));
        let value: Value = serde_json::from_str(&text(&result)).unwrap();
        assert_eq!(value["content"], "hello podman mcp");

        client.cancel().await.unwrap();
        let _ = backend.remove_container(&container_name(&tenant)).await;
    }
}

#[cfg(test)]
mod schema_tests {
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
    fn 参数_schema_由宏生成且必填项正确() {
        let tools = tool_definitions();
        let mut names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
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

        let shell = &tool(&tools, TOOL_SHELL).input_schema;
        assert_eq!(required(tool(&tools, TOOL_SHELL)), ["action"]);
        assert_eq!(shell["additionalProperties"], false);
        assert!(shell["properties"].get("timeout_secs").is_some());
        assert_eq!(required(tool(&tools, TOOL_FS_READ)), ["path"]);
        assert_eq!(required(tool(&tools, TOOL_FS_WRITE)), ["content", "path"]);
        assert_eq!(
            required(tool(&tools, TOOL_FS_EDIT)),
            ["new_string", "old_string", "path"]
        );
        assert_eq!(
            tool(&tools, TOOL_FS_EDIT).input_schema["additionalProperties"],
            false
        );
    }
}
