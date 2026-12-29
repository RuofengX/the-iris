# infer 组件技术与接口契约参考

> 性质：技术与接口契约参考（非 PRD）。产品需求、行为规则与验收标准以 `docs/prd/infer.md` 为准；本文件承接原 PRD 中的接口、配置、协议与实现约束细节，供设计与实现参考。与代码现状冲突处以代码及最新审计为准。

适用范围：`crates/infer` 及其直接驱动的 `core::Inference` 推理循环。
本文件定义**目标契约**（包含待实现的新能力）。尚未落地的条目在末尾第 9 节「历史实现基线与参考（非产品需求）」集中列出，不冒充已实现。

## 1. 定位与不变量（实现口径）

1. **推理与模型密钥的唯一边界**：模型 provider 配置与 API key 只归 `infer` 管理；其他组件（含 `khala`）要通过 `infer` 跑推理，不各自直连模型 API。
2. **上下文是唯一推理状态**：推理上下文持久化在 `infer.db`（rig-memory / `core::SessionStore`），按会话键 `<主体>!<卡片id>!<contextId>` 续接；模型回复整块入栈，半截回复不入栈。
3. **不内置业务工具，内置最小 A2A 编排工具**：`infer` 自己不带 shell/文件等业务工具；业务工具全部来自 MCP（配置默认 MCP、卡片 MCP、请求 `iris.mcp`）。`infer` 提供两个 A2A 原生编排工具 **`agent_list`** 与 **`delegate`**（受卡片 `allow_delegate` 与调用方 ACL 控制），以及兼容保留的 `allow_self` 自调用工具（默认关闭）。
4. **默认卡 `iris` 永不可删**：固定常量 `DEFAULT_CARD_ID = "iris"`。该卡始终存在、`default=true` 且 id 不可变；任何 `Registry` 调用方（HTTP、宿主工具、种子配置）都不能删除它或取消它的 `default` 标记。它的模型、提示词、温度、MCP、`shared` 等配置允许修改。
5. **不设推理预算上限**：没有步数、回合、token、上下文窗口或单任务总时长硬上限；只响应协作式取消。`delegate` 委派也不设隐式步数/预算上限，递归范围由 `allow_delegate`、目标 ACL 与显式取消控制。
6. **不启动 stdio 子进程做 MCP**：只接受 HTTP Streamable MCP（可直接连 TCP，也可经 Unix socket 转发）。
7. **内嵌也必须绑 UDS**：本机 UDS 是内部委派与 `allow_self`、khala 节点派发的承载通道；任何完整桌面嵌入装配都必须实际监听 `socket` 指向的 UDS。

## 2. 部署与嵌入契约

### 2.1 配置结构 `infer::config::Config`

| 字段 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `provider` | `Provider` | 空默认 | 默认模型 provider |
| `providers` | `BTreeMap<String, Provider>` | `{}` | 命名 provider（模型名 `<name>/<model>` 引用） |
| `socket` | `String` | `/run/iris/sockets/infer.sock` | 本机 A2A UDS 路径 |
| `db` | `String` | `~/.local/share/iris/infer.db` | 推理上下文 SQLite |
| `cards_db` | `String` | `~/.local/share/iris/cards.db` | 卡片与 provider 设置库（同时推导 `tasks.db`、`provider.key` 所在目录） |
| `tasks_db` | `String` | 空（取 `cards_db` 同目录 `tasks.db`） | 任务库 |
| `agents` | `Vec<InferAgent>` | `[]` | 种子卡片（仅在库中缺该 id 时写入） |
| `default_mcp` | `Vec<McpConfig>` | `[]` | 所有卡片共享的默认 MCP |
| `http` | `HttpConfig` | 见下 | 对外 TCP HTTP 配置 |

`HttpConfig`：`listen`（空 = 不绑对外 TCP）、`token_file`、`token`（`#[serde(skip)]`，只允许代码嵌入注入，环境变量注入无效）、`public_url`（写入卡片接口地址的基址）、`boxes` / `boxes_mcp`（`#[serde(skip)]`）。

`Provider`（定义在 `crates/core/src/config.rs`）：`model`、`base_url: Option<String>`、`api_key_env`（默认 `OPENAI_API_KEY`）、`api_key_file: Option<String>`（裸文件名走 `$CREDENTIALS_DIRECTORY`，带路径则展开 `~`）、`timeout_secs`（默认 0，0 = 不限；只卡连接与无响应间隔）。密钥优先级：`api_key_file` → `IRIS_API_KEY_FILE` 文件 → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `api_key_env` 环境变量。环境变量前缀为 `IRIS_INFER__`（如 `IRIS_INFER__AGENTS`）。

### 2.2 嵌入入口契约

- `EmbeddedConfig { token: String, boxes_mcp: Option<McpConfig> }`。
- `Config::into_embedded(EmbeddedConfig) -> Config`：清空 `http.token_file`、写入内存 `http.token`；把 `boxes_mcp` 明确写入（即使为 `None` 也不回落默认 boxes socket）。
- `InferServer` 对外入口：
  - `http_router() -> Option<Router>`：宿主 `.nest("/infer", router)` 内嵌的标准方式（保留给本地回环监听）。
  - `serve_tcp(listener, shutdown)`：只用调用方 TCP listener，不碰 UDS。
  - **`serve_uds(shutdown)`（目标新增公开方法）**：只绑定并服务本机 UDS（带 `ConnectInfo<PeerUid>`、权限 `0660`、退出删除套接字），**不要求 `http.listen` 非空**。桌面内嵌宿主用它把 UDS 跑起来，同时继续用 `http_router()` 挂在本地回环 `/infer` 下。
  - `run_with_shutdown(shutdown)` / `run_on(listener, shutdown)`：保留给独立形态或希望 infer 直接拥有 TCP 监听器的调用方（`run_on` 的 TCP 路由根路径不带宿主 `/infer` 前缀，因此桌面把 `/infer` 嵌进总路由时**不**用 `run_on` 绑同一个 TCP listener，而用 `http_router()` + `serve_uds()` 组合）。
  - 修正 `serve` 的边界：显式只请求 UDS 时，不因 `http.listen == ""` 报错。
- 桌面 `app` 内嵌参数：`db=<data>/infer/infer.db`、`cards_db=<data>/infer/cards.db`、`socket=<data>/infer/infer.sock`、`http.listen=""`、`http.public_url="<回环base_url>/infer"`，`into_embedded` 注入内存 token；宿主启动时同时 spawn `serve_uds(shutdown)`。
- **UDS 路径与 AgentCard 契约**：UDS 上的路由根是 `/agents/...` 与 `/.well-known/agent-card.json`，**没有 `/infer` 前缀**。UDS 入口在响应 `GET /.well-known/agent-card.json`、`GET /agents/{id}/.well-known/agent-card.json` 与 `GET /agents` 时，返回的 `AgentCard.supportedInterfaces` 必须派生自 UDS 基址 `http://localhost`（路径即 `/agents/<id>/jsonrpc` 与 `/agents/<id>/rest`），而不是 HTTP `public_url` 的 `<base_url>/infer`。这样在源头就让所有走 `core::a2a::client_from_card_over_socket` 的调用方（khala、irish、`allow_self`、本地 `delegate`）自动拼出 `/agents/...` 路径，不用各调用方各自裁剪 `/infer` 前缀；而本地回环 HTTP `/infer` 入口仍返回带 `/infer` 的卡片 URL。

