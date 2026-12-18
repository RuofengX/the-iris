# infer 用户指南

infer 是 the-iris 的 A2A 推理服务（协议版本 A2A v1.0.1）：一个进程里跑多张智能体卡片，每张卡片有独立的 A2A 端点、模型句柄与会话集合，并同时挂 JSON-RPC 2.0（SSE 流）与官方 HTTP+JSON/REST 两个绑定（`crates/infer/src/cards.rs`、`crates/infer/src/server.rs`）。模型 provider 与 API key 只由 infer 持有，irish、khala 等调用方不读模型密钥。

MCP 工具有三个来源：所有卡片共享的默认 MCP（`IRIS_INFER__DEFAULT_MCP`）、每张卡片自带的 `mcp`（`InferAgent.mcp`，建卡时连接，失败使建卡失败），以及调用方在 A2A 请求 metadata 的 `iris.mcp` 里按请求提供的 MCP（`McpConfig` JSON 数组，只接受 Streamable HTTP MCP）。

入口有两个：

- **本机 Unix 域套接字**：必须开启，`SO_PEERCRED` uid 分主体，免鉴权；供 irish、khala 等本机客户端使用。
- **可选的对外 TCP HTTP 入口**：`IRIS_INFER__HTTP__LISTEN` 非空才开启；除 `/healthz` 外都要 Bearer token，额外提供 `/cards` 卡片增删改查，并给没自带 `iris.mcp` 的推理请求注入 boxes 沙箱工具。

安全边界（设计如此，不做白名单）：能连上任一入口的调用方就等同于 `iris-infer` 进程本身，可以以它的身份向任意可达的 HTTP 服务发请求并带任意请求头（含 `authorization`）。入口的套接字权限与对外 HTTP 的 token 是唯一的边界，不要把这个进程暴露给不受信任的调用方。

本文按当前代码整理。配置变量全集见 [`docs/design/config.md`](../design/config.md)，这里只列最常用的。

## 路由总表

两个入口共用同一套 A2A 路由（`crates/infer/src/server.rs`、`crates/infer/src/cards.rs`）；base 地址由 `Config::base_url` 给出：配了 `HTTP__PUBLIC_URL` 用它，否则配了 `HTTP__LISTEN` 用 `http://<listen>`，都只配本机 UDS 时用 `http://localhost`（UDS 客户端忽略 URL 的 host）。

| 路径 | 方法 | 入口 | 鉴权 | 说明 |
| --- | --- | --- | --- | --- |
| `/agents/<id>/.well-known/agent-card.json` | GET | UDS、对外 HTTP | HTTP 要 Bearer | 该卡片的 `AgentCard`；`<id>` 不存在返回 404 `未知智能体`。 |
| `/agents/<id>/jsonrpc` | POST | UDS、对外 HTTP | HTTP 要 Bearer | A2A JSON-RPC 2.0 绑定，挂官方 `jsonrpc_router`；卡片 `supportedInterfaces` 第 0 位指向 `<base>/agents/<id>/jsonrpc`。 |
| `/agents/<id>/rest`、`/agents/<id>/rest/*` | POST、GET | UDS、对外 HTTP | HTTP 要 Bearer | 官方 HTTP+JSON/REST 绑定，挂官方 `rest_router`：`POST .../rest/message:send`（旧别名 `/message/send`）、`POST .../rest/message:stream`（SSE，旧别名 `/message/stream`）、`GET .../rest/tasks/{id}`、`GET .../rest/tasks`、`POST .../rest/tasks/{id}`（动作后缀 `:cancel`、`:subscribe`）、`POST .../rest/tasks/{id}/cancel`、`GET/POST .../rest/tasks/{id}/subscribe`，以及 `/{tenant}/...` 同形路径；卡片 `supportedInterfaces` 第 1 位指向 `<base>/agents/<id>/rest`。push 通知配置路由因未配置 push 存储返回不支持，`GET .../rest/extendedAgentCard` 因没有扩展卡片来源报错。 |
| `/.well-known/agent-card.json` | GET | UDS、对外 HTTP | HTTP 要 Bearer | 根卡片：标了 `default` 的卡片；没有就取 id 最小的卡片；一张卡片都没有时 404 `没有可用卡片`。 |
| `/healthz` | GET | UDS、对外 HTTP | 不鉴权 | 返回文本 `ok`。对外 HTTP 的 `/healthz` 加在鉴权层之外。 |
| `/cards` | GET、POST | 仅对外 HTTP | HTTP 要 Bearer | 列出全部卡片（按 id 排序，200）／新建卡片（201）。 |
| `/cards/{id}` | GET、PUT、DELETE | 仅对外 HTTP | HTTP 要 Bearer | 读（200）／覆盖（200）／删除（204）。 |

要点：

- **两个绑定都挂载**：每张卡片的单卡片路由由 `nest("/jsonrpc", jsonrpc_router(..))`、`nest("/rest", rest_router(..))` 与 `agent_card_router(..)` 合并而成；卡片 `supportedInterfaces` 第 0 位是 JSONRPC（`<base>/agents/<id>/jsonrpc`），第 1 位是 HTTP+JSON（`<base>/agents/<id>/rest`）。REST 的 `/{tenant}/...` 路径别名只把 tenant 当请求字段，`DefaultRequestHandler` 与 `SqliteTaskStore` 不按租户隔离任务，隔离仍由主体与卡片实例负责。
- **A2A 方法**：JSON-RPC 由官方 `jsonrpc_router` 按 `method` 分派，主要方法名是 `SendMessage`、`SendStreamingMessage`、`GetTask`、`ListTasks`、`CancelTask`、`SubscribeToTask`；REST 是同一套 handler 的 HTTP+JSON 映射（`message:send`、`message:stream`、`tasks/{id}`、`tasks`、`tasks/{id}:cancel`、`tasks/{id}:subscribe`）。push 通知相关方法因没有配置 push 存储而返回不支持。JSON-RPC 的 `SendStreamingMessage`/`SubscribeToTask` 与 REST 的 `message:stream`/`tasks/{id}:subscribe` 走 SSE（SSE 每 15 秒发一个 keep-alive 注释帧）。
- **版本头**：官方版本检查读取 `A2A-Version`（也可用查询参数 `A2A-Version=1.0`，头优先）。缺失时规范按 `0.3` 处理并被拒绝（JSON-RPC 错误码 `VERSION_NOT_SUPPORTED`）；必须发 `A2A-Version: 1.0`（或 `1.x`）。JSON-RPC 与 REST 两个绑定都走这个检查；AgentCard、`/healthz`、`/cards` 不走。
- **HTTP 状态码**：JSON-RPC 的业务错误（含版本不被支持、参数错误）仍是 HTTP 200，错误在 JSON-RPC `error` 对象里；REST 的业务错误走 HTTP 状态码与 `{"error":{"code":...,"status":...,"message":...,"details":[]}}` 信封；401 只来自对外入口的 Bearer 鉴权（`WWW-Authenticate: Bearer`，正文 `需要 Bearer token`），413 来自请求体上限（见下）。
- **请求体上限**：`a2a_server::jsonrpc::MAX_REQUEST_BODY_BYTES` 为 10 MiB。对外 HTTP 开启且配置了 boxes 时，鉴权中间件（`guard`）会先读出整个请求体再注入，超过 10 MiB 返回 413 `请求体过大`；不配置 boxes 时由 JSON-RPC 与 REST 路由各自的 body limit 限制。
- **404/405**：未知的 `<id>` 由 `dispatch` 直接返回 404 `未知智能体`；卡片内未匹配的路径/方法由卡片路由决定。

