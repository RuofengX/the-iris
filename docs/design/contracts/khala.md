# khala 组件契约参考

> 性质：技术与接口契约参考（非 PRD）。产品需求、行为规则与验收标准以 `docs/prd/khala.md` 为准；本文件承接原 PRD 中的接口、配置、协议与实现约束细节，供设计与实现参考。与代码现状冲突处以代码及最新审计为准。
>
> 适用范围：`crates/khala`。图推理框架：节点 + 依赖边构成图，节点推理通过 A2A 委托给 `infer`。
> 契约以代码和工具表计数断言（`crates/khala/tests/mcp.rs`）为准。

## 1. 定位与不变量

1. **不持有模型密钥、不直接调模型**：所有节点推理经 A2A 客户端发给 `infer`。
2. **凭据即能力**：图 id 是 128 位随机值、调用方不可指定；节点作用域工具用一次性尝试 token 隔离 `(graph, node, agent, role, attempt)`，工具参数里**不接受** graph/node/attempt，杜绝跨节点越权。
3. **每图串行会话**：一张图的所有读快照、外部写与节点写回都经无界 mpsc 交给同一个专属 tokio 任务串行处理；图之间不共享可变状态。
4. **取消与状态配对诚实**：远端任务确认 `Canceled` 才落 `cancelled`；远端取消未确认落 `failed` 并保留原因，不假报已取消。
5. **三套工具面隔离**：读面（15 个）、写面（26 个）、节点尝试作用域面（3 个：`submit`/`fail`/`cancel`）。

## 2. 入口、路由与鉴权契约

### 2.1 路由事实

khala **没有 `http_router`**，MCP 路由入口是：

```rust
pub fn mcp_router<H>(handler: H, auth: Option<Arc<EndpointToken>>) -> axum::Router
// 只注册一条路由：/mcp（auth 为 Some 时挂 guard_bearer）
pub async fn serve_mcp_tcp<H>(listener: TcpListener, handler: H, auth: Option<Arc<EndpointToken>>) -> std::io::Result<()>
pub async fn serve_mcp(UnixListener, handler) -> std::io::Result<()> // UDS 无 Bearer
pub async fn serve_mcp_with_auth(UnixListener, handler, Option<Arc<EndpointToken>>) -> std::io::Result<()>
```

- 工具面枚举名是 `daemon::Surface`：`Surface::Read`、`Surface::Write`（与 skill 的 `ToolSurface` 区分）。
- Bearer 凭据：`auth = Some` 时用 `core::config::EndpointToken` 校验 `Authorization: Bearer`，失败返回 `401` + `WWW-Authenticate: Bearer`（常量时间比较）。

### 2.2 独立进程与嵌入两种形态

| 形态 | 入口 | 鉴权与监听事实 |
| --- | --- | --- |
| 独立进程 `serve` | `main` → UDS 读套接字 + `<name>.write` 写套接字（权限固定 `0660`） | UDS 读端点默认不要 Bearer；写端点只在配了 `IRIS_KHALA__WRITE_TOKEN_FILE` 时要 Bearer（未配则打印警告且不鉴权）。可选对外 TCP（`HTTP__LISTEN` / `HTTP__WRITE_LISTEN`）强制要求 token 配置，否则启动失败 |
| 库内嵌（`serve_embedded`） | `EmbeddedServe { read: TcpListener, write: TcpListener, read_token: String, write_token: String }` | **读与写两端都强制要求 Bearer**（与 UDS 读端点免 token 不同）；不装信号处理、不绑 UDS 读/写套接字 |
| 桌面 `app` 当前嵌入方式 | `host.rs` 自己 `App::from_config` + 两个 `Handler` + `mcp_router(..., Some(EndpointToken))`，再嵌进总路由：`/khala/mcp`（读）、`/khala/write/mcp`（写，`mcp_router` 自带 `/mcp` 故外层 `nest("/write")`） | 两个 token 分别由宿主随机生成并驻内存；节点作用域端点仍走 UDS socket |

