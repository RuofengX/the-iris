# 当前架构整理：app、infer、khala、skill、boxes（代码现状）

> 本文按当前工作区代码梳理，重点讲桌面单会话 `app` 的真实装配方式、调用链、状态存储与边界；
> 旧 `architecture.md` 偏独立守护进程与 irisOS 部署视角。标注「与 PRD 差异」的条目以代码为准。

## 1. 两套运行形态，同一批库 crate

工作区里的 `infer`、`khala`、`skill`、`boxes` 同时是**库 crate** 和可独立运行的守护进程；`app` 指桌面单会话这一套：

| 名字 | 代码位置 | 产物 / 角色 |
| --- | --- | --- |
| `app`（唯一 Tauri 应用） | `crates/desktop`（包名与二进制 `iris-app`，库 `iris_app`） | **宿主已直接放进 Tauri crate**：`src/` 根下的 `host.rs`、`api.rs`、`agent_mcp.rs` 等负责装配四个内嵌组件、聚合工具、策略审批与 `/api/*`；`desktop.rs` 在后台线程跑 `host::run` 并用 Tauri 窗口加载回环 `base_url`；不使用 Tauri 命令或插件。不再存在 `crates/app-host` 或独立宿主 CLI 二进制 |
| `app` 前端 | `iris-app/`（仓库根下目录，注意与 Rust 包名同名不同物） | React 19 + Vite + Tailwind 4 + shadcn/ui + AI Elements，只调 `/api/*` 的普通网页应用，构建产物打进 Tauri 包 |
| `infer` | `crates/infer` | 二进制 `infer`（`serve`）或作为库内嵌：A2A 推理服务器，独占模型 provider 密钥 |
| `khala` | `crates/khala` | 二进制 `khala` 或内嵌：图推理框架，节点经 A2A 调 `infer` |
| `skill` | `crates/skill` | 二进制 `skill` 或内嵌：技能库（`SKILL.md`）索引与 MCP 服务 |
| `boxes` | `crates/boxes` | 二进制 `boxes` 或内嵌：容器沙箱执行与管理 MCP 服务 |

公共底座 `core`（`crates/core`）提供 `Context`、`Inference` 推理循环、MCP 客户端 `McpServer`/`McpConfig`、A2A 调用助手、`dir_ops` 安全文件、`Cancel` 协作取消。各功能 crate 编译期只依赖 `core`，彼此不直接依赖；组合全部发生在 `app`（`crates/desktop`，编译期依赖四个组件库）与 A2A/MCP 协议（运行期）。

### 两种部署形态对比

| 维度 | 桌面 `app` 嵌入形态（当前 PRD 主线） | 独立进程形态（irisOS / CLI 守护进程） |
| --- | --- | --- |
| 进程模型 | 一个 Tauri 进程（`crates/desktop`，二进制 `iris-app`）；宿主在后台线程自己的 Tokio 运行时里跑，Tauri 主线程管窗口事件循环 | 四个独立守护进程，由 systemd 管理（`iris-infer` 系统单元，`iris-boxes`/`iris-skill`/`iris-khala` 用户单元），另有交互 shell `irish` |
| 传输与地址 | 绑定一个回环随机 TCP 端口（默认 `127.0.0.1:0`，`IRIS_APP__LISTEN` 可覆盖），按路径前缀区分模块 | Unix 域套接字（UDS），按套接字文件区分服务（可选对外 TCP） |
| 鉴权 | 宿主启动时生成只驻内存的随机 Bearer token（`infer`、`host`、`skill`、`khala_read`、`khala_write`、`boxes` 各一枚），不落盘。token 类型按各 crate 原生入口：`infer` 用自己的内存 token + `bearer_matches`；`khala`/`skill` 用 `EndpointToken::from_token`；`boxes` HTTP 用 `HttpToken::Memory`；统一 401 + `WWW-Authenticate: Bearer` | UDS 权限位 + `SO_PEERCRED` uid 校验，或独立 token 文件 |
| 对话入口 | 前端 `POST /api/chat`（SSE），宿主内部再以 A2A 调自己 `/infer` | `irish` 登录 shell 直接作为 A2A 客户端调 `infer`（UDS） |

