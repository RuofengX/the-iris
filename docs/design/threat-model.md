# the-iris 威胁模型

本文按「资产 → 信任边界 → 威胁 → 现有缓解 → 残余风险」整理当前代码的安全边界，历史审计编号（S-1..S-19 / C-1..C-18）来自 `docs/audit/current-version.md`（基线 `35dd6ec`），修复状态以当前代码为准。只提炼结论与依据，不誊抄审计报告全文。

## 1. 部署假设

当前按**单主用户 appliance** 设计（`irisos/README.md` §10）：

- 系统服务：`iris-infer.service`（`User=iris-infer`），独占模型密钥。
- 用户级服务（主用户 `iris` 的 `systemd --user`，配合 linger）：`boxes`、`skill`、`khala`。
- 登录壳：`iris` 与 `root` 的 shell 是 `/usr/bin/irish`，`iris-admin`（wheel）是 break-glass bash。
- 本机通道：`/run/iris/sockets`（root:iris-services 3775 setgid+sticky）上各服务的 0660 Unix 域套接字。
- 对外 HTTP 入口默认关闭（`IRIS_INFER__HTTP__LISTEN` 为空）。

## 2. 资产

| 资产 | 位置/形态 | 保护手段（代码依据） |
| --- | --- | --- |
| provider API key | 密文 `/var/lib/iris/credstore/iris-infer-api-key`（root:root 0600，目录 0700）；明文只在 `iris-infer.service` 的 `$CREDENTIALS_DIRECTORY` | systemd `LoadCredentialEncrypted=` + `IRIS_API_KEY_FILE=%d/iris-infer-api-key`（`irisos/systemd/system/iris-infer.service`）；`irisos/tmpfiles/iris.conf`、`irisos/provision.sh:229-233,544-548`；查找顺序 `api_key_file` → `IRIS_API_KEY_FILE` → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `api_key_env`（`irisos/README.md` §6） |
| 对话内容与上下文 | infer 的 `infer.db`（SQLite，rig-memory/rig-sqlite）与任务库 `tasks.db`（SQLite；默认与 `cards_db` 同目录，可由 `IRIS_INFER__TASKS_DB` 指定） | `core::SessionStore::open` 新目录 0700、新库文件 0600（`crates/core/src/store.rs:11-15,60-85`）；卡片库与任务库共用 `open_private`（`crates/infer/src/tasks.rs`，新目录 0700、新库文件 0600）；单元 `StateDirectoryMode=0750` 与 `UMask=0077`；`SanitizingTaskStore` 落盘/读出前清敏感 metadata（`crates/infer/src/executor.rs`） |
| 卡片（智能体定义） | `cards_db`（SQLite） | 只能经对外 HTTP `/cards` 增删改查（Bearer）；本机 UDS 无 CRUD（`crates/infer/src/server.rs` 模块注释、`docs/design/config.md`）。卡片自带的 `mcp`（`McpConfig` 数组）随卡片存 `cards_db`，`GET /cards` 会原样返回（可能包含 `authorization`/`headers`，与 Bearer token 同一主体可见） |
| boxes 租户宿主工作目录 | `IRIS_BOXES__WORKSPACE_ROOT/<tenant>`，挂载进容器 `/workspace` | 工作目录 0700（`crates/boxes/src/service.rs:353-374`）；目录内文件操作走 `core::rooted_fs`（`openat2` + `RESOLVE_BENEATH`），新建目录 0755/文件 0644（`crates/core/src/rooted_fs.rs:1-40,59`）；容器默认只读根、`SELinux` 重标、网络 `none`（`crates/boxes/src/config.rs`、`service.rs:204-235`） |
| khala 图 id与图谱/经验库 | `~/.agents/khala` 三库；读端点 `*.sock`、写端点 `*.write` | 读写套接字都是 0660（`crates/khala/src/main.rs`）；配置 `IRIS_KHALA__WRITE_TOKEN_FILE` 后写端点要求 `Authorization: Bearer <写凭据>`（0600/0400 普通文件、常量时间比较，不写进环境变量值/日志/镜像）；未配置时向前兼容不鉴权并启动警告；图 id 由 `create_graph` 随机生成不可枚举，读端点 `source_runs` 与回放图 id 打码；节点作用域套接字目录 2710、套接字 0660 |
| skill 文件 | `IRIS_SKILL__ROOTS` 下的技能目录与 `SKILL.md` | 根级 symlink 只允许落在已配置根的规范路径集合内（`crates/skill/src/scanner.rs:1-13,82-113`）；技能目录内部 `RESOLVE_BENEATH`；写只限可写根，原子替换与 `expected_digest` 乐观并发（`crates/skill/src/daemon/mcp.rs:300-360`）；`skill_delete` 只在危险的 `.dangerous` 端点 |
| 本机 shell 执行能力 | irish 的临时本机 MCP（可执行命令） | 随机目录/随机套接字名；共享目录 `2710` / 套接字 `0660`，回退 `0700` / `0600`（`crates/irish/src/host_mcp.rs:69-78,102-196`）；路径只经本轮 A2A metadata 传递（`crates/irish/src/chat.rs:242-256`） |
| 对外 HTTP Bearer token | `IRIS_INFER__HTTP__TOKEN_FILE` 指向的文件（默认空，开启 HTTP 时必读） | 值不进配置（只进文件路径）；服务启动时读入内存（`crates/infer/src/server.rs:241-265`）；校验用常量时间比较（`server.rs:409-432`）；主体名用 token 摘要，不把明文带进会话键/错误文本（`server.rs:130-137`） |
| 节点尝试 token | khala `node_socket_dir/<token>.sock` 路径里的随机 token | 作用域从连接 token 解析，不从工具参数取（`crates/khala/src/daemon/attempts.rs:1-23`）；目录 2710 不可列、只能按已知路径穿过（`registry.rs:260`）；尝试结束撤销 token 并删 socket |