## 3. 三套 MCP 工具清单契约

### 3.1 读面 `Surface::Read`（恰好 15 个）

`list_graphs`、`get_graph`、`graph_tree`、`get_node`、`graph_context`、`graph_ready`、`graph_log`、`graph_stats`、`search_experiences`、`get_experience`、`related_experiences`、`list_methods`、`get_method`、`search_methods`、`get_replay`。

关键约束：
- `list_graphs` **会列出全部在册图 id**，且写面工具只凭 `graph`（图 id）参数定位、无额外写权限鉴权——所以「能调用读面 `list_graphs` 的调用者就拿到了写图所需的 id」。这是当前代码的真实安全边界，不能宣传为「图 id 不可枚举所以写安全」。
- 经验检索支持 FTS + 中文 bigram 展开、tags 全含、scope 过滤；`graph_log` 支持 `since` 增量读取。
- 敏感引用遮蔽：`get_method` 的 `source_runs` 与 `get_replay`/`export_replay` 的 `graph` 字段对外用 `前4字符 + … + SHA-256前8位` 遮蔽（库存原值）。

### 3.2 写面 `Surface::Write`（恰好 26 个）

| 分组（计数） | 工具名 |
| --- | --- |
| 图生命周期与调度（7） | `create_graph`、`delete_graph`、`accept_graph`、`finish_graph`、`run_graph`、`pause_graph`、`step_graph` |
| 节点、拓扑与上下文（11） | `add_agent`、`add_node`、`link_nodes`、`write_entry`、`claim_node`、`submit_node`、`fail_node`、`cancel_node`、`retry_node`、`supersede_node`、`revise_node` |
| 经验（2） | `write_experience`、`verify_experience` |
| 方法模板（5） | `expand_method`、`create_method`、`add_method_node`、`link_method_nodes`、`update_method_status` |
| 回放（1） | `export_replay` |

按源码精确全集列名（26 个，验收以此列表与计数测试为准）：

`create_graph`、`delete_graph`、`add_agent`、`add_node`、`link_nodes`、`write_entry`、`claim_node`、`submit_node`、`fail_node`、`cancel_node`、`retry_node`、`supersede_node`、`revise_node`、`accept_graph`、`finish_graph`、`run_graph`、`pause_graph`、`step_graph`、`write_experience`、`verify_experience`、`expand_method`、`export_replay`、`create_method`、`add_method_node`、`link_method_nodes`、`update_method_status`。

关键行为规则：
- `create_graph`：生成随机秘密图 id（16 字节 OS 随机 → 32 位小写 hex），不接受调用方指定 id；建默认 planner 智能体与 goal 节点；`link_nodes` 禁环禁重边（`needs` 阻塞 / `joins` 并入）。
- `finish_graph` 要求图已静止且已验收；`run_graph` 启动后立即返回，`step_graph` 跑一轮前沿到图静止才返回报告。
- 乐观并发：外部写入带调用方 `rev` 校验，冲突返回 `rev_conflict`（附当前 `rev`）；内部节点写回用会话当前 `rev`（`WriteCurrent`）但仍校验 `expected_attempt`。

### 3.3 节点尝试作用域面（恰好 3 个）

`submit(result, usage?)`、`fail(note, usage?)`、`cancel(note, usage?)`。

- 参数均**没有** graph/node/attempt，由 socket 文件名对应的 `token` 在 `AttemptRegistry` 反查作用域。
- 每个尝试一个独立 UDS socket：路径 `<node_socket_dir>/<token>.sock`，Streamable HTTP 路径 `/mcp`，套接字权限 `0660`（新建目录 `2710` setgid；已存在目录只校验不改）。
- 撤销即失效：尝试结束、节点结束或图关闭/删除时从 registry 移除 token、abort 监听任务并删除 socket；旧 token 再调用返回 `attempt_invalid`。
- 二次防线：持久化节点记录当前 attempt，节点写入带 `expected_attempt` 并在会话串行提交时原子 `check_attempt`，过期尝试写回按 `AttemptMismatch` 记录 `op="skip"` 日志而不污染状态。