## 3. HTTP 路由与鉴权契约

### 3.1 路由清单

`agents_router`（UDS 与本地对外 HTTP 共有，默认不过滤卡片）：

| 方法 | 完整路径 | 说明 |
| --- | --- | --- |
| GET | `/.well-known/agent-card.json` | 根 AgentCard（取 `default=true` 的卡片，多张取 id 最小；无 default 取 id 最小；无卡 404）。默认卡不变量保证至少存在 `iris` |
| GET | `/agents`（目标新增） | 列出当前入口可见的 `AgentCard[]`（本地入口为全部本地卡；带 ACL 门控的入口只列该调用方可见的卡） |
| ANY（A2A 实际 POST/GET） | `/agents/{id}/jsonrpc`、`/agents/{id}/rest/...` | 由 `a2a-server-lf` 提供完整 A2A 绑定（含 `message:send`、`message:stream`、`tasks/{id}`、`tasks/{id}/cancel`、subscribe 等标准路径） |
| GET | `/agents/{id}/.well-known/agent-card.json` | 指定卡片 AgentCard |
| GET | `/healthz` | 健康检查，**不校验 token** |

`external_router`（**只挂在本地对外 HTTP，不挂 UDS，也绝不直接暴露给对端端口**）：

| 方法 | 路径 | 鉴权 | 契约 |
| --- | --- | --- | --- |
| GET / POST | `/cards` | Bearer | 列出 / 新建卡片（`default=true` 冲突或与非 `iris` 卡冲突返回 409） |
| GET / PUT / DELETE | `/cards/{id}` | Bearer | 读 / 整条覆盖更新 / 删除卡片；`DELETE /cards/iris` 返回 `409`，`PUT /cards/iris` 不允许改 `default=false`；`PUT` 若 `spec.id` 非空且不等于路径 `{id}` 返回 `400`（空串则视为路径 id） |
| PATCH（目标新增） | `/cards/{id}` | Bearer | 部分更新：body `{"patch": {...部分 InferAgent 字段...}, "expected_revision": 可选整数}`；先合并旧 spec 再校验；`patch.id` 若存在且不等于路径 id 返回 `400`；`expected_revision` 与当前 `revision` 不符返回 `409`；主卡保护规则同 `PUT`；成功响应在 `X-Card-Revision` 头返回新 `revision`（`GET /cards`、`GET /cards/{id}` 也带 `X-Card-Revision` 头，JSON body 形状不变） |
| GET / PUT | `/provider` | Bearer | `GET` 返回 `{"model": string|null, "base_url": string|null, "has_key": bool}`（不回传密钥）；`PUT` 请求 `{model: string, base_url: string, api_key?: string}`：`model` 去空白非空、`base_url` 非空须以 `http://` 或 `https://` 开头（否则 400），`api_key` 省略或空串表示不改密钥 |

`PUT /provider` 语义不变：`api_key` 省略或空串表示不修改密钥；非空则写 `<cards_db 目录>/provider.key`（父目录 0700、文件 0600、临时文件 `.tmp` 原子 rename）。`model` 与 `base_url` 落 `cards.db` 的 `settings` 表（键 `provider`）。目标契约下模型在每次任务开始时按当前 provider 配置与命名 provider 表解析，改 provider 或改卡片 `model` 后**新任务立即生效**，无需改 `instance` 重建卡片。

### 3.2 受控门控路由与自定义主体（供对端 HTTPS 入口复用）

目标在 `infer::server` 新增公开能力（具体类型签名以实现为准，行为必须如下）：

- **`Principal` 公开可构造**：校验非空、无控制字符、长度 ≤128；提供 `as_str()`。宿主对端网关可创建 `Principal("peer:<peer_id>")`。
- **`AgentAccessGate`（async trait，tokio）与 `gated_agents_router(registry: Arc<Registry>, gate: Arc<dyn AgentAccessGate>, public_base: String) -> Router`**：
  - `public_base` 为该门控入口对外的规范化基址（如 `https://192.168.1.23:47620`，去尾部 `/`、纯 https origin、无 userinfo/query/fragment；构造 Router 时校验一次）。
  - `gate` 对每个已认证请求返回 `GateDecision`：
    - `principal: Principal`；
    - `allowed_cards: Option<BTreeSet<String>>`（`None` 为不额外按集合过滤本地卡，但共享入口由 gate 自己给精确集合 `Some(...)`；未授权卡一律 **404**）；
    - `mcp_injection: McpInjection` = `AllowClient`（仅可信内部入口）| `Deny` | `ReplaceWith(Vec<McpConfig>)`（服务端按当前会话上下文算出的可信 MCP 列表）；
    - `allow_parent_task_id: bool`；
    - `scope_allow_delegate: bool`（对端 ACL 的 `allow_delegate` 从这里传入 infer 工具注入判断）。
  - `GET /agents`、根 `agent-card.json`、单卡 `agent-card.json` 与 `/agents/{id}/...` 分发统一应用卡片过滤，且这些接口返回的 `AgentCard` 接口 URL 以 `public_base` 为基址生成（`/agents/<id>/jsonrpc` 与 `/agents/<id>/rest`，对端门控卡声明 HTTP Bearer scheme）。
  - **metadata 唯一最终改写规则**（门控在请求进入官方 handler 前统一做，外层网关只出 `GateDecision` 不自行改 body）：
    1. 对 `SendMessage` / `SendStreamingMessage`（及 REST 对应 message:send / message:stream）若 `message.contextId` 为空，先生成 32 位随机小写 hex `contextId` 写入 `message.contextId`。
    2. 从请求级 `params.metadata`（`SendMessageRequest.metadata`）与消息级 `params.message.metadata`（含 REST 对应位置）中**一律删除**保留键：`iris.mcp`、`iris.parent_task_id`、`iris.usage`、`iris.system_instructions` 及所有 `khala.` 前缀键；`iris.trace_id` 仅保留格式合法者（否则删除后由服务端生成新随机值）。
    3. 根据 `mcp_injection`：`ReplaceWith(list)` 把 `list` 写进请求级 `params.metadata["iris.mcp"]`；`Deny` 不写；`AllowClient` 保留客户端请求级 `iris.mcp`（仅允许内部可信入口选这个值）。门控路由一律剥除 `iris.system_instructions`；只有不走门控的内部可信 `external_router`（Bearer 为内存 `infer_token`）允许它透传到执行器。
    4. 把 `allow_parent_task_id` 与 `scope_allow_delegate` 放进请求扩展，`dispatch` 先剥外部伪造的 `x-iris-principal`、`x-iris-allow-parent-task`、`x-iris-scope-allow-delegate` 头，再从扩展写内部头供 `ExecutorContext.service_params` 读取。
  - 门控中间件把 `Principal` 放进请求扩展，`dispatch` 继续执行「先删外部 `x-iris-principal` 头、再写扩展中的主体头」的现有逻辑。
  - 门控路由**只包含 A2A 卡片与任务路由**，绝不合并 `/cards`、`/provider`。

