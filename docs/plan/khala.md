# khala 多图计划（草案）

日期 2026-12-15。范围：把老的单图设计改成常驻守护进程。对内跑多张图，对外只开一个 MCP 接口。

实现说明：原 `irisd` 已更名为 `khala`，代码拆为三个 crate：`crates/iris-core`（公用抽象）、`crates/irish`（人机对话）、`crates/khala`（图推理框架，`khala serve` / `khala mcp`）。irish 不启动 khala，由用户在 irish 配置里用 `[[mcp.servers]]` 以 stdio 接入；最终集成留给 the-iris OS 项目。共享经验库概念见 `docs/design/khala-concepts.md`。

## 老设计

老实现是 Python 的 the-harness，已归档，代码不在磁盘。按会话记录复原，语义如下。

- 图是唯一状态。目标、节点、边、上下文、经验、智能体都在一张图里，序列化成一个 TOML。
- 节点是一次任务。边是依赖。任务绑定图内智能体。角色四种：planner、scout、worker、deliverer。system 角色负责结束。
- 上下文条目不可变，同文按哈希去重。写操作先过角色与领取人检查。
- 改图只追加。修订用取代标记，不删除节点。
- 结束有四道门槛：没有在飞节点、有通过的验收、有完成的交付、至少一条经验。
- 模型侧只有一个 `graph` 工具，输入 `op` 加 `args`。读操作不改状态。

这次沿用这些语义。改的是进程模型与接口位置。

## 与今天的三处不同

1. 一张图变成一个进程里的多张图。每张图独立调度、独立落盘、不共享可变状态。
2. 图函数变成 MCP 服务端。客户端可以是 irish，也可以是别的 MCP 客户端。
3. 单一图文档拆成图文档与节点上下文文件。节点上下文独立，继承按边显式取。

## 现成方案

- `ri-agent-graph`（Rust，MIT，0.2.4）：LangGraph 风格，共享 KV 状态，构建期固定图，SQLite 检查点。图不能在运行中改，共享状态与每节点独立上下文冲突。不嵌入。借鉴异步 run、容量上限、每步检查点。
- `task-orchestrator`（MCP 服务，MIT）：服务器强制流程与依赖门槛，但执行由外部智能体完成。不嵌入。借鉴服务器拒绝越级推进、质量门槛、actor 归属。
- `rmcp` 3.12 自带服务端、工具宏、stdio 传输。Cargo 里为服务端开 `server`、`macros`、`transport-io` 特性。
- `rig` 的 `DynModel` 与 `DynamicTool`、本仓库的 `Context` 与 `Inference` 直接复用。

结论：只自研图模型与调度器。其余用现成件。

## 结构

```
MCP 客户端（irish / pi / 其他）
        │ stdio
   khala mcp（薄代理）
        │ Unix 域套接字，同一套 MCP 协议
   khala serve（守护进程）
     ├ 注册表：graph id → 图文档 + 调度任务
     ├ 每图一个调度任务，节点并行跑
     └ 节点：Context<FileStore> + Inference + 工具白名单
```

一个二进制，两种角色。`serve` 持有全局状态。`mcp` 把标准输入输出接到套接字。这样多个客户端看到同一批图，客户端也不需要支持 HTTP。套接字文件权限 0600，只给本用户。

## 数据模型

```
Graph   { id, goal, criteria, status, rev, seq, agents, nodes, edges, contexts, lessons, log }
Agent   { id, role, model, tools }
Node    { id, title, agent, payload, needs, context, status, result, usage, note }
Edge    { from, to, kind }          kind = needs | joins
Context { id, sha, text, owner, kind }
```

