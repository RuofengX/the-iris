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

已有：审计修复后的 core 114 个单位测试全绿。

还差：

- 跨 crate 重复工具下沉（`normalize_deserialize_error`/`format_value` 在 khala 与
skill 各一份）；`Conversation` 与 `Context` 双表示是否合并的最终取舍。
- 卡片→`DynamicTool` 支持 v0.3 卡片（或文档写清只支持 v1.0）。
- 一个可复用的“假 A2A 服务端/假 MCP 服务端”测试夹具，供 infer/irish/khala 共用。

验收：`cargo test -p core` + 下游四个 crate 全过 + `$ clippy -D warnings`。

### 2. infer（A2A 推理服务）

终态：

- 单进程多智能体，A2A v1.0.1 JSON-RPC + SSE，官方 handler/store；本机 UDS 免鉴权；
`IRIS_INFER__HTTP__LISTEN` 开启的对外 HTTP 入口带 Bearer 鉴权（token 只从文件读）。
- 卡片运行时 CRUD（`/cards`）落 infer 自己的 SQLite `cards_db`，`IRIS_INFER__AGENTS`
只是种子；卡片 = 智能体定义（id/name/description/version/model/system_prompt/
temperature/allow_self/default）+ 卡片派生信息（工具、沙箱租户、模型策略）。
- 对外 HTTP 给没自带 `iris.mcp` 的推理请求注入 boxes 沙箱 MCP（socket + tenant 可配）。
- 会话与任务不隔离的边界写清；取消窗口与流断开等价；续接轮次 `Task.history` 正确；
答案先发再落库；会话键可逆安全；卡片改动即时生效且落盘。

还差（向终态补齐）：

- 每卡片工具策略：卡片自带 `mcp`/技能/图 id/租户字段（不只是全局 `default_mcp`）。
- 持久化 TaskStore（当前 `InMemoryTaskStore` 重启丢任务记录）。
- 主体隔离：UDS 用 `SO_PEERCRED` uid、HTTP 用 token 主体，进会话键与父任务校验。
- REST/gRPC 绑定（官方 `rest_router` 已提供，接线即可）与 push notifications。
- 卡片版本化/导入导出/默认卡片切换 API；模型路由（命名 provider 已支持，可做卡片级回退）。
- 用量观测：终态 metadata 已有 `iris.usage`，补审计日志（不设预算）。
- A2A 联邦：把远端卡片当工具（core 已有 `A2aCardBuilder`）与卡片发现。

验收：UDS 与对外 HTTP 两套入口的 A2A 流式调用、卡片 CRUD 落盘+重启恢复、
boxes 注入端到端真实模型调用、`cargo test -p infer`（含取消/并发/历史/存储失败）。

### 3. irish（交互 shell）

终态：

- 基于 `brush-core`/`brush-builtins` 的 bash 语义 shell（管道、重定向、jobs、`-c`、
脚本、非 TTY、登录 shell）；默认输入当命令，行首 `:` 走沙盒智能体、`::` 走本机
智能体、`?` 切换模式；`~`/`!`/`!!` 等保持 shell 原义。
- AI 聊天经 A2A 到 infer，不持模型密钥；流式增量交给 TUI；取消发 `CancelTask`；
会话上下文续接；`Update` 增量而非每事件全量克隆；`::` 回退私有目录时明确提示跨 UID 不可用。

还差：

- 把当前 shell 暴露成 MCP 已做（`::`），可再把「当前 irish 会话」登记为 infer 卡片的
动态工具。
- `::` 全链路集成测试；交互循环自动化测试；`--local -p` 输出通道干净。
- 作业控制/补全/历史等 bash 细节的兼容性清单与测试。

验收：`cargo test -p irish` + VM 里 `irish -c`、`irish -p`、PTY 交互三步。

### 4. khala（经验/方法论图谱）

终态：

- SQLite 三库（图/经验/方法）；秘密图 id（持有即可写，文档硬约束 + 读端点遮蔽
`source_runs`）；读/写双端点（写端点 `.write`）；节点作用域套接字（`(graph, node,
attempt)` 随机 token，只删自家残留套接字，目录只在新建时 chmod）；节点推理经 A2A
交 infer；图编辑走 MCP 工具；结束图不再卡 `auto`、准备失败不重试、取消未确认落
`failed` 并保留原因、关闭不等远端。

