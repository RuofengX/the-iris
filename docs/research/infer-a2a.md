# A2A、infer 与 AgentCard 工具调研报告

> 历史调研：本书记录当时的调研结论；当前实现与决策以代码和 [`overview.md`](overview.md) 为准。

调研时间：2026-12-15。基线：`the-iris` 工作树 `8efb8c3`。只读调研，未修改项目文件，未运行构建或测试。网络可用：`a2a-protocol.org`、GitHub API、crates.io、static.crates.io 均能访问；crates.io API 需带 User-Agent。以下用【核实】表示直接查过官方规范、源码或本机文件，【二手】表示来自他人 README 或既有结论，【推测/建议】表示设计判断。

---

## 0. 结论摘要

1. **协议版本【核实】**：最新规范是 **v1.0.1**（2026-05-28 发布，前版 v1.0.0 2026-03-12，v0.3.0 2025-07-30）。线上协议版本用 `Major.Minor`，即 `"1.0"`。来源：<https://a2a-protocol.org/latest/specification/>、<https://github.com/a2aproject/A2A/releases/tag/v1.0.1>、<https://github.com/a2aproject/A2A/blob/v1.0.1/specification/a2a.proto>。
2. **Rust 选型【核实 + 建议】**：协议层优先用官方 `a2aproject/a2a-rs` 发布的 **`a2a-lf 0.4.3` + `a2a-server-lf 0.6.0` + `a2a-client-lf 0.3.0`**（Apache-2.0，活跃）。
   - 社区 `tomtom215/a2a-rust`（`a2a-protocol-* 0.16.0`，Apache-2.0）更全，有 SQLite/Postgres store、优雅关闭、TCK 自述 87/115 MUST；但非官方且带自有扩展，建议作为备选而非首选。
   - **`rig-a2a 0.47.14`**（MIT）直接命中“A2A 服务端 + 远端 AgentCard 变 DynamicTool”，但只支持 rig 0.47（当前工程是 rig-core 0.46），且服务端包装的是 `rig_agent::Agent` 自带历史，与项目“Context 是唯一状态”冲突。推荐协议用官方 SDK，客户端卡片适配在 core 做薄层；是否升级 rig 0.47 复用 `rig-a2a` 客户端需先验证。
3. **infer 架构【建议】**：以官方 `a2a-server-lf` 的 `DefaultRequestHandler` + 自研 `AgentExecutor` 桥接 `core::Inference`：
   - `contextId` 对应一个会话（一个 `Context<FileStore>` 文件），`taskId` 对应一次 `Inference` 运行；多轮用相同 `contextId` 新建 task。
   - 用官方路由：`/.well-known/agent-card.json` 卡片、`/jsonrpc` JSON-RPC、`/rest` HTTP+JSON；流式直接复用其 SSE 与多订阅广播。
   - 复用 `core` 的 `Inference`、`Context`、`Toolbox`、`McpServer`；自研部分集中在 AgentExecutor、事件映射、会话注册表、取消/递归防护、鉴权中间件、持久化 TaskStore（如需）。
   - MVP 建议 `streaming=true`、`pushNotifications=false`、`extendedAgentCard=false`，JSON-RPC + SSE 足够；gRPC 后续再说。
4. **AgentCard → DynamicTool【建议】**：一张卡一个工具，参数为通用 `{message, context_id?, task_id?}`；`skills` 写进工具描述，不按 skill 拆工具（A2A `SendMessage` 没有标准 skill 路由字段）。工具返回 JSON 摘要（`reply/context_id/state/data/files/task_id`）+ 图片内容块；失败转为工具错误。该能力放 **`core` 的 `tool` 模块**，作为 `Toolbox` 可装配组件，不放进 `Inference` 循环内部。`rig-a2a` 的 `RemoteAgent::into_tool()` 已实现类似语义，可作参考。
5. **自己调自己【建议，已按新决策更新】**：默认走本机 loopback/UDS 到自己的 A2A 服务（走标准协议，不做旁路）；子任务必须使用**独立 Context**，不共享父 Context；通过 `Message.metadata` 传任务谱系并在 infer 服务端校验父任务属于同一 principal；现行决策不设步数/深度/上下文/token 预算硬上限（见 `overview.md` 决策 3、4），自调用默认关闭（`allow_self=false`）、需要时按智能体配置开启；外层取消时显式 `CancelTask` 子任务（A2A 没有自动级联取消）。
6. **boxes【核实 + 待确认】**：本地项目和 `~/Coding` 没有同名模块；网上有多个互不相关的 `boxes` 项目（Meta FAIR 的分布式容器编排、TwillAI 的 TypeScript 沙盒 SDK、madarco 的并行沙盒 VM 等），没有唯一标准含义。“infer 内置 boxes 模块作稳健运行环境”最可能指会话运行时/监督层，也可能指沙盒执行环境（会与 toolbox 重叠），需要用户确认。
7. **最大架构风险【建议】**：khala 节点推理移到 infer 后，节点当前的进程内 `graph` 角色工具、actor 权限、工具白名单是 khala 进程内的 `DynamicTool`，**标准 A2A 不会把调用方工具定义传给远端 agent**。必须先决定节点工具如何执行（khala MCP 暴露 + per-task 凭据、或第一阶段保留 khala 本地推理），否则不能直接切换。另有官方服务端无内置 Bearer 鉴权、TaskStore 仅内存、单端点多 Agent 路由未定义等坑（`Inference` 工具执行期取消后续已实现），详见第 6 节。

---

## 1. A2A 当前规范（v1.0.1）

### 1.1 版本、权威来源与发现【核实】

| 项 | 结论 | 来源 |
|---|---|---|
| 最新规范 release | v1.0.1（2026-05-28）；v1.0.0（2026-03-12） | <https://github.com/a2aproject/A2A/releases> |
| 规范正文 | `/latest/` 由 main 构建；核心定义在 §4、§5.3、§9–11 | <https://a2a-protocol.org/latest/specification/> |
| 机器可读权威源 | `specification/a2a.proto`（`message AgentCard` 等） | <https://github.com/a2aproject/A2A/blob/v1.0.1/specification/a2a.proto> |
| 非规范 JSON Schema | `$defs.AgentCard` 含 `additionalProperties: false`；无 `required` 数组 | <https://a2a-protocol.org/latest/spec/a2a.json> |
| Agent 发现 | `https://{server_domain}/.well-known/agent-card.json`；也可用注册表或直接配置 | 规范 §8.2 |
| 版本格式 | `Major.Minor`，如 `"1.0"`；patch 不用于协商 | 规范 §3.6 |
| 版本头 | 客户端每次请求带 `A2A-Version`；空值按 `0.3` 解释；不支持返回 `VersionNotSupportedError` | 规范 §3.6.1、§3.6.2、§14.2.1 |

### 1.2 核心对象【核实】（规范 §4.1、§4.2、§4.4）