对外入口的 token 是单个字符串：启动时从 `IRIS_INFER__HTTP__TOKEN_FILE` 读取并去掉首尾空白；`LISTEN` 非空时文件必须可读且非空，否则启动失败。`LISTEN` 为空时根本不读 token 文件。

## 卡片（智能体定义）

卡片即智能体定义，`/cards` 载荷、`IRIS_INFER__AGENTS` 元素与 `cards_db` 里存的都是同一个 `InferAgent` 结构（`crates/infer/src/config.rs`）。当前字段全集：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `id` | 字符串 | 路由 id：非空、小写 ASCII 字母/数字/连字符，不能以连字符开头或结尾；卡片地址是 `<base>/agents/<id>`。启动时拒绝非法与重复 id。 |
| `name` | 字符串 | 卡片名；空串用 `id`。 |
| `description` | 字符串 | 卡片描述，也写进技能描述与默认系统提示。 |
| `version` | 字符串 | 卡片版本；空串用 `1.0`。 |
| `model` | 字符串 | 模型引用。规则同 `core::config::resolve_model`：`provider/model` 用命名 provider（按第一个 `/` 切开）；`model` 用默认 provider；空串用默认 provider 的 `model`；`provider/` 用该 provider 自己的 `model`；`/model` 按默认 provider 处理。 |
| `system_prompt` | 字符串 | 系统提示词；空串时按实际工具生成（列出 `default_mcp` 与卡片 `mcp` 的工具、开启时的自调用工具；完全没有工具时说明工具由调用者按请求提供）。 |
| `temperature` | 可空浮点 | 采样温度；不填不传。 |
| `allow_self` | 布尔 | 允许这个智能体通过 A2A 调自己的卡片，默认 `false`；开启时构造一个走本机 UDS 的 A2A 卡片工具（工具名按 `a2a_<卡片名>` 规范）。 |
| `default` | 布尔 | 根 `/.well-known/agent-card.json` 指向这张卡片；最多一张卡片为 `true`。 |
| `mcp` | `McpConfig` 数组 | 这张卡片自带的 MCP 服务器，默认空。建卡（新建、覆盖、启动装载）时逐个连接并列出工具，追加在 `IRIS_INFER__DEFAULT_MCP` 工具之后；`prefix_tools` 照常生效。连接或列工具失败使建卡失败（`CardError::Invalid`，对外 HTTP `/cards` 返回 400），卡片不落库也不进内存；与其它工具重名交给推理期的重名规则处理。字段形状同请求 `iris.mcp`（只接受 HTTP MCP）。 |

对外 `AgentCard` 由这些字段派生（`cards.rs::build_card`）：`name`（空则 `id`）、`description`、`version`（空则 `1.0`）、`supportedInterfaces` 两个接口——第 0 位 JSONRPC 指向 `<base>/agents/<id>/jsonrpc`，第 1 位 HTTP+JSON 指向 `<base>/agents/<id>/rest`、`capabilities.streaming=true`、`defaultInputModes`/`defaultOutputModes` 均为 `text/plain`、一个技能（id `chat`，名字取卡片名，描述取卡片描述，tags 为 `chat`）；卡片不声明任何鉴权方案，对外 HTTP 的 Bearer token 由调用方自己加在请求头里。

**卡片字段的校验**：`InferAgent` 没有 `deny_unknown_fields`，未知字段（例如拼错的字段名）会被忽略而不是报错；`McpConfig` 自身带 `deny_unknown_fields`，卡片 `mcp` 里的旧 stdio 字段会被拒绝。技能/图 id/租户仍未进卡片（沙箱租户由对外 HTTP 的 `IRIS_INFER__HTTP__BOXES__TENANT` 统一给定），仍在 `docs/plan/final-state.md` 的待办里。工具合并规则见下文「工具」。

### 卡片库与种子

- 卡片持久化在 `IRIS_INFER__CARDS_DB`（默认 `~/.local/share/iris/cards.db`）的 SQLite 表 `cards(id TEXT PRIMARY KEY, spec TEXT NOT NULL, instance TEXT NOT NULL)`，`spec` 是 `InferAgent` 的 JSON，`instance` 是卡片实例 id（新建或覆盖卡片时重新生成，任务库按它隔离；旧库缺该列时启动自动补上并给旧行补实例 id）。
- 启动时先读库里的全部卡片并逐张构造运行期部件；`IRIS_INFER__AGENTS` 里的元素只在库里缺该 `id` 时作为种子写入，已在库里的卡片保持原样。因此：改 `IRIS_INFER__AGENTS` 不会覆盖已有卡片；用 `DELETE /cards/<id>` 删掉一张同时还在 `IRIS_INFER__AGENTS` 里的卡片，下次重启会重新补种。要改已有卡片请用 `PUT /cards/<id>` 或直接改 `cards_db`。
- 启动允许一张卡片都没有（之后可经对外 HTTP 的 `/cards` 创建）；启动阶段也会校验 `IRIS_INFER__AGENTS` 的 id 不重复、非法，以及 `default` 最多一个。
- 每张卡片按配置构造模型句柄与工具；模型引用解析失败、provider 读不到密钥、或卡片自带 `mcp` 连接/列工具失败，都会使整个启动失败（`build_entry` 返回 `CardError::Invalid`）。库里已有的卡片在每次启动时也会重新连接它的 `mcp`。

