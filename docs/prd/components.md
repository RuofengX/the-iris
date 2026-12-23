# 组件契约总纲：app、infer、khala、skill、boxes

> 本文件与四份子契约（`infer.md`、`khala.md`、`skill.md`、`boxes.md`）共同构成组件级 PRD。
> 口径规则：**以当前代码可执行接口为契约基线**；旧文档中未实现或写错的条目单独列入「已知缺口与边界」，不冒充已实现能力。
> 后续修改任何对外路由、metadata 键、MCP 工具名/参数、状态字符串、文件布局或鉴权规则，必须同步修改对应 PRD 与契约测试。

## 1. 组件分层与组合关系

- `core`（`crates/core`）：公共底座，提供 `Inference` 推理循环、`Context`/`SessionStore`、MCP 客户端 `McpConfig`/`McpServer`、A2A 客户端与折叠器、协议常量、`safe_fs`、`Cancel`（即 `tokio_util::sync::CancellationToken` 的别名）。各功能组件编译期只依赖 `core`，互不直接依赖。
- `infer`（`crates/infer`）：A2A 推理服务与模型密钥边界。独占 provider 密钥，持有推理上下文；不绑定固定业务工具。
- `khala`（`crates/khala`）：图推理框架。不持有模型密钥，通过 A2A 客户端把节点推理交给 `infer`。
- `skill`（`crates/skill`）：`SKILL.md` 技能库索引与 MCP 服务。
- `boxes`（`crates/boxes`）：容器沙箱执行与沙箱内 `shell`/`fs_*` 工具服务。
- `app`（`crates/desktop`，唯一 Tauri 应用，包名与二进制 `iris-app`，库 `iris_app`）：把 `host`（原 `app-host` 装配代码）直接内嵌在 Tauri crate 中，与四个组件库和前端同处一个进程。

## 2. 协议分工契约

| 场景 | 协议 | 说明 |
| --- | --- | --- |
| 发起/续接一轮模型推理（`app`→`infer`、khala 节点→`infer`） | **A2A**（`a2a-lf` / `a2a-client-lf`，JSON-RPC 或 HTTP+JSON） | 用 A2A 标准 `contextId`（及 `taskId`）标识会话/任务；扩展参数放 `metadata` 的约定键（`iris.*`、`khala.*`） |
| 调用工具（模型→宿主聚合 MCP、`infer`→MCP、宿主→上游 MCP、khala 节点→节点 MCP） | **MCP Streamable HTTP**（`rmcp`） | 工具定义来自 `rmcp` 类型并转为 rig `DynamicTool`；只接 HTTP MCP（可经 UDS socket 转发），不支持 stdio 子进程 |
| 沙箱生命周期管理（`sandbox_*`） | **宿主本地工具 + 进程内 `boxes::service::Service`** | `sandbox_list` / `sandbox_create` / `sandbox_info` / `sandbox_delete` 是宿主聚合层工具，**不是** boxes MCP 工具 |

## 3. 元数据与身份契约（跨组件统一口径）

1. **会话标识走 A2A `message.contextId`**。不存在 `iris.contextId` metadata 键；任何组件不得把会话 id 写到虚构的 `iris.contextId` 里。
2. **已固化的 A2A metadata 键**（常量定义在 `crates/core/src/protocol.rs`）：
   - `iris.mcp`：值为 **`Vec<McpConfig>` JSON 数组**（不接受 `{servers:[...]}` 包装或单对象——那仅在 `McpConfig::list` 内部支持，未接入执行器）。
   - `iris.parent_task_id`：父任务 id 字符串（子任务谱系，校验归属主体）。
   - `iris.usage`：模型用量 JSON，由 `infer` 在终态 status/artifact metadata 写出，khala 读取。
   - `khala.node_id` / `khala.attempt` / `khala.agent_id` / `khala.role` / `khala.node_mcp` / `khala.graph_token`：khala 节点谱系与节点作用域凭据。
