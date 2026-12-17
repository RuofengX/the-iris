# khala 共享经验库概念

本文记录从同名 khala 项目（Agent 的零信任共享经验库）合并过来的概念，以及
它们如何落到本仓库的 Rust khala 图推理框架上。

只合并概念：原项目的 Python 实现、依赖、Docker 与脚本不进入本仓库，也不打算
用别的语言复制一套；需要落地时按本仓库的 Rust 结构与复用规则重新评估实现。

## 原项目的四个核心概念

1. **问题才是检索键**
   经验按 `question + answer + evidence + scope`（另有 tags）保存，而不是标题或
   自由帖子。Agent 遇到的困难天然以问题的形态出现，两边形态对齐才能检索得到。
2. **写入零信任**
   每条笔记从写下那一刻起就当作永久公开处理：服务端对每一个入站字段做脱敏
   （密钥、家目录路径、内网主机名/IP、邮箱与个人标识），并把脱敏统计返回给
   调用方；不信任客户端自己洗干净。
3. **证据是一等公民**
   没有证据的条目只算 `rumor`，永久降权；佐证（corroboration）与反驳
   （refutation）都是追加式操作，不删除任何东西——静默删除会让共享记忆变成
   一堆自信的谎言。范围（scope）与时效（ttl）用来表达“什么时候不再可信”。
4. **半公开与读写分离**
   不产出 HTML，读通过 MCP/JSON 开放，写需要令牌；读端点和写端点是分开的
   MCP 服务/工具组，只读客户端根本看不到写工具；默认绑定本地或私有网络。

## 映射到 Rust khala 的当前形态