## 2. 桌面 `app` 单进程端口地图

宿主（`crates/desktop/src/host.rs`）在同一个 axum 服务上合并以下路由：

| 路径前缀 | 挂载内容 | 鉴权 |
| --- | --- | --- |
| `/` | 前端静态文件 `iris-app/dist`（找不到的路径回退 `index.html`） | 无（本机回环信任） |
| `/api/*` | `/api/state`、`/api/provider`、`/api/chat`（SSE）、`/api/chat/cancel`、`/api/approval/{id}`、`/api/session/reset`、`/api/policy/*`、`/api/archive` | 无（本机回环信任） |
| `/api/mcp` | 宿主聚合 MCP（`HostHandler`，暴露给 `infer` 调工具） | Bearer `host_token` |
| `/infer/*` | `infer::InferServer::http_router()`：A2A JSON-RPC `/agents/<id>/jsonrpc`、HTTP+JSON `/agents/<id>/rest`、`/cards`、`/provider` 等 | Bearer `infer_token` |
| `/khala/mcp` | khala 读工具面 MCP | Bearer `khala_read_token` |
| `/khala/write/mcp` | khala 写工具面 MCP | Bearer `khala_write_token` |
| `/skill/mcp` | skill 单一 MCP 端点（内嵌配置为 `ToolSurface::Dangerous`，含读、写、删除全部工具） | Bearer `skill_token` |
| `/boxes/tenants/{tenant}/mcp` | boxes 每租户沙箱工具 MCP（`shell`、`fs_*`） | Bearer `boxes_token` |
| `/boxes/sandboxes*` | boxes 沙箱管理 HTTP 路由（宿主 `sandbox_*` 工具直接调 `boxes_service`，不经此 HTTP） | Bearer `boxes_token` |

## 3. 架构图

```mermaid
flowchart TB
  UI["前端 iris-app/ React SPA（Tauri Webview，也可在浏览器打开）"]
  subgraph HOST["单一 Tauri 应用 app（crates/desktop，同一回环端口）"]
    API["/api/* 与 SSE：会话门面、策略审批、归档、模型配置转发"]
    AMCP["/api/mcp 聚合 MCP（HostHandler）"]
    subgraph BUILTIN["宿主内置工具层"]
      LOCAL["local_* 本机工具（Landlock + dir_ops）"]
      MEM["memory_* 归档读写"]
      SET["settings_* / policy_* 配置与策略集"]
      SBOX["sandbox_* 沙箱生命周期管理"]
    end
    subgraph EMBED["内嵌的四个模块（HTTP 前缀路由）"]
      INF["/infer：infer A2A 服务与卡片注册表"]
      KHA["/khala：khala 读/写 MCP"]
      SKI["/skill：skill MCP（Dangerous 面）"]
      BOX["/boxes：boxes 租户 MCP 与 HTTP 路由"]
    end
    SVC["boxes::service::Service（容器服务实例，路由与管理共用）"]
  end
  MODEL["外部模型 Provider API"]
  ENGINE["容器引擎（Podman/Docker API 或 podman CLI）"]
  BOXFS["沙箱工作目录 boxes/workspaces/<tenant>"]

  UI -->|"HTTP / SSE /api/*"| API
  API -->|"A2A JSON-RPC /streaming 带 iris.mcp=/api/mcp"| INF
  INF -->|"模型调用"| MODEL
  INF -->|"作为 MCP 客户端回调工具"| AMCP
  AMCP --> LOCAL
  AMCP --> MEM
  AMCP --> SET
  AMCP --> SBOX
  AMCP -->|"上游 MCP 转发（每次新建连接）"| SKI
  AMCP -->|"上游 MCP 转发"| KHA
  AMCP -->|"上游 MCP 转发（当前固定 default 租户）"| BOX
  SBOX --> SVC
  BOX --> SVC
  SVC --> ENGINE
  SVC --> BOXFS
  KHA -->|"图节点推理走 A2A（目标为 infer 端点）"| INF
```