### 运行时增删改查（仅对外 HTTP）

- `GET /cards`：返回卡片数组（按 `id` 排序）。
- `POST /cards`：校验 id 与 `default` 冲突后新建，返回 201 和规范化后的卡片；id 已存在返回 409。
- `GET /cards/{id}`：200 或 404。
- `PUT /cards/{id}`：整条覆盖已有卡片（不是局部更新，没写的字段按默认值；**载荷里的 `id` 会被路径 id 覆盖**），返回 200；不存在 404；`default` 冲突 409。
- `DELETE /cards/{id}`：成功返回 204；不存在 404。
- 错误响应体是 `{"error": "说明"}`：400（载荷不合法，如 id 格式、模型引用解析失败、卡片 `mcp` 连接或列工具失败）、404（不存在）、409（id 重复或已有默认卡片）、500（构造运行部件如自调用工具失败，或卡片库出错）。

**改/删立即生效**：新建或覆盖卡片会重新构造该条目的运行期部件（`AgentCard`、模型、卡片 `mcp` 连接、`AgentRuntime`、执行器、`DefaultRequestHandler` 与按卡片实例隔离的 `SqliteTaskStore` 视图），删除会直接移除条目，新请求立刻走新卡片（或返回 404）。新建或覆盖卡片会换新的实例 id；旧实例的任务记录留在任务库里但新卡片看不到（`GetTask`/`ListTasks`/`SubscribeToTask`/`CancelTask` 按 `TASK_NOT_FOUND`），重启装载时清理不属于当前卡片实例的孤立记录；会话上下文仍在 `infer.db` 里，只要主体、智能体 id 与 `contextId` 相同，重建同 id 的卡片后仍能续上历史。建卡/覆盖时连卡片 `mcp`、列工具在全局写锁之外做（锁内只做冲突重判、落库与内存替换），网络 I/O 期间不影响其它 A2A 请求。**改/删不会主动取消已经在跑的旧任务**：旧任务继续跑完并把结果写回会话（任务记录写在旧实例名下）；会话互斥与取消登记挂在跨卡片共享的 `Shared` 里，所以旧任务在跑期间，新卡片上同一（主体、智能体 id、`contextId`）的请求仍会被拒（`会话 <contextId> 已有任务在运行`）；执行器层的取消句柄仍按主体保留在 `Shared`，但新卡片的任务视图查不到旧任务记录，经 A2A 的 `CancelTask` 会按 `TASK_NOT_FOUND` 处理。

根卡片的选择：`Registry::default_card` 先取 `default=true` 的卡片（按 id 最小），没有则取全部卡片里 id 最小的；没有卡片时 `/` 根卡片返回 404。

## 会话与任务

（实现见 `crates/infer/src/executor.rs`、`crates/core/src/store.rs`、`crates/core/src/a2a.rs`）

### 映射

- **`contextId` 是会话**：落到 infer 自己的 SQLite 库（`IRIS_INFER__DB`，默认 `~/.local/share/iris/infer.db`），底层是 `rig-memory` 的会话日志落在 `rig-sqlite` 上（`core::SessionStore`）。会话里是完整的 `core::Context` 消息列表（system 提示、用户消息、模型回复、工具调用与工具结果），上下文是推理的唯一状态。
- **`taskId` 是一次推理**：任务记录由官方 `DefaultRequestHandler` 与每卡片实例的 `SqliteTaskStore`（`crates/infer/src/tasks.rs`）落到 infer 自己的 SQLite 任务库（`IRIS_INFER__TASKS_DB`，默认与 `cards_db` 同目录的 `tasks.db`，新建目录 0700、新库文件 0600）；整条 `a2a::Task` 存成一列 JSON，另带主体、调用深度、版本与进入终态的顺序；重启后同主体仍能查到自己的记录。每卡片实例的终态任务记录最多保留 256 条（`Shared.terminal_task_limit = 256`，只是记录回收，不是推理上限）。
- 新 `contextId` 的会话是空的，首次推理会先放入系统提示再追加用户提示；续聊同一 `contextId` 时直接从库里读已有上下文继续追加。
- 客户端给 `taskId` 走续接：上游先要求该 `taskId` 存在（否则 `task_not_found`），终态任务不能再续（`UNSUPPORTED_OPERATION`），且若同时给 `contextId` 必须与任务所属 context 一致；续接时上游把上一条状态消息与本轮用户消息追加进 `Task.history`。infer 的 `task_snapshot` 再按 `messageId` 判断本轮用户消息是否已经在 history 里，不在才补进去（避免旧 `stored_task` 丢掉本轮消息）。

### 主体隔离

两个入口各自从可信来源算出主体，写进请求头 `x-iris-principal` 再交给卡片路由；客户端自己送的同一个头会在转发前被清掉（`server.rs::dispatch`）。

- 本机 UDS：连接方 `SO_PEERCRED` 的 uid，主体名 `uid:<n>`；读不到 peer 凭据时为 `uid:unknown`。
- 对外 HTTP：Bearer token 的 SHA-256 摘要前 8 字节的小写十六进制，主体名 `token:<16 位十六进制>`；因为只有一个 token，对外入口只有一个主体，拿到同一 token 的调用方彼此不隔离。
- 没有主体头（不经入口、直接挂路由的测试）归到 `none`。

会话键把「主体 + 智能体 + 上下文」编码成 rig-memory 的日志名（`executor.rs::session_key`）：

- 三段分别做可逆转义：`A-Za-z0-9-_` 原样，其余字节写成 `%XX`；段之间用 `!` 连接。键里因此不会有 `/`，且不会因为段里自带分隔符而撞键。
- 编码后的键超过 `rig_memory::MAX_NEW_LOG_NAME`（200 字节）时，改用 `h` + 整键 SHA-256 的十六进制摘要，保证客户端给任意长的 `contextId` 也不会让该会话永久失败。
- 旧的会话键（不含主体或长度前缀的旧格式）不迁移：升级后旧会话看起来像新会话，历史需要重新累积。