| 对象 | 关键字段（必填加粗） | 说明 |
|---|---|---|
| **AgentCard** | **name、description、supportedInterfaces、version、capabilities、defaultInputModes、defaultOutputModes、skills**；可选 provider、documentationUrl、securitySchemes、securityRequirements、signatures、iconUrl | v1.0 **没有**顶层 `url`、`protocolVersion`、`preferredTransport`、`security`。`supportedInterfaces` 第一项为首选 |
| **AgentInterface** | **url、protocolBinding、protocolVersion**；可选 tenant | 核心 binding：`JSONRPC`、`GRPC`、`HTTP+JSON`（开放字符串）。生产 HTTP 须为绝对 HTTPS URL，gRPC 为 `host:port` |
| **AgentCapabilities** | 可选 streaming、pushNotifications、extensions、extendedAgentCard | extensions 是声明扩展位置 |
| **AgentExtension** | 可选 uri、description、required、params | required=true 时客户端未激活必须报错 |
| **AgentSkill** | **id、name、description、tags**；可选 examples、inputModes、outputModes、securityRequirements | 描述性元数据；**`SendMessage` 没有 skill 选择字段** |
| **Task** | **id、status**；可选 contextId、artifacts、history、metadata | 核心工作单元 |
| **TaskState** | `TASK_STATE_UNSPECIFIED/SUBMITTED/WORKING/COMPLETED/FAILED/CANCELED/INPUT_REQUIRED/REJECTED/AUTH_REQUIRED` | 终态：COMPLETED、FAILED、CANCELED、REJECTED；中断态：INPUT_REQUIRED、AUTH_REQUIRED |
| **Message** | **messageId、role、parts**；可选 contextId、taskId、metadata、extensions、referenceTaskIds | role 为 `ROLE_USER` / `ROLE_AGENT`；服务端消息须带 contextId，有 task 时带 taskId |
| **Part** | `text` / `raw` / `url` / `data` **四选一**；可选 metadata、filename、mediaType | v1.0 已扁平化 |
| **Artifact** | **artifactId、parts**；可选 name、description、metadata、extensions | 任务输出 |
| **TaskStatusUpdateEvent** | **taskId、contextId、status**；可选 metadata | v1.0 移除旧 `final` 字段 |
| **TaskArtifactUpdateEvent** | **taskId、contextId、artifact**；可选 append、lastChunk、metadata | 文本/工件增量流 |
| **StreamResponse** | oneof：task / message / statusUpdate / artifactUpdate | 流式响应统一包装 |
| **TaskPushNotificationConfig** | **url**；可选 id、taskId、token、authentication、tenant | 推送 webhook 配置 |

**contextId 与 taskId 语义【核实，规范 §3.4.1、§3.4.2】**：
- `contextId` 是逻辑分组标识，表示同一 conversational session；不是独立资源，没有创建/删除/关闭操作。
- 客户端不提供时 agent 可生成，但必须在响应中返回；客户端提供时 agent 要么接受，要么报错，不能拒绝后又自行生成。
- 一个 task 属于一个 context；同一 context 可跨多个 task（每次新消息新建 task 是常用多轮模式）。
- 终态 task 不能继续接收消息；非终态 task 可接受后续消息。
- `ListTasks` 的 `contextId` 过滤是唯一与 context 直接相关的操作。

### 1.3 方法与传输绑定【核实，规范 §3.1、§5.3、§9–11、proto】

| 功能 | JSON-RPC 方法（v1.0 PascalCase） | REST（HTTP+JSON） | gRPC |
|---|---|---|---|
| 发送消息 | `SendMessage` | `POST /message:send` | `SendMessage` |
| 流式发送 | `SendStreamingMessage` | `POST /message:stream` | `SendStreamingMessage` |
| 查询任务 | `GetTask` | `GET /tasks/{id}` | `GetTask` |
| 列表任务 | `ListTasks` | `GET /tasks` | `ListTasks` |
| 取消任务 | `CancelTask` | `POST /tasks/{id}:cancel` | `CancelTask` |
| 订阅任务 | `SubscribeToTask` | `POST /tasks/{id}:subscribe` | `SubscribeToTask` |
| 推送配置（创建/查/列/删） | `CreateTaskPushNotificationConfig` 等 | `/tasks/{id}/pushNotificationConfigs...` | 同名 |
| 扩展卡 | `GetExtendedAgentCard` | `GET /extendedAgentCard` | 同名 |

**关键行为【核实】**：
- **SendMessage 默认阻塞**：`returnImmediately=false` 时等到终态或中断态才返回；`true` 时创建 task 后可立即返回，之后用 GetTask/SubscribeToTask。
- **流式用 SSE**：JSON-RPC 流式帧是 `data: {"jsonrpc":"2.0","id":1,"result":StreamResponse}`；REST 是 `data: StreamResponse`。事件必须按生成顺序发送；同一 task 可多个并发流并广播同样顺序；关闭单个流不影响其他流和 task 生命周期。
- **CancelTask 幂等**；终态任务再取消返回不可取消错误。
- **ListTasks**：支持 `contextId`、`status`、`pageSize`（默认 50、最大 100）、`pageToken`、`historyLength`、`statusTimestampAfter`、`includeArtifacts`。
- **错误**：`TaskNotFound`、`TaskNotCancelable`、`ContentTypeNotSupported`、`UnsupportedOperation`、`VersionNotSupported`、`ExtensionSupportRequired` 等。
- **认证安全**：生产用 HTTPS/TLS；`securitySchemes` 支持 apiKey/http/oauth2/openIdConnect/mtls；§7.6 定义任务内授权与范围约束。
- **推送通知**：可选能力；服务端 HTTP POST 推送任务更新。
- **扩展机制**：卡片 `capabilities.extensions[]` 声明；客户端用 HTTP `A2A-Extensions` 激活；扩展数据点主要是 Message/Artifact 的 `metadata`，key 用扩展 URI。**不要用顶层 `x-iris`**：官方 JSON Schema `additionalProperties:false` 会判非法。

### 1.4 v0.3 → v1.0 关键不兼容差异【核实】

| 维度 | v0.3.0 | v1.0.x |
|---|---|---|
| JSON-RPC 方法名 | `message/send`、`message/stream`、`tasks/get`、`tasks/list`、`tasks/cancel`、`tasks/resubscribe`、`tasks/pushNotificationConfig/*`、`agent/getAuthenticatedExtendedCard` | `SendMessage`、`SendStreamingMessage`、`GetTask`、`ListTasks`、`CancelTask`、`SubscribeToTask`、`CreateTaskPushNotificationConfig` 等、`GetExtendedAgentCard` |
| REST 路径 | `/v1/message:send`、`/v1/tasks/...`、`/v1/card` | 去掉 `/v1` 前缀；`/message:send`、`/tasks/...`、`/extendedAgentCard` |
| 枚举 JSON 值 | 小写（`input-required`、`user`） | ProtoJSON 大写（`TASK_STATE_INPUT_REQUIRED`、`ROLE_USER`） |
| AgentCard | 顶层 `protocolVersion`、`url`、`preferredTransport`、`additionalInterfaces`、`security`、`supportsAuthenticatedExtendedCard` | `supportedInterfaces` 数组；`securityRequirements`；`capabilities.extendedAgentCard`；顶层协议版本与 URL 字段移除 |
| Part | FilePart/DataPart 分离 | 扁平 `Part` oneof：text/raw/url/data；mediaType 通用 |
| TaskStatusUpdateEvent | 含 `final` 字段 | 移除 `final` |
| 推送配置 | 分开的 config 类型；创建请求带重复 id | 合并 `TaskPushNotificationConfig`；创建请求去重复 id；方法复数化 |
| OAuth2 | 含 implicit/password | 移除 implicit/password，新增 deviceCode/PKCE、oauth2MetadataUrl |
| ListTasks | JSON-RPC 无列表 | JSON-RPC 也有 `ListTasks`，支持 contextId/status/分页过滤 |
| 多租户 | 无统一 tenant 字段 | `AgentInterface.tenant` 与请求 `tenant` |
| 其他 | 拼写 “cancelled” | 统一美式 “canceled”；扩展与版本协商细化 |

**结论**：不能用 v0.3 卡片或方法名冒充 v1.0；本机 `a2a_gateway` 的卡片就是 v0.3 形状却写了 `protocolVersion: "1.0"`。

---

## 2. Rust 生态与可复用实现

### 2.1 官方 `a2aproject/a2a-rs`【核实，crates.io/GitHub API 2026-12-15】

| crate | 版本（发布时间） | 许可证 | 累计下载 | 范围 |
|---|---|---|---|---|
| `a2a-lf`（Rust lib 名 `a2a`） | 0.4.3（2026-11-26） | Apache-2.0 | 383,226 | A2A v1 类型、JSON-RPC 类型、错误、事件 |
| `a2a-server-lf`（`a2a_server`） | 0.6.0（2026-11-26） | Apache-2.0 | 161,472 | axum 服务：JSON-RPC、REST、SSE、任务生命周期、TaskStore、推送、扩展卡、TLS、版本检查 |
| `a2a-client-lf`（`a2a_client`） | 0.3.0（2026-11-26） | Apache-2.0 | 161,626 | 异步客户端：JSON-RPC、REST、AgentCard 解析/传输选择、SSE、鉴权拦截器 |
| `a2a-pb` | 0.4.0（2026-11-26） | Apache-2.0 | 311,108 | ProtoJSON 类型与转换 |
| `a2a-grpc` / `a2a-slimrpc` | 0.4.0 | Apache-2.0 | 较小 | gRPC/SLIMRPC binding（独立 crate） |
| 仓库 `a2aproject/a2a-rs` | — | Apache-2.0 | 130 stars；pushed 2026-12-14 | 官方 Rust SDK，多 binding |

