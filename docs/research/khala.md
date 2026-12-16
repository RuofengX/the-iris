# khala 解耦与 A2A 推理托管调研报告

> 历史调研：本书记录当时的调研结论；当前实现与决策以代码和 [`overview.md`](overview.md) 为准。

调研基线：`the-iris` master `8efb8c3`；外部 Python khala：`~/.local/share/delta/worktrees/mvc1t27vpnwb/khala`（MIT）。本次只读，未修改任何文件，未运行构建或测试；代码事实来自当前工作区，旧方案事实来自 Delta 线程记录，外部 crate 事实来自 crates.io API / docs.rs / GitHub（查询时间 2026-12-15）。

## 0. 结论摘要

- 当前 khala 的推理全部集中在 `NodeWorker` 里：模型构造、工具装配、系统提示、节点上下文文件、`Inference` 循环、重试、模型并发、取消、用量收集都在 `crates/khala/src/graph/executor.rs:729-852`。图状态、调度、存储、MCP 接口是另外一套，边界比较清楚。
- 把推理交给 infer 时，不需要重写图核心；需要把 `NodeWorker` 抽成“A2A 任务派发器”，把 `ToolsFactory`/`graph` 工具抽成“节点作用域的 MCP 调用”，并补上 A2A 任务 ID、取消、流式进度和节点级授权。
- 方法论库需要两类东西：可复用的**方法图**（结构、契约、元属性）和结构化的**经验**（question/answer/evidence/scope/tags/verify）。当前 `Graph` 混合了“方法”和“一次运行”，`lessons` 还是自由文本列表，需要分概念。
- 存储建议保持“权威文档仍是 `graph.toml` + JSONL，原子写、可 git diff”；另外增加**可重建的派生索引**。首选 SQLite + FTS5（`rusqlite`，MIT），不要用图数据库替代权威存储。这样能解决“可查询”与“不引入 SQLite”的表面冲突：不把 SQLite 作为权威存储，只作为可删除、可重建的索引。
- A2A 客户端/服务端建议优先用官方 Rust SDK `a2a-lf`/`a2a-client-lf`/`a2a-server-lf`（Apache-2.0，A2A v1）。`rig-a2a` 的 `RemoteAgent::into_tool()` 现成满足“AgentCard 即 DynamicTool”，但它依赖 `rig-core ^0.47.1`，与本仓库 `rig-core 0.46` 不兼容，需要先评估升级 rig。
- “卡片即工具、包含自己”放在 `core` 更合适；对 khala 有三个直接影响：取消传播、自调用默认关闭（`allow_self=false`）与节点级令牌。现行决策不设步数/深度/上下文/token 预算硬上限（见 `overview.md` 决策 3、4）；当前 `Inference` 已在工具执行期间用 `select!` 响应取消并补中断结果；当前 khala 的节点权限仍只按 `Agent.id` 判断，嵌套子代理可能提交或取消父节点（需升级为节点级令牌）。

## 1. 现有 Rust khala 的职责边界与耦合点

### 1.1 职责边界（已核实）

| 职责 | 现有位置 | 说明 |
| --- | --- | --- |
| 图状态与规则 | `crates/khala/src/graph/model.rs:335-368`（`Graph` 字段）、`:415-514`（`WriteOp`）、`:841-1007`（`validate`）、`:1024-1040`（`apply`）、`:1114-1153`（`authorize`）、`:772-786`（前沿） | 目标、验收、智能体、节点、边、上下文条目、经验、日志都在图里；`rev`/`seq` 乐观并发；改图只追加，修订用取代 |
| 调度与会话 | `crates/khala/src/graph/executor.rs:118-192`（`Control`/`ExecutorConfig`）、`:213-222`（`Executor`）、`:316-411`（`step`/`run`）、`:421-438`（`start_frontier`）、`:608-660`（`start_node`）、`:666-724`（结果写回）；`crates/khala/src/daemon/session.rs:258-350`（每图会话循环）、`:110-188`（`GraphHandle`） | 每图一个 tokio 会话任务；外部请求、节点结果、节点工具写图都通过通道串行进入会话 |
| 存储 | `crates/khala/src/daemon/storage.rs:1-16`（布局）、`:128-134`（`save_graph`）、`:136-151`（`log.jsonl` 镜像修复）；`crates/khala/src/graph/model.rs:803-831`（`Graph::load/save`）；`crates/khala/src/daemon/registry.rs:343-393`（启动扫描恢复） | 图文档 TOML；节点上下文与日志 JSONL；临时文件加 rename 原子写 |
| MCP 接口 | `crates/khala/src/daemon/mcp.rs:51-131`、`crates/khala/src/daemon/ops.rs:40-114,120-367`、`crates/khala/src/daemon/mod.rs:124-288`、`crates/khala/src/main.rs:33-85` | 两个工具 `graphs`、`graph`，参数统一 `op`+`args`；Unix 套接字权限 0600，`khala mcp` 是 stdio 代理；外部 MCP 客户端等同 `Actor::system()`（`ops.rs:112`） |
| 模型调用与模型配置 | `crates/khala/src/graph/executor.rs:70-78`（`ModelFactory`/`TryModelFactory`）、`:792-800`；`crates/khala/src/daemon/registry.rs:151-157`；`crates/core/src/config.rs:47-78,284-339` | `Agent.model` 是 `provider/model` 字符串；密钥、base_url、模型名都在 core 配置里 |
| 工具装配与工具循环 | `crates/khala/src/graph/executor.rs:81`（`ToolsFactory`）、`:213-222`、`:790-815`；`crates/khala/src/daemon/session.rs:75`（`GraphToolsFactory`）；`crates/khala/src/daemon/tools.rs:46-57,89-110,116-153,159-180` | 角色 `graph` 工具始终可用；外部 MCP 工具按 `Agent.tools` 精确匹配；`shell` 默认关闭 |
| 上下文构建 | `crates/khala/src/graph/input.rs:32-107,110-131`；`crates/khala/src/graph/executor.rs:858-903,749,801-831` | 图切片由 khala 拼；系统提示、工具定义与对话会话也在 khala 里；重试会删掉并重建节点上下文文件 |
| 取消、重试、用量 | `crates/khala/src/graph/executor.rs:64,118-121,140-147,465-520,752-774,196-207,908-946`；`crates/core/src/infer.rs:295-298,381-395,443-452` | 取消是本地协作式标记，不是网络任务取消；重试用 `retries + 1` 次；用量直接复用 rig 的 `Usage` |