| 概念 | 现有落点 | 说明 |
| --- | --- | --- |
| 共享经验 | `crates/khala/src/store/experience.rs`（`experiences.db`）：表 `experiences`、`experience_verifications`、`experience_links`、`experiences_fts`；写端点 `write_experience`/`verify_experience`，读端点 `search_experiences`/`get_experience`/`related_experiences` | 结构化经验：`question` + `answer` + `evidence` + `scope`（`os`/`runtime`/`tool`/`version`/`note`）+ `tags` + `confidence`（缺省 0.5，截到 0..1）+ `ttl_days`（缺省或非正数按 180）+ `author`（缺省 `system`）；无 `evidence` 自动降级为 `rumor`。`question` 与 `scope` 相同的再次写入更新原条目（保留 id 与验证计数，`status` 置回 `active`），不重复插入；id 形如 `exp_<24 位十六进制>`。早期运行图里的自由文本经验字段已不再存在，经验统一放这里。 |
| 证据与验证 | `experience_verifications` 表（追加式）与 `experiences` 上的 `corroboration_count`/`refutation_count` | 只追加不删除：`corroborate` 增加佐证并记录 `verified_at`（`disputed` 不会被佐证改回 `active`），`refute` 增加反驳并把 `status` 置 `disputed`。检索按 `relevance * confidence * freshness * reputation / penalty` 排序（`freshness = 1 / (1 + age_days / ttl_days)`，`reputation = 1 + corroboration_count`，`penalty = 1 + 0.6 * refutation_count`；同分按 `updated_at` 降序），命中后把 `retrieval_count` 加一。`ttl_days` 只影响时效分，不自动删除或改状态。 |
| 入站脱敏 | 未做 | 服务端还不做入站脱敏；`write_experience`、`verify_experience`、`create_method` 原样写库，写入前由调用方负责。读端点会原样返回经验与方法文本字段；`get_method` 只在输出时遮蔽 `source_runs` 里的图 id（见下）。写端点工具描述已写明不要把秘密图 id 写进这些文本。 |
| 角色与权限 | `graph/model.rs` 的 `Actor` 与 `authorize`；外部写端点等同 `Actor::system()`，节点作用域凭据绑定 `(graph, node, attempt)`（另带智能体与角色） | 图内智能体（`Agent`）只有 `id`、`role`、`card_url`；`role` 取 `planner`/`scout`/`worker`/`deliverer`，`system` 只用于外部写端点与守护进程（`add_agent` 与图校验都拒绝图内 system 智能体）。带 `agent` 的发起者以图内该智能体的角色为准，调用方填的 `Actor::role` 不生效，也永远拿不到 system 权限；节点作用域发起者只能 `claim`/`submit`/`fail`/`cancel` 自己绑定的节点，改图结构、验收与结束走 system。system 可以越级领取节点（不看 `needs`），也可以在验收未通过时结束图并记日志「system 越过验收」。读操作不走 `Actor` 授权；套接字权限固定 `0660`，写端点另要求配置的 Bearer 写凭据（未配置时退回旧的不鉴权行为并打警告，见下）。 |
| MCP 服务 | `daemon/mcp.rs`、`daemon/attempts.rs`、`main.rs`：读端点（只注册查询工具）、写端点（图编辑/运行控制/经验与方法写入/回放导出）、节点作用域端点（每次尝试一个，只注册 `submit`/`fail`/`cancel`） | 三套都在 Unix 域套接字上提供 Streamable HTTP MCP（路径固定 `/mcp`），不监听 TCP。读端点用 `IRIS_KHALA__SOCKET`（默认 `~/.agents/khala.sock`），写端点是它文件名加 `.write`；配置 `IRIS_KHALA__WRITE_TOKEN_FILE` 时写端点要求 `Authorization: Bearer <写凭据>`（缺失/错凭据 401）；控制端点固定 `0660`，可用 `IRIS_KHALA__SOCKET_DIR` 换目录。节点端点每次尝试一个 `<token>.sock`（token 为 16 字节随机数的 32 位十六进制），默认在 `<db_dir>/node-sockets`；目录新建时设 `2710`（setgid），套接字 `0660`，已存在目录只校验不修改。工具调用失败返回工具结果里的 `{"error": "错误码", "message": "..."}`，不抛 JSON-RPC 协议错误。 |
| 存储 | `store/mod.rs`、`store/graph.rs`、`store/experience.rs`、`store/method.rs`；`IRIS_KHALA__DB_DIR`（默认 `~/.agents/khala`）下三个独立 SQLite 库：`graphs.db`、`experiences.db`、`methods.db` | `graphs.db` 表：`graphs`、`agents`、`nodes`、`edges`、`entries`、`graph_log`、`replays`（整图保存在一个事务里删旧行再写新行，按 `ord`/`seq` 还原顺序）；`experiences.db` 表：`experiences`、`experience_verifications`、`experience_links`、`experiences_fts`（FTS5 虚表）；`methods.db` 表：`methods`、`method_nodes`、`method_edges`。每库各用 `tokio_rusqlite::Connection`，不混库混表；数据库是唯一真源（不再有 `graph.toml`/`log.jsonl`/`nodes/*.jsonl`）。图与日志满足 `rev == seq`、日志 `seq`/`rev` 严格递增且最后一条等于图版本。经验库用 FTS5 加中文 bigram 展开检索；方法检索不是 FTS，是 `MethodStore::search` 读出后按名称/意图/标签/节点 `does` 与 `op`/状态过滤。 |
| 方法图 | `store/method.rs`（`methods.db`）；写端点 `create_method`/`add_method_node`/`link_method_nodes`/`update_method_status`/`expand_method`，读端点 `list_methods`/`get_method`/`search_methods` | 可复用的方法图模板：`name`、`intent`、`version`（缺省 `1`）、`status`（`draft`/`active`/`retired`/`superseded`，新建为 `draft`）、`criteria`、`tags`、`scope`、`preconditions`、`resolve_when`、`tools`、`env`、`source_runs`、`uses`、`success_rate`、`avg_cost`、`last_used`、`signature`（合约字段稳定 JSON 的 SHA-256）与带契约的节点（`does`/`returns`/`check`/`op`/`resolve_when`/`needs`/`context`）及边；节点重名、依赖缺失或成环会被拒。`get_method` 输出时遮蔽 `source_runs`；运行图记录 `method_id`/`method_version`，`create_graph` 指定 `method_id` 时展开，已有图用 `expand_method` 幂等展开（`draft`/`active` 可展开，版本不匹配与 `retired`/`superseded` 拒绝）：`does`/`returns`/`check`/`op`/`resolve_when` 拼进节点 `payload`，`needs`/`context` 落到节点（`context` 条目必须已在运行图存在），角色/`agent` 落成运行图智能体，展开前重校验方法图成环/依赖缺失/needs 与边一致，已有同契约节点跳过、同 id 冲突返回 `duplicate_node`。 |
| 回放导出 | `store/graph.rs` 的 `replays` 表、写端点 `export_replay`、读端点 `get_replay` | 导出当前运行图（节点、边、`attempt`、状态、用量摘要、日志、调度状态）为 JSON 回放记录并存进 `graphs.db`（每图最近一次）；图 id 按 `mask_graph_id` 遮蔽，不包含 `attempt_session`、节点作用域 token、MCP 端点或 A2A metadata；删除图同时清掉回放。 |
| 秘密图 id 与写凭据 | `util::secret_graph_id`、`config::WriteToken`、`daemon/mod.rs`、`daemon/registry.rs`、`daemon/ops.rs`、`daemon/mcp.rs` | 见下文「秘密图 id、独立写凭据与回放导出」。 |
| 节点作用域凭据 | `daemon/attempts.rs`、`graph/executor.rs`、`daemon/a2a.rs` | 见下文「节点作用域 `(graph, node, attempt)` 凭据」。 |
| 节点 A2A 与状态机 | `daemon/a2a.rs`、`graph/executor.rs`、`daemon/session.rs`、`graph/model.rs` | 见下文「A2A 节点派发与节点状态机」。 |