3. **鉴权与主体**：
   - TCP 入口一律 `Authorization: Bearer <token>`，失败返回 `401` + `WWW-Authenticate: Bearer`，不进入 MCP 会话或 A2A handler；鉴权使用常量时间比较。
   - UDS 入口不依赖 Bearer：靠套接字权限位（通常 `0660`，父目录 setgid）与 `SO_PEERCRED` uid（`infer` 用 `uid:<n>` 作主体；khala 节点端点用尝试 token 文件名作能力凭据）。
   - 各组件 token 类型不完全相同：`infer` 用自带 `http.token`/`token_file`（`token:<sha256 前8字节 hex>` 作主体，不走 `EndpointToken` 的权限校验）；`khala`、`skill` 的 `mcp_router` 用 `core::config::EndpointToken`；`boxes` TCP 路由用 `HttpToken`。**桌面 `app` 嵌入时四种 token 均由宿主启动时随机生成、只驻内存、不落盘**。

## 4. 工具命名与重名规则

- 聚合层与推理层**不静默合并同名工具**：`core::Inference` 开始前发现重名直接以 `InferError::DuplicateTool` 终止本轮（对外表现为 `TaskState::Failed`，文案含工具重名）。
- 命名空间约定（宿主侧）：本机工具 `local_*`；记忆工具 `memory_*`；配置与策略 `settings_*` / `policy_*`；沙箱生命周期 `sandbox_*`；沙箱内执行工具保持裸名 `shell` / `fs_*`；上游 `skill` 用 `skill*` / `skills_list`；`khala` 工具名与宿主内置工具无交集。
- `McpConfig.prefix_tools` 按上游配置给 MCP 工具名加前缀，合并发生在前缀之后。

## 5. 上下文与持久化所有权

| 数据 | 唯一真源归属 | 其他方不得做的事 |
| --- | --- | --- |
| 模型推理上下文 | `infer`（`infer.db`，按「主体+卡片+contextId」会话键存 rig-memory） | `app` 不得伪造模型上下文；`session.json` 只是界面快照 |
| 卡片与 provider 配置 | `infer`（`cards.db`）；运行时 API key 写 `cards_db` 同目录 `provider.key`（0600） | `config.json`、前端存储不得落 API key 明文 |
| 任务与任务归属 | `infer`（`tasks.db`） | — |
| 界面消息快照、`contextId`/`taskId` 指针、策略集、归档设置 | `app`（`config.json`、`session.json`） | 推理循环不读 `session.json` 作为模型上下文 |
| 话题归档 Markdown | `app` 管理目录 `memory/` | — |
| 图、经验、方法 | `khala`（`graphs.db`、`experiences.db`、`methods.db`） | 其他组件只能通过 khala MCP 或会话接口读写 |
| 技能正文与索引 | 正文在各根目录 `SKILL.md`；`skill` 索引库只存元数据 | 索引库不得存技能正文本体 |
| 沙箱工作目录与容器状态 | 容器引擎 + `boxes/workspaces/<tenant>` | 容器内路径必须限制在 `/workspace` |

## 6. 取消与预算不变量

1. 取消统一使用 `tokio_util::sync::CancellationToken`（`core::Cancel`），不自造标志位拼通道。
2. 推理循环**不设步数、回合数、深度、token、上下文窗口或单任务总时长的硬上限**；只响应显式取消与调用方断流（断流等价取消）。
3. 取消时的上下文自洽规则：已完成模型回复整块入栈、**半截流式回复不入栈**、**每个未完结 tool call 补齐对应结果**（取消/中断结果），保持调用与结果数量配对。
4. 连接超时/单次请求无响应超时与推理预算无关，由 provider `timeout_secs`（0 = 不限）与 MCP 超时单独控制。

## 7. 子契约索引与验收方式

- `docs/prd/infer.md`：`infer` A2A / 卡片 / provider / 上下文 / 取消契约。
- `docs/prd/khala.md`：`khala` 图谱 / 工具面 / 节点作用域 / A2A 调用契约。
- `docs/prd/skill.md`：`skill` 技能库 / 工具面 / 只读默认 / 并发写入契约。
- `docs/prd/boxes.md`：`boxes` 沙箱 / 容器后端 / 工具参数 / 回收契约。

契约验收统一要求：
1. 路由级契约用真实 `rmcp` 客户端 / HTTP 请求验证（401/200/404 与工具清单），禁止用手写假 JSON-RPC 脚本代替。
2. 工具数量与名称用常量表 + 单元测试断言（如 khala 读 15 / 写 26 / 节点 3，skill 4/7/8，boxes 8）锁定，防止悄悄漂移。
3. 序列化字符串（`ToolState`、任务状态、`ToolError` 代码、状态码字符串）用 `serde_json` 往返单测锁定。