### 1.2 当前耦合点（已核实）

1. **`Executor` 与 `NodeWorker` 把模型、工具、上下文、取消都绑在本地**（`executor.rs:213-222,727-736,801-828`）。节点任务只通过 `NodeOutcome` 消息把结果交回执行器（`executor.rs:908-946`），这个内部通道可以保留为 A2A 派发的抽象缝。
2. **`graph` 工具是进程内对象，依赖 `GraphHandle` 通道**（`tools.rs:159-180`；`ops.rs:452-471`）。推理移到 infer 后必须变成跨进程工具。
3. **`Agent` 同时承载图内角色和模型配置**：`Agent { id, role, model, tools }`（`model.rs:198-210`）。`role` 属于图权限，`model` 属于模型配置，`tools` 属于推理侧工具白名单。
4. **节点上下文归 khala 文件所有**（`nodes/<节点 id>.jsonl`，`executor.rs:749,801,831`）。交给 infer 后会话状态应按 A2A `contextId` 归 infer；两边都写会产生重复真源。
5. **节点权限只到 Agent 粒度**：`Actor::agent(id, role)` 只带 Agent id（`model.rs:377-399`）；`authorize` 对 `Claim/Submit/Fail/Cancel` 只检查 `Self::bound(actor, &target.agent)`（`model.rs:1134-1142,1156-1158`），不检查具体节点或尝试。这个漏洞在“子代理与父代理共享 Agent 身份”时会被放大。
6. **取消没有网络任务概念**：`Control.cancel` 只是置位（`executor.rs:118-147`）；`shutdown` 最多等 1 秒后 abort 并把 `running` 写回 `cancelled`（`executor.rs:64,465-520`）。A2A 的取消是 `tasks/cancel`，规范明确不保证成功；khala 必须记录 task id 并处理迟到结果。
7. **用量与状态依赖 rig 类型和本地错误**：`Node.usage`/`Report.usage` 是 `rig_core::completion::Usage`（`model.rs:51,240-242`）；`NodeOutcome` 只分 Done/Failed/Cancelled。A2A 任务状态比这多。
8. **khala 启动时连接 `[mcp]` 外部服务器，并把自身条目靠启发式跳过**（`registry.rs:158`；`tools.rs:59-110`）。推理移走后外部工具/shell 由 infer/toolbox 负责，这段代码会消失或转为 infer 职责。

### 1.3 交给 infer 时需要迁移或抽象的接口

| 现有接口 | 建议的新接口 | 要点 |
| --- | --- | --- |
| `ModelFactory`/`TryModelFactory`（`executor.rs:70-78`）；`Agent.model`；`Config::build_model` | khala 不再造模型。`Agent` 改为引用 A2A 智能体/卡片（`agent: String` 或 `card_url`）；模型选择、密钥、provider 全归 infer | 保留 `Agent.role` 给图权限；`[provider]`/`[providers]`/`[agent]` 模型部分移到 infer；`graphs create` 的 `model` 参数改掉 |
| `NodeWorker::run/attempt`；`NodeOutcome` | `NodeExecutor`/`A2aNodeTask`：`submit(NodeTask) -> TaskRef`、`stream/wait -> NodeOutcome`、`cancel(TaskRef)`；写回逻辑不变 | `NodeTask` 携带 graph id、node id、attempt、agent 引用、节点输入材料、元数据；执行器仍负责 `Claim` 与 `Submit/Fail/Cancel` 写回 |
| `input::build`；`node_prompt` | khala 继续生成图切片文本；系统提示、角色话术、工具清单移到 infer | `node_prompt` 依赖 `DynamicTool` 定义，必须随工具一起移走 |
| `Context<FileStore>` 与 `nodes/<id>.jsonl` | infer 用 A2A `contextId` 保存会话；khala 不再写节点对话 JSONL，只保存结果、备注、用量和证据引用 | 每次尝试新 `contextId`（对应现有删文件重建行为） |
| `ToolsFactory`/`GraphToolsFactory`/`graph_tools`/`agent_tools`/外部 MCP 连接 | infer 负责工具装配与白名单；khala 只暴露节点作用域的 `graph` MCP 工具；外部 MCP、shell、toolbox 由 infer 配置 | `Agent.tools` 白名单迁移或收缩；外部工具连接从 khala 移除 |
| `Control` 与 `Cancel` | 图级暂停仍只停调度；节点级取消新增 `TaskRef` 表与 A2A `tasks/cancel` | 取消要级联到 infer 的 Inference，再到子代理；迟到结果幂等跳过 |
| `ExecutorConfig.retries`/`model_slots`/`max_parallel` | 保留节点重试与每图并行上限；`model_slots` 改为 A2A 并发槽或删除；infer 自己限制模型/任务并发 | 明确重试归属：khala 控制整节点重试，infer 不自动重试整个任务 |
| `NodeOutcome/Usage` | A2A `TaskState` + artifacts 映射成 `NodeOutcome`；用量通过 A2A `metadata` 约定传回（可选） | 状态映射见 §4 |
| 流式 | `Inference` 已有 `run_streaming`；图没有进度字段 | A2A 流式事件只作为会话内存临时进度或可选运行事件文件，不要每事件推进 `rev` |

## 2. “方法论库 / 方法图谱 + 元属性”的语义

### 2.1 现有材料中的事实

**Rust khala 当前图模型（已核实）**

- `Graph` 字段：`id, goal, status, rev, seq, criteria, agents, nodes, edges, contexts, lessons, log`（`model.rs:335-368`）。`lessons: Vec<String>` 是自由文本列表，不要求证据，不参与结束门槛。
- `Node`：`id, title, agent, payload, needs, context, status, result, note, usage`（`model.rs:213-243`）。没有节点级 `returns`/`check`/`op`/`resolve_when` 等契约字段。
- `Edge` 只有 `needs`（阻塞依赖）与 `joins`（只并入输入，不阻塞）（`model.rs:245-254`）；继承只取直接上游。
- `Entry`：`id, sha, text, owner, kind`，文本不可变，同文按 SHA-256 去重（`model.rs:256-305`）。是“证据/材料”的自然落点，但没有 `scope`/`tags`/`confidence`/`ttl`。
- 角色与权限：`planner/scout/worker/deliverer/system`；节点智能体不能是 system；`Actor` 区分外部 system 与节点 agent。
- 单图上限：节点 256、上下文条目 512、日志滚动 2048；图文档 `rev == seq`，每次写入后落盘。