## 3. 主体与信任边界

### 3.1 本机主体（UID）

| UID | 身份 | 能做什么 |
| --- | --- | --- |
| root | provisioning、systemd PID 1、credstore 所有者 | 写 `/var/lib/iris/credstore`、解密凭证、写 systemd drop-in |
| `iris` | 主用户，登录壳与用户级服务 `boxes`/`skill`/`khala` | 自己的 `~/.agents`、工作目录、本机 MCP；在 `iris-services` 组内 |
| `iris-infer` | 系统服务 `infer`，唯一持有密钥的进程 | 读密文解出的凭证；连 `/run/iris/sockets/*.sock`（组权限）；向模型网关与**任意可达 HTTP 服务**出网 |
| `iris-admin` | break-glass 管理员（wheel，bash） | 运维退路；不是日常入口 |

- 共享组 `iris-services`：`iris` 与 `iris-infer` 都在组内（`irisos/sysusers/iris.conf`、`provision.sh:213-226`）。
- `/run/iris/sockets` 是 `3775`（setgid + sticky）：组内服务能在这里建自己的套接字；setgid 让新套接字继承组；sticky 阻止同组进程删除/顶替别人的套接字（`irisos/tmpfiles/iris.conf`、`provision.sh:221-226`；审计 S-2 已确认先前“无 sticky”为误报，且 `5775` 丢 setgid 的改动已被 VM 烟测抵回）。
- 套接字权限固定 `0660`（`core::daemon::SocketOptions` 默认值，`crates/core/src/daemon.rs:92-99`；各服务显式传入），不提供 mode/group 配置项（`docs/design/config.md`）。权限作用在 `O_PATH|O_NOFOLLOW` 打开的文件系统条目 FD 上，不按路径二次打开（`daemon.rs:104-135`；审计 S-12）。
- `bind_unix_with` 用父目录 FD 上的排他 flock 互斥（`daemon.rs:205`；审计 C-3）。

### 3.2 infer 入口

