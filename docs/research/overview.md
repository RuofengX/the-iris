# 下一里程碑调研总览

日期：2026-12-15。基线：`master 8efb8c3`。调研原文：

| 主题 | 文档 |
| --- | --- |
| 技能库与 MCP 技能服务 | [`skill.md`](skill.md) |
| irisOS：bootc、启动参数与默认 shell | [`irisos.md`](irisos.md) |
| rootless Podman 沙盒 toolbox（已改名 boxes） | [`toolbox.md`](toolbox.md) |
| khala 图谱服务与 A2A 推理解耦 | [`khala.md`](khala.md) |
| A2A 协议、infer 与 AgentCard 工具 | [`infer-a2a.md`](infer-a2a.md) |
| irish 交互壳与接入 | [`irish.md`](irish.md) |
| rig 上下文存储（rig-memory / rig-sqlite） | [`rig-context-storage.md`](rig-context-storage.md) |

## 决策记录（2026-12-15，覆盖下文冲突内容）

> 历史决策记录；其中 irish 引导符等后续实现变化见下「当前实现状态」与当前代码/指南。

1. **rig 升级 0.47**；上下文与会话持久化统一走 `rig-memory` + `rig-sqlite`。`rig-memory` 是存储抽象（`Store` / `AsyncStore`，自带 `MemoryStore` / `DirStore`）；`rig-sqlite` 的 `memory` feature 提供 `SqliteSessionStore`（依赖方向 `rig-sqlite → rig-memory → rig-core`）。`rig-sqlite` 另带 SQLite 向量库（`sqlite-vec`），但不会自动索引会话历史。
2. **各模块独立存储**：每个模块用自己的 SQLite 库（rusqlite / rig-sqlite），不要混库；khala 存储直接使用 rusqlite，不做 TOML 权威 + 派生索引。
3. **不设 `max_steps` 之类的步数上限**；只做工具执行期间响应取消（`select!` / 取消传播 / `CancelTask`）。
4. **AgentCard 自调用默认关闭**；给智能体简明提示引导，不设一刀切的深度/超时/预算限制；需要时按 Agent 配置开启。
5. **khala 图编辑做成 MCP 工具**：创建图时生成带秘密性的唯一图 ID，凭图 ID 开放编辑，不做鉴权；节点/子代理都通过 MCP 工具操作图。**不分阶段做半成品**，按完整目标实现。
6. **skill 做成独立服务器**：直接用 rmcp，自动导入常见 skills 文件夹，底层用 SQLite。
7. **沙盒服务 toolbox 改名 boxes**，避免与推理中的 `core::Toolbox` 重名；infer 的会话环境交给 boxes。
8. **infer 单进程多智能体会话**：一个服务进程里跑多个智能体会话，避免内存浪费；环境交给 boxes。
9. **irish 直接 shell 化**（向 bash 改造），不接受 `分发器/回退 bash` 方案；登录 shell 兼容是 irish 自身需求。集成 infer、boxes 等模块；默认输入当普通命令，行首 `:` 进入沙盒智能体（带 boxes MCP），`::` 在本机直接提问（把当前 shell 当 MCP 工具，风险更高）。早期草案中的 `~`/`!` 前缀与 `?` 模式切换已废弃，以当前 `:`/`::` 两种引导符为准；默认聊天配置一个 infer 的智能体卡片。

## 按决策更新后的结论