**Python khala 的经验模型（已核实）**

- 表 `notes`：`question, answer, evidence_json, scope_json, tags_json, confidence, kind, status, created_at, updated_at, verified_at, ttl_days, corroboration_count, refutation_count, retrieval_count, redactions_json`；另有 `note_links`、`feedback`、`notes_fts`。
- `scope` 允许键只有 `os, runtime, tool, version, note`；检索按 `question/answer/tags` 做 FTS5，再按 scope 过滤；排序公式为 relevance/confidence/freshness/reputation 加权再除以 `1 + 0.6 * refutations`。
- 写入时：没有证据降为 `rumor`，有证据才是 `experience`；TTL 默认 180 天；重复问题不重复写入；所有入站字段经过服务端脱敏；`verify` 是追加式，不删除；中文检索靠 CJK 连续字符展开成重叠 bigram；读/写 MCP 端点分开 `/mcp` 与 `/mcp/write`。
- 这些概念已合并到 `docs/design/khala-concepts.md:9-24`，映射表在 `:26-34`；文档明确“不复制原项目的 Python 代码、SQLite schema 或 FastMCP 服务”。

**旧 the-harness / method-graph 线程（线程记录）**

- `Archive Iris and land method-graph compiler harness`：把方法图当源码、LLM 当编译器；`Method(name, intent, root, nodes)`，`Node(does, returns, check, needs, op, resolve_when)`，产物是 Artifact/诊断/动作记录；上下文折叠只取祖先；内容寻址缓存以签名/模型为键。
- `Implement the-iris-harness milestone graph executor` / `Design a graph-folding context harness`：GraphFold 设计把系统分为 **Plan Graph**（方法/里程碑）、**Run State**、**Artifact Store**、**Context Renderer** 四层；节点是里程碑状态；`tbd` 必须带 `resolve_when`；`GraphPatch` 只能在边边界应用，修改已完成节点要让下游失效；可复用单位是从成功运行抽取的 **MethodCapsule**（任务签名、前置条件、输入/输出契约、可复用连通子图、工具与环境要求、验收方法、历史成功率/成本）。
- `调研 Graph of Thoughts 与上下文折叠`：区分静态 **MethodGraph** 与动态 **RunGraph**；第一版算子 `generate/merge/verify`；折叠保留可回读句柄，原始证据不删；模板/经验带 `last_used`、`success_rate`、`source_run`，缓存键包含上游内容哈希、模板版本、模型标识。

### 2.2 建议 khala 存什么（设计建议）

建议明确区分三种对象：

**1）MethodGraph（可复用的方法图 / 方法模板）**
- 标识与元属性：`id`、名称、`intent/goal`、`version`、`status`（draft/active/retired/superseded）、`criteria`、`tags`、`scope`、`preconditions`、`resolve_when`、工具/环境要求、`source_runs`、使用统计（`uses/success_rate/avg_cost/last_used`）、内容哈希/签名。
- 节点契约：除 `id/title/role/agent`，需要 `does`、`returns`、`check`、`op`（generate/merge/verify 等）、`resolve_when`、`needs`、`context` 引用。
- 边：保留 `needs`/`joins`；可增加方法级关系，但执行依赖仍无环。
- 智能体引用：存 A2A 智能体/卡片引用与图内角色，不存 provider 模型密钥；工具策略归 infer。
- 证据/材料：沿用不可变、SHA-256 去重的 `Entry`。

**2）Run（一次运行实例）**
- 引用 `method_id/version`、目标、节点状态/结果/用量/备注、日志、A2A `taskId/contextId`、产物/证据句柄。
- 当前 Rust `Graph` 基本就是 Run 的运行态；长期把 Method 从 Graph 中抽出来，避免运行态污染可复用模板。

**3）Experience（结构化经验）**
- 字段对齐 Python khala：`question`（检索键）、`answer`、`evidence`、`scope {os, runtime, tool, version, note}`、`tags`、`confidence`、`kind`（experience/rumor）、`status`（active/disputed/stale）、`ttl_days`、`author/source`、`corroboration_count`、`refutation_count`、`created_at/verified_at`、`links`（corroborates/refutes/derived_from/supersedes/applies_to）。
- 可引用 `method_id/node_id/run_id/evidence_sha`；验证记录 append-only；无证据降权为 rumor；入站文本服务端脱敏。

**经验与图谱的关系（建议）**：方法图是可复用的“怎么做与如何验收”；运行图是“这次实际做了什么”；经验是“问题→答案+证据+适用条件”。复用结构可以，复用结论必须重新核对 scope 与时效。折叠时保留“结论 + 未决项 + 证据句柄”。

### 2.3 khala 应查询什么

1. **按问题检索经验**：`search(question, scope?, tags?, limit?)`，索引 question/answer/tags，支持 os/runtime/tool/version 过滤、CJK 分词、按相关性/置信度/时效/反驳数排序；返回证据、scope、flags。
2. **按图/方法检索**：`get`、`tree`、`subgraph`、`ancestors/descendants`、`path`、按角色/op/工具/标签过滤节点。
3. **按元属性过滤**：scope、tags、status、证据有无、confidence、ttl 过期、方法版本、成功率/成本、来源运行。
4. **关联查询**：`related`（corroborates/refutes/derived_from），经验↔方法节点/证据的关联。
5. **复用查询**：按任务签名/意图/前置条件/输入输出契约找可复用方法或连通子图；实例化时把未验证部分标为 `tbd`，证据仅在 scope/时效匹配时沿用。

## 3. 存储与查询的现成方案评估

### 3.1 现有决定与冲突（已核实）

- `docs/plan/khala.md:97-108`：图文档 TOML、节点上下文/日志 JSONL；人可读、git 可 diff；原子写；启动扫描；单图上限。
- `docs/design/khala-concepts.md:34,51-55`：当前不引入 SQLite；不提前引入向量检索或外部数据库。
- 新目标“可查询推理图数据库/方法论库”带来的需求：跨图按 question/scope/tags 检索、排序、过滤、经验验证/关联、方法子图查询。单纯扫描所有 `graph.toml` 做小规模精确查找可以，但没有全文检索、排序、跨图索引；规模大后内存和延迟上升。

### 3.2 crate 评估（crates.io API 查询，2026-12-15）

