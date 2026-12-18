//! boxes 的 MCP 服务端：`shell` 与 `fs_*` 工具。
//!
//! 处理器在构造时绑定租户；工具参数里没有也不可能选租户，模型只能操作
//! 绑定租户的容器与工作目录。工具执行失败返回 `CallToolResult::error` 文本，
//! 不抛 JSON-RPC 协议错误；`call_tool` / `list_tools` 分派全部由 rmcp 的
//! `#[tool_handler]` 宏生成（复用 `ToolRouter::call`），本文件不再手写分派或
//! 匹配上游错误文案；参数反序列化失败沿用 rmcp 的 `CallToolResult::error`
//! 文本，未知工具由上游返回 JSON-RPC `invalid_params` 错误。

use std::sync::Arc;

use rmcp::ErrorData as McpError;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, Implementation, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};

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
        description = "读取工作目录 /workspace 内的文件（path 为相对路径，也接受 /workspace/...）。文本按行返回（offset 行偏移，默认 0；limit 行数，不给就读到文件末尾），内容保留原始换行符（\n 或 \r\n），分页拼接后与文件一致；二进制内容自动用 base64 返回（offset/limit 为字节），也可显式指定 encoding。不能读工作目录外的路径，符号链接逃逸会被拒绝。"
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
        description = "列出工作目录 /workspace 内的目录内容（path 默认根目录）。recursive=false 只列目标目录自身一层（等价于 max_depth=0）；recursive=true 默认遍历全部层级，max_depth 指定最多进入的子目录层数（0 只列一层，1 再进入一层子目录）。不跟随符号链接。"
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
}