## 4. 一轮对话的完整调用链

1. 前端 `POST /api/chat`：宿主建 SSE 通道和 `turn_cancel`（`core::Cancel`），后台执行 `turn::run_turn`。
2. `turn::run_turn` 用 `core::a2a` 客户端请求本进程 `/infer/agents/iris`（携带 `infer_token`、会话 `contextId`，并在 metadata 写入 `iris.mcp = [{ url: "<base>/api/mcp", authorization: "Bearer <host_token>" }]`）。
3. `infer` 的 `InferExecutor`（`crates/infer/src/executor.rs`）接管任务：按「主体 + 卡片 + contextId」加载或创建会话上下文（落 `infer.db`），连接 `iris.mcp` 取出 `rig::DynamicTool` 工具集，调用 `core::Inference` 循环。
4. `core::Inference` 循环：把上下文和工具交给 rig `DynModel` -> 模型回复整块写回上下文 -> 若有工具调用则逐个执行、把工具结果写回上下文 -> 直到模型不再请求工具。上下文是唯一推理状态；不设步数、深度、token 预算、超时硬上限，只做 `Cancel` 协作取消（取消时保证已执行工具调用都有对应结果、半截回复不入栈）。
5. 工具真正执行发生在宿主的 `/api/mcp`（`agent_mcp.rs`）：
   - 先查当前策略集 `allow / ask / off`（共用 `requires_approval` 判定）：`off` 不执行并直接报错；`ask` 且本会话未放行时**只推 `approval-requested`（带 `approval.id`）与 `approval` 事件**，不预先推 `input-available`（避免先亮运行灯膜再跳审批）。阻塞等待 `POST /api/approval/{id}`（`once` / `session` / `deny`），批准后立刻推 `input-available` 再执行；拒绝返回 `output-denied`（errorText `用户拒绝`），前端显示 `已拒绝`。
   - 不需要审批的工具一进来就推 `input-available` 并写入 `session.json`。
   - 执行分发：`local_*` -> `local_tools`（子进程预执行设 Landlock 只读根+可写工作目录与 `/tmp`，文件操作用 `dir_ops` openat2）；`memory_*` -> `memory/`；`settings_*`/`policy_*` -> 宿主 `config.json`（模型 `policy_create` 只能新建策略集，不能改 `active`）；`sandbox_*` -> 直接调内存中的 `boxes_service`；其余上游工具 -> `call_upstream` 按工具所属上游服务器拼 URL 与 token，**每次新建一次 MCP 客户端连接**，调用后取文本内容并关闭连接。
   - 执行结果或错误直接由宿主推 SSE `tool`（`output-available` / `output-error`）给前端，同时把文本结果作为 MCP 结果返回给 `infer`。
6. `infer` 的 A2A 流式事件经 `core::a2a::Emitter` 折叠为 `text` / `reasoning` SSE 发给前端；回合结束后宿主把界面消息与 `contextId` 写入 `session.json` 并推 `done`。
7. 策略集默认有四套（`strict` / `standard` / `relaxed` / `open`），默认激活 `standard`：`local_*` 与 `settings_set` 为 `Ask`，其余未列名工具按 `"*"` 为 `Allow`。因此沙箱 `shell`/`fs_*`、skill 全部工具（含内嵌 Dangerous 面）、khala 写工具在 `standard` 下默认直接放行。

## 5. 各组件内部职责