### 3.3 鉴权与主体隔离

- 对外 HTTP：`Authorization: Bearer <token>`，常量时间比较，失败 `401` + `WWW-Authenticate: Bearer`。`/cards`、`/provider`、`/agents/*` 要 token；`/healthz` 不要。UDS 路由无 token，按套接字权限 + `SO_PEERCRED` uid。
- 主体标识：UDS = `uid:<n>`（peer uid 缺失则 `uid:unknown`）；对外 HTTP = `token:<sha256 前8字节 hex>`。请求头 `x-iris-principal` 仅供内部转发，入口先剥离客户端伪造的该头再写入。
- **主体隔离矩阵**：
  - 会话键为 `<主体>!<智能体id>!<contextId>`（转义后超长取 sha256 摘要）。不同主体（例如两个 `peer:<peer_id>`、或 `peer:...` 与本地用户 `token:...`）拿同一 `contextId` 也接不上彼此上下文。
  - 跨主体 `GetTask` / `CancelTask` / `SubscribeToTask` 对普通外部主体一律按 `TASK_NOT_FOUND` 拒绝（线上数值错误码 `-32001`，reason `"TASK_NOT_FOUND"`）；`ListTasks` 按主体过滤并重算 `totalSize` 与分页。
  - **UDS 内部调用的任务访问边界**：现有执行器允许 `internal`（UDS 连接方 uid == infer 自身 euid）请求绕过单任务 `owner` 相等检查，是为了让 `delegate` 在 UDS 上的调用助手能轮询/取消它自己发起的子任务。这条旁路**只对 UDS 连接生效**（对端 HTTPS 与本地 HTTP `/infer` 入口的请求绝不走它）；而模型通过 `delegate` 工具参数传来的 `task_id` 续接请求在工具层先做归属白名单校验（见 6.2「续接参数归属校验」），**不靠** internal 旁路替模型兜底，防止模型拿别的会话的 `task_id` 去续接或取消别人的任务。
  - 卡片定义本身在 `Registry` 全局共享，但可见性由入口门控决定：单 token `external_router` 登录后可管理所有卡；门控路由按 `AgentAccessGate` 过滤，且对端网关额外要求 `shared=true`。
- 父任务与跨实例规则：
  - **同一 infer 实例内**：普通外部主体引用 `iris.parent_task_id` 时，父任务必须已在 `task_owners` 中存在且属于同主体；内部调用（UDS 上 peer uid == 本进程 euid，如本地 `delegate`）可引用本实例任意存在的父任务，并让子任务**继承父任务的原始主体**。
  - **跨 infer 实例**：对端端口入站一律剥掉 `iris.parent_task_id`；`delegate` 到远端 `peer:...` 目标时不发送该键。跨机调用链只用 `iris.trace_id` 关联，不把另一台机器的任务 id 当本机外键。
  - **内部 uid 的信任圈**：同机同 euid 的 UDS 连接方都会被判为 `internal`；桌面内嵌模式下 khala 与宿主同进程，属于该内部信任圈，故 khala 节点调用**禁止**携带 `iris.parent_task_id`（维持现状），`delegate` 只对非 khala 作用域的普通会话开启或按卡片 `allow_delegate` 与目录过滤执行（khala 作用域见 `khala.md`）。

## 4. A2A 契约

### 4.1 卡片与寻址

- URL `/agents/{id}` 的 `{id}` 必须命中注册表卡片 `id`（或在门控入口中对当前调用方不可见），否则 404。
- **默认卡**：常量 `DEFAULT_CARD_ID = "iris"`。
  - **启动单事务迁移（幂等，修复旧库坏状态）**：打开 `cards.db` 时在同一 SQLite 事务里执行：① 若 `cards` 表缺 `revision` 列先补列（默认 `1`）；② 若 `iris` 不存在则插入 `InferAgent { id: "iris", default: true, shared: true, allow_delegate: true, ..默认 }`（`revision=1`）；若已存在则保留用户改过的 `model`/`system_prompt`/`mcp` 等字段，强制把 `spec.id` 修正为 `"iris"` 且 `spec.default` 改回 `true`；③ 把**所有非 `iris` 卡**的 `spec.default` 强制改为 `false`。事务提交后再加载运行时，保证无论从什么旧状态升级都恰好只有 `iris` 一张 `default=true` 卡且永不缺它。种子 `agents` 仍在迁移后只对库中缺失的普通 id 补入（拒绝给非 `iris` 卡 `default=true`）。
  - `iris` 记录先持久化在 `cards.db`，即使 provider 尚未配置也保证在列表与 `GET` 中存在；provider 未就绪时实际调用 `iris` 返回清晰的「模型未配置」任务失败/错误，不删除卡片。
  - `Registry::delete("iris")` 返回 `CardError::Conflict`（HTTP 409，`default_card_protected`）。`Registry::update`/`PATCH` 对 `iris` 强制 `id="iris"`、`default=true`（显式传 `default=false` 返回 409）。
- **id 与 MCP server name 校验**：`PUT`/`PATCH` 中若显式给了非空 `id` 且不等于路径 `{id}` 返回 **400**（统一拒绝路径与载荷 id 不一致）。卡片 `mcp` 列表内各元素的 `name` 必须**互不重复**（建卡或更新 `mcp` 时校验，重名返回 `400`），以便宿主 `card_update` 能按 `name` 无歧义还原脱敏凭据。
- **脱敏辅助函数**：infer 提供共用的 `redact_card_spec(spec) -> InferAgent`（把 `mcp[].authorization` 与 `mcp[].headers` 各 value 替换为 `"***"`，并去掉/打码 `url` 中的 userinfo 密码与 query 里键名含 `token`/`key`/`secret`/`auth` 的参数值），供 `card_*` 工具与将来管理接口统一调用，避免各处漏脱敏。
- 普通卡片 id 规则：小写字母/数字/连字符，首尾非 `-`（保留现有 `validate_agent_id`）。普通卡 `default=false`，`shared` 默认 `false`。
- 卡片 `capabilities.streaming = true`，未声明 `pushNotifications`；接口列表首项 JSONRPC、第二项 HTTP+JSON。`AgentCard` 的接口 URL 由生成入口的公开基址决定：本地回环入口用 `http://127.0.0.1:<port>/infer`，对端入口用 `peer_public_base`（`https://...`，无 `/infer` 前缀）；同一 `InferAgent` 规格不因入口不同而改库，只按入口基址派生 `AgentCard`。对端门控入口的 `AgentCard` 声明 HTTP Bearer 认证方案。