| 方案 | 版本 / 许可证 | 关键事实与评估 |
| --- | --- | --- |
| 当前文件存储 | 本仓库代码 | 权威文档可读、可 diff、原子替换；查询能力弱；不应放弃作为唯一真源 |
| SQLite + `rusqlite` | `0.44.0` / MIT | 单文件、零服务、ACID、FTS5/JSON；`bundled` 编译 SQLite C 代码（nix devShell 已有 gcc）；同步 API 需 `spawn_blocking` 或专用线程。最适合做**可重建派生索引** |
| `sqlx` | `0.9.1` / MIT OR Apache-2.0 | 异步、支持 SQLite；宏/编译期校验更重；若索引层要完全异步可用它，但 khala 当前是单写者会话，`rusqlite` 更小更直接 |
| `redb` | `5.0.1` / MIT OR Apache-2.0 | 纯 Rust 嵌入式 KV，ACID；没有 SQL/全文检索/排序；要自己写索引和 FTS，不建议作为查询层 |
| `oxigraph` | `0.5.14` / MIT OR Apache-2.0 | RDF/SPARQL 图数据库；需要把方法图映射为三元组，与 TOML 模型重复概念；查询能力强但对当前 DAG 规模过度设计 |
| `kuzu` | `0.11.3` / MIT | 嵌入式属性图/Cypher；页面更新停在 2025-10；C++ 构建重；引入第二套图 schema 和写路径 |
| `surrealdb` | `4.1.0` / 非 OSI 开源（BSL 1.1） | 不是 OSI 开源许可，完整数据库服务，过重，不建议 |
| `tantivy` | `0.27.0` / MIT | 成熟 Rust 全文检索；需自己配 schema/tokenizer（CJK 需 ngram）以及元数据过滤/排序；如果绝对禁止 SQLite 可作为第二选择，但胶水更多 |
| `petgraph` | `0.8.3` / MIT OR Apache-2.0 | 图数据结构/算法库，不是数据库；当前单图最多 256 节点，内存遍历足够；可替换手写 `has_cycle`/`topo_order`，不是“图数据库”方案 |

### 3.3 推荐：权威文档 + 可重建派生索引

```text
权威层（可读、可 diff、原子写、进 git）：
  graphs_dir/<method-or-run-id>/graph.toml
  graphs_dir/<method-or-run-id>/log.jsonl
  graphs_dir/<method-or-run-id>/nodes/*.jsonl   （如仍需要审计；交给 infer 后可由引用替代）
  library/experiences/<id>.toml（或 append-only JSONL + 验证事件）
  library/links.jsonl / evidence refs

派生层（可随时删除重建，不进 git）：
  library/index.sqlite（SQLite + FTS5）
```

- **权威存储不引入 SQLite**：继续 TOML/JSONL + 原子 rename。保留可读、可 diff、可手工修复与 Git 审查。
- **SQLite 只做派生索引**：用 `rusqlite` 建表存方法元数据/经验字段/scope/tags/links、FTS5 `question/answer/tags`；中文用 CJK 连续字符展开 bigram 思路，或 SQLite trigram tokenizer（需实现时验证）。查询结果永远以权威文档为准；索引可以滞后，但不能成为第二真源。
- **一致性策略**：保存权威文档成功后再更新索引；索引写失败只标 dirty，下次启动或第一次查询前重建；启动时按 `graph.rev`、文件 mtime/哈希或库版本号判断；提供 `rebuild_index` 命令，测试保证重建结果一致。`log.jsonl` 已采用“派生镜像、启动时按真源修复”的模式。
- **为什么不用图数据库**：当前方法图是小型有界 DAG（单图上限 256 节点、512 条目），图遍历直接在内存或 SQLite 索引上做即可；引入 RDF/属性图数据库会把 `Graph/Node/Edge` 再映射成第二套模型。SQLite FTS5 解决跨图检索；关系表解决链接与过滤；图遍历可选用 petgraph 或索引里的边表。
- **如果“任何 SQLite 都不引入”是硬约束**：退回 `tantivy` + 内存/JSON 元数据过滤与自写排序；缺点是排序、scope 过滤、链接查询都要自己拼。建议把 `khala-concepts.md:34,51-55` 的“不引入 SQLite”解释为“不把 SQLite 当权威存储”，并更新文档说明派生索引例外。
- **`petgraph`**：可作为图算法依赖评估；当前手写 `has_cycle`/`reaches`/`topo_order`；不是本次迁移阻塞点。

## 4. 解耦后的架构草案

> 以下均为设计建议；当前仓库没有 `infer` 服务和 A2A 依赖。

### 4.1 组件与数据流

```text
irish（交互 shell）
  ├─ MCP 读/写 ──────────────> khala（方法论库 + 图调度器）
  ├─ A2A 默认工具 ───────────> infer（单进程多智能体会话）
  └─ MCP ────────────────────> skill

khala（MCP 服务端 + A2A 客户端）
  ├─ 图状态/调度/存储/方法论库
  ├─ A2A client ────────────> infer（节点执行委托）
  └─ node-scoped MCP graph 工具 <── infer 的节点智能体调用

infer
  ├─ A2A server（AgentCard、任务/上下文、流式、取消）
  ├─ core Inference（上下文 + 工具循环）
  ├─ MCP tools（toolbox、skill、khala 节点 graph 工具）
  └─ AgentCard 作为 DynamicTool（含自己的卡片）
```

### 4.2 khala 调度器何时把节点交给 infer

1. **算前沿**：仍由 `Graph::frontier` 与 `Executor::frontier_ids` 完成，`needs` 全部 `done` 才就绪。
2. **先 claim**：现有 `start_node` 先 `WriteOp::Claim`，把节点从 `pending/interrupted` 置为 `running`，`rev` 加一。A2A 版本保留这一步。
3. **构造节点任务**：`input::build` 生成图切片；读取节点绑定的 A2A 智能体/卡片引用；为本次尝试创建节点级能力令牌和新的 `contextId`。
4. **异步派发**：像当前 `tokio::spawn` 节点任务一样派发 A2A 请求，通过 `outcome_tx` 把结果交回会话任务。**不能在会话循环里直接 `.await` A2A 的完整结果**，否则 infer 回调 `graph` 工具时会卡死。
5. **接收状态与产物**：流式状态更新只更新会话内存中的进度；最终 artifacts 文本作为 `NodeOutcome::done`；失败/拒绝/输入等待映射为失败备注；取消映射为 cancelled。
6. **写回图**：仍走 `apply_outcome` 的 `Submit/Fail/Cancel`，保留“节点已被外部取消/取代时写回遇到 `InvalidTransition` 幂等跳过并记 skip 日志”。