隔离效果：同一 UDS 上的不同 uid（或不同 token 的主体）拿别人的 `contextId` 接不上别人的会话（键不同）；请求 metadata 的 `iris.parent_task_id` 必须是服务端登记过且属于当前主体的任务，否则报 `invalid_params`；父任务深度由服务端按父任务记录计算（父任务深度 + 1），只注入推理的 `TaskScope` 给工具，不因深度拒绝请求；执行器里的取消句柄按任务 id 登记并记录所属主体，`CancelTask` 只置位同主体的取消句柄。

**任务记录也按主体隔离**：`Shared.task_owners` 记 task id 到主体的归属，跟任务记录同寿命（终态记录回收时一起清）；任务记录落库时同时写 `principal` 与调用深度，启动装载卡片时再恢复到共享表，所以重启后同主体仍能 `GetTask`/`ListTasks`/`CancelTask` 自己名下的记录。每张卡片的 `DefaultRequestHandler` 装了 `RequestAuthorizer`（`executor.rs::authorize_task`），跨主体的 `GetTask` / `CancelTask` / `SubscribeToTask` 一律返回「任务不存在」（`TASK_NOT_FOUND`），不会先把别人的任务标成已取消；`ListTasks` 由 `PrincipalScopedHandler` 逐页取回后按主体过滤，重算 `next_page_token` / `total_size` / `page_size`。`run_task` panic 时任务记录停在非终态、不会被终态回收，任务守卫在析构里把该任务的归属、谱系与取消登记一起清掉；正常结束或错误返回的任务归属保留到终态记录回收。卡片被覆盖或删除后会换新实例 id，旧实例的任务记录对新卡片不可见（`GetTask`/`ListTasks` 查不到）；库里不属于当前卡片实例的孤立记录在下次启动装载时清理。

**自调用（`allow_self`）**：自调用工具经本机 UDS 回连 infer，连接方 uid 就是 `iris-infer` 自己的 uid；执行器把这种「内部调用」单独放行——可以引用任何存在的父任务，子任务主体继承父任务主体（不继承连接方 uid），也能读取/取消这些任务。因此跨 uid 调用方开启 `allow_self` 时，子任务仍归属原主体，其他主体看不到。边界：同 uid 的本机客户端都在这个信任圈内（与现有「同 uid 即同义」的边界一致）。详细行为与测试见本节末尾的集成测试说明。

### 并发

- 同一主体、同一智能体、同一 `contextId` 同时只跑一个任务：第二个请求被拒，错误文本 `会话 <contextId> 已有任务在运行`（`invalid_request`）。不同 `contextId` 之间可以并发。互斥表与取消登记都在跨卡片共享的 `Shared` 里，改/删卡片重建执行器不会放开在跑任务的会话占用，也不会丢取消句柄。
- 会话键由 `SessionGuard` 持有，任务正常结束、失败、早退、取消或 panic 都会释放（`Drop`）。

### 取消

- 客户端发 `CancelTask` 是服务端协议上的取消入口。官方 handler 先把任务在 `TaskStore` 里原子置为 `CANCELED`（幂等；其他终态返回 `TASK_NOT_CANCELABLE`），再调执行器的 `cancel`。
- 执行器在 `execute` 一开始（第一次 `await` 之前）就登记取消句柄，早到的 `CancelTask` 不会丢；建连/列工具阶段也用 `select!` 监听取消，所以调用方提供的 MCP 不响应时，取消能让任务立刻收手且释放会话键。
- 推理在下一个检查点收手（每步开始、流每收到一项、工具执行前后、工具执行期间），半截流式回复不入上下文，上下文照常写回；终态发 `Canceled` status update（带 `iris.usage`）。取消时如果已经有文本流出去过，不再用旧答案替换文本 artifact；一个字都没流出去时才补发最终答案。
- **流被端掉等价于取消**：发给调用方的流发送失败时置位取消（覆盖「任务已入 store、执行器还没登记取消句柄」的窗口里 a2a-server 丢掉执行流的情况）。
- **取消确认的边界**：`core::a2a::call` 直接调用时，调用方会等远端对 `CancelTask` 的回应，远端确认任务到 `Canceled` 才返回 `CallError::Cancelled`，否则返回 `CallError::CancelUnconfirmed`（任务可能还在跑）；但经 `Inference` 执行工具时收到取消，推理用 `select!` 抢先 drop 工具 future，走不到显式确认，只剩 Drop 守卫在后台 fire-and-forget 补发 `CancelTask`，远端任务可能还在跑。客户端（如 khala）要把这两种情况区分对待。

### 流式事件与持久化

- 任务开始后先发一条 `Task` 快照（状态 `Working`，带 `history`、已有 artifacts 与清理后的 metadata），之后发事件：
  - 模型文本分片进 artifact id `response`（第一片 `append=false`，之后 `append=true`）；
  - 思考分片进独立的 artifact id `reasoning`（不算答案正文）；
  - 文本/思考增量按 128 字节攒一批再发（不是每个 token 一条事件）：上游 `a2a-server-lf` 的流式广播缓冲只有 32 条，逐 token 事件一快就会让稍慢的调用方收到 `subscription fell behind active execution`（客户端只能看到一条 `Internal error`）；每批首片 `append=false`、后续 `append=true`，顺序与内容不变；
  - 工具执行结果发 `Working` status update（文本 `工具 <名字> 完成` 或 `失败`）；
  - 结束时用完整答案替换 `response` artifact（`append=false`、`last_chunk=true`），然后发终态 status update；本轮答案为空时也会发一次空文本的替换，避免续接非终态任务时上一轮留在 `Task.artifacts` 里的 `response` 被当成本轮答案。