### 4.2 A2A 方法与线上协议格式

委托官方 `DefaultRequestHandler`（`a2a-server-lf`）11 个方法。本仓锁定版本 `a2a-lf 0.4.3` / `a2a-server-lf 0.6.0` / `a2a-client-lf 0.3.0` 的线上格式已对照上游源码核实，契约如下：

- **版本协商**：接口只支持 A2A 主版本 `1`（请求头 `a2a-version: 1.0`，或上游支持的 query `?a2a-version=1.0`，header 优先）。**缺少 `a2a-version` 时上游按规则解释为 `"0.3"` 并拒绝**（返回 `VERSION_NOT_SUPPORTED`），不是「默认 0.3 放行」。官方 `a2a-client-lf` 会自动带 `a2a-version: 1.0`；任何手写 HTTP 调用（如 curl/运维脚本）必须带 `a2a-version: 1.0`。
- **线上字段名与状态字符串**（线上 JSON 是 ProtoJSON 风格驼峰，不要写 Rust 字段名）：
  - 消息字段：`message.contextId`、`message.taskId`（Rust 里叫 `context_id`/`task_id`），不存在 `iris.contextId` metadata 键。
  - `TaskState` 序列化字符串（`core::a2a::state_name` 返回值相同）：`TASK_STATE_UNSPECIFIED`、`TASK_STATE_SUBMITTED`、`TASK_STATE_WORKING`、`TASK_STATE_COMPLETED`、`TASK_STATE_FAILED`、`TASK_STATE_CANCELED`、`TASK_STATE_INPUT_REQUIRED`、`TASK_STATE_REJECTED`、`TASK_STATE_AUTH_REQUIRED`。文档行文中提到 Rust 枚举 `Working` 时，指线上 `TASK_STATE_WORKING`。
- **错误格式**：
  - JSON-RPC 业务/参数错误返回 HTTP **200**，body `{"jsonrpc":"2.0","id":...,"error":{"code":<int>,"message":"...","data":...}}`：参数非法 `code=-32602`（reason `INVALID_PARAMS`）、请求非法/会话互斥 `-32600`（`INVALID_REQUEST`）、任务不存在/跨主体拒访 `-32001`（`TASK_NOT_FOUND`）、内部错误 `-32603`（`INTERNAL_ERROR`）。
  - REST 错误返回 HTTP 4xx/5xx，body 为 `google.rpc.Status` 结构（`details[0].reason` 为大写 reason，如 `VERSION_NOT_SUPPORTED`、`TASK_NOT_FOUND`；版本不符 HTTP 400 且 `error.code`/`-32009` 映射为 `FAILED_PRECONDITION`）。
- **可用方法**：`SendMessage`、`SendStreamingMessage`、`GetTask`、`ListTasks`、`CancelTask`、`SubscribeToTask`。
- **不可用方法（上游不支持错误）**：四个 push notification 方法（`PUSH_NOTIFICATION_NOT_SUPPORTED`，`-32003`）与 `GetExtendedAgentCard`（`EXTENDED_CARD_NOT_CONFIGURED`，`-32007`）。

### 4.3 metadata 契约

| 键 | 方向 | 格式 | 语义与校验 |
| --- | --- | --- | --- |
| `iris.mcp`（常量 `META_MCP`） | 请求读入 | **`Vec<McpConfig>` JSON 数组** | 非数组或结构非法 → `INVALID_PARAMS`（-32602）；连接或列工具失败 → `INTERNAL_ERROR`（-32603）；门控默认剥外部值并按 `ReplaceWith` 写服务端可信值 |
| `iris.system_instructions`（常量 `META_SYSTEM_INSTRUCTIONS`，目标新增） | 请求读入（仅内部可信 `external_router` 保留） | 非纯空白 UTF-8 字符串，UTF-8 字节长度 ≤ 65,536（64KB） | 本轮临时附加系统指令：交 `core::Inference::with_ephemeral_system`，只在 `Inference::request()` 生成的临时 `messages` 里插入基础 `system` 消息之后（折叠开启时也在 `render_view` 之后插入），**不写入 `self.context`、不持久化到 `infer.db`、不进折叠账本**，下一轮未携带即失效；非字符串、全空白或超长 → `INVALID_PARAMS`（-32602）；门控入站剥除，`delegate` 子任务与跨机出站不携带 |
| `iris.parent_task_id`（常量 `META_PARENT_TASK_ID`） | 请求读入 | 非空字符串 | 仅同一 infer 实例内做父任务存在与归属校验；跨实例门控 `allow_parent_task_id=false` 强制剥离/不发送 |
| `iris.trace_id`（常量 `META_TRACE_ID`，目标新增） | 请求读入并透传/写出 | 1–64 位 ASCII 字母数字或 `-`（推荐 32 位小写 hex） | 只作跨机与跨代理链路追踪，不参与鉴权；格式非法时忽略并生成新值；终态 metadata 可携带便于对账 |
| `iris.usage`（常量 `META_USAGE`） | 响应写出（入站只删不写） | rig `Usage` 序列化 JSON | 写在终态 status update 与终态答案 artifact 的 metadata；门控入口删除入站同名键防伪造用量 |
| `iris.tool_event`（目标新增，只写事件 metadata） | 响应 `StatusUpdate` 写出 | JSON 对象（见 4.4） | 原生工具（`delegate`/`agent_list`/`allow_self` 等）的生命周期工具事件，供界面折叠成工具卡 |
| （仅本地 `external_router` 自动注入） | 服务端注入 | `[{boxes}]` | 仅当配置了 `boxes_mcp` 且调用方未传 `iris.mcp` 时注入默认 boxes MCP；对端门控入口用服务端 `ReplaceWith` 注入的作用域 MCP，不走无差别默认注入 |

- `contextId` **必须走 A2A 消息标准字段 `message.contextId`**（以及续接任务用 `message.taskId`）；不存在 `iris.contextId` metadata 键。
- `McpConfig` 字段与约束不变（HTTP only、无 stdio、客户端不跟随重定向、`Debug` 对 `authorization`/`headers` 脱敏）。补充安全规则：会话作用域 token 一律放 `authorization: "Bearer <scope_token>"`，**不得放进 `url` 的 path/query**（`Debug` 与 URL 错误信息不脱敏 URL）。
- **任务级 MCP 连接的内部归因头（服务端注入，非模型参数）**：执行器 `effective_tools` 为当前任务连接服务端注入的可信 `iris.mcp` 时，把克隆出的 `McpConfig` 的 `headers` 加上 `X-Iris-Task-Id: <当前 task_id>` 与 `X-Iris-Context-Id: <当前 contextId>`（若是客户端外部入口传来的不可信 MCP 则不注入）。宿主回环 MCP 只把这两个头用于**把工具调用事件归因到具体任务以便折叠展示**，权限与 `session_allowed` 仍完全由 `Authorization` 的 scope token 决定。