## 秘密图 id、独立写凭据与回放导出

- `create_graph` 由操作系统随机数生成 16 字节（32 位十六进制）的图 id，不能由调用方指定，不可枚举。
- 独立写凭据：`IRIS_KHALA__WRITE_TOKEN_FILE` 指向一个 0600 或 0400 的普通文件（拒绝符号链接、空内容、含空白/控制字符），`khala serve` 启动时读入；写端点（`.write`）的每个 HTTP 请求都要带 `Authorization: Bearer <写凭据>`（常量时间比较，缺失或错误返回 401，进不了 MCP 会话）。token 不进环境变量值、日志或镜像。
- 配置了写凭据后，读端点（只注册查询工具、不要求凭据）与它列出的图 id 都不能写图；没配置时保留旧的「写端点不鉴权」行为以便向前兼容，但启动时在 stderr 打印警告，此时仍是「能访问端点（或读端点）就等于能写图」。`list_graphs`/`get_graph` 的工具描述与用户指南写明该边界。
- `source_runs` 遮蔽：只发生在读端点 `get_method` 返回之前——每个来源图 id 变成「前 4 个字符 + `…` + SHA-256 全长摘要前 8 位十六进制」（`mask_graph_id`）；库里保持原值。相同图 id 的遮蔽值相同、便于对照，但不能反推出写凭据；前 4 位只泄露 16 位信息（图 id 有 128 位随机量）。`list_methods`/`search_methods` 的 summary 不返回 `source_runs`。
- 回放导出：`export_replay` 把当前运行图显式整理成 JSON（`format`、遮蔽后的 `graph`、目标/状态/版本/验收/方法绑定、智能体、节点、边、条目、`attempts`、累计 `usage`、日志与调度状态），存入 `graphs.db` 的 `replays` 表（每图保留最近一次，不推进图 `rev`）；读端点 `get_replay` 读回同一份。节点只取业务字段与 `attempt` 序号，不包含 `attempt_session`、节点作用域 token、MCP 端点或 A2A metadata；图 id 用 `mask_graph_id`，不落入经验/方法库。删除图同时删除回放记录。
- 经验文本、证据、验证说明、方法名/意图/验收标准等可读字段没有自动遮蔽；读端点原样返回。写工具（`write_experience`、`verify_experience`、`create_method`）的描述提示不要把秘密图 id 写进这些字段；`create_method` 的 `source_runs` 只记来源运行（读时遮蔽）。回放记录也不把图 id、`attempt_session` 或任何凭据写进可读字段。
- 节点尝试的 A2A 请求不携带图 id：A2A `contextId` 是每次尝试随机的 `attempt_session`（32 位十六进制，持久化在节点状态里），消息与请求 metadata 只带非敏感谱系（`khala.node_id`/`khala.attempt`/`khala.agent_id`/`khala.role`）、本次尝试的节点作用域凭据（`khala.node_mcp`、`khala.graph_token` 与 `iris.mcp` 的 `khala-node` 端点），不写图 id。

## 节点作用域 `(graph, node, attempt)` 凭据