- 终态 status update 与终态答案 artifact 的 metadata 都带 `iris.usage`（rig `Usage` 的 JSON），供 khala 等客户端读回用量。失败原因文本覆盖模型停止原因（如 `模型输出被长度截断`、`模型调用失败: ...`）以及模型要调用工具但没有可用工具的情况；`iris.mcp` 非法或连不上时任务以 `Failed` 或流错误结束。
- **先发答案再落库**：会话保存队列由一个后台任务串行执行，避免并发写同一份 rig-memory 日志；提示在发送任务快照后先存一次，每个完成的 step 再存一次，推理结束再存一次。最终答案与终态事件先发给调用方，然后才 `flush` 等落库；落库失败只在 stderr 打印 `infer：会话 <key> 保存失败（本轮答案已返回）`，不会把已经算出来的答案抹掉。
- 敏感 metadata 清理：任务顶层 metadata、history 每条消息与其 part 的 metadata、状态消息的 metadata 都按不区分大小写的键名过滤 `iris.mcp`、`authorization`、`headers`、`secret`、`token`、`khala.node_mcp`、`khala.graph_token`；任务存储包装 `SanitizingTaskStore` 在 create/update/get/list/begin_cancel 都清理，流式 `Task` 快照也清理。凭据不进消息、`Task.history`、`Task.metadata` 与日志；`iris.mcp` 只放在请求顶层 `params.metadata`（irish 与 khala 都这样做），不要放进 `message.metadata`。

## 工具（MCP）

### 来源与合并规则

每轮推理的有效工具是四者按序合并（`crates/infer/src/cards.rs::build_entry`、`crates/infer/src/executor.rs::effective_tools`）：

1. `IRIS_INFER__DEFAULT_MCP` 连接得到的工具（启动时连接一次，所有卡片共享；`prefix_tools` 按各自配置生效）；
2. 卡片自带 `mcp`（`InferAgent.mcp`）在建卡时连接得到的工具（追加在默认工具之后，失败使建卡失败）；
3. `allow_self=true` 时的自调用 A2A 卡片工具；
4. 请求 `params.metadata` 里 `iris.mcp` 的 `McpConfig` JSON 数组连接得到的工具（每轮建立连接、列工具，受取消控制）。请求 `iris.mcp` 不替换前三项，只会追加工具。

合并后工具名必须唯一：重名不静默取舍，`Inference` 在开始前检查并返回 `InferError::DuplicateTool`，本轮以 `Failed` 结束（状态消息 `推理失败: 工具重名: <名字>`）。`prefix_tools=true` 时模型看到的工具名加 `<服务器名>__` 前缀，调用时仍发给服务器它自己的工具名。

`McpConfig` 字段（`crates/core/src/tool/mcp.rs`，`deny_unknown_fields`）：`name`、`transport`（只接受 `http`，也是默认）、`url`（必填，HTTP 端点地址）、`socket`（可选 Unix 域套接字路径；给定时 HTTP 客户端经该 UDS 连接并忽略 URL 的 host，适合本机 `http://localhost/...` 服务）、`headers`、`authorization`、`prefix_tools`、`timeout_secs`（握手、列工具与单次工具调用都跟随它；不填或 `0` 表示不设超时）。旧的 `command`/`args`/`env`/`cwd` 与 `transport: "stdio"` 会被反序列化直接拒绝，infer 不启动任何子进程。

### 安全边界

- **只接受 HTTP MCP，不设 host/形状白名单**：本机服务（boxes、skill、khala、irish 本机 shell）都在各自的 UDS 上提供 Streamable HTTP MCP；调用方可以给任意可达的 HTTP(S) MCP 地址与任意 `headers`/`authorization`。
- 能连上 infer 任一入口的调用方就等同于 `iris-infer` 进程本身，可以以它的身份出网并带任意请求头；入口的套接字权限与对外 HTTP 的 token 是唯一边界。`IRIS_INFER__DEFAULT_MCP` 与卡片 `mcp` 会写进部署配置，`irisos/render-config.py` 在校验处拒绝其中的 `authorization` / `headers`，需要凭据的 MCP 由调用方按请求在 `iris.mcp` 里提供，或运行时经对外 HTTP 的 `/cards` 写进 `cards.db`。
- 凭据与按请求 MCP 配置不进消息、`Task.history`、`Task.metadata` 与日志（清理键集合见上文）；`McpConfig` 的 `Debug` 也脱敏。

### 对外 HTTP 的 boxes 注入

只有**对外 HTTP 入口**的鉴权中间件做这件事，本机 UDS 入口不注入（irish/khala 自己带 `iris.mcp`）：

- 只处理 JSON-RPC 方法名为 `SendMessage` 或 `SendStreamingMessage` 的请求；请求体不是合法 JSON、`method` 不是这两种、`params` 不是对象时原样放行。REST 绑定（`/rest/...`）的请求体没有 `method` 字段，因此不会被注入（仍然会被鉴权中间件缓冲，见下）。
- 只在顶层 `params.metadata` 里没有 `iris.mcp` 键时插入：若 `params.metadata` 缺失则新建对象；若它存在但不是对象（例如 `null`）则原样放行；已有 `iris.mcp`（哪怕是空数组）则以调用方为准。
- 注入的 `McpConfig` 形状：`{"name":"boxes","url":"http://localhost/tenants/<tenant>/mcp","socket":"<boxes.sock>"}`，`prefix_tools=false`；套接字路径展开 `~`。
- 配置来自 `IRIS_INFER__HTTP__BOXES__SOCKET`（默认 `/run/iris/sockets/boxes.sock`）与 `IRIS_INFER__HTTP__BOXES__TENANT`（默认 `iris`）；任一为空时不注入 boxes。
- 中间件会在注入时缓冲请求体，上限 10 MiB（超过返回 413 `请求体过大`）；未配置 boxes 时不做缓冲。

## 配置（最常用）