- **本机 UDS**（默认开启）：免鉴权，但每个连接的主体由 `SO_PEERCRED` 的 uid 得出（`crates/infer/src/server.rs:110-146`）。中间件把主体写进请求扩展，`dispatch` 先清掉客户端自送的 `PRINCIPAL_HEADER` 再写入可信主体（`server.rs` 模块注释与 `dispatch`），客户端伪造无效（审计 S-14）。会话键 = 主体 + 智能体 + 上下文，按 `%XX` 可逆转义、超长摘要（C-10）；父任务/取消都按主体校验。
- **对外 HTTP**（`IRIS_INFER__HTTP__LISTEN` 非空才开，默认关）：除 `/healthz` 外全部要 `Authorization: Bearer <token>`；token 从 `IRIS_INFER__HTTP__TOKEN_FILE` 读，空或读不到启动失败（`server.rs:241-265`）；只有一个 token，所以只有一个主体 `token:<摘要>`，拿 token 的调用方彼此不隔离。收到 `SendMessage`/`SendStreamingMessage` 且顶层没有 `iris.mcp` 时，自动注入 boxes 的 MCP配置（`server.rs:440-462`）；REST 请求不会被注入。
- **两个 A2A 绑定**：每张卡片同时挂 JSON-RPC（`/agents/<id>/jsonrpc`）与官方 HTTP+JSON/REST（`/agents/<id>/rest`），`supportedInterfaces` 第 0 位 JSONRPC、第 1 位 HTTP+JSON（`crates/infer/src/cards.rs::build_card`；`docs/design/config.md`）。REST 的 `/{tenant}/...` 路径别名只传递 tenant 字段，上游不按租户隔离，隔离仍靠主体。
- **卡片 `mcp`**：`InferAgent.mcp` 是卡片自带的 `McpConfig` 数组，建卡/覆盖/启动装载时由 `iris-infer` 连接并列出工具，追加在全局 `default_mcp` 之后；连接或列工具失败使建卡失败（`/cards` 返回 400，`CardError::Invalid`），不落库也不进内存（`crates/infer/src/cards.rs::build_entry`）。与按请求 `iris.mcp` 一样，它没有 host/形状白名单（入口权限是唯一边界）；`irisos.toml` 路径上的卡片 `mcp` 与 `default_mcp` 共用同一份校验（拒绝字面凭据），运行时经 `/cards` 写入的卡片 `mcp` 仍可带凭据（见 4.3）。

### 3.3 boxes 边界

- URL 路径里的租户 id 只当请求：每个 HTTP 请求先用 `validate_tenant` 校验（首字符 ASCII 字母数字，其余只允许字母/数字/`_`/`-`，拒 `.`/`/`/空白），再用连接套接字的 `SO_PEERCRED` uid 按 `IRIS_BOXES__TENANTS` 判定，拒绝分别 400/403（`crates/boxes/src/daemon.rs:51-54,121-148`、`crates/boxes/src/tenant.rs:56-76`）。
- 默认只允许守护进程自身 uid（即 `iris`）；跨 UID 接入（如 `iris-infer`）必须显式写进 `uids`（`tenant.rs:112-122`）。`uids` 非空时完全按列表校验，空表不是「谁都能进」。
- 每个租户一套 MCP 服务与会话表，会话 id 不跨租户（`daemon.rs:65-118`）；请求体上限固定 4 MiB，Host 白名单 `localhost`/`127.0.0.1`/`::1`（`daemon.rs:63-70`）。
- 快路径也校验管理/租户/规格标签（`crates/boxes/src/service.rs:322-325`；审计 S-15）。

### 3.4 khala 边界

- 控制读端点 `IRIS_KHALA__SOCKET`、写端点是它加 `.write`，两者都 0660（`crates/khala/src/main.rs`）。写端点可配独立写凭据 `IRIS_KHALA__WRITE_TOKEN_FILE`（Bearer，0600/0400 普通文件；缺失/错误 401；文件不可读/权限过宽则启动失败）；**未配置时向前兼容**不鉴权并在启动时打警告（此时"读即写"仍然成立，生产部署应配置）。读端点永远没有写工具。
- 节点作用域端点：在 `node_socket_dir/<token>.sock` 起一个只属于本次尝试的 MCP，只注册 `submit`/`fail`/`cancel`，不接受 graph/node/attempt 参数；旧 token 失效返回 `attempt_invalid`（`attempts.rs:1-23`）。
- 节点目录只在本次新建时在 FD 上 `fchown`/`fchmod`，已有目录只校验不改（`attempts.rs:159-250`；审计 S-6）。

### 3.5 skill 边界

- 多根聚合；根级 symlink 解析后的真实路径必须在已配置根的规范集合内，否则记 `symlink_outside_roots` 后跳过（`scanner.rs:1-13,82-113`；审计 S-5）。
- 技能目录内部用 `RESOLVE_BENEATH` 限定在该技能目录，逃逸记 `symlink_escape`（`scanner.rs:11-13`）。写入/删除拒绝 symlink 技能目录，只能写可写根（`daemon/mcp.rs:300-360`）。

## 4. 已识别风险与缓解