- `needs` 决定顺序。`joins` 只并入输入，不阻塞。两种边都必须无环，加边时检查。
- 节点状态：pending、running、done、failed、cancelled、superseded。
- 节点上下文 = 自身条目 + 直接上游结果。显式引用可以取更远的节点。总 token 设上限。
- 写操作带 `rev`。版本不符拒绝。每次写追加日志。
- 结束门槛：图静止，且有通过的验收。system 角色可以越过验收，但要记日志。交付与经验在 v1 设为可选。

继承只取直接上游，是刻意的。全祖先闭包会让上下文随图增长，成本不可预测。

## 执行

每张图一个 tokio 任务，持图文档的锁。循环很短。

1. 算前沿：pending 且 `needs` 全部 done。
2. 取前沿，最多 N 个，起节点任务。全局信号量限制模型并发。
3. 节点任务建独立上下文文件，写系统提示、指令、继承材料，调用 `Inference::run`。
4. 结果、用量、状态一次写回图，落盘。
5. 失败重试 k 次，仍失败标 failed。planner 加修复节点，或客户端取代它。
6. 没有前沿且在飞为空，本轮结束。图停在那里等客户端或 planner。

暂停只停调度。在飞节点自然结束。要立刻停，用 `Inference` 的 `Cancel` 句柄。恢复后重新算前沿。

节点工具是进程内的角色工具，走同一套图操作，但按角色过滤。外部 MCP 客户端等同 system 角色。两条路径不共用权限检查。节点写图走消息通道，不直接持图锁，避免重入。

## MCP 接口

两个工具。参数都是 `op` 加 `args`。

| 工具 | 作用 | 操作 |
|---|---|---|
| `graphs` | 全局掌握 | list、create、get、close、delete |
| `graph` | 单图读写与运行 | get、tree、node、context、ready、log、stats、add_agent、add_node、link、add_context、claim、submit、fail、supersede、revise、lesson、run、pause、step、finish |

- `run` 立刻返回。进度靠 `get`、`stats` 或 `ready`。`step` 跑一轮前沿并等它们结束，供测试与手动推进。订阅推送留到以后。
- `graphs create` 只建图与 goal 节点。计划节点由 planner 加。
- 错误返回文本与错误码，不抛异常。
- 外部客户端可以改任何图。节点智能体只能改自己领取的节点。

## 存储

```
~/.agents/graphs/<id>/graph.toml
~/.agents/graphs/<id>/nodes/<node>.jsonl
~/.agents/graphs/<id>/log.jsonl
```

- 图文档用 TOML，节点上下文与日志用 JSONL。人可读，git 可 diff。
- 原子写：临时文件加 rename。每次状态变更后落盘。
- 启动时扫描目录。`running` 节点标 `interrupted`，附说明。客户端决定重跑还是取代。
- 单图设上限：节点数、条目数、日志长度。超限拒绝写。

## 配置

- 新增 `[providers.<name>]`，字段沿用现有的 `Provider`。agent 的 `model` 写 `provider/model`，不带前缀用默认。
- 新增 `[daemon]`：套接字路径、图目录、最大图数、每图并行节点数、全局模型并发数。
- 现有 `[mcp]` 直接复用，作为节点可用的外部工具。
- 系统外壳默认关闭，按 agent 白名单开。

## 里程碑

1. 图核心：类型、校验、环检测、改图、结束门槛、TOML 往返。纯逻辑，无模型。
2. 执行器：单图、每节点上下文、前沿调度、重试、用量。用 rig 的假模型测。
3. khala：注册表、两个 MCP 工具、run/pause/step、stdio 与套接字。
4. 多图与恢复：并发上限、崩溃恢复、日志与规模限制。
5. 接入：irish 配置里加 khala，跑一张真实的计划图。补文档与示例。

## 待定

1. 保留角色制，还是改用显式节点类型（goal、plan、task、check、deliver）。建议保留角色制，老设计验证过。
2. 继承只取直接上游结果，还是允许整段上游上下文。建议前者，显式引用做例外。
3. 套接字代理够不够，还是直接上 HTTP。建议先套接字，有远程需求再加。