### infer（推理与模型密钥边界）
- `cards.rs`：卡片注册表（模型、系统提示、卡片自带 `mcp`、默认 `default_mcp`）与 provider 设置。卡片落 `cards.db`（`settings` 表只存模型名等，不存 key）；API key 单独写 `<数据目录>/provider.key`（0600 权限）。提供 `/cards` CRUD 与 `/provider` 读写。
- `executor.rs`：桥接官方 `a2a-server-lf` 与 `core::Inference`。会话按主体隔离（UDS 用 uid，HTTP 用 token 摘要）；同一 `contextId` 同时只允许一个任务；任务归属表拦截跨主体 `GetTask`/`CancelTask`/`SubscribeToTask`；支持 `allow_self` 自调用子任务（新 `contextId`）；把 `iris.mcp`、卡片 `mcp`、`default_mcp` 合并为有效工具（重名报 `DuplicateTool` 失败，不静默取舍）。连接 MCP 失败或 `iris.mcp` 非 HTTP 子进程由上游规则约束（不启动 stdio 子进程）。流结束或发送失败等价取消；上下文在提示接收、每个完成 step、任务结束时写回 SQLite（先给答案后等落库）。
- `server.rs` / `tasks.rs`：JSON-RPC 与 HTTP+JSON 双绑定路由、鉴权中间件（入口剥离客户端伪造主体头）、SQLite 任务存储与持久化归属恢复。
- 内嵌方式：`Config::into_embedded` 注入内存 token（不落 token 文件），宿主直接 `.nest("/infer", server.http_router())`。

### khala（图推理框架，节点经 A2A 调 infer）
- 概念：图是一组带角色的节点与依赖边。`khala` 不持有模型密钥、不直接调模型；节点推理作为 A2A 客户端发给 `infer`（`daemon/a2a.rs`），并读取返回 usage 元数据。
- 三套 MCP 面：读端点（查图库）、写端点（图编辑、运行控制、经验与方法写入）、**每尝试节点作用域端点**（`(graph,node,attempt)` 动态注册，经 UDS 暴露给 `infer` 内的该节点推理，限制节点只能访问自己的作用域工具/输入，`attempts.rs`）。节点作用域端点即使在嵌入模式下也仍走 UDS（`node_socket_dir`）。
- 并发与存储：每图一个会话任务与消息通道串行处理状态变更；三个独立 SQLite 库（图谱 / 经验 / 方法，`store/`），图 id 不可枚举、凭 id 访问。

### skill（技能库与 MCP 面）
- 多根扫描 `SKILL.md`（默认常见代理技能目录，可配置 `roots`），支持 symlink、隐藏目录、嵌套去重；宽松解析 frontmatter。
- SQLite（`skill/index.db`）只存元数据索引，不存 `SKILL.md` 正文；读取时按路径从磁盘读原文。
- 三个工具面 `ToolSurface`：`Read`（4 个只读工具）、`Write`（加建/写工具）、`Dangerous`（再加 `skill_delete`）。独立守护进程可按端点绑定不同面；**桌面 `app` 内嵌时只挂一个 `/skill/mcp` 且直接用 `Dangerous` 面**，读写删全部可用，安全完全交给宿主策略与审批。

### boxes（容器沙箱服务）
- 模型与目录：一个租户一个容器，宿主工作目录（`boxes/workspaces/<tenant>`）持久挂载到容器 `/workspace`；`default` 沙箱在宿主启动时确保创建且不可删除。默认镜像 `debian:12-slim`（`IRIS_APP__SANDBOX_IMAGE` 可改）。
- 后端抽象 `ContainerBackend`：`EngineBackend`（bollard 连容器引擎 API socket）与 `CliBackend`（调 `podman`/`docker` CLI）。宿主启动时按显式环境变量、默认 socket 是否存在依次选择，找不到 socket 时回退 `podman` CLI。启动时执行 `reconcile` 接管已有容器、清理孤儿容器，并起 TTL reaper 定时回收。
- 工具：`mcp.rs` 暴露 `shell`（前台/后台会话、session 名、send/kill/output/list，后台输出有界环形缓冲）与 `fs_*` 系列工具；`service.rs` 负责沙箱创建/列表/删除/关闭。

