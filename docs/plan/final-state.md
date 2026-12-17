# the-iris 终态目标与直接构建它需要的东西

> 这份文档描述完整终态，不拆成简化版 v1；每节对照当前代码给出「已有 / 还差什么 / 验收方式」。
> 不估工期，只列工程项与前置条件。

## 一、终态一句话

一台带 rootless Podman 沙盒的 Fedora bootc appliance：登录即 `irish`；`:` 在沙盒里问
智能体，`::` 在本机问；所有推理经 A2A 交给独占模型密钥的 `infer`；智能体（卡片）
可运行时创建、改、删、持久化；沙盒、技能、图谱、推理都是同一套本机 UDS 上的标准
服务，外部客户端通过 Bearer 鉴权的对外 HTTP 接入同一套 A2A 路由；没有人为的步数、
回合、上下文窗口或 token 预算上限，只有取消。

## 二、不变量（所有子系统都得满足）

1. **不造轮子**：事件/协议/类型直接用 rig-core 0.47.2、rmcp 3.13、a2a-lf 0.4.3、
a2a-server-lf 0.6.0、a2a-client-lf 0.3.0、bollard 0.22、rustix、axum；自研只限
项目独有的编排，且必须在代码里写清「为什么不复用」。
2. **不设上限**：不引入步数/回合/深度/上下文窗口/token 预算/单任务超时的硬上限；
只做显式取消（`CancelTask`）。
3. **上下文是唯一状态**：推理只读写 `core::Context`，落到 infer 自己的 SQLite（rig-memory
+ rig-sqlite）。
4. **密钥不是配置**：环境变量里只有路径/变量名/凭证名；token/API key 只在文件或
systemd 加密凭证里；渲染器拒绝把字面凭据写进镜像与 drop-in。
5. **配置只从环境变量读**：每个 crate 自己定义并读 `IRIS_<CRATE>__*`；`irisos.toml`
是部署的唯一来源，由 `irisos/render-config.py` 渲染。

## 三、各子系统终态

### 1. core（公用抽象）

终态：

- rig 模型/工具/上下文封装；`Inference` 推理循环支持取消（模型流与工具执行期都响应），
失败/截断语义与文档一致，失败后可重试。
- `safe_fs`：全 `openat2(RESOLVE_BENEATH/NO_SYMLINKS)` + FD 相对 I/O；递归删除用显式栈；
权限语义写清（目录 0755、文件 0644，会话库 0600）。
- MCP 客户端：只接 HTTP（直连或 UDS），工具适配走 `rig-rmcp`，取消发
`notifications/cancelled`，`timeout_secs` 0=不限，`Debug` 脱敏。
- A2A 客户端助手：流式/轮询归一、`Assembly` 合并、取消确认与 Drop 守卫、卡片→
`DynamicTool`、自调用判定按 URL 语义。
- 守护进程脚手架：UDS 绑定带 flock 互斥、权限用 FD 操作、信号处理不会误判。

已有：两批审计修复已落地，core 114 个单位测试全绿。具体包括：失败轮次不再被当已完成
（重试可得结果）、`StopReason::Length` 无工具调用算 `Failed`、并发 `bind_unix_with` 排他 flock、
套接字权限改用文件系统条目 FD、`McpConfig::Debug` 脱敏与自调用按 `url::Url` 语义判断、
`McpError::Spawn` 删除；`ShellTool::send` 错开全局锁、shell 日志目录按 uid 隔离、进程组
杀孙进程、`output` 锁外读、前台超时返 `timeout`；`safe_fs` / `store` 权限语义写清（目录
0755、文件 0644、会话库 0600）；MCP 只接 HTTP（列工具走 `McpConnection::list_tools`，
不继承上游 30 秒默认）、`timeout_secs` 不填或 `0` 不限、响应上限写进模块文档；
`timed_http` 失败写 stderr 不静默吞。

还差：

- 跨 crate 重复工具下沉（`normalize_deserialize_error`/`format_value` 在 khala 与
  skill 各一份）；`Conversation` 与 `Context` 双表示是否合并的最终取舍。
- 卡片→`DynamicTool` 支持 v0.3 卡片（或文档写清只支持 v1.0）。
- 一个可复用的“假 A2A 服务端/假 MCP 服务端”测试夹具，供 infer/irish/khala 共用。

验收：`cargo test -p core` + 下游五个 crate（infer/irish/khala/skill/boxes）全过 +
`cargo clippy --workspace --all-targets -- -D warnings`。