### 4.1 按设计接受（不是漏洞，但是硬边界）

| 项 | 事实 | 依据 |
| --- | --- | --- |
| 能连 infer 入口 ≈ `iris-infer` 身份 | 本机 UDS 免鉴权，所以要在 `iris-services` 组内；能连上就能让 `iris-infer` 向任意可达 HTTP MCP 发请求并带任意头（含 `authorization`）。infer 不设 MCP 白名单或入口形状限制，唯一拒绝 stdio MCP（不启动子进程） | `crates/infer/src/server.rs` 模块注释、`crates/core/src/tool/mcp.rs:1-30`、`docs/design/config.md`（审计 S-13 结论：已写入文档，不修补白名单） |
| khala 未配置写凭据时读即写 | 未设 `IRIS_KHALA__WRITE_TOKEN_FILE` 时写端点不鉴权，读端点 `list_graphs`/`get_graph` 仍列出图 id；`source_runs` 与回放已打码（保留库里原值），但经验文本没有自动屏蔽 | `crates/khala/src/config.rs`、`daemon/ops.rs`、`README.md`（审计 S-7/S-17）；配置写凭据后图 id 不再是写凭据 |
| 单用户 appliance 假设 | 不做多用户区分：共享组内任一进程都能访问四个套接字；对外 HTTP 只有一个 token、不做多租户、不自带 TLS | `irisos/README.md` §10、`crates/infer/src/server.rs:320-345` |
| rootless Podman 不是强隔离 | boxes 共享宿主内核；容器内提权/内核漏洞可影响宿主；`iris-boxes.service` 故意不加 `NoNewPrivileges=`/严格 `ProtectSystem=`（否则 rootless Podman 用不了） | `irisos/systemd/user/iris-boxes.service` 注释、`docs/plan/final-state.md` §6「还差」 |
| irish 本机 shell MCP | 能连上其套接字就等于能执行命令；共享目录下目得靠 `2710` 不可列 + 128 位随机文件名 + 只通过本轮 metadata 传路径；模型有本机执行能力本身就是 `::` 的目的 | `crates/irish/src/host_mcp.rs:69-101`、`docs/guide/irish.md` §5 |

### 4.2 已修（审计编号对应现状）

| 编号 | 现状与代码依据 |
| --- | --- |
| S-1 | 渲染器拒绝 `default_mcp` 的 `authorization`/`headers`，`/etc/irisos/irisos.toml` 0600（`irisos/render-config.py` 校验与 `strip_secrets`，`irisos/provision.sh:544-548`） |
| S-2 | `/run/iris/sockets` 保持 `3775`（setgid+sticky），由静态测试锁定（`irisos/tests/test_deploy_files.py`） |
| S-3 | provision 对已存在共享目录补 `chown root:iris-services`（`provision.sh:221-226`） |
| S-4 | tmpfiles 删除不存在的 `khala-nodes` 行，改由 `ensure_khala_node_socket_dir` 创建（`tmpfiles/iris.conf`、`provision.sh:294-301`） |
| S-5 | 根级 symlink 限制在已配置根规范集合（`skill/src/scanner.rs:82-113`） |
| S-6 | khala 节点目录只在新建时在 FD 上 `fchown`/`fchmod`，只校验不改已有目录（`daemon/attempts.rs:159-250`） |
| S-8 / S-9 | boxes 有界输出与 `fs_read`/`fs_edit` 按 FD 区间读；杀进程组 pid 文件有限重试（审计第二批记录；`boxes/src/fs.rs:247,589,648` 使用 `rooted_fs`） |
| S-10 / S-11 / S-12 | core shell 锁外写、日志目录按 uid 隔离与 `O_NOFOLLOW`；套接字权限用 `O_PATH` FD 作用（`core/src/daemon.rs:104-135`） |
| S-14 | infer 真加主体：UDS `SO_PEERCRED` uid / HTTP token 摘要（`infer/src/server.rs:110-146,373-444`） |
| S-15 | boxes 快路径校验 managed/tenant/spec 标签（`boxes/src/service.rs:322-325`） |
| S-16 | skill 读写分锁、`ToolRouter` 缓存（审计第二批记录，未逐行复核） |
| S-17 | khala 读端点对 `source_runs` 打码（`khala/src/daemon/ops.rs:944-955`） |
| S-18 | `McpConfig` 的 `Debug` 脱敏（未逐行复核）；A2A 自调用判定改用 URL 规范化（未逐行复核） |
| S-19 | `rooted_fs` 新建目录 0755 / 文件 0644，`SessionStore` 目录 0700 / 文件 0600（`core/src/rooted_fs.rs:30-40,59`、`core/src/store.rs:11-15`） |
| C-1..C-18 | 审计第二批逐项修复：核心推理失败/截断语义（C-1/C-2）、`bind_unix_with` flock（C-3）、infer 取消窗口/流断开（C-4）、history 续接（C-8）、先发答案再落库（C-9）、会话键转义（C-10）、boxes 先绑套接字再对账（C-7）、khala 取消未确认/关闭宽限/结束图（C-5/C-6/C-11）、irish `Emitter` 增量与 `contextId` 保留（C-17）、`:：` 回退提示（C-18）；C-12/C-13/C-14 同类修复 |
| C-15 | 取消确认仍为 Drop guard 的尽力而为（无 runtime 时降级为 fire-and-forget），已写入文档；不是硬保证 |