### app（`crates/desktop`：单一 Tauri 应用 = 宿主 + 集成组件 + 前端）
- `host.rs`：唯一组合根，负责端口、内存 token、四个模块路由合并、上游工具预拉取缓存（`refresh_upstream` 把 skill/khala/boxes 工具定义拉入 `upstream_defs`）与关闭清理。
- `agent_mcp.rs`：对模型暴露聚合 MCP，统一施加 `allow/ask/off` 策略、审批等待、事件推送与上游转发。工具目录去重注意：同名工具重名时 `infer` 侧会报 `DuplicateTool`（内置与上游名字按命名规则分开：`local_*` 本机前缀，裸 `shell`/`fs_*` 沙箱层）。
- `local_tools.rs` / `landlock.rs` / `dir_ops`：本机层在 `<data_dir>/workspace` 下执行，Landlock 限制子进程写权限，`dir_ops` 用 `openat2`/`RESOLVE_BENEATH` 防路径逃逸。`local_shell` 在 Linux 用 Landlock，macOS 用本地 bash/sh，Windows 用 PowerShell；`local_fs_*` 与 `dir_ops` 全平台通用。
- `desktop.rs`（`src/main.rs` 只做入口调用）：后台线程建 Tokio 运行时跑 `host::run`（默认 `127.0.0.1:0`），拿到 `base_url` 后用 Tauri 打开 `WebviewUrl::External`（无 Tauri IPC 命令）；有 X11 显示且未设 `GDK_BACKEND` 时强制 `x11`（规避 WebKitGTK 2.54 Wayland 分数缩放 bug）；所有平台 `decorations(false)`（不开 transparent，避免 WebKitGTK 透明窗白条与视口错位）不使用原生窗框与标题栏：自绘 1px 直角外框线（最大化/全屏时撤掉）、边缘拖拽缩放、右上角窗口按钮；macOS 在自绘顶栏左上角自绘红黄绿窗口灯，不在自绘窗体外再叠原生框。打包配置：Linux AppImage，macOS app/dmg，Windows nsis/msi。

## 6. 状态与文件存储对照

数据根目录默认 `<XDG_DATA_HOME>/iris-app`（`IRIS_APP__LISTEN` 等环境变量可调）：

| 路径 | 归属 | 内容 |
| --- | --- | --- |
| `infer/infer.db` | infer | 模型推理上下文（rig-memory + rig-sqlite），推理的唯一上下文真源，按 `contextId` 续接 |
| `infer/cards.db` 与任务库 | infer | 卡片定义、模型名与 base_url 设置、任务记录与归属 |
| `provider.key`（数据根下） | infer | API key，0600 权限；不进 `config.json` 或 `cards.db` |
| `config.json` | app 宿主 | 宿主设置（`workspace_root`、`archive_threshold`、策略集 `policy.sets` 与 `policy.active`） |
| `session.json` | app 宿主 | 界面展示用的消息流（文本、工具片段、审批状态）与 `contextId`（展示快照，不是推理上下文） |
| `memory/` | app 宿主 | 归档话题 Markdown（`memory_*` 工具读写，手动归档写入） |
| `workspace/` | app 宿主 | `local_*` 本机工具的工作目录 |
| `khala/db/` 等 | khala | 图谱、经验、方法三个 SQLite 库；`node-sockets/` 放节点作用域 UDS |
| `skill/index.db` | skill | 技能元数据索引（正文留在原目录） |
| `boxes/workspaces/` | boxes | 各租户沙箱挂载进容器 `/workspace` 的宿主持久目录 |

## 7. 代码现状与直觉 / PRD 的主要出入