**已确认的官方服务端能力【核实，解包 0.6.0 源码】**：
- `DefaultRequestHandler`：任务创建/续接/取消、`TaskStore`、流式广播多订阅、断线重订阅、`returnImmediately`、`A2A-Version` 校验、扩展 required 校验、推送配置、扩展卡、`RequestAuthorizer` 与拦截器。
- `jsonrpc_router` 单 POST `/`；`rest_router` 同时注册规范路径和多个兼容路径；`agent_card_router` 提供 `/.well-known/agent-card.json` 与 CORS/ETag/Cache-Control；`sse_jsonrpc_stream` / `sse_from_stream` 提供 SSE 和 15 秒 keep-alive。
- `AgentExecutor` trait：`execute(ExecutorContext) -> BoxStream<Result<StreamResponse, A2AError>>`；`cancel(ExecutorContext) -> BoxStream<...>`。`ExecutorContext` 提供 message、task_id、stored_task、context_id、metadata、user、service_params、tenant。
- `TaskStore` trait：`create/update/get/list/begin_cancel`；默认只有 `InMemoryTaskStore`（内容不跨重启）。
- 推送：`PushConfigStore`、`HttpPushSender`；扩展卡：`ExtendedAgentCardResolver`；TLS：可选 `tls` 模块（rustls）。
- **缺口/注意【核实】**：没有内置 Bearer 鉴权（只有 `RequestAuthorizer` 和 `CallInterceptor`；JSON-RPC 错误响应固定 HTTP 200）；没有内置 Host 白名单/防 DNS rebinding；默认 TaskStore 只在内存；多租户默认不隔离；只支持 v1，不提供 v0.3 适配。

### 2.2 社区实现对比【核实 + 二手标注】

| 项目 / crate | 版本 / 仓库 | 许可 / 活跃度 | 结论 |
|---|---|---|---|
| **tomtom215/a2a-rust**：`a2a-protocol-types/server/client/sdk` | 0.16.0（2026-11-19）；21 stars；活跃 | Apache-2.0 | v1.0.1；JSON-RPC、REST、WebSocket、gRPC；SQLite/Postgres store；优雅关闭；限流/审计/OTel/鉴权拦截器；README 自称官方 TCK 87/115 MUST（二手，未独立验证）。带自有扩展；非官方；若用非标准扩展会锁定 |
| **emillindfors/a2a-rs** | 0.11.0（2026-12-04）；92 stars；活跃 | MIT | A2A 1.0 + MCP 2026-07-28；三个传输；同仓库 `a2a-mcp 0.11.4` 做双向集成。可参考，不是官方 |
| **tolgaki/a2a-rs**：`a2a-rs-core` / `a2a-rs-server` | 1.0.26（2026-04-18） | Apache-2.0；较久未更新 | 停在 4 月，落后于 v1.0.1；不建议 |
| **qntx/ra2a** | 0.10.1（2026-04-08）；170 stars | MIT OR Apache-2.0 | 4 月后未发新版本；不建议新项目首选 |
| `a2a 0.1.0`（kkharji） | 2025-04-10 | 无明确 license | 已过时 |
| `a2a-mcp` | 0.11.4（2026-12-04） | MIT | 双向 A2A/MCP；不是 rig DynamicTool 适配 |

### 2.3 `rig-a2a`：直接命中，但当前版本与状态模型冲突【核实，解包 0.47.14 源码】

- 仓库：<https://github.com/pingedbrain/rig-contrib>；crate：<https://crates.io/crates/rig-a2a>；MIT；0.47.14（2026-12-03）；MSRV 1.97.1；仓库 2 stars，创建于 2026-11-26。
- 依赖：官方 `a2a-lf ^0.4`、`a2a-server-lf ^0.6`、`a2a-client-lf ^0.3`，以及 **`rig-core ^0.47.1`、`rig-agent ^0.47.1`、`rig-memory ^0.47.1`**。没有 rig 0.46 兼容版；`DynamicTool` 类型来自不同 crate 版本，不能互相传给 `core`。
- 能力：
  - 服务端：`A2aServer::new(agent, url).into_router()`，卡片在 `/.well-known/agent-card.json`，JSON-RPC 在 `/jsonrpc`，REST 在 `/rest`，v0.3 在 `/v03`；SSE、任务 get/list/cancel、按 `contextId` 的会话历史；默认限制：32 并发任务、10 分钟运行、1000 会话、32k history token、2 MiB 请求、bearer token、Host 白名单、push 默认关闭且需 bearer+HTTPS 白名单、扩展卡、扩展、OTel（可选）。
  - 客户端：`RemoteAgent::connect(url).await?.into_tool()?` 返回 `DynamicTool`；工具名由卡片名归一化为 `[a-z0-9_]`、最多 64 字符、空则 `remote_agent`；描述含卡片名/描述和 skills 列表；参数 `{message: string, context_id?: string}`；输出 JSON（`reply/context_id/state/data/files`）+ 图片内容块（≤5 MiB）；默认超时 300 秒；支持 v1.0 和 v0.3；卡片上限 1 MiB。
- **不能直接用于本项目的原因**：
  1. 当前工程 `rig-core = "0.46"`，`rig-a2a` 需要 rig 0.47。
  2. 服务端包装 `rig_agent::Agent` 及其自身历史模型，不是 `core::Inference` + `Context` 唯一状态。
  3. 客户端工具没有自调用递归深度、任务取消级联（`RemoteAgent` 没有公开 cancel 方法；dropping HTTP 不会取消远端 task）；没有把 `taskId` 返回给模型。
  4. 项目很新（2 stars，首个 release 2026-11-26）。

**建议**：把 `rig-a2a` 当作客户端适配的参考实现；是否升级 rig 0.47 后复用 `RemoteAgent` 客户端，作为独立升级验证选项；服务端仍用官方 `a2a-server-lf` + 自研 `AgentExecutor`。若坚持 rig 0.46，则在 `core` 写薄适配，并在提交信息说明“无法复用 rig-a2a：版本不兼容 + 状态模型不兼容”。

### 2.4 本机 `~/Coding/a2a_gateway/gateway` 的实现与可复用性【核实】

- 工作区成员：`a2a-envelope`、`a2a-table`、`a2a-auth`、`a2a-gw`；Apache-2.0；Rust 2024；声明了 `a2a-lf = "0.3"`，但源码没有使用 `a2a_lf` / `a2a::`；协议处理是手写 JSON-RPC 与自定义信封。
- 实现的 A2A 面：`POST /` JSON-RPC 2.0、`GET /.well-known/agent-card.json`；没有 REST、没有 gRPC。`A2A-Version` 必须精确等于 `"1.0"`。流式支持 `SendStreamingMessage` / `SubscribeToTask` 识别，转发上游 SSE 帧；有空闲超时、流数量限制、背压和 pending 存储。鉴权/治理：Authorization 头 + MySQL 主体/授权/限流/审计；按路由方法白名单；`X-A2A-Route` 选择路由。跨域边界用自定义 `Envelope` v1（Ed25519 签名、分片、确认水位）。
- 卡片问题：硬编码 `"protocolVersion": "1.0"`、`"url": "/"` 等 v0.3 形状；不能作为 v1.0 卡片范例。
- 可复用性：**不建议复用**作为 infer 的 A2A 协议层（没用上 `a2a-lf`、缺 REST/完整 v1 语义、卡片不合规、与 MySQL/sqlx 强耦合）。**可借鉴**：版本头校验、Bearer 鉴权返回 HTTP 401、方法白名单、SSE 空闲超时/流限额/背压、审计、流式 pending 管理。