完整变量表、provider 语义与部署契约见 [`docs/design/config.md`](../design/config.md)。infer 只读环境变量，不读配置文件，没有 `--config`。

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `IRIS_INFER__PROVIDER__MODEL` | 空 | 默认 provider 的模型名。 |
| `IRIS_INFER__PROVIDER__BASE_URL` | 空（官方地址） | OpenAI 兼容接口地址（填到 `/v1`）；所有 provider 都走 `/chat/completions`。 |
| `IRIS_INFER__PROVIDER__API_KEY_ENV` | `OPENAI_API_KEY` | 从哪个环境变量读密钥。 |
| `IRIS_INFER__PROVIDER__API_KEY_FILE` | 空 | 密钥文件路径或 systemd 凭证名。 |
| `IRIS_INFER__PROVIDER__TIMEOUT_SECS` | `0` | 单次模型请求的连接与无响应等待上限（秒），0 不设上限。 |
| `IRIS_INFER__PROVIDERS__<NAME>__*` | 空 | 命名 provider，字段同上；模型引用写 `fast/模型名` 时查它（名字运行期小写，必须写小写）。 |
| `IRIS_INFER__SOCKET` | `/run/iris/sockets/infer.sock` | 本机 UDS 路径；空串回退默认值，本机入口不可关。套接字固定 `0660`，属组继承父目录 setgid。 |
| `IRIS_INFER__DB` | `~/.local/share/iris/infer.db` | 会话库（SQLite；新建目录 0700、新库文件 0600）。 |
| `IRIS_INFER__CARDS_DB` | `~/.local/share/iris/cards.db` | 卡片库（SQLite）。 |
| `IRIS_INFER__TASKS_DB` | 空（取 `cards_db` 同目录的 `tasks.db`，默认 `~/.local/share/iris/tasks.db`） | 任务记录库（SQLite；新建目录 0700、新库文件 0600）。 |
| `IRIS_INFER__AGENTS` | `[]` | 智能体 JSON 数组（`InferAgent`，可带卡片 `mcp`）；只在卡片库缺该 `id` 时作为种子写入。 |
| `IRIS_INFER__DEFAULT_MCP` | `[]` | 所有智能体默认加载的 MCP 服务器（`McpConfig` JSON 数组）。 |
| `IRIS_INFER__HTTP__LISTEN` | 空 | 对外 HTTP 监听地址（如 `127.0.0.1:8080`）；空表示不开对外入口。 |
| `IRIS_INFER__HTTP__TOKEN_FILE` | 空 | Bearer token 文件路径；`LISTEN` 非空时必须可读且非空，否则启动报错。 |
| `IRIS_INFER__HTTP__PUBLIC_URL` | 空 | 写进卡片 `supportedInterfaces` 的外部地址；空则用 `http://<LISTEN>`。 |
| `IRIS_INFER__HTTP__BOXES__SOCKET` | `/run/iris/sockets/boxes.sock` | boxes MCP 的 UDS 路径；空时不注入 boxes。 |
| `IRIS_INFER__HTTP__BOXES__TENANT` | `iris` | boxes 租户 id；空时不注入 boxes。 |

密钥不是配置：`Provider::api_key` 依次尝试 `api_key_file`、`IRIS_API_KEY_FILE`、`$CREDENTIALS_DIRECTORY/iris-infer-api-key`、`api_key_env` 指名的环境变量；环境变量里只放名字或路径，不放密钥值。

## 客户端接入

### irish：`:` 与 `::`

irish 的交互壳把行首冒号的行交给 infer，其余行原样交回 shell（`crates/irish/src/route.rs`）：

- `:`（单个冒号，含全角 `：`）→ `Guide::Sandbox`：本轮请求顶层 `params.metadata.iris.mcp` 带一个 boxes 的 `McpConfig`（`name=boxes`，`url=http://localhost/tenants/<tenant>/mcp`，`socket` 来自 `IRIS_IRISH__BOXES__SOCKET`，tenant 来自 `IRIS_IRISH__BOXES__TENANT`）。套接字不存在时在发请求前直接报错，不静默降级。
- `::`（两个冒号，半角/全角任意组合，如 `:：`、`：:`、`：：`）→ `Guide::Local`：懒启动把当前交互 shell 包装成 Streamable HTTP MCP 的本机服务（随机 UDS），请求顶层 `metadata.iris.mcp` 带 `{"name":"irish","url":"http://localhost/mcp","socket":"<随机 sock>"}`。
- 只看行首；引导符与问题之间不需要空白；问题里的冒号保留。其余行（包括前面有空白的 ` : 问题`）都是 shell 命令。
- 两端 AI 都走 `IRIS_IRISH__A2A__SOCKET`（默认 `/run/iris/sockets/infer.sock`）上的 UDS，先取根卡片 `http://localhost`；卡片支持流式就走流式，否则 `SendMessage` + `returnImmediately=true` 再每 100ms 轮询 `GetTask`。会话在成功后被记住：`contextId` 只在服务端给出时覆盖，`taskId` 只在服务端处于 `InputRequired`/`AuthRequired` 时记下并用于下一句续接（其他状态清掉 `taskId`）。每侧一个会话，取消保留在飞内容并向远端发 `CancelTask`。
- `IRIS_IRISH__*` 配置与 `-p`/`--local` 用法见 [`docs/design/config.md`](../design/config.md)。

### khala：节点 A2A

khala 把每次节点尝试当成一个 A2A 任务发给 infer（`crates/khala/src/daemon/a2a.rs`）：

- 只走 `IRIS_KHALA__A2A__SOCKET`（默认 `/run/iris/sockets/infer.sock`）的 UDS；按节点绑定智能体的 `card_url` 取卡片（空串用 `http://localhost`，卡片按 URL 缓存在内存里）；卡片 `capabilities.streaming == true` 走流式，否则 `SendMessage` + `returnImmediately=true` + 100ms `GetTask` 轮询。
- `contextId` 是本次尝试的随机 `attempt_session`（32 位十六进制，持久化在节点状态里，不含图 id）；消息 metadata 只放非敏感谱系；请求 metadata 另带节点作用域凭据与 `iris.mcp`：

```json
{
  "khala.node_id": "research",
  "khala.attempt": 1,
  "khala.agent_id": "worker",
  "khala.role": "worker",
  "khala.node_mcp": {
    "transport": "http",
    "url": "http://localhost/mcp",
    "socket": "/run/iris/sockets/khala-nodes/<token>.sock",
    "token": "<token>",
    "tools": ["submit", "fail", "cancel"]
  },
  "khala.graph_token": "<token>",
  "iris.mcp": [
    {
      "name": "khala-node",
      "transport": "http",
      "url": "http://localhost/mcp",
      "socket": "/run/iris/sockets/khala-nodes/<token>.sock"
    }
  ]
}
```