### 4.3 A2A task/contextId 映射与会话归属

| khala 侧 | A2A 侧 | 建议 |
| --- | --- | --- |
| 一次节点尝试（`node.id` + attempt） | `contextId` | 每次尝试新建 `contextId`（例如 `khala:<graph>:<node>:<attempt>`）；若要跨尝试延续对话，再显式复用同一 `contextId` |
| 节点执行任务 | `taskId` | 由 `message/send` / `message/stream` 返回；khala 在内存保存 `node -> (taskId, contextId)`，重启恢复或审计需要时写侧车记录（不要写进 `graph.toml` 的每次事件） |
| Agent 引用 | `AgentCard` / infer 智能体端点 | `Agent.model` 不再表示 provider/model；改为卡片 URL、infer 智能体名或技能名；模型选择、密钥、系统提示、工具策略由 infer 负责 |
| 图切片文本 | A2A message 的 text part（可选 data part） | 图切片仍由 khala 生成；角色话术、工具清单、系统提示由 infer 按卡片/智能体配置生成 |
| A2A `metadata` | 图/节点/尝试/角色/能力令牌 | 例如 `khala.graph_id`、`khala.node_id`、`khala.attempt`、`khala.agent_id`、`khala.graph_token`；不要信任模型参数里的身份 |
| 任务状态 | 节点状态 | `submitted/working` → 已 claim 的 `running`；`completed` → `done`；`failed/rejected` → `failed`；`canceled` → `cancelled`；`input_required/auth_required` 建议映射为 `failed` 并在 note 说明需要人工/授权 |
| artifacts | `Node.result` | 取最终文本产物；多产物按约定拼接或只取主文本；证据引用放 result 或 `add_context` 条目 |
| A2A 事件流 | 进度 | 会话内存（`GraphView` 可加临时 progress）或可选运行事件 JSONL；**不要**每个事件推进图 `rev` |
| `tasks/cancel` | 取消 | 见 4.5 |

**会话归属**：infer 持有以 `contextId` 为键的对话状态、工具消息、流式任务；khala 不再使用 `Context<FileStore>`、不再写 `nodes/<node>.jsonl`。khala 持有图状态、方法/经验文档、证据条目与节点结果。若需要审计完整对话，优先让 infer 返回 artifact/日志引用，khala 只保存引用，避免两份对话记录。

### 4.4 khala 作为 A2A 客户端

- **协议版本**：A2A 最新发布 1.0.0（https://a2a-protocol.org/latest/specification/）。任务有 `taskId`/`contextId`，支持 `tasks/cancel`（取消不保证成功），消息/任务/产物可带 `metadata`；任务状态包括 `TASK_STATE_SUBMITTED/WORKING/COMPLETED/FAILED/CANCELED/REJECTED/INPUT_REQUIRED/AUTH_REQUIRED`。
- **Rust 实现选型**：
  - 官方 SDK：`a2a-lf 0.4.3`、`a2a-client-lf 0.3.0`、`a2a-server-lf 0.6.0`，Apache-2.0，仓库 https://github.com/a2aproject/a2a-rs。
  - `rig-a2a 0.47.14`（MIT，https://github.com/pingedbrain/rig-contrib）：把 Rig agent 暴露为 A2A server，也提供 `RemoteAgent::into_tool()`；但依赖 `rig-core ^0.47.1`、`rig-agent ^0.47.1`，而当前工作区是 `rig-core 0.46`、`rig-rmcp 0.46`。直接引入会版本冲突；要么整体升级 rig 到 0.47，要么用官方 `a2a-client-lf` 写薄适配。
  - `a2a-protocol-sdk 0.16.0`（Apache-2.0，https://github.com/tomtom215/a2a-rust）另一实现，可评估；优先官方 SDK。旧 `a2a 0.1.0` 更新停在 2025-04，不建议。
- **khala 客户端职责**：拉取/缓存 infer 的 AgentCard；按 `Agent` 引用选卡片或技能；发 `message/send` 或 `message/stream`；保存 taskId；必要时 `tasks/get` 轮询或订阅流；取消走 `tasks/cancel`；把 A2A 错误转换为节点失败 note。khala 不应引入 `rig-agent` 或模型 provider 依赖。
- **配置调整**：khala 配置新增 `[infer]`（端点/卡片地址、超时、重试边界），保留 `[daemon]`；`[provider]`、`[providers]`、`[agent]` 中模型/温度/系统提示部分迁到 infer；`[mcp]` 外部工具也迁到 infer/toolbox。`Config` 需要拆分或允许不同服务各自读取子集。

### 4.5 取消、失败重试与并发

**取消链**（建议）：

```text
graph cancel / close / delete / 进程 shutdown
  -> khala 找到 node 的 A2A taskId
  -> 调 A2A tasks/cancel
  -> infer 取消对应任务 / 置位该次 Inference 的 Cancel
  -> infer 内 AgentCard 工具取消它派发的子任务（级联）
  -> khala 等可配置超时，仍无结果则 abort 本地派发任务
  -> 节点写回 cancelled（或已有终态则幂等跳过）
```

- 现有 `shutdown` 等 1 秒后 abort 对 A2A 太短；应可配置，并且先发 `tasks/cancel`。A2A 取消是尽力而为，khala 仍需超时、abort、迟到结果丢弃。
- 需要把 `taskId` 持久化或在重启时能定位在飞任务；当前 `recover_interrupted` 只把 `running` 标为 `interrupted`，不知道 infer 侧任务，会留下孤儿任务。建议把 taskId/contextId 放进节点侧车记录或日志，启动扫描时尝试取消。
- 外部 `graph cancel` 目前只改图状态，不停止在飞模型调用；A2A 版本应把外部 cancel 接到任务取消。

**失败与重试**：
- khala 保留节点级重试配置；每次尝试是一个新 A2A 任务、新 `contextId`；累计 usage、保留最后一次失败原因。
- infer 不应再对整节点任务自动重试，避免叠加；infer 只处理单次模型调用/工具调用的内部错误。
- 超时/连不上 infer/A2A 返回错误 → 记为一次尝试失败，仍按 khala 重试次数决定最终 `failed`。

**并发**：
- 每图 `max_parallel_nodes` 保留。
- 全局 `model_slots` 原本限制本地模型并发；迁移后模型并发应在 infer 侧限制。khala 可保留“全局 A2A 请求并发槽”或删除该配置。
- infer 侧的并发上限要配合“自己调用自己”：父任务占着容量等待子任务时，不能把容量耗尽导致死锁。