---

## 3. 用现有 rig 0.46 + core 实现 infer 的可行架构

### 3.1 现状与约束【核实】

- `crates/core/src/infer.rs`（当前语义）：`Inference` 持有 `DynModel<Completion>`、`Vec<DynamicTool>`、唯一 `Context`、可选温度/`Cancel`/`TaskScope`/`step_hook`；没有 `max_tokens`，也不设步数/深度/超时硬上限。`run`/`run_streaming` 每步把回复整块写回 Context、执行工具并写回结果；流事件原样透传 `rig_core::streaming::Item<StreamEvent>`，只用于显示；另有工具结果回调与每步 `step_hook`。取消句柄直接复用 `tokio_util::sync::CancellationToken`（可克隆、可 `cancelled().await`），不是 `AtomicBool`；检查点包括每步开始、每个流项后、工具执行前后与**工具执行期间**（用 `select!` 与取消竞争，取消时 drop 工具 future 并为未完成调用补一条“已中断”工具结果）。每次执行工具都会注入可序列化的 `TaskScope` 与运行时 `Cancel` scope（`ToolContext::scope::<Cancel>()`）。流式回调同步执行在推理任务线程。
- `crates/core/src/context.rs`：`Context<FileStore>` 按 JSONL 消息行存对话；`FileStore` 按间隔落盘并在 Drop 时同步刷新。Context 是普通可变对象，非线程共享；并发写需要外部串行化。
- `crates/core/src/config.rs`：配置只有 provider/providers/agent/storage/mcp/daemon，无 infer 配置；`Provider::api_key()` 只读环境变量，没有凭证文件支持。
- `crates/core/src/tool/mod.rs`：`Toolbox` 包装 `Vec<DynamicTool>`；`mcp.rs` 通过 `rig-rmcp` 把 MCP 工具适配为 `DynamicTool`，支持 stdio 与 Streamable HTTP；`ShellTool` 是本地进程外壳。
- `crates/irish/src/main.rs`：启动时构建 `Vec<DynamicTool>`（shell + MCP），Session 持有模型/工具/系统提示；TUI 用 `Inference::run_streaming`。
- `crates/khala/src/graph/executor.rs`：每次节点尝试新建节点上下文文件、`Context<FileStore>`，调用 `Inference::new(model, context).with_tools(tools).with_cancel(...)`，持全局模型并发信号量；节点工具由 `graph_tools` 提供，包括 `graph` 角色工具、白名单 MCP 工具和可选 shell。
- `crates/khala/src/daemon/registry.rs`：khala 自己用 `Config::build_model` 调模型，`App::from_config` 连接 MCP 并调 `graph_tools`。

### 3.2 推荐分层与复用/自研边界

新建 `crates/infer`（二进制 crate，加入 workspace，依赖 `core`）：

| 层 | 推荐实现 | 复用/自研 |
|---|---|---|
| 协议类型、错误、JSON-RPC 类型 | `a2a-lf 0.4.3`（package rename `a2a`） | 复用 |
| HTTP 服务、路由、SSE、任务生命周期、TaskStore trait、推送、扩展卡、版本检查 | `a2a-server-lf 0.6.0` + `axum` | 复用 |
| A2A 客户端（irish/khala 或 infer 自调用） | `a2a-client-lf 0.3.0` | 复用 |
| Agent 执行桥接 | 自研 `InferExecutor: a2a_server::AgentExecutor`：接收 `ExecutorContext`，按 `context_id` 找/建会话，跑 `core::Inference`，把事件转成 `StreamResponse` | 自研（项目独有编排） |
| 会话与上下文 | 自研 session registry：`contextId -> Session`（`Context<FileStore>` + 队列 + 元数据）；文件路径 `<state_dir>/contexts/<safe-id>.jsonl` | 复用 `Context<FileStore>`，自研注册/调度 |
| 模型 | `core::config::Config::build_model`；每 agent 配置模型引用；infer 独占凭证 | 复用/小改 config |
| 工具 | 每个 agent 装配 `Toolbox`：MCP（skill/toolbox/khala）、shell（如需要）、A2A 卡片工具 | 复用 `McpServer`、`DynamicTool`；新增卡片适配 |
| 卡片 | 自研从配置生成 `AgentCard`（`StaticAgentCard` 或动态 producer） | 自研生成逻辑，类型复用 |
| 鉴权 | axum middleware（Bearer，cards 公开；或 `RequestAuthorizer`） | 自研薄中间件 |
| TaskStore | MVP `InMemoryTaskStore::with_terminal_task_limit`；需跨重启则实现 `TaskStore`（文件/SQLite） | 复用 trait；持久化自研 |
| HTTP 服务/关闭 | `axum::serve(listener, app).with_graceful_shutdown(...)`；TLS 可选 `a2a-server-lf` tls/rustls 或反代 | 复用/自研启动与关闭 |
| systemd/凭证 | `infer serve`；读取 `$CREDENTIALS_DIRECTORY`/`api_key_file`（需给 `Provider` 增加支持） | 自研配置读取 |

**路由结构建议**：

```
/.well-known/agent-card.json  -> agent_card_router(StaticAgentCard(card))
/jsonrpc                      -> jsonrpc_router(Arc<DefaultRequestHandler>)
/rest                         -> rest_router(Arc<DefaultRequestHandler>)
```

卡片 `supportedInterfaces` 可写 `{base}/jsonrpc`（JSONRPC）与 `{base}/rest`（HTTP+JSON），`protocolVersion: "1.0"`。`a2a-client-lf` 的 `A2AClientFactory::create_from_card` 会按卡片 `supported_interfaces` 选可用传输，并自动发 `A2A-Version: 1.0`。

**必须自研的最小部分**：`AgentExecutor` 与会话调度/事件翻译；卡片配置生成；卡片→`DynamicTool` 适配；自调用递归防护/取消级联；本地 Bearer/Host 中间件；可选持久化 TaskStore、credential 文件读取。

### 3.3 任务/会话映射

- **一个 `contextId` = 一个会话 = 一个 `Context<FileStore>`**，持久化在 infer state 目录。`contextId` 做安全化：限制字符集和长度（如 1–128 个 `[A-Za-z0-9_-]`），或哈希映射到内部文件名，防止路径穿越。
- **一个 A2A `Task` = 一次 `Inference` 运行**。首次请求没有 `taskId`：handler 生成新 taskId；若 `message.contextId` 为空，handler 生成新 contextId 并返回。后续轮次带上次 contextId 发新消息，新建 task，使用同一会话文件。正常一次运行到终态，多轮用同一 contextId 新建 task。
- **会话内串行**：同一 `contextId` 同时只能有一个推理运行（队列或 actor + mpsc 通道）；不同 contextId 并发，全局用 `Semaphore` 限并发。
- **消息到 Context**：`text` → `UserContent::text`；`data` → 序列化为 JSON 文本（或结构化 content）；`raw`/`url` 文件按 mediaType 映射为 image/audio/video/document（rig-a2a 的 `parts.rs` 是参考）；不支持的 mediaType 返回 `TaskState::Rejected` 或 Failed。
- **系统提示**：每个 infer agent 配置对应自己的 system prompt 和工具；会话首次创建时写入 `Message::system`；后续复用。
- **任务状态映射**：`TaskState::SUBMITTED` 由 handler 创建；`Inference` 开始后发 `WORKING`；

| `Inference` 结果 | A2A 终态/事件 |
|---|---|
| `End::Answer` | 最终 artifact（lastChunk=true） + `TASK_STATE_COMPLETED` |
| `End::UnresolvedToolCalls` | `TASK_STATE_FAILED`（状态消息说明无工具可用） |
| `End::Failed(stop)` | `TASK_STATE_FAILED`（状态消息给可行动原因，不泄露 provider 原始错误） |
| `End::Cancelled` | `TASK_STATE_CANCELED` |
| `End::AlreadyAnswered` | 返回 `COMPLETED` + 现有回答，或 `FAILED` 明确说明 |
| `InferError::EmptyContext/MissingPrompt/Model/Context` | `TASK_STATE_FAILED`；服务端日志记录详情，客户端见简短原因 |