## 4. 节点推理调 infer 的 A2A 契约

- 客户端：`core::a2a::call`（`a2a-lf` + `a2a-client-lf`），走本机 UDS（`IRIS_KHALA__A2A__SOCKET`，默认 `/run/iris/sockets/infer.sock`），UDS 上免 token。
- **桌面内嵌模式的 UDS 前提（目标修复项）**：桌面 `host.rs` 把 `khala_cfg.a2a.socket` 设为 `<data>/infer/infer.sock`，但当前内嵌 infer 只挂了 HTTP 路由、没有绑定这条 UDS，且 infer UDS 上若返回带 `/infer` 前缀的卡片 URL 会导致 khala 请求 404。目标契约要求：桌面启动时 infer 必须通过 `serve_uds` 监听该 socket，且 UDS 上的 `agent-card.json` 接口 URL 使用根路径 `/agents/<id>/...`（见 `docs/prd/infer.md` 2.2）。这样 khala 不改代码即可经 `client_from_card_over_socket` 连通本机 infer。
- AgentCard：按节点智能体的 `card_url` 解析（为空时默认 `http://localhost`，去 `/.well-known/agent-card.json` 后缀），经 UDS `resolve_card_over_socket` 获取并在内存缓存；UDS 卡片接口路径为 `/agents/<id>/...`。
- 会话 `contextId`：`attempt_context_id`——优先用节点持久化的 `attempt_session`（随机 32 位 hex），无则临时随机生成；**不拼入图 id**。
- metadata：
  - 只写非敏感谱系到 A2A 消息 metadata：`khala.node_id`、`khala.attempt`、`khala.agent_id`、`khala.role`。
  - 请求级 metadata 额外携带：`khala.node_mcp`（节点作用域 endpoint JSON：`{transport:"http", url:"http://localhost/mcp", socket:..., token:..., tools:["submit","fail","cancel"]}`）、`khala.graph_token`（尝试 token 字符串）、`iris.mcp`（`[{"name":"khala-node","transport":"http","url":"http://localhost/mcp","socket":...}]`）。
- **不携带图 id 到模型上下文，也不携带 `iris.parent_task_id`**（节点任务是顶层任务，khala 不写该键）。注意桌面内嵌时 khala 与 infer 同进程同 uid，infer 在 UDS 上会把同 euid 连接方识别为 `internal` 主体（`uid:<euid>`）；因为 khala 不传 `iris.parent_task_id`，khala 会话键仍落在该 uid 主体下，不同图/尝试靠各自随机的 `contextId` 区分。对端协作引入后此规则不变：khala 节点**不是**远端 `peer:` 主体，也**不允许**远端对端借 khala 图 id 走 khala MCP（khala 路由只在回环）。
- **`delegate` 与节点能力隔离（目标契约）**：khala 节点的 `iris.mcp` 只包含本尝试的 `khala-node` MCP，metadata 另带 `khala.node_mcp` / `khala.graph_token`。当节点所用卡片开启 `allow_delegate` 时，infer 默认**对带 `khala.node_id` / `khala.graph_token` 的节点作用域任务关闭 `delegate`/`agent_list`**（除非为 khala 显式配置了委派白名单）；即便显式开启，也**绝不**把 `khala-node` 节点提交 MCP 或 `khala.graph_token` 继承给子代理（见 `infer.md` 5.2 可继承 MCP 白名单）——子代理不能用父节点的 `submit`/`fail`/`cancel` 能力写回父节点结果。节点任务仍由父节点自己调用 `submit`/`fail` 收尾。
- 流式：仅当卡片 `capabilities.streaming == Some(true)` 时走流式。
- 终态映射：`Completed`/无状态 → `Done`；`Canceled` → `Cancelled`；其他 → `Failed`（note 含状态名 + 文本）。用量从终态 status/artifact metadata 的 `iris.usage` 读取，缺键或解析失败按未上报处理。