### 4.4 流式事件折叠契约

`core::Inference` 流事件折成 A2A 流响应（缓冲阈值 `128` 字节，防 broadcast 溢出）：

- 起始：发一次 `Task` 快照（`state` 线上为 `"TASK_STATE_WORKING"`）。
- `artifact_id = "response"` 的 `ArtifactUpdate`：模型 `Text` 增量（≥128B 或终态 flush 时发送），首段 `append=false`、后续 `append=true`；正常结束前最后发一次 `append=false, last_chunk=true` 的**整段答案替换**（带 `iris.usage`）。
- `artifact_id = "reasoning"` 的 `ArtifactUpdate`：`Reasoning` 增量走独立 artifact，**不进答案正文**。
- **工具生命周期事件（目标补齐原生工具可见性）**：
  - 会话工具卡来自两个通道：① 宿主作用域 MCP 执行回调（本地会话现有 MCP 工具卡，宿主直接发自己的 `tool` SSE）；② **infer 原生工具**（`delegate`、`agent_list`、`allow_self` 自调工具）不经过宿主 MCP，必须由 `infer` 发结构化事件。
  - `infer` 在每轮任务构造原生工具时给闭包捕获当前任务的流事件发送器：原生工具开始执行时发一条 `StatusUpdate`（status.state = `TASK_STATE_WORKING`），其事件**顶层 `metadata`**（即现有 `status_update(task_id, context_id, state, text, metadata)` 写入的 `TaskStatusUpdateEvent.metadata` 字段）携带键 `iris.tool_event`；工具完成、失败或被取消时各发一条更新。
  - `iris.tool_event` JSON 固定字段：`{"id": "<内部调用id>", "name": "delegate", "state": "input-available"|"output-available"|"output-error", "input": {...可选...}, "output": {...可选...}, "errorText": "可选错误"}`。其中 `delegate` 的 `input` 含 `{"target": "<规范agent_ref>", "message": "<前200字摘要>"}`，`output` 只含摘要 `{"agent_ref":..., "context_id":..., "task_id":..., "state":...}`（不放整段 `reply` 或大文件内容，防事件膨胀与敏感结果重复外发）；`agent_list` 的 `output` 含目标数量摘要。
  - 宿主本地会话收到带 `iris.tool_event` 的 `StatusUpdate` 时折叠成与 MCP 一致的 `tool` SSE 事件（按 `id` 更新同一张工具卡），用于展示 `delegate` 卡的目标 `agent_ref` 与 `context_id`/`task_id`；普通不带该 metadata 的 `StatusUpdate` 保持原行为（只更新文本状态，不伪造工具卡）。
- 终态 `StatusUpdate`：`state` 为 `TASK_STATE_COMPLETED` / `TASK_STATE_CANCELED` / `TASK_STATE_FAILED`（含 `UnresolvedToolCalls` 固定文案），均带 `iris.usage`。

### 4.5 并发互斥与按主体并发配额契约

- 同一 `<主体, 智能体id, contextId>` 同时只允许一个运行中的任务：第二个并发请求立即以 `INVALID_REQUEST`（`-32600`）失败（文案含「会话 {contextId} 已有任务在运行」）。不同主体、不同卡片、不同 `contextId` 互不阻塞。
- **按主体运行中任务数准入（覆盖继承主体的 UDS 子任务）**：`Shared` 维护按最终归属主体 `owner` 的运行计数与上限配置（`set_principal_task_limit(principal, limit)`，对端网关给 `peer:<peer_id>` 配默认 8，本地主体默认不设上限）。在 `run_task` 解析出 `owner` 后、开始推理前原子递增计数并检查上限，超限立即失败并返回 `A2AError` `-32600`（message 前缀 `"rate_limited: "`），同时回滚计数；任务结束或守卫清理时释放计数。外层入口若想在未开流前直接回 HTTP 429，可在调用 handler 前按同一 `Shared` 计数做预检（预检到执行器准入之间仍有并发窗口，由执行器内的原子计数作最终防线；未开流预检失败返回 HTTP 429，进入流后竞争超额以任务失败事件 `"rate_limited: ..."` 发出）。

## 5. `core::Inference` 循环契约

1. 会话恢复与入栈：按会话键 `load`；空上下文先 `push(system_prompt)`（卡片 `system_prompt` 为空时按工具自动生成默认提示词），再 `push(user prompt)`。提示入栈后立刻调度一次持久化，之后每个 step 完成 hook 再持久化一次；任务结束写最后一份并等落盘（先发出答案再 flush，落盘失败只告警不把成功回合改判失败）。**临时系统指令隔离**：带合法 `iris.system_instructions` 的任务调用 `Inference::with_ephemeral_system(...)`，由 `Inference::request()` 在每次构造模型请求（折叠开启时先 `render_view`）后把临时 system 消息插入首条 system 消息之后；持久化上下文 `self.context` 与 step hook 保存的对象不含它。测试须验证「首轮带 `iris.system_instructions`、第二轮不带时，第二轮模型请求历史与持久化 store 中均无该文本」。
2. 工具来源与每任务动态装配顺序：
   1. `default_mcp`（启动时连一次的基础工具）
   2. 卡片 `mcp`（建卡/改卡时连接并校验，连不上则保存失败返回 400；更新时只换工具列表与 runtime 快照，非 MCP 字段更新不换 `instance`）
   3. `allow_self` 自调用工具（仅 `allow_self=true` 且当前作用域 `scope_allow_delegate=true` 时构造，工具名按 `A2aCardBuilder` 规则）
   4. 原生编排工具 `agent_list` 与 `delegate`（仅当 **`card.allow_delegate == true` 且 `scope_allow_delegate == true`** 且非 khala 节点默认关闭范围、且未被宿主工具过滤钩子按 `off` 隐藏时注入；`scope_allow_delegate` 来自服务端入口门控写入的扩展/内部头，**不是模型参数**，默认无头时为 true；对端 ACL `allow_delegate=false` 时这里为 false，连工具都不会注入。每次任务开始时按当前 `Registry`、远端目录与该任务最终归属主体 ACL 动态构造，不在建卡时冻死目标列表）
   5. 请求 `iris.mcp`（**支持数组里传多个 MCP 服务器**：每次请求逐个连接并合并工具；例如本机会话可同时传主作用域 `/api/mcp` 与浏览器作用域 `/api/browser/mcp` 两个 `McpConfig`；对端入口该值由门控 `ReplaceWith` 统一给可信列表）
   任何阶段出现的同名工具**不做取舍、不覆盖**，循环启动前直接报 `DuplicateTool` 使任务失败（例如卡片 MCP 自定义了一个名叫 `delegate` 的工具会触发重名失败，不会静默覆盖）。