/// 对外 MCP 处理器：本地容器后端（`shell` / `fs_*`），或转发给上游 boxes。
///
/// 两种来源共享同一套租户路由与 Streamable HTTP 会话；本地路径的分派仍由
/// rmcp 的 `#[tool_handler]` 宏生成的 `BoxesHandler` 实现完成，这里只做转发
/// 与上游代理。
#[derive(Clone)]
pub enum Handler {
    /// 本地租户容器后端。
    Local(BoxesHandler),
    /// 上游 boxes MCP 转发。
    Upstream(Arc<crate::upstream::UpstreamHandler>),
}

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        match self {
            Handler::Local(handler) => handler.get_info(),
            Handler::Upstream(handler) => handler.get_info(),
        }
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        match self {
            Handler::Local(handler) => ServerHandler::list_tools(handler, request, context).await,
            Handler::Upstream(handler) => handler.fetch_tools().await,
        }
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        match self {
            Handler::Local(handler) => ServerHandler::call_tool(handler, request, context).await,
            Handler::Upstream(handler) => handler.forward_call_tool(request, &context).await,
        }
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        match self {
            Handler::Local(handler) => handler.get_tool(name),
            Handler::Upstream(handler) => handler.get_tool(name),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};
    use tokio::time::Duration;

    use super::*;
    use crate::backend::mock::MockPlan;
    use crate::test_util::{TestEnv, call_tool, tool_names};

    #[tokio::test]
    async fn 工具列表包含_shell_与_fs_工具() {
        let env = TestEnv::new("mcp-tools").await;
        let client = env.connect("alice").await;

        let names = tool_names(&client).await;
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
        client.shutdown().await;
    }

    #[tokio::test]
    async fn 通过_mcp_调用_fs_与_shell_工具() {
        let env = TestEnv::new("mcp-call").await;
        env.backend
            .add_plan("echo mcp", MockPlan::stdout("hi\n", 0));
        let client = env.connect("alice").await;

        let result = call_tool(
            &client,
            TOOL_FS_WRITE,
            json!({"path": "note.txt", "content": "hello mcp"}),
        )
        .await
        .expect("fs_write 应成功");
        assert!(result.contains("bytes_written"), "实际: {result}");

        let result = call_tool(&client, TOOL_FS_READ, json!({"path": "note.txt"}))
            .await
            .expect("fs_read 应成功");
        let value: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(value["content"], "hello mcp");

        let result = call_tool(
            &client,
            TOOL_SHELL,
            json!({"action": "run", "command": "echo mcp", "mode": "foreground"}),
        )
        .await
        .expect("shell 应成功");
        assert!(result.contains("退出码: 0"), "实际: {result}");
        assert!(result.contains("hi"), "实际: {result}");

        client.shutdown().await;
    }

    #[tokio::test]
    async fn 参数非法与越权租户参数返回工具错误() {
        let env = TestEnv::new("mcp-invalid").await;
        let client = env.connect("alice").await;

        let error = call_tool(&client, TOOL_SHELL, json!({"action": "run"}))
            .await
            .expect_err("缺少 command 应报错");
        assert!(error.contains("command"), "实际: {error}");

        let error = call_tool(
            &client,
            TOOL_SHELL,
            json!({"action": "list", "tenant": "bob"}),
        )
        .await
        .expect_err("tenant 参数应被拒绝");
        assert!(
            error.contains("tenant") || error.contains("unknown field"),
            "实际: {error}"
        );
        assert!(
            !env.backend
                .container_names()
                .contains(&"boxes-bob".to_string()),
            "不应访问其他租户容器"
        );

        let error = call_tool(&client, TOOL_FS_READ, json!({"path": "../secret"}))
            .await
            .expect_err("越界路径应被拒绝");
        assert!(error.contains(".."), "实际: {error}");

        let error = call_tool(&client, TOOL_FS_READ, json!({"path": "missing.txt"}))
            .await
            .expect_err("不存在的文件应报错");
        assert!(error.contains("路径不存在"), "实际: {error}");

        client.shutdown().await;
    }

    #[tokio::test]
    async fn 租户隔离_文件与会话互不可见() {
        let env = TestEnv::new("mcp-isolation").await;
        env.backend.add_plan("sleep 99", MockPlan::hang());

        let alice = env.connect("alice").await;
        let bob = env.connect("bob").await;

        let result = call_tool(
            &alice,
            TOOL_FS_WRITE,
            json!({"path": "alice.txt", "content": "only alice"}),
        )
        .await
        .expect("alice fs_write 应成功");
        assert!(result.contains("bytes_written"), "实际: {result}");

        let error = call_tool(&bob, TOOL_FS_READ, json!({"path": "alice.txt"}))
            .await
            .expect_err("bob 不应读到 alice 的文件");
        assert!(error.contains("路径不存在"), "实际: {error}");
        assert_eq!(
            env.backend.container_names(),
            vec!["boxes-alice", "boxes-bob"]
        );

        let result = call_tool(
            &alice,
            TOOL_SHELL,
            json!({"action": "run", "command": "sleep 99", "session": "s"}),
        )
        .await
        .expect("alice 后台 shell 应成功");
        assert!(result.contains("s"), "实际: {result}");
        let bob_list = call_tool(&bob, TOOL_SHELL, json!({"action": "list"}))
            .await
            .expect("bob 列会话应成功");
        assert_eq!(bob_list, "没有会话");
        let alice_list = call_tool(&alice, TOOL_SHELL, json!({"action": "list"}))
            .await
            .expect("alice 列会话应成功");
        assert!(
            alice_list.contains("s\tbackground\trunning"),
            "实际: {alice_list}"
        );

        alice.shutdown().await;
        bob.shutdown().await;
    }

    #[tokio::test]
    async fn 取消前台_shell_调用会结束进程组() {
        let env = TestEnv::new("mcp-cancel").await;
        env.backend.add_plan("sleep 99", MockPlan::hang());
        let client = env.connect("alice").await;

        let shell = client
            .tools(false)
            .await
            .expect("列工具失败")
            .into_iter()
            .find(|tool| tool.name().as_str() == TOOL_SHELL)
            .expect("缺少 shell 工具");
        let arguments = json!({
            "action": "run",
            "command": "sleep 99",
            "mode": "foreground"
        });
        let handle = tokio::spawn(async move { shell.run(arguments).await });
        for _ in 0..200 {
            if env.backend.running_execs() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(env.backend.running_execs() > 0, "命令应已开始执行");
        // 丢弃调用 future 就是推理取消：客户端发 notifications/cancelled。
        handle.abort();
        let _ = handle.await;
        for _ in 0..200 {
            if !env.backend.kill_calls().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!env.backend.kill_calls().is_empty(), "取消应杀掉进程组");
        assert_eq!(env.backend.running_execs(), 0);

        env.backend.add_plan("echo ok", MockPlan::stdout("ok\n", 0));
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            call_tool(
                &client,
                TOOL_SHELL,
                json!({"action": "run", "command": "echo ok", "mode": "foreground"}),
            ),
        )
        .await
        .expect("取消后下一条命令应能立即执行")
        .expect("取消后下一条命令应成功");
        assert!(result.contains("ok"), "实际: {result}");
        client.shutdown().await;
    }

    #[tokio::test]
    async fn 处理器构造时校验租户() {
        let env = TestEnv::new("mcp-handler").await;
        assert!(BoxesHandler::new(Arc::clone(&env.service), "../bad").is_err());
    }

    /// 真实 rootless Podman 的 MCP 端到端测试：经 UDS Streamable HTTP 客户端
    /// 跑一次 `shell` 与一次 `fs_write` + `fs_read`。默认跳过（没设
    /// `IRIS_BOXES_TEST_PODMAN=1` 就直接返回 ok），变量名与 `tests/podman.rs`、
    /// `backend/podman.rs` 三处统一：
    ///
    /// ```sh
    /// podman pull docker.io/library/debian:12-slim
    /// IRIS_BOXES_TEST_PODMAN=1 cargo test -p boxes 真实_podman_mcp_端到端 -- --nocapture
    ///
    /// # 指定套接字、镜像或允许按需拉取：
    /// IRIS_BOXES_TEST_PODMAN=1 \
    /// IRIS_BOXES_TEST_PODMAN_SOCKET=unix:///run/user/1000/podman/podman.sock \
    /// IRIS_BOXES_TEST_IMAGE=docker.io/library/debian:12-slim \
    /// IRIS_BOXES_TEST_ALLOW_PULL=1 \
    /// cargo test -p boxes 真实_podman_mcp_端到端 -- --nocapture
    /// ```
    #[tokio::test]
    async fn 真实_podman_mcp_端到端() {
        if std::env::var("IRIS_BOXES_TEST_PODMAN").ok().as_deref() != Some("1") {
            eprintln!("跳过真实 Podman 测试：设置 IRIS_BOXES_TEST_PODMAN=1 后运行");
            return;
        }
        use std::collections::HashMap;

        use crate::backend::ContainerBackend;
        use crate::backend::engine::EngineBackend;
        use crate::config::{Config, current_uid_gid, default_engine_endpoint};
        use crate::daemon::{self, DaemonBackend, SocketOptions};
        use crate::tenant::{TenantAccess, container_name};
        use crate::test_util::{TempDir, connect_mcp, tool_names};

        let dir = TempDir::new("podman-mcp-it");
        let socket = std::env::var("IRIS_BOXES_TEST_PODMAN_SOCKET")
            .or_else(|_| std::env::var("IRIS_BOXES__ENGINE_ENDPOINT"))
            .unwrap_or_else(|_| default_engine_endpoint());
        let image = std::env::var("IRIS_BOXES_TEST_IMAGE")
            .unwrap_or_else(|_| "docker.io/library/debian:12-slim".to_string());
        let allow_image_pull =
            std::env::var("IRIS_BOXES_TEST_ALLOW_PULL").ok().as_deref() == Some("1");
        let config = Config {
            engine_endpoint: socket,
            image,
            allow_image_pull,
            workspace_root: dir.0.join("workspaces").to_string_lossy().into_owned(),
            socket_path: dir.0.join("boxes.sock").to_string_lossy().into_owned(),
            idle_ttl_secs: 60,
            ..Config::default()
        };
        config.validate().unwrap();
        let backend = Arc::new(
            EngineBackend::connect(
                &config.engine_endpoint(),
                config.engine_timeout_secs,
                config.engine_choice().unwrap(),
            )
            .await
            .expect("连接容器引擎失败：请先启用 podman.socket 并预载镜像"),
        );
        let service = Arc::new(Service::new(config, backend.clone()).unwrap());
        let access = Arc::new(TenantAccess::new(current_uid_gid().0, &HashMap::new()));
        let socket_path = dir.0.join("boxes.sock");
        let listener = daemon::bind_unix_with(
            &socket_path,
            SocketOptions {
                mode: 0o660,
                group: None,
            },
        )
        .await
        .expect("绑定套接字失败");
        let server = tokio::spawn(daemon::serve_unix(
            listener,
            DaemonBackend::local(Arc::clone(&service)),
            access,
        ));
        let tenant = format!("it-{}", std::process::id());
        let client = connect_mcp(&socket_path, &tenant).await;
        assert_eq!(tool_names(&client).await.len(), 8);

        let result = call_tool(
            &client,
            TOOL_SHELL,
            json!({
                "action": "run",
                "command": "echo boxes-mcp-it",
                "mode": "foreground",
                "timeout_secs": 30
            }),
        )
        .await
        .expect("shell 应成功");
        assert!(result.contains("boxes-mcp-it"), "实际: {result}");
        assert!(result.contains("退出码: 0"), "实际: {result}");

        let result = call_tool(
            &client,
            TOOL_FS_WRITE,
            json!({"path": "it/note.txt", "content": "hello podman mcp"}),
        )
        .await
        .expect("fs_write 应成功");
        assert!(result.contains("bytes_written"), "实际: {result}");

        let result = call_tool(&client, TOOL_FS_READ, json!({"path": "it/note.txt"}))
            .await
            .expect("fs_read 应成功");
        let value: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(value["content"], "hello podman mcp");

        client.shutdown().await;
        server.abort();
        service.shutdown().await;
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
