# infer 组件契约 PRD

> 适用范围：`crates/infer` 及其直接驱动的 `core::Inference` 推理循环。
> 本契约按当前代码核实；文末「已知缺口与边界」列出尚未实现或需要调用方注意的真实限制。

## 1. 定位与不变量

1. **推理与模型密钥的唯一边界**：模型 provider 配置与 API key 只归 `infer` 管理；其他组件（含 `khala`）要通过 `infer` 跑推理，不各自直连模型 API。
2. **上下文是唯一推理状态**：推理上下文持久化在 `infer.db`（rig-memory / `core::SessionStore`），按会话键续接；模型回复整块入栈，半截回复不入栈。
3. **不内置业务工具**：`infer` 自己不带 shell/文件等业务工具；工具全部来自 MCP（配置默认 MCP、卡片 MCP、请求 `iris.mcp`）以及 `allow_self` 自调用工具。
4. **不设推理预算上限**：没有步数、回合、token、上下文窗口或单任务总时长硬上限；只响应协作式取消。
5. **不启动 stdio 子进程做 MCP**：只接受 HTTP Streamable MCP（可直接连 TCP，也可经 Unix socket 转发）。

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

`Provider`（定义在 `crates/core/src/config.rs`）：`model`、`base_url: Option<String>`、`api_key_env`（默认 `OPENAI_API_KEY`）、`api_key_file: Option<String>`（裸文件名走 `$CREDENTIALS_DIRECTORY`，带路径则展开 `~`）、`timeout_secs`（默认 0，0 = 不限；只卡连接与无响应间隔）。密钥优先级：`api_key_file` → `IRIS_API_KEY_FILE` 文件 → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `api_key_env` 环境变量。

### 2.2 嵌入入口契约

- `EmbeddedConfig { token: String, boxes_mcp: Option<McpConfig> }`。
- `Config::into_embedded(EmbeddedConfig) -> Config`：清空 `http.token_file`、写入内存 `http.token`；把 `boxes_mcp` 明确写入（即使为 `None` 也不回落默认 boxes socket）。
- `InferServer` 对外入口：
  - `http_router() -> Option<Router>`：宿主 `.nest("/infer", router)` 内嵌的标准方式（`app` 当前做法）。
  - `serve_tcp(listener, shutdown)`：只用调用方 TCP listener，不碰 UDS。
  - `run_with_shutdown(shutdown)`：绑 UDS + 可选对外 TCP（适合独立形态）。
- 桌面 `app` 内嵌参数：`db=<data>/infer/infer.db`、`cards_db=<data>/infer/cards.db`、`socket=<data>/infer/infer.sock`、`http.listen=""`、`http.public_url="<base_url>/infer"`，`into_embedded` 注入内存 token。

## 3. HTTP 路由与鉴权契约

### 3.1 路由清单

`agents_router`（UDS 与对外 HTTP 共有）：

| 方法 | 完整路径 | 说明 |
| --- | --- | --- |
| GET | `/.well-known/agent-card.json` | 根 AgentCard（取 `default=true` 的卡片，多张取 id 最小；无 default 取 id 最小；无卡 404） |
| ANY（A2A 实际 POST/GET） | `/agents/{id}/jsonrpc`、`/agents/{id}/rest/...` | 由 `a2a-server-lf` 提供完整 A2A 绑定（含 `message:send`、`message:stream`、`tasks/{id}`、`tasks/{id}/cancel`、subscribe 等标准路径） |
| GET | `/agents/{id}/.well-known/agent-card.json` | 指定卡片 AgentCard |
| GET | `/healthz` | 健康检查，**不校验 token** |

`external_router`（**只挂在对外 HTTP，不挂 UDS**）：