3. 模型解析时机：任务开始构建 `Inference` 时按当前运行时 provider 槽、命名 `providers` 表与卡片 `spec.model` 解析模型；provider 未配置时任务以清晰错误失败，卡片记录保留。`PUT /provider` 后立即对下一条新任务生效，不需调用方重建卡片。
4. 停止条件与取消语义：保持原契约（`Cancelled` / `AlreadyAnswered` / `Failed` / `UnresolvedToolCalls` / `Answer`；A2A `CancelTask` 主体归属校验与幂等；执行器协作取消；半截回复不入栈、tool call 与结果配对；先发答案再 flush；断流等价取消）。
5. **按主体或卡片批量取消（目标新增公开接口）**：`Registry` / 执行器共享表提供 `cancel_principal(principal)` 与 `cancel_card(card_id)`，供解绑对端、删除卡片时取消相关在跑任务并触发对应 `Cancel`。

### 5.1 统一目标解析与远端目录接口

`infer` 不认识桌面 `peers.db` 或配对细节；它通过一个最小的异步目录接口（`RemoteAgentDirectory`，`async_trait` / boxed future，默认空实现）查询远端可用目标：

- `list_remote(principal: &str, query: Option<&str>, policy: ...) -> Vec<RemoteAgentEntry>`：返回调用方当前可见的远端卡片条目。`RemoteAgentEntry` 含规范 `agent_ref`（`peer:<peer_id>/<card_id>`）、`AgentCard`（接口 URL 已指向对端 HTTPS 地址）、卡片描述、对端显示名与在线提示。
- `resolve_remote_connection(agent_ref: &str, principal: &str) -> Option<RemoteAgentConnection>`：返回连接该远端卡所需的出站 Bearer token（宿主从 0600 文件读出）、**已配置证书指纹固定的 `reqwest::Client`**（强制 `.redirect(Policy::none())`）与已验证的对端 `base_url` origin。凭据只在 infer 内部组装 A2A 客户端用，**绝不放进工具 schema、工具描述、工具输出或模型上下文**。连接远端卡时按该已验证 origin + `/agents/<card_id>/...` 固定路径重写 `AgentCard.supportedInterfaces`（不盲信卡片自报的外来 host），防止 token 被卡片里的恶意 URL 带去别的机器。

可见性规则（对本地 `agent_list` 与 `delegate` 完全一致）：

| 调用方主体 | 本地 `local:` 目标 | 远端 `peer:` 目标 |
| --- | --- | --- |
| 本机用户或本机内部主体（非 `peer:` 前缀的已认证本地主体，如 `uid:<n>`、`token:<摘要>`） | 全部本地注册卡（且卡片/作用域未被禁用委派） | 目录中全部已配对设备共享给本机的卡（实际能否调通还受远端 ACL 约束） |
| 对端主体 `peer:<peer_id>` | 仅 `shared=true` 且在宿主为该对端配置的 `delegate` 目标白名单内的本地卡（默认同该对端的 `allowed_cards` 共享范围，不要求额外配置） | 仅当该对端 ACL `allow_peer_relay=true` 时才可见；否则一律拒绝（默认 false，防 confused-deputy 借本机身份调第三方） |
| khala 节点作用域任务（metadata 含 `khala.node_id` / `khala.graph_token` 或节点作用域标记） | 默认关闭 `delegate`（除非调用方显式为 khala 配置允许委派的目标白名单） | 默认关闭 |

本地目标解析结果记为规范 `local:<card_id>`；`delegate.target` 接受规范引用或裸 `<card_id>` 简写。**目录过滤所用的主体是该任务解析 `iris.parent_task_id` 后得到的最终归属主体（继承后的 `owner`），而不是本地 UDS 连接自身的 `uid:<euid>`**，保证对端设备委派到本地子代理后，子代理看到的候选目标仍受原对端权限约束。

### 5.2 `agent_list` 与 `delegate` 工具契约

两个工具都用 rig `DynamicTool` 形态（schema 均 `deny_unknown_fields`）：

#### `agent_list`

- 参数：`{"query": "可选，匹配 id/名称/描述的子串", "kind": "可选，local 或 peer"}`，参数均可省略。
- 返回 JSON：`{"agents": [{"ref": "local:writer", "name": "...", "description": "...", "kind": "local"|"peer", "peer_id": null|"32hex", "online": true|false}]}`（本地卡 `online` 恒为 `true`；远端 `online` 只是最近发现/缓存提示，不代表本次调用必成功）。
- 只列当前调用方主体按上表可见的目标；不返回任何 token、内部 socket 或请求头。

#### `delegate`

- 参数：

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `target` | string | 是 | `local:<card_id>`、`peer:<peer_id>/<card_id>`，或裸 `<card_id>`（视为本地卡） |
| `message` | string | 是 | 交给目标智能体的任务或问题文本（非空，去空白后非空） |
| `context_id` | string | 否 | 续接与该目标智能体的已有 A2A 上下文时填写上次返回的 `context_id`；不填则由对端生成新 `contextId`（子代理独立上下文） |
| `task_id` | string | 否 | 续接该目标智能体未终态任务时填写（须通过下方续接参数归属校验） |

- **续接参数归属校验（安全硬规则，防借 internal 旁路劫持任务）**：`delegate` 在执行前若给了 `task_id`，必须在当前 infer 的任务归属表/任务库中核验该 `task_id` 同时满足：① `owner` 等于本次调用方任务的**最终归属主体**（继承后的 `owner`）；② 所属卡片 id 等于 `target` 解析出的本地卡 id（对本地目标；远端目标由远端校验且本端要求该 `task_id` 来自本作用域之前对该 `agent_ref` 的成功返回记录）；③ 任务处于非终态；④ 若同时传了 `context_id`，必须与该 `task` 的 `contextId` 完全一致。任一不满足直接返回工具参数错误，**绝不发起 A2A 请求**。同理传了 `context_id` 不带 `task_id` 时，它属于按 `<owner, 卡片, contextId>` 隔离的会话键，天然只命中当前主体上下文。

- 工具描述：固定说明委派语义、`local:` 相对本实例的寻址规则、`context_id`/`task_id` 续接规则，并列出部分常用可见目标摘要 + 提示「完整候选列表用 `agent_list` 查询」；卡片与远端描述一律标注为不可信参考文本。
- 成功输出：复用 `core::tool::a2a::A2aCardBuilder` 的 JSON 字段并新增 `agent_ref`：`{"reply": string, "reasoning": string, "context_id": string|null, "task_id": string|null, "state": string|null, "data": [...], "files": [...], "agent_ref": "规范目标引用"}`（含图片内容块时一并透传）。
- 失败语义与 `A2aCardBuilder` 一致：`Failed`/`Rejected`/`Canceled` 返回工具错误（含状态名与原因），由调用方模型看到失败后继续处理。