### 4.3 残余风险与未闭合点

| 项 | 描述与依据 | 建议/状态 |
| --- | --- | --- |
| `cards.db` 依赖 `UMask` 兑底（已修） | `Registry::open` 原来只 `create_dir_all` + `Connection::open`（`crates/infer/src/cards.rs`）；现与 `core::SessionStore::open` 一致：新建目录 0700、新建库文件 0600（已存在的不改），并有单测 `卡片库目录与文件权限收紧` | 已修 |
| 任务记录层主体过滤（已修） | `Shared.task_owners` 记 task id 到主体，跟任务记录同寿命（`SanitizingTaskStore` 回收时一起清）；持久化 `SqliteTaskStore` 写任务时连同主体/调用深度落库，启动装载时恢复到 `Shared`（跨重启仍隔离）；每卡片 handler 装 `with_authorizer`（`executor.rs::authorize_task`），跨主体 `GetTask`/`CancelTask`/`SubscribeToTask` 一律 `TASK_NOT_FOUND`（不会先把任务标成已取消）；`ListTasks` 由 `PrincipalScopedHandler` 逐页取回后按主体过滤并重算分页字段（`crates/infer/src/executor.rs`、`cards.rs`、`tasks.rs`） | 已修；集成测试 `跨主体不能读取或取消别人的任务`、`重启后任务记录仍可查且按主体过滤分页` 覆盖。剩余边界：任务入 store 到 `run_task` 登记归属之间有极短窗口（同主体也会拿到 `TASK_NOT_FOUND`，跨主体不泄露存在性）；崩溃在该窗口内留下的未完成任务没有主体，重启后不对任何主体可见 |
| 卡片 `mcp` 凭据 | 卡片 `mcp` 随 `cards_db` 保存并可由 `GET /cards` 读回（同 token 主体可见）；`irisos.toml` 路径上的卡片 `mcp` 与 `default_mcp` 共用同一份校验（拒绝 `authorization`/`headers` 字面凭据、只允许 HTTP）；运行时经 `/cards` 写入的卡片 `mcp` 仍允许带凭据，它们仅存于 0600 的 `cards.db`（新建即 0600，不靠 `UMask` 兑底） | 已接受：运行时卡片可带凭据，保持同等权限（同 token 主体可读回）；如需分隔，待产品决定 |
| 卡片删除/覆盖的库与内存一致性（已修） | `Registry::delete` 原来先 `agents.remove(id)` 再写库，写库失败时会内存已删而库里还在；现改为先 `remove(id)` 落库成功再移内存条目 | 已修 |
| 建卡/覆盖持全局写锁做 MCP 网络 I/O、握手无超时（已修） | `Registry::create`/`update` 原来在 `self.agents.write().await` 之后调 `build_entry`（连卡片 `mcp`、列工具），期间所有 A2A 请求在 `registry.entry()` 的读锁上排队，整个服务停摆；`McpServer::connect` 的 `initialize` 握手也不受 `timeout_secs` 约束。现先锁外构造 `AgentEntry`（锁外先看一眼冲突/不存在，拿写锁后按最新状态重判），锁内只做落库与内存替换；握手用 `tokio::time::timeout` 跟随 `McpConfig::timeout()`（不填或 `0` 仍不限） | 已修；单测 `建卡时连_mcp_不占全局写锁`、`握手跟随配置超时` |
| 改/删卡片的会话互斥与取消登记（已修） | 会话互斥表与取消句柄原来挂在 `InferExecutor` 上，改/删卡片重建执行器会丢：旧任务在跑时同（主体、智能体、contextId）的第二个任务会被放进来并发写同一份会话日志，`CancelTask` 也找不到旧任务。现移入跨卡片共享的 `Shared`（统一用 `Shared::new(store, terminal_task_limit)` 构造），新卡片的执行器仍按主体校验取消并看到旧任务占着的会话 | 已修；单测 `改卡片后会话互斥与取消登记仍然生效`。旧任务记录仍在旧 handler 的任务存储里，新 handler 看不到（`GetTask` 仍 404，已接受） |
| 任务 panic 时归属/谱系滞留（已修） | `task_owners`/`lineage` 靠终态记录回收清理；`run_task` panic 时任务记录停在非终态，登记永不回收。`TaskGuard` 现在持有 `Arc<Shared>`：正常返回（含错误返回）标 `terminal`，析构只清取消句柄；非终态（panic 兑底）时同时清掉本任务的 `task_owners`/`lineage` | 已修；单测 `非终态守卫析构时清理归属与谱系` |
| 外层转发路径二次解码（已修） | `dispatch` 原来用 axum `Path` 已解码的 `rest` 重拼内层 URI，`%2F` 会变成路径分隔符、`%20` 让 URI 解析失败返回 400。现从原始 `uri.path()` 切掉 `/agents/{id}` 前缀，保留原始百分号编码转给内层路由 | 已修；集成测试 `转发时保留路径里的百分号编码` |
| `allow_self` 自调用（已修） | 自调用工具经本机 UDS 回连 infer，连接方 uid 即 `iris-infer` 自身；执行器按「内部调用」放行（可引用任意存在的父任务），子任务继承父任务主体，也能读取/取消这些任务（`crates/infer/src/executor.rs`） | 已修；集成测试 `自调用子任务继承父任务主体` 覆盖。边界：同 uid 的本机客户端都在该信任圈内（与现有「同 uid 即同信」一致） |
| `infer.db` / 已有文件权限不重写 | `SessionStore::open` 只对新建文件收紧（、目录新建时 0700），已有文件/目录不改；若之前被放宽，后续不会自动纠正 | 上机用 `ls -l` 核对；运维责任 |
| boxes 工作目录内的文件默认 0644 | 工作目录自身 0700 挡住同机其他用户遍历，但通过工具创建的目录/文件是 0755/0644（受 umask 再收紧），若目录权限被改宽则内容可读；`fs_edit` 保留原文件 mode（`boxes/src/fs.rs:699`） | 单用户假设下影响有限；多用户场景需重新评估 |
| Task 快照窗口（已核实无泄露） | 上游 `a2a-server-lf 0.6.0` 的 `subscribe_to_task`：活动任务首帧来自 `ExecutionManager.start` 里的 `task.clone()`，而该 task 由 `prepare_task_for_execution` 构造——新建时 `Task.metadata` 为 `None`（只有请求的 message 进 `history`），续接时来自 `SanitizingTaskStore::get`（已清理）；两轮之间订阅的 `load_task` 也读同一包装；流事件由 infer 的 `task_snapshot` 与带清理的状态/产物构造（`crates/infer/src/executor.rs`） | 无泄露；已对照上游源码核实，不依赖 infer 添加 `subscribe` 特判 |
| 真机验证缺口（已缩小） | 真实 Podman 集成测试默认跳过（未设 `IRIS_BOXES_TEST_PODMAN` 直接返回 ok）；已在 bootc 真机（SELinux enforcing、rootless podman、烘进镜像的 `fedora-minimal:42`）里跑通两个真实 Podman 测试，以及 bootc 镜像启动、provision、四服务、UDS/对外 HTTP、卡片 CRUD、irish；仍未验：bootc 升级/回滚、真实模型 key、SSH 交互/scp/sftp、getty 下的登录壳（`irisos/README.md` §11） | 真机验证入口入仓在 `irisos/bootc-verify/`；剩 CI 化与升级/回滚 |
| `iris` 登录壳链路上机未验证（部分） | `/etc/profile.d/60-iris-irish.sh` 靠 `/etc/profile` source；`irish -c` 与 sshd 已在 bootc 真机验证，`getty`、SSH 交互与 scp/sftp 未上机 | 上机验收表见 `irisos/README.md` §8 |
| `iris.mcp` 路径进任务记录 | 请求 metadata 的 `iris.mcp` 不进 `Task.history`/`Task.metadata`（`sanitize_task` 清 `iris.mcp`、`authorization`、`headers`、`secret`、`token`），落盘的 Task 记录同样已清理；本机 socket 路径（仅路径，不是凭据）可能随请求/日志保留 | 落盘记录无凭据；路径本身无凭据价值，套接字权限与随机名是边界 |
| 密码/SSH 初始凭证 | 镜像不包含密码或 SSH 密钥；provision 不设密码，需运维用 `passwd` 或 `--ssh-key-file` | 运维流程，见 `irisos/README.md` §5 |
| 密钥重装/换机不可解密 | `systemd-creds` 默认 TPM2+host key 绑定；无 TPM2 时退化为 `/var/lib/systemd/credential.secret`（root-only）；无自动轮换 | 文档已写；运维风险 |