### 2. infer（A2A 推理服务）

终态：

- 单进程多智能体，A2A v1.0.1 JSON-RPC + SSE，官方 handler/store；本机 UDS 免鉴权；
`IRIS_INFER__HTTP__LISTEN` 开启的对外 HTTP 入口带 Bearer 鉴权（token 只从文件读）。
- 卡片运行时 CRUD（`/cards`）落 infer 自己的 SQLite `cards_db`，`IRIS_INFER__AGENTS`
只是种子；卡片 = 智能体定义（`InferAgent`：id/name/description/version/model/
system_prompt/temperature/allow_self/default）+ 卡片派生信息（工具、沙箱租户、模型策略）。
- 对外 HTTP 给没自带 `iris.mcp` 的推理请求注入 boxes 沙箱 MCP（socket + tenant 可配）。
- 会话与任务按「主体 + 智能体 + 上下文」隔离：UDS 主体是连接方 `SO_PEERCRED` uid，
对外 HTTP 主体是 Bearer token 的摘要；不同主体拿不到对方的会话/任务、也取消不了对方的
任务；客户端伪造主体头无效。取消窗口与流断开等价；续接轮次 `Task.history` 正确；
答案先发再落库（落库失败只告警）；会话键对三段可逆转义（过长用摘要）；凭据与按请求 MCP
配置不进 `Task.history`/`Task.metadata`/日志；卡片改动即时生效且落盘。

已有：上述能力当前均已实现并有测试（对外 HTTP 的 `/cards` 增删改查与持久、401/
Bearer、boxes 注入、主体隔离、会话键转义、先发答案再落库、取消窗口、续接 history、
存储失败降级、按请求 MCP 成功路径）。

还差（向终态补齐）：

- 每卡片工具策略：卡片自带 `mcp`/技能/图 id/租户字段（当前 `InferAgent` 没有 `mcp`
  字段，工具只有全局 `default_mcp` 与请求 metadata 的 `iris.mcp`）。
- 持久化 TaskStore（当前 `InMemoryTaskStore` 重启丢任务记录；`cards_db` 与 `infer.db`
  的会话上下文不受影响）。
- REST/gRPC 绑定（官方 `rest_router` 已提供，接线即可）与 push notifications。
- 卡片版本化/导入导出/专用默认卡片切换 API（当前只能 PUT 卡片改 `default`）。
- 用量观测：终态 metadata 与终态答案 artifact 已带 `iris.usage`，补审计日志（不设预算）。
- A2A 联邦：把远端卡片当工具（core 已有 `A2aCardBuilder`）与卡片发现。

验收：UDS 与对外 HTTP 两套入口的 A2A 流式调用、卡片 CRUD 落盘+重启恢复、
boxes 注入端到端真实模型调用、`cargo test -p infer`（含取消/并发/历史/存储失败）。

### 3. irish（交互 shell）

终态：

- 基于 `brush-core`/`brush-builtins` 的 bash 语义 shell（管道、重定向、`-c`、
脚本、非 TTY、登录 shell）；默认输入当命令，只有行首冒号进 AI（`:` 走沙盒智能体带
boxes MCP、`::` 走本机智能体带当前 shell 作为 MCP，半角/全角任意组合）；其余行原样
交给 shell。
- AI 聊天经 A2A 到 infer，不持模型密钥；流式增量交给 TUI；取消发 `CancelTask`；
会话上下文续接；`Update` 增量而非每事件全量克隆；`::` 回退私有目录时明确提示跨 UID 不可用。

已有：上述 shell 语义与 `-c`/`-p`/脚本/非 TTY/登录壳/退出码都有 CLI 自动化测试；
`Update` 增量、`contextId` 不被空值回写、渲染失败后继续排空事件、`::` 回退提示均已
落地；`::` 懒启动的本机 MCP 在共享目录下用 `2710` 专用子目录 + `0660` 套接字。

还差：

- 把「当前 irish 会话」登记为 infer 卡片的动态工具（当前只是把 shell 当本机 MCP 经
  请求 metadata 提供）。
- `::` 全链路集成测试；交互循环自动化测试；`--local -p` 输出通道干净（待确认）。
- 作业控制/补全/历史等 bash 细节的兼容性清单与测试。

验收：`cargo test -p irish` + VM 里 `irish -c`、`irish -p`、PTY 交互三步。

### 4. khala（经验/方法论图谱）