#### 本地 `delegate` 执行与 MCP 继承规则

- 传输：走本机 infer UDS 根路径 `/agents/<card_id>`（不走外网 TCP，不带 Bearer），复用 `core::a2a::call` 与 `A2aCardBuilder` 已有的流式/轮询、取消守护与 `CancelTask` 确认。
- 谱系与主体：携带 `iris.parent_task_id = <当前 TaskScope.task_id>`（当前入口 `allow_parent_task_id` 允许内部 UDS 链路）与 `iris.trace_id`（继承父任务 trace 或新建）。子任务被识别为内部调用后**继承原调用方主体**（例如本地用户主体或 `peer:<某对端>`），因此子会话键落在原主体名下，不串到别的设备。子任务同样计入该主体的 `max_running_tasks` 并发配额（见 4.5）。
- **工具继承白名单（安全硬规则）**：子代理默认只拿自己的 `card.mcp` 与 `default_mcp`；此外，若父任务的 `iris.mcp` 来自服务端注入，infer 用其 `(url, authorization)` 指纹查询宿主维护的 **`ScopeRegistry`（内存表：只登记服务端创建的会话作用域 MCP，记录 `inheritable: bool` 与归属 kind）**，只把 `inheritable=true` 的配置随本地 `delegate` 转发给子代理，使子代理能使用同一批沙箱/宿主工具且工具事件仍记在原会话作用域下。
  - 外部调用方任意自带的 `iris.mcp`、对端用户传入的 MCP（不在 `ScopeRegistry` 登记）、以及 khala 的 `khala.node_mcp`（含一次性节点提交能力 token）**一律不可继承**；父任务的节点提交凭据绝不泄漏给子代理。
  - 可继承属性只存在服务端 `ScopeRegistry` 账本里，**不是 `McpConfig` 字段，也不传给模型**。子代理直接复用父会话的这一个 MCP 作用域（不另建子代理 scope），因此它的 `card_admin`、`tool_policy`、沙箱限制、`session_allowed` 与父会话完全一致，绝不因多一层委派而升权；子代理调 MCP 时 infer 注入的内部归因头（`X-Iris-Task-Id`）让宿主能把工具事件归到对应子任务下折叠显示。

#### 远端 `delegate` 执行规则

- 目标解析经 `RemoteAgentDirectory` 拿到出站 token、已固定证书且禁重定向的 `reqwest::Client` 与已验证 `base_url`；把 `AgentCard` 接口 URL 强制收敛到该 `base_url` origin + 本卡固定路径后，将 client 注入官方 `JsonRpcTransportFactory`/`RestTransportFactory`（扩展 `A2aCardBuilder` 支持自定义 `reqwest::Client` 或复用 `core::a2a` 客户端工厂），不另写传输。
- metadata **只**带 `iris.trace_id`；**不带** `iris.parent_task_id`、**不带** `iris.mcp`、不带本机任何 token（出站 Bearer 由官方 `AuthInterceptor::bearer` 放到请求头里）。
- 目标无权调用、对端解绑、证书指纹不符、远端拒绝或超时断流时返回明确工具错误；取消父任务时按 `core::a2a` 取消助手向远端发送 `CancelTask`。

### 5.3 自研边界与复用说明（对应「不造轮子」规则）

- 完全复用：`AgentCard`、`A2AClient`、官方 JSON-RPC/REST 传输工厂、SSE 流与 `TaskStore`、`core::a2a::call`、`A2aCardBuilder` 的参数与取消模型。
- 允许最小自研的部分（提交信息必须写明「为什么不复用与评估过的现成方案」）：
  - `agent_list` / `delegate` 的 `DynamicTool` 分发壳：因为 `A2aCardBuilder` 一张 builder 绑定一张固定卡，不能按 `target` 参数在本地卡与已配对远端卡之间动态选择；`rig_a2a::RemoteAgent::into_tool()` 缺少 `task_id` 返回与取消方法（`core/tool/a2a.rs` 头注释已论证）。分发壳内部仍调 `core::a2a` 与官方客户端。
  - `AgentAccessGate` 与目录 trait：上游 SDK 不提供按请求主体过滤卡片注册表与剥离扩展 metadata 的策略接口。
- 不支持跨机转发 `iris.mcp` 回连本机 loopback（例如 `127.0.0.1` 在对端会指向对端自己）；跨机需要的工具必须走本机对端授权注入或显式可达的受保护 MCP 地址。

## 6. 卡片（`InferAgent`）契约

`#[serde(default)]`（未设 `deny_unknown_fields`，保留兼容；新增字段同步加 `serde(default)`），用于 `IRIS_INFER__AGENTS`、`/cards` API 与 `card_*` 工具：

| 字段 | 类型 / 默认 | 说明 |
| --- | --- | --- |
| `id` | `String` / `""` | 小写字母数字连字符，首尾非 `-`；`iris` 为永久默认卡 id |
| `name` | `String` / `""` | 空则取 `id` |
| `description` | `String` / `""` | 卡片描述（也用于 `agent_list` / `delegate` 目标摘要） |
| `version` | `String` / `"1.0"` | 用户语义版本字符串 |
| `model` | `String` / `""` | 模型引用（`model` 或 `<provider>/<model>`），空用默认 provider |
| `system_prompt` | `String` / `""` | 空则自动生成默认提示词（工具摘要包含 `delegate`/`agent_list` 等可用工具） |
| `temperature` | `Option<f64>` / `null` | 有值时传给模型 |
| `allow_self` | `bool` / `false` | 兼容保留：额外注入一张只调本卡的 `a2a_...` 自调用工具；启用 `delegate` 后通常保持 false 避免重复 |
| `allow_delegate`（目标新增） | `bool` / `true` | 是否给本卡注入 `agent_list` 与 `delegate`；所有卡（含 `iris` 与新卡）默认具备子代理/跨卡对话能力 |
| `default` | `bool` / `false` | 根卡片标记；只允许 `iris` 为 `true` 且 `iris` 恒为 `true` |
| `shared`（目标新增） | `bool` / `false` | 是否允许已配对对端通过 A2A 发现并调用本卡（还需对端自身 ACL 放行）；`iris` 初始种子显式设 `true` |
| `mcp` | `Vec<McpConfig>` / `[]` | 卡片级 MCP；保存即连接校验 |

补充规则：