### 4.6 节点 `graph` 工具如何回接 khala

**主方案：khala 暴露节点作用域 MCP 端点**

1. khala 增加专门的节点工具 MCP 端点（可复用现有 rmcp/Unix 套接字架构），不注册 `graphs`、不注册系统级 `graph` 写操作。
2. khala 在派发 A2A 任务时生成短生命周期能力令牌，绑定 `(graph_id, node_id, attempt, agent_id, role)`，放进 A2A `metadata`；infer 为该任务构造 `graph` DynamicTool 闭包，调用 khala 节点端点时携带令牌。
3. khala 服务端从令牌解析 `Actor`（而不是从模型传入参数或 MCP 客户端默认 `system`）。当前外部 MCP 路径 `call_graph` 直接 `Actor::system()`，绝不能给节点用。
4. 节点工具的 `rev` 省略时自动取当前版本的行为保留；读操作和角色白名单保持现有语义（`NODE_WRITE_OPS`）。
5. 子代理（AgentCard 工具）如果也拿到 graph 工具，应继承同一节点令牌或更小权限；**不能**让其按 `Agent.id` 获得同 Agent 其他节点的写权限。

**备选方案**：infer 通过普通 MCP 客户端连接 khala 的共享 `graph` 工具。问题在于 `DynamicTool` 参数是模型可见的，令牌不能放模型参数；stdio 共享连接也无法每任务换认证头。因此更稳妥的是“每任务包装节点令牌 + 服务端解析”，或在 infer 内按任务建独立 MCP 连接。

**外部工具与 shell**：`[mcp]` 外部工具和 `ShellTool` 当前由 khala 的 `ToolsFactory` 装配。新架构下它们属于 infer/toolbox；khala 删除外部 MCP 启动连接和自跳过逻辑，避免启动时等待外部服务器。

### 4.7 如何避免循环依赖

**编译期（crate）**
- `core` 保持基础库：通用 `Inference`、`Context`、A2A 客户端/卡片工具适配（如果放这里）、配置；不依赖 khala/infer/irish。
- `khala` 不依赖 `infer` crate，不依赖 `rig-agent`/模型 provider；只依赖 A2A 客户端协议类型以及共享配置（不再用 `Inference`/`Context`/`FileStore`/`ToolsFactory`；相关依赖会收缩）。
- `infer` 依赖 `core` 和 A2A server SDK，不依赖 `khala`；它调用 khala 只是作为外部 MCP 服务。
- `irish` 依赖 `core`，通过协议连接 infer/khala/skill，不依赖 khala crate。

**运行期（服务调用环）**
- khala → infer（A2A）；infer → khala（MCP graph 工具）形成运行期环。破环办法是保持现有“图会话单写者 + 消息通道 + `select!` 同时处理请求/结果”：A2A 派发必须 `spawn` 成任务，结果走 `outcome_tx`；会话循环在等待节点结果时仍能处理 infer 发来的 `GraphRequest::Write`。不要阻塞等待网络返回。
- 启动顺序：khala 先绑定 MCP 套接字；infer 连接 khala MCP 可以重试；khala 第一次派发节点时再连接/拉取 infer AgentCard（失败变成节点失败或启动警告）。避免双方启动时同步互等；现有 khala 启动时同步连接 `[mcp]` 应先移除。
- 若 `irish` 同时连接两者，不要以 irish 的连接作为唯一通道；每个服务独立连接，khala/infer 都不假设对方永远在线。

### 4.8 MCP 对外接口的读/写分离调整

当前只有一个 `DaemonHandler`，`graphs`/`graph` 两个工具，读写混在 `graph` 里，外部客户端全部等同 `Actor::system()`。建议按“读端点无写工具，写端点需令牌”拆分：

1. **读 MCP 端点**：只注册查询工具（经验检索 `search`、`get`、方法图 `tree/subgraph/ancestors/descendants`、`node`、`context`、`related`、`stats`、`log`）；不注册任何写操作；`irish` 默认加载这个端点。
2. **写 MCP 端点**（需令牌/授权）：方法图与经验写入/修订（`add_node`/`link`/`add_context`/`lesson`/`publish_method`/`write_experience`/`verify`）与图运行控制/管理（`run/pause/step/accept/finish`、`graphs create/close/delete` 建议单独 admin 工具或管理员令牌）；入站脱敏统计返回调用方；默认本机或私有网络，不提供 HTML。
3. **节点作用域端点**（只给 infer 的节点工具）：只注册节点 `graph` 工具操作（`NODE_WRITE_OPS` 子集 + 读操作）；令牌绑定图/节点/尝试/角色；禁止 `add_agent`、`run/pause/step`、系统 `create/close/delete`。
4. **`khala mcp` 代理**：增加 `--write` 或 `--socket` 参数；默认连接读端点，写客户端显式连接写端点并带令牌。当前只是字节桥接，加端点选择即可复用。
5. **工具命名兼容**：短期可保留 `graphs`/`graph` 名字，只改变各端点注册的操作；长期再引入 `search`/`method`/`experience` 等语义化工具。外部 system 能力应收敛到写/管理端点，节点端点永远不是 system。

### 4.9 补充需求：core 的 AgentCard 即 DynamicTool（含自调用）

这是父线程转来的新增要求，放在 `core` 的推理循环里实现。与 khala 的关系是：节点被交给 infer 后，节点里的模型可以把 A2A 智能体卡片当工具派发子代理，包括自己。

**4.9.1 现成实现与版本事实**

- `rig-a2a 0.47.14` 的 `RemoteAgent::into_tool()` 已经做了“卡片即工具”：工具名取自 AgentCard，参数是 `message` 和可选 `context_id`，返回 JSON（`reply`、`context_id`、`state`、`data`、`files`）及图片；`RemoteAgent` 还提供 `connect`/`card`/`stream`/`send`。符合需求，但依赖 `rig-core ^0.47.1`，与当前工作区 `rig-core 0.46` 不兼容。
- 官方 `a2a-lf`/`a2a-client-lf`（Apache-2.0）提供 A2A v1 类型、客户端（含 AgentCard 协商、传输抽象、任务管理）和服务端框架。若不想升级 rig，可在 `core` 写一个薄 `DynamicTool` 适配器，内部用 `a2a-client-lf` 发消息/流/取消；这是协议适配胶水，不是重造协议。
- `core` 的 `Inference` 自己写循环，与 rig Agent 自带历史的设计冲突，因此不建议用 `rig-a2a` 的 `A2aServer` 包 `rig-agent` 作为 infer 的核心，除非接受两套状态；更一致的做法是 `a2a-server-lf` + `core::Inference`。