- 每次尝试开始前先 `record_attempt`：由守护进程以 `Actor::system()` 发 `WriteOp::BeginAttempt`，把递增的尝试序号与随机会话 id（`attempt_session`）写进图节点（推进 `rev`/`seq`）。尝试序号图内持久化在 `attempt_seq`，重启后从已有最大值继续，不重计。
- `NodeScoper::begin` 为本次尝试生成 16 字节随机 token，在节点作用域注册表登记 `ActiveAttempt`（图、节点、智能体、角色、尝试序号、图会话句柄、取消句柄、套接字路径与监听任务），并在 `node_socket_dir/<token>.sock` 启动只属于本次尝试的 Streamable HTTP MCP 端点。返回的 endpoint 与 token 放进 A2A 请求 metadata 的 `khala.node_mcp` 与 `khala.graph_token`，同时以 `iris.mcp` 的 `khala-node` HTTP MCP 配置交给 infer（见下文）。
- 端点只注册 `submit`/`fail`/`cancel` 三个工具，参数里没有图、节点或尝试字段；服务端从连接上的 token 解析活动作用域，并用 `Actor::node(agent_id, role, node_id)` 写图。三个工具分别对应 `WriteOp::Submit`/`Fail`/`Cancel`，都带 `expected_attempt = Some(attempt)`；图会话串行提交时 `check_attempt` 原子校验节点当前尝试序号。`cancel` 还额外置位该尝试的取消句柄，从而请求取消远端 A2A 任务。
- 尝试结束（派发返回）或图关闭/删除时撤销 token、abort 监听任务并删除 socket 文件；旧 token 再调用返回 `attempt_invalid`。即使旧尝试已经在飞、撤销后才写回，`expected_attempt` 与节点当前尝试不符会得到 `attempt_mismatch`（工具层错误码 `attempt_invalid`）。
- 执行器把节点结果写回时，遇到 `InvalidTransition`（节点已被外部取消/取代/结束）或 `AttemptMismatch` 按幂等跳过，并追加一条 `op = "skip"` 的日志（同样推进 `rev`/`seq`）。
- 节点套接字目录只在本次新建时在已打开的目录 FD 上做 `fchown`/`fchmod` 设为 `2710`（setgid，继承共享组）；已存在时只校验权限与属组，不符直接报错，不去修改可能是别的服务共享的目录。启动时只清理「是套接字、属主是当前 euid、连接被拒」的遗留 `*.sock`。

## A2A 节点派发与节点状态机

### 派发

- 一次节点尝试就是一个 A2A 任务。khala 作为 A2A 客户端只通过 `IRIS_KHALA__A2A__SOCKET`（默认 `/run/iris/sockets/infer.sock`）走 UDS；按节点绑定智能体的 `Agent.card_url` 取 AgentCard（空串用 `http://localhost`），卡片按 URL 缓存在内存里、不主动刷新。
- 卡片 `capabilities.streaming == true` 就走流式，否则 `SendMessage` + `returnImmediately=true` + 100ms `GetTask` 轮询；两条路径与事件累积、取消守护、`CancelTask` 都复用 `core::a2a::call`。
- 消息正文是节点输入材料；`contextId` 用 `attempt_session`；消息 metadata 只放 `khala.node_id`/`khala.attempt`/`khala.agent_id`/`khala.role`；请求 metadata 放谱系加节点作用域凭据与 `iris.mcp` 的 `khala-node` 端点（形状见 [`docs/guide/infer.md`](../guide/infer.md) 的客户端示例）。请求不带 `iris.parent_task_id`（节点任务是顶层任务）。
- 用量从终态 status update、Task 快照与 artifact 的 metadata 读 `iris.usage`（rig `Usage` 的 JSON）；缺键或解析失败当作未上报，不把成功调用变失败。
- 结果映射：任务终态 `Completed` 或没有状态 → `Done`（结果取答案文本）；`Canceled` → `Cancelled`；其他终态或 A2A/传输错误 → `Failed`（说明带状态名与文本或错误文本）；`CallError::Cancelled` → `Cancelled`；`CallError::CancelUnconfirmed` → `CancelUnconfirmed`；其他 `CallError` → `Failed`。

### 状态机