- **协议与库**：A2A 用官方 Rust SDK `a2a-lf` 0.4.3 + `a2a-server-lf` 0.6.0 + `a2a-client-lf` 0.3.0（Apache-2.0，v1.0.1 线协议 `1.0`）；rig 升级到 0.47 以复用 `rig-a2a` 的 `RemoteAgent::into_tool()`，服务端仍用 `a2a-server-lf` + 自研 `AgentExecutor` 桥接 `core::Inference`。
- **infer**：单进程多会话；`contextId` = 会话（持久化到 rig-memory + rig-sqlite 或各自模块存储），`taskId` = 一次推理；上下文存储走 rig 的持久化层，不另造文件格式。
- **AgentCard 即 DynamicTool**：放 `core::tool`，一张卡一个工具，参数 `{message, context_id?, task_id?}`；取消要能在工具执行期间生效（`select!` + 取消传播 + 显式 `CancelTask`）。不设步数/深度硬限制，自调用默认关闭、按需配置并以提示引导模型。
- **khala**：图编辑也是 MCP 工具（凭秘密图 ID 开放，不鉴权）；节点推理经 A2A 交给 infer；图谱/经验/方法概念分开；rusqlite 独立存储；不设阶段。
- **skill**：独立 MCP 服务器，直接用 rmcp，自动导入常见 skills 配置目录，底层 SQLite；兼容 SEP-2640 与工具面，支持渐进披露（不列嵌套全部）。
- **boxes**：rootless Podman 沙盒 MCP 服务（原 toolbox），用户服务 + linger + 用户 `podman.socket`，每租户一容器；`bollard` 做 Podman 客户端；shell 走 `podman exec`，fs 限制在工作目录。
- **irisOS**：Fedora bootc 起步；infer 系统服务独占 API key（systemd credentials，绝不放 kernel cmdline）；其余服务按用户/系统需要编排；cmdline 只放非敏感模型配置（`irisos.*`）（后续已取消 cmdline 与配置文件，配置只在各 systemd 单元的 `Environment=`，见 `docs/design/config.md`）；irish 由 getty/sshd 作为登录 shell 调起，且必须自身具备 shell 能力。
- **irish**：bash 风格交互 shell，默认执行普通命令；特殊前缀进 AI；集成 infer/boxes；登录 shell 兼容、历史/补全、TUI suspend/resume、`-c`/非 TTY 语义都作为 irish 自身需求实现。

## 仍待确认

1. **irisOS**：base 选 Fedora bootc 45 / CentOS Stream / AlmaLinux？单用户 appliance 还是多用户？密钥注入与轮换方式（TPM2 / credential secret / 外部）？
2. **boxes 策略**：租户 = 用户/会话/agent？根只读还是可写？默认断网还是受控出网？镜像基础与软件清单？
3. **skill 范围**：自动导入哪些常见目录（是否含 `~/.pi/agent/skills`、`~/.codex/skills/.system`）；可写根是否只 `~/.agents/skills`；大技能与嵌套策略。
4. **A2A 范围**：是否需要兼容 v0.3 客户端？MVP 是否要 REST/gRPC/push notifications？TaskStore 是否跨重启持久化？
5. **鉴权与传输**：本地 loopback HTTP + Bearer 是否可接受；是否需要多用户隔离/TLS/mTLS/OAuth。

## 架构评审后的修订

2026-12-15 对上面的决定做了一轮评审（只读），已采纳：

1. **infer**：`(主体, 智能体, contextId)` 才算会话，键 `主体:智能体:上下文`
   （rig-memory 日志名不允许 `/`）；每个智能体一套 `DefaultRequestHandler`
   + 自己的 TaskStore；同一会话同时只跑一个任务，第二个直接拒；请求
   `metadata` 的 `iris.mcp` 是本次任务专有的 MCP 工具（凭据不进消息与
   Task.history），`iris.parent_task_id` 只用于服务端算深度，不因深度拒。
2. **取消**：`Inference` 等模型流时 `next()` 与 `finish()` 都跟取消竞争，
   模型没输出时也能及时停。
3. **khala**：节点作用域凭据由每次 attempt 生成随机 token + 只给本次尝试的
   socket；请求 metadata 带 `khala.*` 与 `iris.mcp`（节点 MCP 以 `khala
   node-mcp --socket` 接进 infer 节点任务），消息 metadata 只放非敏感谱系。
   图 ID 仍是持有即可写的秘密凭据（用户决定），文档如实写明这是能力凭据。
4. **irish**：shell 语义用 `brush-core` + `brush-builtins`，不再转交 bash；
   主聊天走 A2A 调 infer，不跑本地 Inference、不持 provider key。
5. **cmdline**：`parse_kernel_cmdline` 改为允许列表，URL 类配置拒绝 userinfo、
   query 与 fragment。
6. **boxes / skill / irisOS** 的其余评审项（fs 改用 cap-std/openat2、
   host-executor 与跨 UID 通道、技能写工具分端点等）中，openat2、跨 UID
   通道与技能写端点后续已实现，其余留作后续。

## Kimi k3.1-pro 评审与后续