| 方法 | 路径 | 鉴权 | 契约 |
| --- | --- | --- | --- |
| GET / POST | `/cards` | Bearer | 列出 / 新建卡片 |
| GET / PUT / DELETE | `/cards/{id}` | Bearer | 读 / 整条覆盖更新 / 删除卡片 |
| GET | `/provider` | Bearer | 返回 `{"model": string\|null, "base_url": string\|null, "has_key": bool}`，**不回传密钥** |
| PUT | `/provider` | Bearer | 请求 `{model: string, base_url: string, api_key?: string}`；`model` 去空白非空，`base_url` 非空须以 `http://`/`https://` 开头，否则 400 |

`PUT /provider` 语义：`api_key` 省略或空串表示不修改密钥；非空则写 `<cards_db 目录>/provider.key`（父目录 0700、文件 0600、临时文件 `.tmp` 原子 rename）。`model` 与 `base_url` 落 `cards.db` 的 `settings` 表（键 `provider`）。运行时模型工厂每次读内存 provider 槽即时生效，无需重启；`has_key` 依据 `provider.key` 存在且非空。

### 3.2 鉴权与主体隔离

- 对外 HTTP：`Authorization: Bearer <token>`，常量时间比较，失败 `401` + `WWW-Authenticate: Bearer`。`/cards`、`/provider`、`/agents/*` 要 token；`/healthz` 不要。UDS 路由无 token，按套接字权限 + `SO_PEERCRED` uid。
- 主体标识：UDS = `uid:<n>`（peer uid 缺失则 `uid:unknown`）；对外 HTTP = `token:<sha256 前8字节 hex>`。请求头 `x-iris-principal` 仅供内部转发，入口先剥离客户端伪造的该头再写入。
- **主体隔离矩阵**：
  - 会话键为 `<主体>!<智能体id>!<contextId>`（转义后超长取 sha256 摘要）。不同主体拿同一 `contextId` 也接不上彼此上下文。
  - 跨主体 `GetTask` / `CancelTask` / `SubscribeToTask` 一律按 `TASK_NOT_FOUND` 拒绝；`ListTasks` 按主体过滤并重算 `totalSize` 与分页。
  - **卡片不按主体隔离**：持有 token 的调用方共享同一份 `/cards`；**对外 HTTP 只有一个 token 即只有一个主体**，同一 token 的多个调用方彼此不隔离会话与任务。
- 普通子任务引用 `iris.parent_task_id` 时，父任务必须存在且属于同主体；内部调用（peer uid == 本进程 euid）可引用任意父任务并继承父任务主体。

## 4. A2A 契约

### 4.1 卡片与寻址

- URL `/agents/{id}` 的 `{id}` 必须命中注册表卡片 `id`（否则 404）。代码无内置硬编码 `"iris"` id；`"iris"` 由宿主启动后 `ensure_iris_card` 或部署配置创建。
- 卡片 id 规则：小写字母/数字/连字符，不能以 `-` 开头或结尾；`default=true` 全库唯一（配置冲突或 API 冲突返回 409 / 启动错误）。
- 卡片 `capabilities.streaming = true`，未声明 `pushNotifications` 或扩展卡；接口列表首项 JSONRPC、第二项 HTTP+JSON。

### 4.2 A2A 方法支持情况

委托官方 `DefaultRequestHandler`（`a2a-lf`）11 个方法；所有绑定校验 `a2a-version`（缺省按 `0.3`）：

- **可用**：`SendMessage`、`SendStreamingMessage`、`GetTask`、`ListTasks`、`CancelTask`、`SubscribeToTask`。
- **不可用（返回上游不支持错误，而非静默成功）**：四个 push notification 方法（`PUSH_NOTIFICATION_NOT_SUPPORTED`）与 `GetExtendedAgentCard`（`EXTENDED_CARD_NOT_CONFIGURED`）。

### 4.3 metadata 契约