**4.9.2 对 khala 节点生命周期的影响**

- 子代理调用发生在 infer 的节点任务内部，khala 图里仍然只有原来的一个节点处于 `running`；子代理不会自动变成图节点。只有子代理显式调用 `graph` 工具才会改变图，`rev` 增加，会话循环需处理并发写和 `rev_conflict`。
- 父节点直到 infer 返回最终 artifact 才写回 `done`；子代理长耗时会让节点运行时间变长，khala 的节点超时/取消必须覆盖整个任务。
- 如果 khala 需要看到子代理产生的证据，应让 infer 把证据/引用放进最终 artifact 或通过节点 `graph` 工具 `add_context` 写入；否则 khala 只保存父节点结果。

**4.9.3 上下文与结果回写**

- 每个子代理调用应有独立的 A2A `taskId`/`contextId`；子代理默认不继承父对话（通过 message 传需要的材料），返回结果作为工具结果写进父 `Inference` 的 `Context`。若同一卡片工具连续调用复用 `context_id`，要明确这是子代理自己的会话，不是父会话。
- khala 仍只保存最终 `Node.result` 与证据引用；父/子代理对话都在 infer。`DynamicTool` 返回值应是模型可读的 JSON 文本，错误应是带错误码的 `ToolExecutionError`。

**4.9.4 取消传播**（原书写作关键缺口；`Inference` 侧后续已实现）

- 现状（基线 `8efb8c3` 时）：`DynamicTool` 执行闭包只拿到参数 `Value`，`Inference` 只在工具调用前后检查取消。现在：`Inference` 等工具时用 `select!` 与取消竞争，取消时 drop 工具 future、返回 `End::Cancelled`，并给未完成调用补“已中断”结果保持调用/结果数量相等；每次执行工具都通过 `ToolContext` 注入可序列化的 `TaskScope` 与运行时 `Cancel` scope（`context.scope::<Cancel>()`），卡片工具可以感知取消。
- 卡片工具侧仍需：捕获本次推理/任务的取消，收到后调用子任务的 A2A `tasks/cancel`；A2A 取消尽力而为，工具应尽快返回“已中断”，同时丢弃迟到结果。
- 级联链：khala 节点取消 → A2A cancel infer 任务 → infer 取消 `Inference` → 卡片工具取消它派发的子任务。khala 侧仍保留超时后 abort + 幂等跳过写回；需要持久化 taskId 以便重启后取消孤儿任务。

**4.9.5 权限、工具白名单与节点级令牌**

- 卡片工具属于工具，应由 infer 的智能体/卡片策略过滤：允许调用哪些卡片、是否包含自己的卡片、是否允许继续 `context_id`；自调用默认关闭（`allow_self=false`），需要时按智能体配置开启，不设最大递归深度/步数/预算硬上限（见 `overview.md` 决策 3、4）。不应把全部卡片默认暴露给每个节点，也不应让“包含自己”成为无条件行为。
- khala 侧 `Agent.tools` 原本按工具名过滤；迁移后工具策略在 infer，khala 只保留图相关的授权（是否允许 graph 工具以及节点令牌权限）。
- **已核实的权限风险**：当前 `Actor::agent` 只带 Agent id；`authorize` 对 `Submit/Fail/Cancel/Claim` 只检查 `Self::bound(actor, &target.agent)`，而 `Submit/Fail` 只要求节点状态为 `running`，`Cancel` 允许 `pending/running/interrupted`。如果子代理/自调用共享同一个 `Agent.id`，并拿到同一个节点 `graph` 工具，它就可以对**父节点或同 Agent 的其他运行中节点**调用 `submit/fail/cancel`。因此 A2A 版本必须把节点令牌升级为 `(graph, node, attempt, agent)` 作用域，并在 khala 权限检查里限制 `Claim/Submit/Fail/Cancel` 只能操作令牌绑定的那个节点；或更严格：节点工具不允许 `submit/fail`（终态只由 khala 执行器写回）。同时建议让节点工具在 `Submit/Fail` 上校验执行器租约，避免外部/子代理抢占。
- 外部 MCP 路径 `Actor::system()` 绝不能用于 infer 的节点工具；读写端点与节点端点必须分开。

**4.9.6 自己调用自己：递归、并发与死锁**

- 【已按新决策更新】`Inference` 不设步数上限（循环是 `loop {}`），不再把它当安全边界回归：现行决策明确不设步数/深度/上下文/token 预算硬上限（见 `overview.md` 决策 3、4），文档注释也已同步；只保留取消与检查点（工具执行期已用 `select!` 响应取消）。原书记录的“必须恢复 `max_steps` 并加 `max_depth`”建议已被新决策取代；自调用默认关闭（`allow_self=false`），需要时按智能体配置开启。
- **容量死锁**：如果 infer 单进程用有限并发槽执行任务，父任务占着槽等待自己派发的子任务，而子任务排不上槽，就会死锁/超时。需要让等待 A2A 工具的任务不占用执行槽、预留子任务槽、或明确返回 `busy`；不靠深度上限防死锁。
- 上下文膨胀：自调用会不断产生新上下文；不设 token/时间硬上限，依靠自调用默认关闭、取消传播与工具调用可中断来收手。
- 环形调用（A→B→A）不靠深度/预算上限，而是靠自调用默认关闭、按智能体显式开启与调用链标识/取消传播防护。

**4.9.7 避免循环依赖**

- 把卡片→`DynamicTool` 的适配放在 `core`，它只依赖 `a2a-client-lf` + rig-core 类型（或升级后的 rig-a2a），不依赖 khala/infer/irish；infer 在自身进程里组装“自己的卡片 + 远程卡片”工具列表，不通过 khala 中转。
- khala 仍只依赖 A2A 客户端类型，不理解 AgentCard 工具；`infer` 不依赖 khala crate，只把 khala 当 MCP 工具服务器。

## 5. 结论与待确认问题

### 5.1 建议方向