- **`revision` 乐观并发整数（不用内容哈希，防秘密离线校验预言机）**：`cards` 表新增 `revision INTEGER NOT NULL DEFAULT 1` 列。新建卡 `revision=1`；每次 `PUT`/`PATCH` 成功修改 spec 都在落库事务内 `revision = revision + 1`（`PATCH` 未给 `expected_revision` 则不强制比对，给了且不等于当前值则返回 `409` 不写库）。`revision` 只是单调递增计数器，**不含** spec 或秘密的任何哈希信息，模型拿到它也推导不出被脱敏的 MCP 凭据。响应头 `X-Card-Revision` 与 `card_*` 工具返回的 `revision` 字段统一用它。
- **`instance` 生成规则**：仅新建卡片或 `mcp` 列表发生变化时生成新 `instance`；只修改名称、描述、版本、`model`、`system_prompt`、`temperature`、`allow_delegate`、`shared` 等字段**不**换 `instance`（但 `revision` 照常递增），避免正在运行与已完成的同卡任务记录因视图隔离变成 `TASK_NOT_FOUND`。
- **删除卡片行为**：`Registry::delete` 先落库删记录再移除内存（现有顺序保留），并在删除前调用 `cancel_card(id)` 取消该卡正在运行的本地任务；删后新请求 404，在跑旧任务收到取消。`iris` 永不进入删除分支。
- `cards.db` 表：`cards(id PRIMARY KEY, spec, instance, revision)`、`settings(id PRIMARY KEY, value)`。

## 7. 持久化文件与重启恢复

数据目录布局（桌面 `app` 在 `<data>/infer/` 下）：

| 文件 | 内容 | 权限/说明 |
| --- | --- | --- |
| `infer.db` | rig-memory 会话日志（`rig_memory_logs`、`rig_memory_log_chunks`、`rig_memory_files`） | 新建目录 0700、新文件 0600 |
| `cards.db` | 卡片 `cards` 表、provider 设置 `settings` 表 | 同上 |
| `tasks.db` | `tasks` 表（含 `principal`、`card_instance`、`version`、`terminal_seq`）与 `tasks_card_view` 索引 | 同上 |
| `provider.key` | 运行时模型 API key 明文 | **0600**，临时文件原子 rename |
| `infer.sock` | UDS 套接字 | `0660`，正常退出删除 |

重启恢复规则：

- 会话惰性恢复：收到提示时才按会话键读 `infer.db`。
- 卡片全量从 `cards.db` 加载并重建运行期对象（卡片 `mcp` 连接）；装载前先在**同一个启动迁移事务**里执行 4.1 的默认卡修复（补 `revision` 列、缺 `iris` 插入、已有 `iris` 强制 `default=true`、其余所有卡强制 `default=false`）。种子 `agents` 迁移后只在库中缺普通 id 时补入，若种子试图让非 `iris` 卡 `default=true` 视为配置错误。
- 若启动时 `iris` 的默认 provider 尚未配置，不为模型句柄构造失败而丢掉 `iris` 卡记录：持久化 spec 保留，运行部件在 provider 就绪后可恢复/按需解析模型。卡片 `mcp` 连接失败仍按现有契约报 `CardError::Invalid`（目标保持：显式配置错的 MCP 不静默降级为无工具）。
- 任务：按当前卡片实例 `purge_orphans` 清理旧实例记录；随后 `fail_interrupted` 把当前实例仍非终态（如 `working`）的旧任务在**同一个事务**里改为 `Failed`（附「进程重启，任务中断」、分配 `terminal_seq`、执行 `terminal_task_limit` 回收）；最后 `restore_shared` 恢复留存记录（含刚收尾任务）的 `principal`/`depth` 归属，保证原主体仍可查询自己的失败记录而跨主体仍不可见。每卡片终态任务记录上限 **256** 条。
- provider：启动读 `settings['provider']` 回内存，`provider.key` 存在则 `has_key=true`。

## 8. 契约测试与静态门禁

1. 路由级契约用真实 `rmcp` 客户端 / HTTP 请求验证（401/200/404 与工具清单），禁止用手写假 JSON-RPC 脚本代替。
2. 序列化字符串（`ToolState`、任务状态 `TASK_STATE_*`、`ToolError` 代码、状态码字符串、`agent_ref` 解析规则）用 `serde_json` 往返或解析单测锁定。
3. 修改任何对外路由、metadata 键、MCP 工具名/参数、状态字符串、文件布局或鉴权规则，必须同步修改对应 PRD 与契约测试。

## 9. 历史实现基线与参考（非产品需求）

写本版契约时核实：以下目标在代码中**尚未实现**，属于当轮待做工作：

1. 默认卡硬保护：`Registry::delete` 目前允许删除任意卡（含 `iris`），`PUT` 可清掉 `default`；`iris` 由宿主 `ensure_iris_card` 在模型已配置后才懒创建，未配模型时库里不存在。需改为 infer `Registry` 层保护、启动补种、无模型也可落库存在。
2. 内嵌 UDS 未绑定：桌面 `host.rs` 只调了 `http_router()`，从未绑 `infer.sock`；且 `serve` 在 `http.listen=""` 时报错，缺公开的 `serve_uds(shutdown)`；`allow_self` 走 UDS 时还带 `/infer` 前缀会 404，khala 桌面 `a2a.socket` 也因此连不上。需全部修复。
3. `delegate` 与 `agent_list` 未实现：`core::tool::A2aCardBuilder` 已存在但全仓零调用；`allow_self` 只会调自己；`RemoteAgentDirectory`、`shared`、`allow_delegate`、`cancel_principal` / `cancel_card` 均待新增。
4. 门控路由与公开 `Principal` 未实现：目前 `external_router` 只有一个 token 对应一个主体，`Principal` 私有，无 `gated_agents_router`、`GET /agents`、ACL 过滤与入站 `iris.mcp` 剥离；对端 HTTPS 路由挂载依赖这部分完成。
5. `PATCH /cards/{id}`、`revision` 列与 `X-Card-Revision` 头、`card_*` 脱敏辅助函数、非 MCP 字段更新不换 `instance`、每次任务解析模型与运行时命名 provider 表、原生工具 `iris.tool_event` 事件与 `X-Iris-Task-Id` 内部归因头均待实现（现状是 `PUT /provider` 后模型工厂传空命名 provider 表导致 `fast/chat` 解析不到，且旧卡需 PUT 重建换 `instance`）。

实现目标后仍保留的已知边界（非当轮消除对象）：

1. 崩溃/重启前的非终态任务**不自动续跑**，重启装载时在同一事务标为 `Failed`（状态消息「进程重启，任务中断」）。
2. 无会话/任务长期 TTL 垃圾回收（除每卡片终态 256 条上限外随对话轮数增长）。
3. push notification 与扩展 AgentCard 未配置（上游返回 `PUSH_NOTIFICATION_NOT_SUPPORTED` / `EXTENDED_CARD_NOT_CONFIGURED`）。
4. `iris.mcp` 只接受 `Vec<McpConfig>` 数组，不支持 `{servers:[...]}` 包装。
5. `infer` 的 `token_file` 只读取文本并 trim，不校验 0600 权限位（本地单 token 入口文件权限由部署方负责；对端 token 哈希存 `peers.db` 不走该文件）。

口径规则：本文件与 `docs/prd/infer.md` 配套；产品需求、行为规则与验收标准以 PRD 为准，本文件仅为接口与实现约束参考。