- infer 侧合并后的工具仍包含 `default_mcp`（若配置）与 `allow_self` 自调用工具，再加 `khala-node` 这三个节点作用域工具；`khala-node` 的 `iris.mcp` 不会排除默认工具。
- infer 的终态映射由 khala 侧处理：`Completed`（或没有状态）→ 节点 `done`，`Canceled` → `cancelled`，其他终态或 A2A 错误 → `failed`；用量从 `iris.usage` 读回。取消由 `core::a2a::call` 的取消守护向远端发 `CancelTask`；取消没能确认（`CancelUnconfirmed`）时节点落 `failed` 并保留说明。
- khala 自己的概念与状态机见 [`docs/guide/khala.md`](khala.md) 与 [`docs/design/khala-concepts.md`](../design/khala-concepts.md)。

### 外部 HTTP：curl 最小示例

对外 HTTP 入口需要 Bearer token；JSON-RPC 请求还必须带 `A2A-Version: 1.0`（缺了会被按 0.3 拒绝）。`Content-Type: application/json`。

先看卡片与健康检查：

```sh
curl -sS http://127.0.0.1:8080/healthz
curl -sS \
  -H 'Authorization: Bearer <token>' \
  http://127.0.0.1:8080/agents/iris/.well-known/agent-card.json
```

同步发送一条消息（请求形状来自本仓库测试与上游 ProtoJSON 映射：`params.message` 必填，`messageId`、`role`、`parts` 必填；`contextId` 可省略，省略时服务端生成新的）：

```sh
curl -sS -X POST http://127.0.0.1:8080/agents/iris/jsonrpc \
  -H 'Authorization: Bearer <token>' \
  -H 'Content-Type: application/json' \
  -H 'A2A-Version: 1.0' \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "SendMessage",
    "params": {
      "message": {
        "messageId": "m-1",
        "role": "ROLE_USER",
        "parts": [{"text": "你好"}],
        "contextId": "ctx-demo"
      }
    }
  }'
```

响应是 JSON-RPC 信封，成功时 `result` 是上游 `SendMessageResponse` 的形状：`{"task": {...}}` 或 `{"message": {...}}`；infer 走任务路径，通常是终态 `task`（含 `id`、`contextId`、`status`、`artifacts`、`history`）。`configuration.returnImmediately` 可让调用方拿任务 id 后自己轮询 `GetTask`。

流式发送：把方法名换成 `SendStreamingMessage`，加 `-H 'Accept: text/event-stream'` 与 `-N`，响应是 SSE，每帧 `data:` 是一个 JSON-RPC 响应（`result` 为 `task`/`statusUpdate`/`artifactUpdate`），每 15 秒可能有 keep-alive 注释帧；答案正文看 artifact id `response`，思考看 `reasoning`，终态 status update 的 metadata 带 `iris.usage`。

对外 HTTP 的 `SendMessage`/`SendStreamingMessage` 若没有自带 `params.metadata.iris.mcp`，会自动注入 boxes（见上文「对外 HTTP 的 boxes 注入」）；想用自己的工具就显式给出：

```json
"metadata": {
  "iris.mcp": [
    {"name": "khala", "url": "http://localhost/mcp", "socket": "/run/iris/sockets/khala.sock", "prefix_tools": true}
  ]
}
```

卡片增删改查也只在对外 HTTP：

```sh
curl -sS -H 'Authorization: Bearer <token>' http://127.0.0.1:8080/cards
curl -sS -X POST http://127.0.0.1:8080/cards \
  -H 'Authorization: Bearer <token>' \
  -H 'Content-Type: application/json' \
  -d '{"id":"helper","name":"助手","description":"测试卡片","model":""}'
curl -sS -X PUT http://127.0.0.1:8080/cards/helper \
  -H 'Authorization: Bearer <token>' \
  -H 'Content-Type: application/json' \
  -d '{"name":"助手2","system_prompt":"你是助手。"}'
curl -sS -X DELETE -o /dev/null -w '%{http_code}\n' \
  -H 'Authorization: Bearer <token>' http://127.0.0.1:8080/cards/helper
```

本机 UDS 也可以用 `curl --unix-socket` 访问，免鉴权但仍要 `A2A-Version`：

```sh
curl -sS --unix-socket /run/iris/sockets/infer.sock \
  -X POST http://localhost/agents/iris/jsonrpc \
  -H 'Content-Type: application/json' \
  -H 'A2A-Version: 1.0' \
  -d '{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{"messageId":"m-1","role":"ROLE_USER","parts":[{"text":"你好"}]}}}'
```

## 验证

- `cargo test -p infer`：`crates/infer/src/executor.rs` 的单元测试覆盖取消窗口与取消登记清理、同会话并发被拒、父任务主体归属与深度、续接快照按 `message_id` 补消息、敏感 metadata 脱敏、落库失败降级、不同主体会话隔离、取消只对同一主体生效；`crates/infer/src/tasks.rs` 覆盖任务库持久化与重启恢复、列表过滤/分页与上游 `InMemoryTaskStore` 逐项一致、终态上限回收与重启恢复、卡片实例隔离与孤立记录清理、包装器回收同步清归属与谱系、任务库权限 0700/0600；`crates/infer/tests/server.rs` 覆盖对外 HTTP 的 401/`/healthz`、`/cards` 增删改查并落盘、新建卡片立即跑 A2A、boxes 注入、主体头伪造无效、对外入口会话记在 token 主体下、按请求 `iris.mcp` 调用远端 MCP、卡片自带 `mcp` 成功与连不上返回 400、REST `POST /agents/<id>/rest/message:send`、跨主体任务隔离、`allow_self` 自调用子任务继承父任务主体、重启后任务记录与分页可查、改卡片/删后重建看不到旧任务记录。
- `cargo test -p e2e`：跨服务端到端场景（`crates/e2e/tests/{skill_mcp,khala_mcp,http_cards,irish_shell}.rs`），起真实 UDS/TCP 服务并用 rig 的 `MockCompletionModel` 脚本化模型；其中 `http_cards` 覆盖真实 TCP 上的卡片 CRUD、鉴权与两个 token 主体的会话隔离。
- `bash scripts/verify.sh`：仓库级一键门禁（cargo test/clippy/fmt、irisos 单元测试、`bash -n irisos/provision.sh`、`render-config.py --check`）；`nix flake check` 复用同一份离线步骤。
- `irisos/vm-verify/`（`stage.sh`、`serve.py`、`launch.sh`、`run.sh`）：纯 qemu 验证机上端到端跑 provision、四个服务、UDS/对外 HTTP A2A、卡片 CRUD 与 `irish -c`/`-p`，步骤与其自身限制见 `irisos/vm-verify/README.md`。