1. **职责切分**：khala 保留图状态机、调度、存储、MCP 服务、方法论库与经验检索；把模型配置、工具装配、系统提示、对话上下文、`Inference` 循环、模型并发全部交给 infer。执行器只把 `NodeWorker` 换成 A2A 任务派发器，`NodeOutcome` 与图写回逻辑尽量不变。
2. **语义模型**：把“方法图（可复用模板）”“运行图（一次执行）”“经验（question/answer/evidence/scope/tags/verify）”分开；给方法节点补 `does/returns/check/op/resolve_when` 等契约，给经验补结构化字段与追加式 verify；保留现有 `contexts` 的不可变 SHA-256 去重作为证据层。
3. **存储**：权威层继续 TOML/JSONL + 原子写 + git diff；新增可重建 SQLite/FTS5 派生索引（`rusqlite`，MIT），不作为真源；拒绝 SurrealDB（BSL）、Oxigraph/Kuzu（第二套图模型）作为当前方案。更新 `docs/design/khala-concepts.md:34,51-55` 的表述，明确“不引入 SQLite 作为权威存储”。
4. **A2A 与 MCP**：khala 用官方 `a2a-lf`/`a2a-client-lf` 作为 A2A 客户端，infer 用 `a2a-server-lf` + core `Inference`；`Agent.model` 改为 A2A 智能体/卡片引用；`graph` 工具通过节点作用域 MCP 令牌回接 khala；外部工具/shell 移到 infer/toolbox；外部 MCP 拆成只读库端点、写/管理端点、节点工具端点。
5. **AgentCard 工具**：放在 core（后续已用官方 a2a-client-lf 落地，rig 也已升至 0.47.2）；不设 `Inference` 步数/卡片递归深度/预算硬上限，自调用默认关闭；工具执行期取消监听已实现；仍需 infer 容量防死锁，以及 khala 节点级令牌（修复当前按 Agent id 授权导致子代理可 submit/cancel 父节点的风险）。

### 5.2 待确认问题

1. **khala 是否保留调度器？** 新描述说 khala 是“可查询推理图数据库/方法论库”，请确认图执行（`run/step` 前沿调度）仍在 khala，还是只保留图存储/查询、把调度也交给 infer 或 irish。本报告按“保留 khala 调度器、节点执行交给 infer”设计。
2. **Agent 映射方式**：`Agent` 是引用一个 infer AgentCard、一个 infer 智能体名，还是按角色/技能选卡？`Agent.model` 是否需要保留兼容字段？模型名是否允许在 A2A 请求中作为可选提示传给 infer？
3. **工具策略归属**：外部 MCP 工具、shell、skill、AgentCard 工具全部由 infer 配置吗？khala 是否只保留 `graph` 工具授权？`Agent.tools` 要迁移成 infer 的配置还是删除？
4. **节点 `graph` 工具权限**：是否允许节点（以及它的子代理）调用 `submit/fail/cancel` 写自己的节点？建议终态只由 khala 执行器写回，节点工具只做读、`add_context`、按角色的 planner 操作；如保留写操作，节点级令牌必须精确到 `(graph, node, attempt)`。
5. **上下文/对话留存**：khala 是否还需要保存节点完整对话用于审计/回放？建议 infer 按 `contextId` 保存并返回 artifact/task 引用；khala 只存结果与证据引用，避免两份真源。
6. **用量与计费信息**：A2A 标准没有核实到统一 usage 字段；需要在 `metadata` 里约定 usage JSON（复用 rig `Usage` 结构）还是放弃节点用量统计？这会影响现有 `stats` 的 `usage` 字段。
7. **重试、超时与取消语义**：节点重试是否仍由 khala 控制？infer 是否禁止自动重试整任务？`shutdown` 等待时间、A2A 取消失败/迟到结果的处理、重启后孤儿任务如何取消（taskId 持久化放哪）需要定。
8. **存储方案确认**：是否接受“权威文件 + 派生 SQLite 索引”？如果坚持“任何 SQLite 都不用”，是否接受 `tantivy` + 自写排序/过滤的额外胶水？经验文件用每条目一个 TOML 还是 append-only JSONL（以及 verify 事件如何存）？
9. **经验/方法库的具体字段与检索**：经验是否完全采用 Python khala 的 `question/answer/evidence/scope/tags/confidence/kind/ttl/verify`？方法图是否要引入 `does/returns/check/op/resolve_when` 与 `MethodCapsule` 统计？检索第一版做 FTS + 结构化过滤，是否明确不做 embedding/向量？
10. **AgentCard 自调用策略**：哪些智能体允许把自身 AgentCard 作为工具？现行决策：自调用默认关闭（`allow_self=false`），需要时按智能体配置开启；不设最大递归深度/步数/token/时间硬上限（见 `overview.md` 决策 3、4）。等待子任务时 infer 的并发槽如何分配，能否保证不出现父任务占槽等子任务的死锁？
11. **A2A SDK 选择**：工作区 rig 已升到 0.47.2；最终采用官方 `a2a-lf`/`a2a-client-lf`/`a2a-server-lf`，infer 的服务端用 `a2a-server-lf` + core `Inference`（保持“上下文是唯一状态”）。
12. **传输与部署**：A2A 默认是 HTTP/JSON-RPC（或 REST/gRPC）；本地服务是否只绑定 localhost/Unix？khala 的 MCP 目前只有 Unix 套接字 + stdio，拆分读/写端点是用两个 Unix 套接字还是以后提供 HTTP 路径？

### 5.3 已核实 / 未验证与假设说明

- **已核实**：本仓库代码行为、行号、图/经验当前结构；Python khala 的 schema、检索/排序/脱敏/verify 实现与 MIT 许可；`docs/plan`/`docs/design`/`docs/guide` 的现有决定；crates.io API 上各 crate 的版本、许可证和主要特性；A2A 规范最新版本 1.0.0、任务状态、取消不保证成功、metadata 概念；`rig-a2a` 的 `RemoteAgent::into_tool()` 文档与依赖版本；`a2a-lf` 官方仓库/许可证；旧 the-harness 线程的记录内容。
- **设计建议/推测**：§2.2-2.3 的 Method/Run/Experience 拆分与字段建议；§3.3 的派生索引设计；§4 的所有 A2A 接口、令牌、MCP 读/写端点与取消/重试/并发方案；§4.9 对 AgentCard 自调用的具体隔离/死锁缓解。这些尚未实现，也未做编译或运行验证。
- **未验证**：未运行 `cargo test`/`cargo build`；未验证升级 rig 0.46→0.47 的兼容性；未实际启动 A2A 客户端/服务端；未验证 `rusqlite` bundled SQLite 的 FTS5/trigram 编译选项；未验证 A2A 任务是否在具体 infer 实现中总是返回 taskId；未验证 Python khala 的运行时行为，只读取源码与文档。