## 5. 信任边界变化提示

- **开启 `IRIS_INFER__HTTP__LISTEN` 就是对外开放**：它不是为了多租户/外部用户设计的。只有一个 Bearer token、一个主体、不自带 TLS（`infer/src/server.rs:320-345`）。开启时建议只监本机/内网或前置反代做 TLS，并把 token 当唯一门。
- **token 文件不能进仓库或镜像**：token 值不进配置（配置只写文件路径）；不要写入 `IRIS_INFER__HTTP__TOKEN_FILE` 之外的 drop-in、`irisos.toml` 或镜像层（`docs/design/config.md`、`iris-infer.service` 注释）。轮换 = 改 token 文件 + 重启 `iris-infer.service`（无运行时重载）。
- **`IRIS_BOXES__TENANTS` 白名单**：每个写入 `uids` 的 uid 都是跨 UID 访问授权；`irisos/render-config.py` 省略 `[boxes.tenants]` 时会注入默认租户 `{<primary_user>:{"uids":[primary,infer]}}`（与 boxes 原生默认 `{}` 不同），显式写空表才能关掉。
- **新增本机客户端**：任何加入 `iris-services` 组、能连 `/run/iris/sockets/*.sock` 的进程都能连 infer（免鉴权）、能访问 khala 读端点与它列出的图 id（未配写凭据时即等于能写图）。授予该组成员身份前按同等信任处理。
- **khala 写凭据文件**：`IRIS_KHALA__WRITE_TOKEN_FILE` 只放 0600/0400 普通文件的路径；token 不进 `irisos.toml`、drop-in、单元或镜像；`provision.sh` 在缺失时自动生成（主用户 0600，不覆盖、不打印）。轮换 = 替换/删除文件后重跑 provision 并重启 `iris-khala.service`。
- **不要把共享目录改成 0755 或去掉 setgid**：0755 会让 `iris`/`iris-infer` 绑不上；去 setgid 会让新套接字组不对，跨 UID 全部不可用（审计 S-2 曾因此把 3775 误改成 5775 并靠 VM 烟测发现）。
- **节点目录与 irish 专用目录不要改宽权限**：khala 节点目录 `2710`、irish 专用目录 `2710` 是「不可枚举 attempt/会话 token」的设计，`0750` 会变成可枚举（`iris-khala.service` 注释、`host_mcp.rs:69-78`）。
- 运维注意：在会话 libvirt 域里跑本项目相关验证时，注意它不经过 bootc 镜像路径；与本项目安全边界无关，不展开。