## 已知边界与限制

- **任务记录持久化**：任务由每卡片实例的 `SqliteTaskStore` 落在 `IRIS_INFER__TASKS_DB`（默认与 `cards_db` 同目录的 `tasks.db`，新建目录 0700/文件 0600）；重启后同主体仍能 `GetTask`/`ListTasks`/`SubscribeToTask` 查到自己名下的记录（跨主体继续被拒，分页字段重算正确），每卡片视图保留最近 256 条终态任务用于回收（不是推理上限）。知道旧 `taskId` 的客户端可以在重启后读回已完成的任务。任务入 store 到 `run_task` 登记主体之间有一段极短窗口；崩溃在归属写入之前留下的未完成任务没有 `principal`，重启后不对任何主体可见（不恢复归属）。
- **主体隔离**：会话、父任务归属、执行器取消句柄与任务记录（`GetTask`/`CancelTask`/`SubscribeToTask` 按主体拒为 `TASK_NOT_FOUND`，`ListTasks` 按主体过滤）都按主体隔离；集成测试 `跨主体不能读取或取消别人的任务` 与 `自调用子任务继承父任务主体` 覆盖。已知剩余边界：任务入 store 到 `run_task` 登记归属之间有极短窗口，窗口内同主体的 `GetTask`/`CancelTask`/`SubscribeToTask` 也会拿到 `TASK_NOT_FOUND`（跨主体不泄露存在性）；同 uid 的本机客户端按内部调用处理（可访问任意主体任务），与「同 uid 即同信」边界一致。
- **`subscribe`（`SubscribeToTask`）**：支持。上游的实现是：活动任务的首帧从执行中的内存任务快照发出，随后是 broadcast 事件；订阅者落在 32 条事件缓冲后面时收到错误并结束流（`subscription fell behind active execution`）；对已经终态的任务订阅返回 `UNSUPPORTED_OPERATION`；任务处于两轮之间时先发存储里的任务快照再跟随下一次执行。**已对照 `a2a-server-lf 0.6.0` 源码核实不会泄露敏感 metadata**：首帧用 `prepare_task_for_execution` 构造的 task（新建时 `metadata=None`，续接取自 `SanitizingTaskStore::get`），两轮之间读同一个包装，流事件由执行器 `task_snapshot` 与带清理的状态/产物构造。
- **不设推理硬上限**：不设步数、回合数、深度、上下文窗口、token 预算或单任务超时的硬上限；只有显式取消。服务端会算调用深度并注入工具作用域，但不按深度拒绝；上下文随会话持续累积到 `infer.db`，窗口由模型侧处理，infer 不截断。
- **两个绑定与未支持的方法**：JSON-RPC 与官方 HTTP+JSON/REST 都已挂载；push 通知未配置存储（JSON-RPC 方法不支持，REST 的 pushNotificationConfigs 路由报不支持）；`GetExtendedAgentCard`/`GET .../rest/extendedAgentCard` 没有配置扩展卡片来源（按上游行为报错）；REST 的 `/{tenant}/...` 路径别名只传递 tenant 字段，不提供租户级隔离。
- **卡片 `mcp` 的边界**：卡片 `mcp` 只在建卡/覆盖与启动装载时连接一次，运行期不会热重连（改端点用 `PUT /cards/{id}` 重建卡片，或改 `cards_db` 后重启）；连接失败使建卡失败（400）且不落库，但库里已有卡片在重启装载时连不上会让启动失败；握手也跟随 `mcp[].timeout_secs`。改/删卡片会重建任务存储视图（新实例 id）：旧实例的任务记录不删但新卡片看不到（`GetTask`/`ListTasks`/`SubscribeToTask`/`CancelTask` 按看不到/`TASK_NOT_FOUND` 处理），重启装载时清理不属于当前卡片实例的孤立记录；已落库会话保留。**改/删时已经在跑的任务不会被主动取消**：旧执行器会跑到结束并把结果写进 `infer.db` 的会话（同一主体/智能体 id/contextId 的新卡片能读到这段历史），任务记录写在旧实例名下；会话互斥与取消登记在跨卡片共享的 `Shared` 里，所以旧任务在跑期间新卡片上同一（主体、智能体、contextId）的请求仍被拒；执行器层的取消句柄仍按主体保留在 `Shared`，但新卡片的任务视图查不到旧任务记录（A2A `CancelTask` 按 `TASK_NOT_FOUND` 处理）。新请求立刻用新卡片。
- **种子只补缺**：`IRIS_INFER__AGENTS` 只在库里缺该 id 时写入；删掉种子卡片后重启会重新出现；改环境里的种子不会覆盖已有卡片。
- **自调用与主体**：`allow_self` 自调用走本机 UDS，连接方 uid 是 `iris-infer` 自身，执行器按「内部调用」放行并让子任务继承父任务主体；已由集成测试 `自调用子任务继承父任务主体` 覆盖（A 的 token 主体触发 `allow_self`，父子任务都归属 A，B 读/取消/列表都看不到）。
- **对外入口只有一个主体**：只有一个 Bearer token，拿到同一 token 的调用方互相不隔离（会话、任务记录、取消权限都按同一个 token 主体算）；换 token 要到文件里改并重启。
- **入口与权限**：UDS 套接字固定 `0660`，属组靠父目录 setgid 继承，没有 mode/group 配置；对外 HTTP `/healthz` 不鉴权；`/cards` 只在对外 HTTP 提供，UDS 没有卡片增删改查。
- **请求与模型限制**：JSON-RPC 与 boxes 注入缓冲上限 10 MiB；provider 按 OpenAI 兼容协议只走 `/chat/completions`；`timeout_secs` 0 不设上限；MCP 的 `timeout_secs`（握手、列工具与工具调用共用）不填或 0 也不设超时，HTTP 传输沿用上游默认的响应上限与控制超时。
- **MCP 安全边界**：没有 MCP host/形状白名单，只接受 HTTP（含经任意 UDS 路径），不启动子进程；能连上入口等于以 `iris-infer` 身份出网并能带任意请求头。