终态：

- SQLite 三库（图/经验/方法）；秘密图 id（持有即可写，文档硬约束 + 读端点遮蔽
`source_runs`，经验文本不自动屏蔽）；读/写双端点（写端点 `.write`）；节点作用域套接字
（`(graph, node, attempt)` 随机 token，只删自家残留套接字，目录只在新建时在 FD 上
fchmod/fchown）；节点推理经 A2A 交 infer；图编辑走 MCP 工具；结束图不再卡 `auto`、
准备失败不重试、取消未确认落 `failed` 并保留原因、关闭不等远端。

已有：上述能力均已实现并有测试（finish/accept/delete/revise、SIGTERM 退出、取消未确认、
重试语义、`cleanup_stale_node_sockets`、validate 与级联清理）；`get_method` 对
`source_runs` 打码（库里保原值）。

还差：

- 写端点独立权限/凭据（用户已定「套接字权限固定 0660、不做鉴权」，改为文档硬约束+
遮蔽；若将来要真隔离，需引入独立组或 per-graph 写凭据）。
- 经验的语义检索（FTS5 已有，可接 rig-sqlite 的向量索引）；尝试回放/审计导出；
跨图经验推荐。

验收：`cargo test -p khala`（含 SIGTERM、结束图、取消未确认、节点目录、validate）。

### 5. skill（技能库）

终态：

- 多根聚合（agents/claude/pi/codex），SQLite 索引，读+写+危险三端点（写端点
`.write`，危险端点 `.dangerous` 且需 `IRIS_SKILL__DANGEROUS=true`），SEP-2640 资源
URI，frontmatter 校验与 `SKILL_MD` 常量，根级 symlink 限制在所有已配置根的 canonical
集合内，原子写，读写不再全局串行化，`ToolRouter` 缓存。

已有：上述能力均已实现；单元/集成/CLI 冒烟测试覆盖工具面裁剪、根级 symlink 越界、
写工具遇 symlink、级联删除、真实启动 `skill serve` 的 UDS 握手与退出清理。

还差：

- 技能依赖/版本与安装升级；技能脚本在 boxes 租户容器里执行的通道；向量检索；
跨进程写互斥（README 已声明）。

验收：`cargo test -p skill` + VM 里经 UDS 的 MCP 握手与读写。

### 6. boxes（rootless Podman 沙箱）

终态：

- 每租户一容器 + 宿主持久工作目录；`shell`/`fs_*` 工具；SO_PEERCRED 租户授权（每个
请求校路径租户与对端 uid）；有界输出（尾部 1 MiB）与 FD 区间读取；原子写；先绑套接字
再对账；快路径校验 managed/tenant/spec 标签；`ContainerNotFound` 重试；对账/回收失败
可重试；工具定义与分派全部由 rmcp 宏生成；请求体上限 4 MiB；mock 测试全绿 + 真实
Podman 门控测试。

已有：上述能力均已落地，默认 `cargo test -p boxes` 的 mock + 真实 UDS 测试通过；
README 与实现对齐（容器规格、生命周期、工具面、安全默认）。

还差：

- 租户镜像/工具链可配、快照与克隆工作目录、磁盘配额、出网代理与域名白名单、
microVM 隔离选项、租户删除/归档 API、用 Podman 事件流替代轮询。
- 真实 Podman 集成测试进 CI（`IRIS_BOXES_TEST_PODMAN=1`）；本轮 VM 里尚未跑。

验收：`cargo test -p boxes` + `IRIS_BOXES_TEST_PODMAN=1 cargo test -p boxes --test podman`
+ VM 里四服务 active 与 MCP over UDS 握手。

### 7. irisOS（bootc 镜像与部署）

终态：

- `irisos/Containerfile` 产 bootc 镜像（BASE_IMAGE 固定 digest 且构建期拒绝非
`@sha256:` 形式，patchelf 在同一 RUN 内临时安装后移除）；四个 systemd 单元带加固
（`iris-infer` 系统服务独占加密凭证并加 `ProtectSystem=strict`/`UMask=0077`/
`SystemCallFilter` 等，`iris-skill`/`iris-khala` 用户单元 `ProtectSystem=strict`，
`iris-boxes` 因 rootless Podman 需要不套严加固）；sysusers/tmpfiles 不依赖不存在的
用户名，`/run/iris/sockets` 为 `3775`（setgid+sticky）；`provision.sh` 幂等且出错不假阳性
（含补 `chown root:iris-services` 与创建节点作用域套接字目录）；`render-config.py` 严格
校验租户 id/uid/provider 名/凭据字段/`InferAgent` 字段；主用户与 root 的登录 shell 设为
irish（break-glass 保留 bash）。