2026-12-15 又做了一轮只读评审（模型 k3.1-pro），给了 7 项 P0、若干 P1。本轮修了：

- `iris.mcp` 只能引用 `[infer] task_mcp_commands` 白名单里的 stdio 命令
  （HTTP 与其余命令直接拒）；
- 任务执行前先登记取消句柄，早到的 `CancelTask` 不再丢；
- `core::tool::shell` 的会话名限制为 ASCII 字母数字与 `-`/`_`，防日志路径穿越；
- `infer` 加了 `/healthz`；kargs 删掉会被允许列表丢弃的 `api_key_env`；
- `infer` 不再用 `load_or_create` 生成默认配置，免得盖掉 `/etc` 的 `[infer]`。

**未修，待后续**（按严重度）：

1. 任务（不是上下文）的 principal 隔离：每个智能体只有一个共享 TaskStore，
   `ListTasks`/`GetTask`/`CancelTask` 没有主体校验。
2. boxes/skill 的文件操作是检查后再按路径打开，存在 symlink 竞态（应换
   `cap-std`/`openat2`）。
3. irisOS 的身份模型：infer 以 `iris-infer` 系统用户跑且 `ProtectHome=yes`，
   接不上 `iris` 用户的 0600 套接字（本轮 VM 验证里智能体没挂 MCP 工具；后续已实现
   跨 UID 通道与按请求 `iris.mcp`，见 `irisos/README.md` §4.2）。
4. 节点 attempt 撤销后旧调用的在飞写入；attempt 序号重启后重计。
5. 图 ID 同时当写 capability 却在读接口/A2A 元数据里传播；会话键用 `:` 拼接
   有歧义；自调用未传 `iris.parent_task_id`；reasoning 与 response artifact 被
   客户端拼成同一答案。
6. `cargo fmt --check` / `clippy -D warnings` 未过。

## 当前实现状态（后续更新，以 `master 9960fcf` 为准）

- `crates/core`：模型流取消（`Cancel` 直接复用 `tokio_util` 的 `CancellationToken`）、
  工具执行期间响应取消并补中断结果、`TaskScope`；不再有共享配置与内核 cmdline 解析。
- `crates/infer`：A2A 推理服务完成（多智能体路由、TCP bearer 鉴权、本机 UDS 按
  `SO_PEERCRED` uid 认证、会话落库、流式/取消、任务 metadata 的按请求 MCP 与谱系）；
  不设步数/深度/上下文/token 预算硬上限。
- `crates/khala`：SQLite 三库、秘密图 ID、读/写/节点三套 MCP 端点、A2A 节点推理。
- `crates/skill`、`crates/boxes`：已完成；`crates/irish`：brush 交互 shell +
  行首 `:`/`::` A2A 聊天完成。
- `irisos/`：bootc 镜像与 systemd 单元（infer/khala/skill/boxes）；配置在各单元的
  `Environment=`，`provision.sh` 只写 provider API key 密文与带 uid 的 drop-in。
  没有 `irisos/config/config.toml` 或 kargs 配置；`iris` 与 `root` 登录 shell 为
  `/usr/bin/irish`，`iris-admin` 为 `/bin/bash`。

## 下一步（历史计划，供对照）

早期按完整服务实现、不切半成品的计划；多数项已落地，当前状态与部署说明见根
`README.md` 与 [`irisos/README.md`](../../irisos/README.md)。

1. `core`：工具执行期取消、`ToolContext` scope、AgentCard→`DynamicTool`（自调用可选、默认关闭）、上下文存储改走 rig-memory/rig-sqlite；升级 rig 0.47。
2. `infer`：A2A server + 单进程多智能体会话 + 流式/取消 + 鉴权；环境交给 boxes。
3. `skill`：rmcp 服务器，自动导入常见 skills 文件夹，SQLite 存储。
4. `khala`：rusqlite 存储、方法/运行/经验模型、图编辑 MCP 工具（秘密图 ID）、节点经 A2A 交给 infer。
5. `boxes`：rootless Podman MCP 服务（原 toolbox）。
6. `irish`：bash 风格 shell 化、AI 前缀与双引导符、集成 infer/boxes。
7. `irisOS`：bootc 镜像、systemd 单元、默认 shell（不再使用 kargs 配置）。