## 5. 调度与取消契约

- 调度并发控制：
  - `run_graph`：图已结束 → `already_finished`；正在 `step` → `busy`。
  - `step_graph`：`auto` 运行中 → `busy`；已有 `step` 在跑 → `busy`；已 `pause` → `paused`。
- 取消原语统一为 `CancellationToken`：
  - 写面 `cancel_node`：pending/running/interrupted → cancelled，并置位该节点执行 token。
  - 节点面 `cancel`：写回 cancelled 并同时置位取消句柄。
  - 远端取消只有确认 `Canceled` 才落 `cancelled`；未确认（`CancelUnconfirmed`）落 `failed` 并保留原因；已请求取消但未确认远端状态的节点不再自动重试。
  - 关图/删图：先把仍 running 的节点本地写回 cancelled，再 cancel token、abort 任务、撤销尝试作用域（不等远端确认）。

## 6. 持久化与 id 契约

默认目录 `IRIS_KHALA__DB_DIR`（独立默认 `~/.agents/khala`；桌面 `app` 下 `<data>/khala/db`）：

| 文件 | 表 |
| --- | --- |
| `graphs.db` | `graphs`、`agents`、`nodes`、`edges`、`entries`、`graph_log`、`replays`（整图事务先删后写、按 `ord`/`seq` 还原） |
| `experiences.db` | `experiences`、`experience_verifications`（只追加）、`experience_links`、FTS5 虚表 `experiences_fts` |
| `methods.db` | `methods`、`method_nodes`、`method_edges` |

- id 规则：图 id `32 位随机 hex`（不可由调用方指定）；尝试序号图内 `attempt_seq` 持久化并严格递增（重启后从最大值续）；尝试 token 32 位随机 hex（兼作 socket 文件名）；经验 id `exp_<24位hex>`；方法 id 省略时 `method_<16位hex>`。
- 节点状态机写入遇到非法迁移/attempt 不匹配时记 `skip` 日志而不抛错污染会话。
- `delete_graph` 停飞节点并删除 SQLite 图数据；经验写入无 evidence 降级为 `rumor`，同 `question`+`scope` 更新。

## 7. 验收与已修正的文档偏差

1. 工具面计数断言：读 15、写 26（测试在 `crates/khala/tests/mcp.rs:518-519`）；节点面 3。
2. 节点隔离验收：过期尝试 token 调用被拒（`attempt_invalid`）；越界 graph/node 参数因 schema 不存在而不被接受。
3. 鉴权验收：嵌入与 `mcp_router` Bearer 模式缺 token 返回 401（含 `WWW-Authenticate: Bearer`），正确 token 200。
4. 桌面内嵌连通验收（目标）：桌面宿主跑起来后 `infer.sock` 存在且在监听，khala 在桌面内嵌模式下真实完成一次经 UDS 的节点 A2A 派发（不再连接失败或 `/infer` 前缀 404）。
5. 子代理能力隔离验收（目标）：开启节点卡片 `delegate` 的显式白名单测试中，子代理上下文里没有 `submit`/`fail`/`cancel` 工具，metadata 继承不含 `khala.graph_token`；节点任务的 `delegate` 默认不注入。
6. 网络隔离验收：khala 的 `/khala/mcp`、`/khala/write/mcp` 与节点 socket 不出现在对端 HTTPS 监听器上（访问返回 404）。
7. 已修正的旧文档口径（不得再引用旧说法）：
   - 旧 `khala-concepts.md` 说三套端点都不监听 TCP、读端点不要凭据——独立 daemon 可选 TCP，嵌入读端点强制 Bearer，且节点作用域端点是 UDS。
   - khala 没有 `http_router`，统一用 `mcp_router`。