### 3.4 流式事件映射（rig → A2A SSE）

1. 开始时 `StreamResponse::Task(Task{state: Working, ...})`——让 `returnImmediately` 立即返回 taskId/contextId。
2. `Item::Event(StreamEvent::Text { text, .. })` → `StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent { artifact_id: "response", parts: [Part::text(text)], append: 首个 false 后续 true, last_chunk: false })`。
3. `Inference` 完成时，用最终 `Run::answer()` 生成替换式 artifact update（`append: false`, `last_chunk: true`，含最终文本及图片 Part），然后 `StatusUpdate(TaskState::Completed)`。这样中间步骤文本不会污染最终答案。
4. `End::Failed`/`Canceled` 发对应 `StatusUpdate`（带状态消息）。
5. `Reasoning` 事件默认**不转发**，避免泄露内部推理；工具调用/结果没有 A2A 原生事件，MVP 可忽略，或用 `TaskStatusUpdateEvent` 的 `status.message`/`metadata` 标记；不要伪造工具事件。
6. 回调中不要阻塞：用 `tokio::sync::mpsc` 把 `StreamResponse` 发给返回给 server 的流（`futures::stream::unfold` 或 `ReceiverStream`）。

### 3.5 取消、并发与错误

- **取消链路**：`CancelTask` 到达 → handler 先把 TaskStore 原子置 `CANCELED`，再调 `executor.cancel(ExecutorContext)`，并把 cancel stream 事件广播给订阅者。executor 维护 `task_id -> Cancel + AbortHandle`；`cancel` 中置位 `Cancel`，让 `Inference` 在下一个检查点收手；若超时仍未结束（卡在工具内部），再 `abort()` 任务并补发 Canceled（确保 `Context` 被 drop/显式 flush）。**当前实现已在工具执行期竞争取消**：`Inference` 用 `tokio::select!` 监视 `Cancel`，取消时 drop 工具 future 并为未完成调用补一条“已中断”结果，保证调用/结果数量相等；卡片工具通过 `ToolContext::scope::<Cancel>()` 读取取消并在自己被 drop/取消时发远端 `CancelTask`。
- **断线**：官方 handler 的 execution 独立 spawn；客户端断开 SSE 不会自动停止任务，`SubscribeToTask` 可重连；不要把推理任务绑定到单个 HTTP 响应生命周期。
- **并发**：`max_concurrent_tasks` 在 executor 准入阶段用 `try_acquire`，满则直接 `Rejected`（避免排队和嵌套死锁）；同一 `contextId` 串行；全局模型并发用 `Semaphore`；长任务超时（参考默认 600 秒）转 Failed 并触发取消；会话数/terminal task 上限。消息处理期间不要持锁 await 外部工具/子任务；会话 actor 用通道串行处理请求。

### 3.6 以 HTTP 服务供 systemd 运行

- 二进制：`infer`（建议子命令 `infer serve`，参数 `--config`，复用 `core::config` 增加 `[infer]` 段：listen addr、agent 列表、state_dir、max_concurrency、max_run_duration、bearer token 环境变量/credential、terminal_task_limit 等）。
- 监听：本机建议 `127.0.0.1:<port>`；卡片 URL 配成 `http://127.0.0.1:<port>`。**规范偏差**：规范 §4.4.6 要求生产 HTTP 接口 URL 为绝对 HTTPS；本地 loopback 可信边界下用 HTTP + Bearer 是工程折中，需明确记录；跨主机/多用户访问启用 TLS（`a2a-server-lf` 提供 rustls `tls` 模块或前置反代）。
- systemd（历史草案）：`iris-infer.service`，专用用户或 `DynamicUser=yes`，独占 provider API key，用 `LoadCredentialEncrypted=`/`$CREDENTIALS_DIRECTORY`；`Restart=on-failure`、`TimeoutStopSec=15`；`StateDirectory=iris-infer`、`NoNewPrivileges=yes`、`ProtectSystem=strict`、`ProtectHome=yes`、`PrivateTmp=yes`。当前实现已落地 credential 文件读取：`Provider::api_key` 按 `api_key_file` → `IRIS_API_KEY_FILE` → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `api_key_env` 查找；实际部署用静态系统用户 `iris-infer`，不用 `DynamicUser=`；配置只走环境变量（没有 `--config`）。
- 优雅关闭：监听 SIGTERM/SIGINT → 停止接受新请求 → 取消在飞任务（给 `Cancel`，短超时等待）→ flush 所有 Context<FileStore> → 退出。axum `with_graceful_shutdown` 可停接受，但正在运行的推理任务需要自己的任务注册表取消。若未来做 socket activation，官方 axum 组合没有现成 `sd_listen_fds`，需额外 `listenfd` 集成，建议先 `Type=simple`。
- 健康检查：可加 `/healthz`（官方 `a2a-server-lf` 没有内建）。
- 多用户/多客户端：HTTP 本机端口所有用户可访问 localhost；用 Bearer token（文件权限 0600）或 Unix 用户组限制；按用户隔离会话需设计 contextId 命名空间与鉴权。

### 3.7 khala / irish 边界与最大风险

- **khala 节点推理迁移【关键阻塞点】**：
  - 现有 khala 节点在 `crates/khala/src/graph/executor.rs:801-844` 用 `Inference`，工具来自 `ToolsFactory`：`graph` 角色工具绑定 `GraphHandle` 与 `Actor`，外部 MCP 工具按 `Agent.tools` 白名单过滤，shell 可选（`daemon/tools.rs`）。这些 `DynamicTool` 回调在 khala 进程内，**A2A `SendMessage` 只携带消息，不携带调用方工具定义**。
  - 方案 1（推荐先做 MCP 桥）：khala 暴露受限 MCP 端点（已有 `graph` MCP 工具，但当前外部 MCP 等同 system actor；需要按会话/节点签发 scoped token 并让 `graph` 操作按调用者身份受限），infer 的节点 agent 通过 `core::McpServer` 连接该 MCP，并用 A2A 消息 metadata/提示说明 graph id、node id、actor。
  - 方案 2：第一阶段保留 khala 本地推理，只在 khala 需要委派子 agent 时通过 A2A 卡片工具调用 infer；等 MCP scoped graph 工具做完再迁。
  - 方案 3：khala 发送完整消息历史给 infer 的“纯补全”技能并回收 tool calls，要求非标准协议回传 tool call，不建议。
  - 需要用户决策：节点工具（尤其 `graph` 写操作的 actor 权限）如何跨服务执行；否则“khala 推理由 A2A 交给 infer”会在第一步卡住。
- **irish**：现有 `Session` 在启动时构建 `Vec<DynamicTool>`，可以在 `build_tools` 里加载 infer 的 AgentCard 并加入卡片工具；本地 `Inference` + 本地 shell/MCP 工具保留。远程工具在模型工具循环中只返回最终结果，TUI 的流式文本不会展示远端中间输出。若希望 irish 交互主循环直接显示 infer 的流式回答，则需 irish 直接调用 `a2a-client-lf` 的 `SendStreamingMessage` 并订阅 SSE，而不是仅作为 DynamicTool；可同时保留“A2A 默认工具”用于模型主动委派。需要明确交互方式。
- 其他服务：infer 的 agent 通过 `core::McpServer` 连接 `skill`、`toolbox`、`khala` 的 MCP；toolbox 的 rootless Podman 沙盒是工具执行边界，infer 只做推理调度；如果 boxes 指沙盒，则会与 toolbox 重复。

---

## 4. AgentCard 即 DynamicTool（含“自己调自己”）

### 4.1 映射规则【建议，参考 rig-a2a 实现】