已有：上述均已在当前工作树；`python3 -m unittest discover -s irisos/tests` 27 项通过；
本机纯 qemu VM 冒烟已跑通（provision 返回 0、四个服务 active、UDS/对外 HTTP A2A、
卡片 CRUD + 重启持久、boxes 跨 UID 注入、irish `-c`/`-p` 到模型层；模型调用因占位符
key 在提供方鉴权处失败，非代码问题），详见 [`docs/audit/current-version.md`](../audit/current-version.md)
第六节。

还差：

- 真 bootc qcow2 产出与启动/升级/回滚验证：`bootc-image-builder` 需要 rootful podman
（本机 toolbx 不可用）；可选路线：交互 sudo 跑 rootful podman，或继续用宿主
`qemu-system-x86_64` 直接引导 bootc qcow2。
- TPM2 密封凭证；多用户；出厂镜像的自动化冒烟（渲染测试 + 部署静态测试已入仓，可扩
成 CI）；仓库新增的一键验证入口（若已加入当前工作树，文件名以仓库为准，未入仓时按
上面的命令逐条跑）。

验收：`python3 -m unittest discover -s irisos/tests`（当前 27 项）+ `bash -n
irisos/provision.sh` + `render-config.py --check` + 本机 libvirtd VM 跑通
`provision.sh` 返回 0、四服务 active、A2A/对外 HTTP/卡片 CRUD/irish 全绿。

## 四、直接构建这套终态需要什么

### 依赖与工具（已在本机可用）

- 容器：rootless podman + `podman.socket`（boxes 用）；`bootc`/`rpm-ostree`（镜像）；
- 虚拟化：libvirt session 侧 `virtqemud`（已 active）、`qemu:///session`、`/dev/kvm`
（666 可读写）、`virsh`/`qemu-img`/`genisoimage`（宿主 /usr/bin）、Fedora Cloud 45
qcow2（`~/.local/share/libvirt/images/irisos-cloud-45.qcow2`）；
- 构建：nix devShell（rustc 1.99.1、cargo、clippy、fmt、python3）；真实 API key（文件
方式，不入库）——本机 VM 冒烟用的是占位符 key，真实模型调用仍需真 key。

### 缺口（要打通终态需先解决）

1. **rootful podman / bootc-image-builder**：本机 `sudo` 需密码；否则改走 qemu 直接
引导。
2. **真实 Podman 集成测试**：需要宿主用户态 `podman.socket` 与预载镜像
（`docker.io/library/debian:12-slim`）。
3. **上游缺口**（需要 issue 或本地薄封装，不能重造）：
   - `rig-rmcp` 的 `McpTool` 没有 drop-cancel（core 已绕开）；
   - `rig-a2a` 的 `Reply` 无 `task_id`、无公开取消（core 自研薄层）；
   - `cap-std` 不能表达本项目的 fs 策略（core 自研 `safe_fs`）；
   - a2a-server-lf 的 `subscribe` 快照可能带未清理 metadata（需要上游清理或 infer
   在入口先发一版清理快照）。
4. **需要明确的边界**：多租户与鉴权（当前单用户 appliance + 共享组 0660、套接字
   权限是唯一边界）；khala 图 id 是否拆独立写凭据（当前按设计只做文档硬约束）。
   infer 的主体隔离（UDS uid / HTTP token 摘要）已实现，不再待定。

### 顺序（按依赖，不按阶段稀释）

1. 审计两批修复已完成并落在当前工作树（未声明推送/合并状态，以仓库为准）→ 全门禁。
2. 本机 VM 冒烟（纯 qemu）：provision、四服务、UDS/HTTP A2A、卡片 CRUD、boxes 注入、
irish —— **已跑通**，结果见 [`docs/audit/current-version.md`](../audit/current-version.md)
   六；剩余的模型调用验证需要真实 API key。
3. bootc 镜像真机验证（先解决 rootful podman 或 qemu 直导）。
4. 真实 Podman boxes 集成测试。
5. 终态补齐项：infer 持久化 TaskStore/卡片级工具策略、irish 与 khala 的剩余测试缺口、
irish `::` 全链路测试、跨 crate 下沉、CI 化。