还差：

- 写端点独立权限/凭据（用户已定「套接字权限固定 0660、不做鉴权」，改为文档硬约束
+ 遮蔽方案已落地；若将来要真隔离，需引入独立组或 per-graph 写凭据）。
- 经验的语义检索（FTS5 已有，可接 rig-sqlite 的向量索引）；尝试回放/审计导出；
跨图经验推荐。

验收：`cargo test -p khala`（含 SIGTERM、结束图、取消未确认、节点目录、validate）。

### 5. skill（技能库）

终态：

- 多根聚合（agents/claude/pi/codex），SQLite 索引，读+写+危险三端点，SEP-2640 资源
URI，frontmatter 校验与 `SKILL_MD` 常量，根级 symlink 限制在已配置根集合内，原子写，
读写不再全局串行化，`ToolRouter` 缓存。

还差：

- 技能依赖/版本与安装升级；技能脚本在 boxes 租户容器里执行的通道；向量检索；
跨进程写互斥（README 已声明）。

验收：`cargo test -p skill` + VM 里经 UDS 的 MCP 握手与读写。

### 6. boxes（rootless Podman 沙箱）

终态：

- 每租户一容器 + 宿主持久工作目录；`shell`/`fs_*` 工具；SO_PEERCRED 租户授权；
有界输出（尾部 1 MiB）与 FD 区间读取；原子写；先绑套接字再对账；快路径校验
managed/tenant/spec 标签；`ContainerNotFound` 重试；对账/回收失败可重试；
工具定义与分派全部由 rmcp 宏生成；mock 测试全绿 + 真实 Podman 门控测试。

还差：

- 租户镜像/工具链可配、快照与克隆工作目录、磁盘配额、出网代理与域名白名单、
microVM 隔离选项、租户删除/归档 API、用 Podman 事件流替代轮询。
- 真实 Podman 集成测试进 CI（`IRIS_BOXES_TEST_PODMAN=1`）。

验收：`cargo test -p boxes` + `IRIS_BOXES_TEST_PODMAN=1 cargo test -p boxes --test podman`
+ VM 里四服务 active 与 MCP over UDS 握手。

### 7. irisOS（bootc 镜像与部署）

终态：

- `irisos/Containerfile` 产 bootc 镜像（BASE_IMAGE 固定 digest，构建后不留构建工具）；
四个 systemd 单元带加固（infer 系统服务独占加密凭证、用户单元 ProtectSystem=strict），
sysusers/tmpfiles 不依赖不存在的用户名，共享目录 5775 sticky，`provision.sh` 幂等且
出错不假阳性；`render-config.py` 严格校验租户 id/uid/provider 名/凭据字段；
irish 是默认 shell。

还差：

- 真 bootc qcow2 产出与启动/升级/回滚验证：`bootc-image-builder` 需要 rootful podman
（本机 toolbx 不可用）；可选路线：交互 sudo 跑 rootful podman，或用宿主
`qemu-system-x86_64` 直接引导 bootc qcow2。
- 本机 VM 冒烟脚本入仓（目前 `irisos/dist/vm` 不入库，只在工作树里）；TPM2 密封凭证；
多用户；出厂镜像的自动化冒烟（渲染测试 + 部署静态测试已入仓，可扩成 CI）。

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
方式，不入库）。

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
4. **需要明确的边界**：多租户与鉴权（当前单用户 appliance + 共享组 0660）；infer
   会话主体隔离；khala 图 id 是否拆独立写凭据。

### 顺序（按依赖，不按阶段稀释）

1. 合完当前审计修复 → 全门禁 → commit。
2. 本机 VM 冒烟（irisos-verify 域）：provision、四服务、UDS/HTTP A2A、卡片 CRUD、
boxes 注入、irish。
3. bootc 镜像真机验证（先解决 rootful podman 或 qemu 直导）。
4. 真实 Podman boxes 集成测试。
5. 终态补齐项：infer 持久化 TaskStore/主体隔离/卡片级工具策略、irish 与 khala 的
剩余测试缺口、跨 crate 下沉、CI 化。