| 问题 | 建议 |
|---|---|
| 一张卡一个工具还是按 skills 拆 | **一张卡一个工具**。A2A `SendMessageRequest` 没有 skill 选择字段；skills 只是描述性元数据；按 skill 拆会产生多个 schema 相同的工具且需要自造路由。MVP 不拆 |
| 工具名 | 由 `card.name` 生成并归一化：小写 ASCII 字母/数字/下划线，其他字符替换 `_`，截断到 64，首尾 `_` 去掉；空则回退 `remote_agent`。**冲突处理**：建议默认加前缀 `a2a_` 或 `a2a_<slug>_`，冲突时追加 URL 哈希短后缀；允许配置显式别名 |
| 工具描述 | 包含卡片 `name`、`description`、各 skill 的 `name: description`（可选 tags/examples）；限制长度；标注“远程 A2A agent，传 context_id 可续聊” |
| 参数 schema | 通用对象：`message`（string，必填）、`context_id`（string，可选，续聊）、`task_id`（string，可选，仅续接非终态 task）、可选 `data`（object，结构化输入）；`additionalProperties: false` |
| 卡内容信任 | 卡片描述和技能文本会进入模型提示，属于不可信输入；做长度截断和提示注入隔离说明；卡片获取失败/超过 1 MiB 应报错或不注册工具 |

### 4.2 一次工具调用如何对应 A2A 操作【建议】

- **默认（阻塞）**：`SendMessage`（`configuration.returnImmediately=false`）等到终态或中断态，构造 `Reply` 返回模型。
- **流式**：若卡片 `capabilities.streaming=true`，用 `SendStreamingMessage`（SSE）跟随事件；累积 artifact 文本/数据/文件，直到终态。
- **先返回 taskId 再订阅/轮询**：`SendMessage` 带 `returnImmediately=true` 立即拿到 Task（含 taskId/contextId），然后 `SubscribeToTask` 或 `GetTask`。这对“可取消”最友好，适合作为卡片工具内部实现：先拿到 taskId，登记到取消表，再消费流/轮询。
- **取消**：A2A 没有“随连接自动取消”；需要显式 `CancelTask(taskId)`。工具应在拿到 taskId 后保存 `task_id + cancel_handle`；父 `Inference` 被取消或工具超时时调用 `CancelTask`（幂等），并等待/返回 `CANCELED` 状态。若使用阻塞 `SendMessage`，拿不到 taskId 就无法取消远端任务——因此**卡片工具推荐使用流式或 `returnImmediately`**。
- **查询**：`GetTask` 用于非流式/断线重连/轮询最终状态；`ListTasks` 可按 `contextId` 找任务（一般不需要）。
- **返回值给模型**：
  - 成功/中断：`ToolOutput::content`，第一块 JSON：`{ "reply": "<最终文本>", "context_id": "...", "task_id": "...", "state": "TASK_STATE_COMPLETED", "data": [...], "files": [...] }`；模型后续可把 `context_id` 传回来续聊。
  - 图片：以 rig `ToolResultContent::Image` 追加（≤5 MiB 内联；URL 图片可给 URL）；小型文本文件（如 ≤20k 字符）可内联，大文件只给引用与大小。
  - 非终态中断（`INPUT_REQUIRED` / `AUTH_REQUIRED`）：返回成功工具结果但含 `state` 和 message，或按失败返回并附状态。
  - 失败：`ToolExecutionError`，消息包含 `state` + 服务端安全错误消息（不含 provider 原始错误/密钥）。
  - 注意 protobuf `Struct` 数值经 JSON 可能变浮点（`42` 可能返回 `42.0`）。

### 4.3 自己调用自己的语义与防护【建议】

- **路径**：默认让自身的 AgentCard 也生成一个 `RemoteAgent` 工具，工具通过本机 loopback HTTP 请求 infer 自己的 A2A 端点（与外部客户端同一代码路径、同一协议验证），带 Bearer token。不做绕过协议的“同进程直接调函数”旁路；测试可用内存 transport 或本地 mock server。
- **递归与循环防护**（A2A 协议本身没有；以下按现行决策更新：不设一刀切深度/时间/预算硬上限，自调用默认关闭，见 `overview.md` 决策 3、4）：
  - **服务端谱系**：维护服务端 task 谱系表 `taskId -> parentTaskId/rootTaskId/depth`。创建 task 时从 `message.metadata` 读取父 taskId（如 `metadata["iris"]["parentTaskId"]`），校验父任务存在且属于同一 principal，计算 `depth` 供观测与 `TaskScope` 使用；**不按深度拒绝**（决策明确不设深度硬上限）。不要只信任客户端传的 depth 数字；服务端重算。
  - **工具侧作用域**：构建每任务工具时，把当前 `taskId/contextId/depth/rootTaskId` 绑定进自调用卡片工具（每次运行用带 scope 的工厂重建工具列表，而不是全局静态工具）；**自调用默认关闭（`allow_self=false`）**，需要时按 Agent 配置开启。
  - **限制**：不设每根任务最大子任务数或 wall-clock deadline 硬上限；并发上限与 `max_contexts` 只是容量保护，按部署配置，不是推理预算。
  - **并发/死锁**：服务端并发准入用 `try_acquire`（满则 Rejected），并避免父任务占满许可等待子任务；不能假设存在最大递归深度可用来预留槽位；同一 context 的串行锁绝不能跨子任务调用持有——自调用使用独立 context。
  - **上下文隔离**：子任务必须使用**新的 contextId**（不能复用父 contextId）。父 `Context` 正停在 assistant tool_call（无 tool result）处，子任务若向同一 Context 追加消息会破坏消息序列；子任务应是独立会话，只通过工具输入消息获得必要信息（或 `referenceTaskIds` 引用父任务，但不共享可变文件）。
  - **取消传播**：父任务被 `CancelTask` 或模型/工具取消时，取消所有在飞子任务：服务端可按 task 谱系表遍历调用子任务取消，或取消时置位根取消标记；工具侧在父 `Cancel` 置位时调用 `CancelTask(childTaskId)`。当前 `Inference` 在工具执行期用 `select!` 响应取消，并把 `Cancel` 作为运行时 scope 注入 `ToolContext`（`context.scope::<Cancel>()`，可直接 `cancelled().await`）；`Cancel` 是 `tokio_util` 的 `CancellationToken`，不是 `AtomicBool`。
  - **循环检测**：可选维护调用链 agent 标识/卡片 URL 的循环检查；不是硬上限：主要靠自调用默认关闭、显式开启与取消传播。
  - **工具名/卡片**：自调用卡片工具与外部卡片工具同样生成；不要因“自己”特殊放行无限递归；默认关闭（`allow_self=false`），需要时按 Agent 配置开启。

### 4.4 归属：core 还是各服务外部装配【建议】

**推荐：放 `core` 的 `tool` 模块（通用卡片→DynamicTool 适配器），不放进 `Inference` 循环内部。**

- 理由：`Inference::with_tools` 已接受任意 `DynamicTool`，循环本身不应知道 A2A 协议；`core` 已有 `Toolbox`、`McpServer` 适配模式；`Toolbox` 是统一装配点，卡片工具作为其中一个来源，infer/irish/khala 节点都能复用。
- 具体实现：`crates/core/src/tool/a2a.rs`（或独立模块）：`AgentCardTool::new(card, client, policy)` → `DynamicTool`；`Toolbox::a2a_card(...)` 或 `Toolbox::a2a_cards(cards)`；依赖 `a2a-lf` + `a2a-client-lf`（轻量，不引入 axum/server）。若未来升级 rig 0.47，可在该适配器内部委托给 `rig_a2a::RemoteAgent::into_tool()`，保持上层 API 不变。
- 自调用策略（深度、取消、隔离）作为适配器的 `policy`/`RunScope` 参数，由 infer executor 在每次任务构造工具时注入；`Inference` 不需要知道 A2A。
- 与 MCP 工具的关系：二者都产出 `DynamicTool`，并存于 `Vec<DynamicTool>`。MCP 工具 = 能力/动作（shell、文件、skill、toolbox 沙盒、khala 图查询）；A2A 卡片工具 = 委派给另一个完整 agent。不要用 MCP 包装 A2A agent 作为首选。
- 与现有工具名冲突：MCP 已有 `<server>__` 前缀（`core/src/tool/mcp.rs`），khala 保留 `graph`/`shell` 名字；A2A 工具建议默认 `a2a_` 前缀并统一冲突处理。
- 必要的 `Inference` 通用增强：工具执行期间响应取消（`select!` / 传取消上下文）、可选把调用 ID/任务 scope 放入 ToolContext；这不属于 A2A 特有逻辑，但缺了它卡片工具取消传播做不好。