1. ~~沙箱工具路由写死 `default`~~（已修复）：`shell`/`fs_*` 的 schema 已加入可选 `sandbox` 参数（默认 `default`），宿主校验租户名后剥掉该参数再路由到 `/boxes/tenants/<sandbox>/mcp`；非默认沙箱在前端工具条标签显示 `沙箱:<名>`。
2. **skill 在桌面内嵌是单一全功能端点，但默认审批已收紧**：`host.rs` 内嵌挂载一个 `Dangerous` 面的 `/skill/mcp`。`standard` 与 `strict` 默认策略集已把 skill 写/删（4 个）与 khala 全部写工具（26 个）设为 `Ask`（沙箱 `shell`/`fs_*` 与只读工具仍 `Allow`），旧 `config.json` 通过 `version: 2` 迁移只补缺失键、不覆盖用户显式配置。`policy_create` 仍为 `Allow`（只新建待选策略集，不切换 `active`）。
3. **没有自动阈值归档**：`archive_threshold`（默认 80）目前只保存在 `config.json` 并暴露给 `settings_*` 工具，代码里没有任何地方读取它来触发归档。手动 `POST /api/archive` 也只把 `session.json` 中的纯文本消息拼成 Markdown 写入 `memory/`，然后清空 `session.json` 让下一轮换新 `contextId`；旧上下文记录仍保留在 `infer.db`，归档文件不自动进入新上下文（模型需通过 `memory_search`/`memory_read` 主动读取）。
4. **会话有两份持久化**：推理上下文在 `infer.db`，界面消息在 `session.json`。`session.json` 清空或重开会换 `contextId` 与 `infer.db` 的新上下文对齐；两者不是同一份数据。
5. **上游 MCP 每次重连**：`call_upstream` 每次工具调用新建并关闭一次 MCP 连接（审批前闪 `input-available` 的问题已修复）。
6. **任务/回合恢复与生命周期（已加固）**：`infer` 启动时 `fail_interrupted` 在同一事务把旧进程遗留的非终态任务标为 `Failed` 并保留归属；宿主 `local_shell` 改为原生 tokio `.await` + 独立进程组，超时/取消/断流整组 `SIGKILL` 并回收；前端 SSE 通道断开（关页/刷新）时 `state.emit` 自动取消回合并拒绝所有挂起审批；`POST /api/session/reset` 与 `post_archive` 取消并作废当前回合（代次 `turn_epoch` 防旧回合覆写新会话）；审批结论写入 `session.json`；`agent_mcp` 工具失败统一返回 `CallToolResult::error`（`isError: true`）。
7. **界面状态序列化与恢复规则（已固化）**：`session.rs` 的 `ToolState` 已加 `#[serde(rename_all = "kebab-case")]`（含 `OutputDenied` → `"output-denied"`，并兼容读取旧 PascalCase 文件）；页面重载恢复 `session.json` 时前端把未完成工具收为静态「已中断」（不伪造成功、不残留发光）；展开/收起用真正的 Radix `CollapsibleContent`（无高度动画，A→B 切换），相邻工具共用外框拼成连续「拼接账本」，审批在工具单元内以共缝闸口呈现，不再外挂 `Confirmation` 卡片。
8. **安全边界**：`/api/*` 无 token，靠监听回环地址做单机本机信任；`/api/mcp`、`/infer` 与各模块前缀有内存 Bearer token。`infer` 对 `iris.mcp` 不做 URL 白名单（支持任意 HTTP MCP 地址与自定义请求头），这是代码明示的设计边界：持有 `infer_token` 就等于能以 `infer` 身份向可达 HTTP 服务带头发请求。


## 8. 组件契约 PRD（接口与状态机以这些文档为长期约束）

- 总纲与跨组件协议/鉴权/存储/取消契约：`docs/prd/components.md`
- 各组件契约：`docs/prd/infer.md`、`docs/prd/khala.md`、`docs/prd/skill.md`、`docs/prd/boxes.md`