| 键 | 方向 | 格式 | 语义与校验 |
| --- | --- | --- | --- |
| `iris.mcp`（常量 `META_MCP`） | 请求读入 | **必须是 `Vec<McpConfig>` JSON 数组** | 非数组或结构非法 → `invalid_params`；连接或列工具失败 → `internal` |
| `iris.parent_task_id` | 请求读入 | 非空字符串 | 父任务登记与归属校验，不符 → `invalid_params` |
| `iris.usage` | 响应写出 | rig `Usage` 序列化 JSON | 写在终态 status update 与终态答案 artifact 的 metadata |
| （仅对外 HTTP 自动注入） | 服务端注入 | `[{boxes}]` | 仅 `SendMessage` / `SendStreamingMessage` 且调用方未传 `iris.mcp` 时注入默认 boxes MCP |

- `contextId` **必须走 A2A 消息标准字段 `message.contextId`**（以及续接任务用 `message.taskId`）；不存在 `iris.contextId` metadata 键。
- `McpConfig` 字段：`name`、`transport`（目前仅 `Http`）、`url`、`socket`（Unix UDS 连接，非 Unix 不支持）、`headers`、`authorization`（支持 `"Bearer <token>"` 字符串）、`prefix_tools`、`timeout_secs`；`deny_unknown_fields` 拒绝 `command`/`args`/`env`/`cwd` 等 stdio 字段。`Debug` 对 `authorization`/`headers` 脱敏。MCP 客户端不跟随 HTTP 重定向。

### 4.4 流式事件折叠契约

`core::Inference` 流事件折成 A2A 流响应（缓冲阈值 `128` 字节，防 broadcast 溢出）：

- 起始：发一次 `Task` 快照（`state = Working`）。
- `artifact_id = "response"` 的 `ArtifactUpdate`：模型 `Text` 增量（≥128B 或终态 flush 时发送），首段 `append=false`、后续 `append=true`；正常结束前最后发一次 `append=false, last_chunk=true` 的**整段答案替换**（带 `iris.usage`）。
- `artifact_id = "reasoning"` 的 `ArtifactUpdate`：`Reasoning` 增量走独立 artifact，**不进答案正文**。
- 工具结果回调：发 `StatusUpdate`（`Working`，文本形如 `工具 <name> 完成/失败`）。**不产生**步开始/步结束或工具开始执行事件（宿主自己的 `/api/chat` SSE 负责工具卡片生命周期）。
- 终态 `StatusUpdate`：`Completed` / `Canceled` / `Failed`（含 `UnresolvedToolCalls` 固定文案），均带 `iris.usage`。

### 4.5 并发互斥契约

同一 `<主体, 智能体id, contextId>` 同时只允许一个运行中的任务：第二个并发请求立即以 `invalid_request` 失败（文案含「会话 {contextId} 已有任务在运行」）。不同主体、不同卡片、不同 `contextId` 互不阻塞。

## 5. `core::Inference` 循环契约

1. 会话恢复与入栈：按会话键 `load`；空上下文先 `push(system_prompt)`（卡片 `system_prompt` 为空时按工具自动生成默认提示词），再 `push(user prompt)`。提示入栈后立刻调度一次持久化，之后每个 step 完成 hook 再持久化一次；任务结束写最后一份并等落盘（先发出答案再 flush，落盘失败只告警不把成功回合改判失败）。
2. 工具来源合并顺序：
   1. `default_mcp`（启动时连一次）
   2. 卡片 `mcp`（建卡/改卡时连接并校验，连不上则建卡/改卡失败返回 400）
   3. `allow_self` 自调用工具（`allow_self=true` 时构造）
   4. 请求 `iris.mcp`（每次请求连接）
   任何阶段出现的同名工具**不做取舍、不覆盖**，循环启动前直接报 `DuplicateTool` 使任务失败。