### 4.5 对 infer 服务侧的要求【建议】

- 暴露自身 AgentCard：`/.well-known/agent-card.json`，v1.0 字段完整；`supportedInterfaces` 至少 JSONRPC（可选 HTTP+JSON）；`capabilities.streaming=true`、`pushNotifications=false`（MVP）；skills 与 agent 能力一致；Bearer 则填 `securitySchemes` + `securityRequirements`。
- 任务/会话：`contextId` 对应持久化 Context；`taskId` 对应一次推理；支持 `GetTask`、`ListTasks`（按 contextId 过滤）、`CancelTask`、`SubscribeToTask`、`SendStreamingMessage`；`returnImmediately` 支持（先发 Working Task 事件）。
- 流式：SSE 顺序事件；artifact 增量与最终替换；多订阅者广播；客户端断开后任务继续，可重连。
- 取消：`CancelTask` 置位 `Cancel`，推理在检查点停止并返回 `CANCELED`；卡在工具时需超时/abort 兜底；取消子任务显式 `CancelTask`。
- 并发：全局并发上限、每 context 串行、自调用深度/预算、超时、max_contexts、terminal task 上限；准入失败明确 `Rejected`/`Failed` 而不是挂起。
- 自调用所需元数据：接受 `message.metadata` 中的谱系字段（如 `iris.parentTaskId`、`iris.rootTaskId`、`iris.deadlineAt`），服务端权威计算深度并返回/传递；可声明一个 `capabilities.extensions` 扩展（URI 如 `https://iris.local/extensions/task-lineage/v1`）记录约定；不要用顶层 `x-iris` 卡片字段。
- 安全：本地 loopback + Bearer；Host 校验（防 DNS rebinding）；限制请求体大小；不转发 reasoning；远端卡片/工具结果不可信输入。

---

## 5. `boxes` 调研【核实 + 推测】

### 5.1 本地与网上查到的同名项目

- **本地**：`grep -RIl agentbox` 在 the-iris 工作区和 `~/Coding` 无相关项目；仅 `~/Coding/hermes-agent/website/src/data/userStories.json` 提到 `agentbox.id`（邮件服务，与运行环境无关）。crates.io 无同名 Rust crate。【核实】
- **网上 GitHub 搜索（2026-12-15）【核实】**：
  - `facebookresearch/agentbox`（33 stars）：Meta FAIR 的分布式容器编排器，面向 HPC/Slurm，用 Apptainer 隔离、支持无 root/fakeroot、Python；README 称 under construction。最接近“稳健运行环境/容器编排”，但 Python/HPC，不是可嵌入 Rust 模块。
  - `TwillAI/agentbox-sdk`（166 stars）：TypeScript SDK，在 Docker/E2B/Modal/Daytona/Vercel 沙盒中运行编码 agent；WebSocket/HTTP 控制。
  - `madarco/agentbox`（600 stars）：并行沙盒 VM 中运行多个 agent 的 TypeScript 工具。
  - `rcarmo/agentbox`（155 stars）：Docker 化编码 agent 沙盒。
  - 另有 `savannahfeder/agentbox`、`devilcoolyue/agentbox`、`Michaelliv/agentbox`、`langgenius/dify-agentbox`、`thecodacus/agentbox`、`shenxianpeng.dev/agentbox` 等。
  - 没有统一规范或官方“boxes”概念，全是同名不同项目。

### 5.2 可能含义与建议

1. **会话/任务运行时监督层**（最贴合 infer）：管理多个 A2A 会话/任务的生命周期、上下文持久化、每 context 串行队列、取消、超时、并发、优雅关闭、崩溃恢复、配额；类似 khala 的每图 session actor。与 toolbox 不重叠，推荐按这个理解，并可命名为 `boxes`。
2. **沙盒化执行环境**：隔离文件系统、进程、网络，运行 agent 工具或代码。这**与 toolbox（rootless Podman 沙盒 MCP）职责重叠**；infer 若内置沙盒会形成两个执行边界，需明确分工（toolbox 负责受控工具执行，infer 的 boxes 只负责会话运行时）。
3. **集成外部 Boxes 项目**：语言/平台/架构都不匹配，不能作为 Rust 内置模块直接复用；若用户指某个具体项目需要给出链接。

**需要用户确认**（见第 6 节问题 1）。

---

## 6. 推荐方案、风险清单与待确认问题

### 6.1 推荐方案（可决策版）

1. **协议标准**：实现 A2A **v1.0.1 线协议 `1.0`**；用官方 `a2a-lf`/`a2a-server-lf`/`a2a-client-lf`。不要复用 `a2a_gateway` 的卡片或不完整服务端；若需支持 v0.3 客户端，单独做 v0.3 适配面。
2. **SDK 选型**：首选官方三件套（Apache-2.0、官方维护、v1.0、JSON-RPC+REST+SSE+任务生命周期+扩展点齐全）。次选 `tomtom215/a2a-protocol-* 0.16.0`，仅当确实需要 SQLite/Postgres TaskStore、内建鉴权/限流、优雅关闭等运维特性，并接受非官方与自有扩展；先用官方 SDK 做 MVP。`rig-a2a` 仅作参考或升级 rig 0.47 后复用客户端 `RemoteAgent`；不采用其服务端包装 `rig_agent::Agent`。
3. **infer 边界**：新建 `crates/infer`，复用 `core::Inference/Context/Toolbox/McpServer`；自研 `AgentExecutor` 桥接 + session registry + 事件翻译 + 取消映射 + 鉴权中间件 + 可选持久化 TaskStore。`contextId` = 会话文件；`taskId` = 一次推理；同 context 串行、跨 context 并发；全局并发信号量 + 超时 + terminal task 上限。路由：`/jsonrpc`、`/rest`、`/.well-known/agent-card.json`；MVP 只 JSON-RPC + SSE；`pushNotifications=false`、`extendedAgentCard=false`。部署：`infer serve` 系统服务，loopback TCP + Bearer；凭证用 systemd credentials（需给 `Provider` 加 credential 文件读取）；SIGTERM 优雅取消并 flush Context；TLS 留到跨主机场景。
4. **AgentCard 工具**：在 `core/src/tool/a2a.rs` 提供卡片→`DynamicTool` 适配（基于 `a2a-client-lf` + `a2a-lf`，或升级 rig 0.47 后委托 rig-a2a 客户端），接入 `Toolbox`。一张卡一个工具，命名归一化 + `a2a_` 前缀 + 冲突处理；参数 `{message, context_id?, task_id?}`；工具内部用流式或 `returnImmediately` 拿到 taskId，支持取消；返回 JSON 摘要 + 图片；失败转为工具错误。不把 A2A 逻辑塞进 `Inference` 循环；但建议给 `Inference` 加通用取消传播（工具执行期间可取消）。
5. **自调用**：默认允许但受限，或配置 `allow_self=false`；走本机 loopback A2A；子任务独立 context；服务端权威计算深度（metadata 谱系 + 扩展声明）；maxDepth/超时/每根任务预算/并发上限；父取消显式 `CancelTask` 子任务；工具按每次任务 scope 构造，绑定 taskId/depth/cancel。
6. **khala**：先不要切断 khala 本地节点推理。把“节点工具如何跨 A2A 执行”作为独立设计任务：把 `graph` 角色工具与外部白名单工具通过 khala MCP 暴露为按任务/节点限制的 scoped MCP，infer 节点 agent 作为 MCP 客户端调用；或者第一阶段 khala 保留本地推理、仅对子代理委派使用 A2A。明确 actor 权限与凭据后，再把节点推理整体迁到 infer。
7. **irish**：把 infer 的 AgentCard 作为默认工具（`build_tools` 时加载卡片加入 `Toolbox`）；本地 `Inference`/TUI 保留；若需要交互式流式显示 infer 回答，增加直接 A2A streaming 客户端路径，与“作为工具委派”并存。
8. **boxes**：先向用户确认定义；若指会话运行时监督层，可直接作为 infer 内部模块名（session registry + 任务生命周期 + flush/恢复）；若指沙盒，则明确与 toolbox 的分工，不要重复实现。