## 6. 验证方式

已验证（当前仓库内可重跑）：

- `bash scripts/verify.sh`：六步仓库门禁（`cargo test --workspace --locked`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo fmt --check`、`python3 -m unittest discover -s irisos/tests -v`、`bash -n irisos/provision.sh`、`python3 irisos/render-config.py --config irisos.example.toml --check`）；`nix flake check` 复用同一份离线步骤加 `rustfmt --check`。
- `cargo test -p e2e`：四个跨服务场景（`skill_mcp`/`khala_mcp`/`http_cards`/`irish_shell`，真实 UDS/TCP 服务 + rig 脚本化 mock 模型）；其中 `http_cards` 覆盖真实 TCP 上的卡片 CRUD、鉴权、两个 token 主体会话隔离；`irish_shell` 覆盖 `::` 全链路（infer 经 UDS MCP 调 irish 本机 `shell` 工具）。
- `python3 -m unittest discover -s irisos/tests -v`：48 项（`test_render_config.py` 26 + `test_deploy_files.py` 8 + `test_vm_verify.py` 10 + `test_bootc_verify.py` 4），覆盖渲染器校验、`--strip-secrets`、幂等与残留清理、S-2/S-3/S-4、单元加固、Containerfile digest、验证机脚本静态检查、khala 写凭据不写死进镜像。
- `bash -n irisos/provision.sh`；端到端验证机入口 `irisos/vm-verify/`（纯 qemu：`stage.sh` → `serve.py` → `launch.sh`，报告 `irisos/dist/report.log`）覆盖 provision、四服务、UDS/对外 HTTP A2A、卡片 CRUD 与 `irish -c`/`-p`（此前手工 VM 冒烟结果见 `docs/audit/current-version.md` 第六节）。
- 相关单测覆盖：core 套接字权限/会话库权限、MCP 握手/列工具超时、boxes 租户授权与标签校验、khala 节点作用域与打码、skill 根级 symlink 与写入、irish 本机 MCP 权限与回退提示、infer 主体隔离/脱敏/常量时间比较、卡片 `mcp` 建卡与 400、建卡不占全局写锁、跨卡片版本会话互斥与取消登记、REST `message:send`、转发保留百分号编码。
- 文档依据：`docs/audit/current-version.md`（审计与修复记录）、`docs/plan/final-state.md`（终态与未闭合点）、`docs/guide/infer.md`、`irisos/README.md` §11。

未覆盖（不能声称已验证）：

- 真实 Podman 的 boxes 路径已在 bootc 真机（SELinux enforcing + rootless podman + 烘进镜像的
  `quay.io/fedora/fedora-minimal:42`）里跑通 `真实_podman_的_shell_与文件读写` 与
  `真实_podman_mcp_端到端`（`IRIS_BOXES_TEST_PODMAN=1`）。
- bootc 镜像启动（`irisos/bootc-verify/`）已验；升级/回滚、systemd credentials 在真实
  TPM2/host key 上的行为、真实模型 key、SSH 交互/scp/sftp 与 getty 下的 irish 登录壳未验。
- `CancelUnconfirmed` 端到端路径（irish 交互循环已有自动化测试：普通命令/退出码/空行多行/EOF/Ctrl-C/SIGINT 取消/`:` 与 `::` 路由；交互循环自动化已补）；真实 TTY/PTY 下的行编辑/补全/TUI 渲染未覆盖。
- 上游 `a2a-server-lf` 的 `subscribe` 快照已对照 0.6.0 源码核实不走漏敏感 metadata（见 4.3）。
- 任务记录层主体过滤与 `allow_self` 自调用已补集成测试（见 4.3）；仍有极短登记窗口与同 uid 内部调用信任圈。
- 以不同 UID 连接的 `::` 端到端主体隔离（`crates/e2e/README.md` 已写明要暴露 UDS 主体中间件或可注入 `ModelFactory` 的构造器才能补）。
- `cards.db` 在非 systemd 下的文件权限（新建目录 0700 / 库文件 0600 已修并单测）；

## 7. 与代码/文档不一致处（供修正参考）

1. 已对齐：`docs/plan/final-state.md` 不再写 irish 的 `?` 切换模式；`docs/guide/khala.md`、`crates/skill/README.md`（卡片 `mcp` 现为合法字段）、`docs/guide/infer.md`、`README.md`、`docs/design/architecture.md` 与本文件已按当前代码同步（`docs/guide/khala.md`、`docs/design/config.md`、`docs/guide/irisos.md`、`irisos/**`、`crates/**` 由其他 worker 负责，未改）。
2. 已修：`cards.db` 现在与 `core::SessionStore` 一样显式收紧（新建目录 0700、库文件 0600，见 4.3）。
3. 运行时经 `/cards` 写入的卡片 `mcp` 可带凭据（`irisos.toml` 路径已与 `default_mcp` 一样拒绝字面凭据）；是否把运行时凭据也改为独立性校验或凭证引用（见 4.3，待产品决定）。
4. `docs/design/config.md` 说「共享目录与套接字权限」与 `tmpfiles`/`provision.sh`/代码一致；本文未发现其它不一致。