- 节点状态：`pending`、`running`、`done`、`failed`、`cancelled`、`superseded`、`interrupted`。图状态只有 `open` 与 `finished`。
- 写入迁移：`claim` 把 `pending`/`interrupted` → `running`（非 system 要求 `needs` 全部 `done`，否则 `not_ready`；system 可以越级领取）；`begin_attempt` 要求 `running`；`submit` 要求 `running` → `done`；`fail` 要求 `running` → `failed`；`cancel` 把 `pending`/`running`/`interrupted` → `cancelled`；`retry_node` 只接受 `interrupted` → `pending`；`supersede_node` 不能用于 `running` 或已 `superseded`，且不能有下游 `needs`；`revise_node` 不能用于 `running` 或已 `superseded`，把旧节点标 `superseded`（备注「被 <新 id> 取代」）并让下游的 `needs` 边与 `needs` 字段改指替代节点（`joins` 不重连）。
- 启动恢复：扫描 `graphs.db` 时先 `validate`，失败打印 `khala：跳过损坏的图 <id>：...` 后跳过；上次退出时仍为 `running` 的节点改成 `interrupted`（备注「上次退出时运行被打断」并追加 `op = "interrupt"` 的 system 日志）；恢复后的图初始不自动运行（`paused` 与 `auto` 都是 false）。
- 终态选择（`NodeWorker::run`）：每次派发先看 `DispatchOutcome`——`Done` 优先于取消（远端已经交出结果就算 `done`，即使之前请求过取消）；`Cancelled` 才落 `cancelled`；`CancelUnconfirmed` 落 `failed` 并保留说明（取消没能确认，任务可能还在远端跑）；`Failed` 在已经请求取消时不再重试并保留原因。
- 重试：`IRIS_KHALA__RETRIES` 默认 `0`，总尝试次数 `retries + 1`；只重试执行阶段的 `DispatchOutcome::Failed`（每次尝试是新一轮：新 token、新 socket、新尝试序号、新 `attempt_session`，无等待间隔）。准备阶段失败（登记尝试写图失败、节点作用域端点/目录准备失败）立即落 `failed`，不重试，也不被后面的失败说明掩盖。仍失败时节点落 `failed`，`note` 记录最后一次原因；其他独立节点继续，依赖它的下游不会解锁。
- 结束图不卡 `auto`：`Graph::frontier()` 在图不是 `open` 时返回空；`run_graph` 对 `finished` 图返回 `already_finished` 且不打开 `auto`；`finish_graph` 成功后会话状态把 `auto` 置 false；自动推进循环在 `in_flight == 0` 且前沿为空时自己关掉 `auto`。结束门槛要求图静止（无 `running` 节点），验收未通过时只有 system 能越过并在日志记「system 越过验收」。结束后的写入返回 `already_finished`（`rev` 检查在结束检查之前），读操作仍可用。
- 关闭与删除：`shutdown` 先把仍在 `running` 的节点写回 `cancelled`（备注「图已关闭，在飞节点取消」），再给在飞任务发取消、abort 任务、撤销尝试作用域；不等远端对 `CancelTask` 的回应，所以 `SIGTERM` 不会因远端不回应而卡住。`delete_graph` 先停会话并清该图的活动尝试，再删除 SQLite 里的图数据；`finished` 图保留数据与读操作。
- 节点输入材料（`graph/input.rs`）：按「目标与验收、节点 id/标题/指令（`payload`）、自身 `context` 条目、直接上游 `needs` 中状态 `done` 且结果非空的结果、显式引用 `joins` 中 `done` 且结果非空的结果」拼接，不按 token 裁剪、不截断，不做全祖先闭包；`joins` 只并入输入、不阻塞调度。
- 没有规模、并发或超时上限：不设图/节点/条目/日志/并发上限与单任务超时，只有取消；两个调度入口 `run_graph`/`step_graph` 互斥（`busy`），暂停时 `step_graph` 报 `paused`。用量累加跳过未报告用量的轮次（`add_usage`），不让 rig 0.47 的 `incomplete` 语义改变累计值。

## 概念落地的进度

1. **结构化经验**：已落地（`experiences.db` 与 `write_experience`/`verify_experience`/`search_experiences`/`get_experience`/`related_experiences`）。
2. **入站脱敏**：未做，仍是待办；写入前调用方负责，读端点原样返回文本，只有 `get_method` 输出遮蔽 `source_runs`。
3. **证据与验证**：已落地（无证据降 `rumor`，佐证/反驳追加式记录并影响排序）。
4. **按问题检索**：已落地（FTS5 全文检索、`tags`/`scope` 过滤、按相关性/置信度/时效/反驳数排序）；未引入 embedding。方法图的检索是内存过滤，不是 FTS。
5. **读写分离**：工具面分读/写/节点三套 MCP 端点，只读端点看不到写工具；配置 `IRIS_KHALA__WRITE_TOKEN_FILE` 后写端点要求独立 Bearer 写凭据，只读端点与图 id 无法写图（未配置时保留旧的不鉴权行为并打警告，见上）。
6. **方法图**：已落地存储与方法读写工具（`create_method`/`add_method_node`/`link_method_nodes`/`update_method_status` 与读端点的三个查询工具），以及按模板展开运行图（`create_graph` 指定 `method_id` 或 `expand_method` 幂等展开，含版本/退役校验与既有成环/依赖拒绝规则）。
7. **秘密图 id 与节点作用域**：已落地秘密图 id 生成、`get_method` 的 `source_runs` 遮蔽、独立写凭据（`IRIS_KHALA__WRITE_TOKEN_FILE` + Bearer）、每次尝试的 `(graph, node, attempt)` 随机 token 与 `expected_attempt` 校验。
8. **回放导出**：已落地 `export_replay`/`get_replay`（节点、边、attempt、状态、用量摘要与日志；遮蔽图 id、不含敏感 metadata）。

## 非目标

- 不复制原项目的 Python 代码、SQLite schema 或 FastMCP 服务。
- 不为了“统一”把图塞进对话上下文流式存储；运行图、经验与方法各用独立的 SQLite 库，不混库混表。
- 不引入向量检索或外部数据库服务。