### 6.2 风险与坑（按严重度）

1. **khala 节点工具无法穿过标准 A2A（高）**：`graph` 角色工具绑定 khala 的 `GraphHandle`/actor 权限，A2A 不会把调用方 `DynamicTool` 传给 infer。必须先设计 MCP scoped tool 或保留本地推理。
2. **自调用递归/死锁/取消（高）**：A2A 无取消级联；父任务占满并发许可再等子任务会死锁；共享父 Context 会破坏消息序列。现行决策不设深度/时间/预算硬上限，自调用默认关闭；已实现工具执行期 `select!` 取消、`Cancel` 运行时 scope 与中断结果补写；仍需自研谱系记录、独立 Context、免死锁的并发准入与卡片工具侧取消 `CancelTask`。
3. **`rig-a2a` 版本/状态模型不兼容（中高，历史）**：当时 rig 0.46 vs 0.47；服务端包装 rig `Agent` 自带历史，违反“Context 唯一状态”；不要直接引入 server 半边。后续已升至 rig 0.47.2，客户端薄适配用官方 `a2a-client-lf`。
4. **官方 server 的运维缺口（中）**：无内置 Bearer（JSON-RPC 错误 HTTP 200 而非 401）；仅内存 TaskStore（重启丢 task）；无 Host 校验/多租户隔离；卡片能力与 handler 能力需手工保持一致；`InMemoryTaskStore` 默认无限保留终态任务需设上限。
5. **流式语义损失（中）**：rig 的 reasoning/tool call 流没有 A2A 原生事件；A2A artifact 增量最终可能需要替换式最后一帧；多步文本与最终答案需区分；客户端断线/重订阅行为由 handler 负责，别把推理绑在单个 SSE 连接上。
6. **版本兼容（中）**：v0.3 客户端与 v1.0 不互通；A2A-Version 缺失按 0.3 解释，v1.0 服务会拒绝；`a2a_gateway` 的卡片不能作为模板。
7. **传输安全（中）**：规范要求生产 HTTPS；本地 loopback HTTP + token 是折中，需文档化；跨主机/多用户必须 TLS；卡片里的 `url`/`supportedInterfaces` 与实际监听地址要一致。
8. **远端卡片与工具输出的提示注入/SSRF（中）**：卡片 description/skills 和 A2A 返回文本进入模型上下文，不可信；限制卡片大小、工具输出长度；不要自动抓取 A2A 返回的任意 URL 文件。
9. **多智能体单端点路由（中）**：A2A 无 skill 路由字段；单进程多 agent 需要多端口/多路径、tenant 路由或 metadata 约定；官方 handler 不隔离 tenant。需确认“多智能体”是多个会话还是多个不同 Agent。
10. **持久化与重启（中）**：Context 文件落盘，但 TaskStore 若用内存则重启后 GetTask 404、task 历史丢失；需确定任务历史保留要求，必要时自研 TaskStore 或改用带 SQL store 的 SDK。
11. **上游依赖新度（低中）**：官方 SDK 0.4/0.6 仍 <1.0，API 可能演进；rig-a2a 2 stars 很新；tomtom215 非官方；锁定版本并在升级前跑互操作测试。可参考官方 TCK。
12. **凭证（中，已实现）**：`Provider::api_key` 已支持 `api_key_file` → `IRIS_API_KEY_FILE` → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `api_key_env`；irisOS 里只有 `iris-infer.service` 持有 provider API key，irish/khala 已改走 A2A 不持密钥（见 `irisos/README.md`）。

### 6.3 待用户确认的问题

1. **boxes 具体指什么？** 是“会话/任务运行时监督层”（生命周期、上下文持久化、并发、取消、恢复），还是“沙盒执行环境”（若后者，与 toolbox 如何分工）？是否要求重启恢复/崩溃恢复？是否有指定外部项目？
2. **“单进程多智能体会话”指什么？** 是一个 Agent 进程内多个并发 context/会话，还是多个不同 Agent/角色/卡片？若是后者，希望按什么路由（tenant、metadata、独立端口/路径、每 Agent 一个卡片）？
3. **是否需要兼容 A2A v0.3 客户端**？还是只支持 v1.0？若需要，是否接受单独的 `/v03` 适配面？
4. **是否接受将 rig-core 从 0.46 升级到 0.47** 以复用 `rig-a2a` 客户端？还是保持 0.46，采用官方 SDK + 自研薄卡片适配？
5. **khala 节点工具如何处理？** `graph` 角色工具/actor 权限和外部 MCP 白名单能否改为 khala MCP + per-task 凭据供 infer 调用？还是第一阶段保留 khala 本地推理、只做 A2A 委派？
6. **Task/TaskStore 持久化要求**：重启后是否需要 GetTask/ListTasks 仍可查历史？任务/上下文保留多久、清理策略？
7. **鉴权与传输**：仅本机 loopback HTTP + Bearer 是否可接受（记录偏离规范 HTTPS 的取舍）？是否需要多用户隔离、TLS、mTLS、OAuth/OIDC？是否接受 systemd credentials 并给 `core` 增加 `api_key_file`？
8. **自调用默认策略**：默认开启（有深度上限）还是默认关闭、按 Agent 配置开启？最大深度、并发、单任务超时、每根任务子任务数/预算取值？
9. **功能范围**：MVP 是否只需 JSON-RPC + SSE + Get/Cancel/Subscribe/List？是否需要 HTTP+JSON REST、gRPC、push notifications、extended agent card？
10. **卡片工具命名/拆分**：一张卡一个工具是否可接受？工具名前缀/冲突策略（如 `a2a_`）？是否需要按 skill 拆工具并接受 metadata 路由？是否允许模型传 `context_id`/`task_id`？
11. **SDK 选型容忍度**：是否只用官方 SDK（推荐），还是允许为 SQLite/Postgres TaskStore、TCK 等引入非官方 `tomtom215/a2a-rust`？
12. **irish 交互方式**：infer 只作为模型可调用的 A2A 工具，还是 irish 主对话也直接走 A2A 流式显示 infer 的中间输出？

---

### 主要来源索引

- A2A 规范与 proto：<https://a2a-protocol.org/latest/specification/>、<https://github.com/a2aproject/A2A/blob/v1.0.1/specification/a2a.proto>、<https://a2a-protocol.org/latest/spec/a2a.json>
- 版本发布与 v0.3 对比：<https://github.com/a2aproject/A2A/releases>、<https://a2a-protocol.org/v0.3.0/specification/>
- 官方 Rust SDK：<https://github.com/a2aproject/a2a-rs>、<https://crates.io/crates/a2a-lf>、<https://crates.io/crates/a2a-server-lf>、<https://crates.io/crates/a2a-client-lf>
- 社区 SDK：<https://github.com/tomtom215/a2a-rust>、<https://github.com/emillindfors/a2a-rs>、<https://github.com/qntx/ra2a>
- `rig-a2a`：<https://crates.io/crates/rig-a2a>、<https://github.com/pingedbrain/rig-contrib>
- 本机项目：`crates/core/src/infer.rs`、`crates/core/src/context.rs`、`crates/core/src/tool/`、`crates/core/src/config.rs`、`crates/khala/src/graph/executor.rs`、`crates/khala/src/daemon/tools.rs`、`crates/khala/src/daemon/registry.rs`、`crates/irish/src/main.rs`、`docs/research/irisos.md`
- 本机网关：`~/Coding/a2a_gateway/gateway/`
- boxes 候选：<https://github.com/facebookresearch/agentbox>、<https://github.com/TwillAI/agentbox-sdk>、<https://github.com/madarco/agentbox>、<https://github.com/rcarmo/agentbox>、<https://github.com/savannahfeder/agentbox>