3. 停止条件（`End`）：`Cancelled`（开始前或运行中取消）、`AlreadyAnswered`（上下文末尾已是有效回答）、`Failed`（模型错误或截断且无工具调用）、`UnresolvedToolCalls`（要调工具但未注册工具）、`Answer`（模型本轮回复无工具调用）。其余情况执行工具并把结果入栈后继续下一步。
4. 取消语义：
   - A2A `CancelTask`：官方 handler 先做主体归属校验（跨主体 `TASK_NOT_FOUND`），SQLite 事务置 `CANCELED`；重复取消幂等，已终态不可取消返回 `TASK_NOT_CANCELABLE`。
   - 执行器 `cancel()` 只置位 `CancellationToken`，不自行伪造终态事件；协作检查点覆盖步界、每个流事件后、`stream.finish()` 竞争、工具执行前后及执行期间 `select!`。
   - 上下文自洽：已完成回复整块入栈、半截回复不入栈；已执行工具结果照常入栈、未执行/被取消的工具各补一条中断结果，保证 tool call 与结果一一配对。取消后上下文仍写回 SQLite。
   - 若一个字都还没流出去过，取消时补发 `final_artifact`；已流出部分文本则保留用户已见的半截，不用旧完整答案覆盖。
   - **调用方断流等价于取消**（SSE 发送失败即触发 `cancel`）。

## 6. 卡片（`InferAgent`）契约

`#[serde(default)]`（未设 `deny_unknown_fields`），同时用于 `IRIS_INFER__AGENTS` 与 `/cards` API：

| 字段 | 类型 / 默认 | 说明 |
| --- | --- | --- |
| `id` | `String` / `""` | 小写字母数字连字符，首尾非 `-` |
| `name` | `String` / `""` | 空则取 `id` |
| `description` | `String` / `""` | 卡片描述 |
| `version` | `String` / `""` | 空则 `1.0` |
| `model` | `String` / `""` | 模型引用（`model` 或 `<provider>/<model>`），空用默认 provider |
| `system_prompt` | `String` / `""` | 空则自动生成默认提示词 |
| `temperature` | `Option<f64>` / `null` | 有值时传给模型 |
| `allow_self` | `bool` / `false` | 开启自调用子任务工具（子任务用新 `contextId`） |
| `default` | `bool` / `false` | 根卡片，最多一张 |
| `mcp` | `Vec<McpConfig>` / `[]` | 卡片级 MCP；保存即连接校验 |

`cards.db` 表：`cards(id PRIMARY KEY, spec, instance)`（`instance` 每次建/改卡生成新随机十六进制串，用于重启后清理孤立任务视图）、`settings(id PRIMARY KEY, value)`。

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
- 卡片全量从 `cards.db` 加载并重建运行期对象（模型与卡片 `mcp` 连接）；**卡片 MCP 连不上会导致 `infer` 启动失败**（`CardError::Invalid`）。配置 `agents` 只补缺 id，不覆盖库内修改。
- 任务：按当前卡片实例 `purge_orphans` 清理旧实例记录；随后 `fail_interrupted` 把当前实例仍非终态（如 `working`）的旧任务在**同一个事务**里改为 `Failed`（附「进程重启，任务中断」、分配 `terminal_seq`、执行 `terminal_task_limit` 回收）；最后 `restore_shared` 恢复留存记录（含刚收尾任务）的 `principal`/`depth` 归属，保证原主体仍可查询自己的失败记录而跨主体仍不可见。每卡片终态任务记录上限 **256** 条。
- provider：启动读 `settings['provider']` 回内存，`provider.key` 存在则 `has_key=true`。

## 8. 已知缺口与边界（PRD 不把它们算作已实现）

1. 崩溃前的非终态任务**不会自动续跑**，但会在重启装载时被标记为 `Failed`（状态消息「进程重启，任务中断」），不再永久停留在 `working`。
2. 无会话/任务长期 TTL 垃圾回收（除终态 256 条上限外随对话轮数增长）。
3. push notification 与 extended agent card 未配置。
4. 执行器 `iris.mcp` 只接受数组；`{"servers":[...]}` 或单对象写法不被支持。
5. `PUT /provider` 设置运行时 provider 后，构造默认模型传入的命名 `providers` 表为空（命名 provider 引用 `fast/chat` 在运行时 provider 生效后解析不到）。
6. `infer` 的 `token_file` 只读取文本并 trim，不校验 0600 权限位；文件权限由部署方负责。
