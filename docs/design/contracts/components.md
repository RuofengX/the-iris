# components 组件协作契约参考

> 性质：技术与接口契约参考（非 PRD）。产品需求、行为规则与验收标准以 `docs/prd/components.md` 为准；本文件承接原 PRD 中的接口、配置、协议与实现约束细节，供设计与实现参考。与代码现状冲突处以代码及最新审计为准。

来源：由原 `docs/prd/components.md`（组件契约总纲）的接口/协议/实现章节迁移而来；产品级职责、协作原则与验收场景保留在 `docs/prd/components.md`。

## 1. 组件分层与组合关系（代码对应）

- `core`（`crates/core`）：公共底座，提供 `Inference` 推理循环、`Context`/`SessionStore`、MCP 客户端 `McpConfig`/`McpServer`、A2A 客户端与折叠器、协议常量、`dir_ops`、`Cancel`（即 `tokio_util::sync::CancellationToken` 的别名）。各功能组件编译期只依赖 `core`，互不直接依赖。
- `infer`（`crates/infer`）：A2A 推理服务与模型密钥边界。独占 provider 密钥，持有推理上下文；不内置 shell/文件等业务工具（业务工具走 MCP）；提供原生 A2A 编排工具 `delegate` 与 `agent_list`（由 `allow_delegate` 控制）。
- `khala`（`crates/khala`）：图推理框架。不持有模型密钥，通过 A2A 客户端把节点推理交给 `infer`。
- `skill`（`crates/skill`）：`SKILL.md` 技能库索引与 MCP 服务。
- `boxes`（`crates/boxes`）：容器沙箱执行与沙箱内 `shell`/`fs_*` 工具服务。
- `app`（`crates/desktop`，唯一 Tauri 应用，包名与二进制 `iris-app`，库 `iris_app`）：把宿主直接内嵌在 Tauri crate 中，与四个组件库和前端同处一个进程；另内置主机浏览器管理模块（拉起主机原生 Chrome + CDP + 浏览器 MCP，不进沙箱，见 `browser.md`）。

## 2. 协议分工契约

| 场景 | 协议 | 说明 |
| --- | --- | --- |
| 发起/续接一轮模型推理（`app`→本地 `infer`、khala 节点→`infer`、`app`→已配对对端 `infer`、`delegate`→本地或远端卡） | **A2A**（`a2a-lf` / `a2a-client-lf` / `a2a-server-lf`，JSON-RPC 或 HTTP+JSON） | 用 A2A 标准 `contextId`（及 `taskId`）标识会话/任务；扩展参数放 `metadata` 的约定键（`iris.*`、`khala.*`）。远端跨实例调用走对端 HTTPS 监听器，不走本地 `/api/chat` |
| 调用工具（模型→宿主作用域聚合 MCP、`infer`→MCP、宿主→上游 MCP、khala 节点→节点 MCP） | **MCP Streamable HTTP**（`rmcp`） | 工具定义来自 `rmcp` 类型并转为 rig `DynamicTool`；只接 HTTP MCP（可经 UDS socket 转发），不支持 stdio 子进程。宿主内部 MCP 按会话/调用来源携带作用域凭据 |
| 局域网发现、配对与引荐 | **mDNS / DNS-SD** + 对端 HTTPS 上的配对 API + **SPAKE2（PAKE）**（开关打开时走 X25519 + Ed25519 签名的免 PIN 握手）+ 已配对对端引荐（`GET /peers/referrals`） | 本机「免配对码直连」开关默认关闭，只影响新配对准入；引荐导入与一键批量连接永不绕过目标自身的 PIN 开关（见 `peer.md`） |
| 沙箱生命周期管理（`sandbox_*`） | **宿主本地工具 + 进程内 `boxes::service::Service`** | `sandbox_list` / `sandbox_create` / `sandbox_info` / `sandbox_delete` 是宿主聚合层工具，**不是** boxes MCP 工具 |
| 主机浏览器自动化（`browser_*`） | **MCP Streamable HTTP（`/api/browser/mcp`）**，由宿主转成 **CDP** 控制主机原生 Chrome | 浏览器与 USB/证书/摄像头都在**主机 OS**运行，不进 boxes 沙箱；经 `iris.mcp` 的 `McpConfig` 下发给 infer（见 `docs/prd/browser.md`） |

## 3. 统一智能体引用（`agent_ref`）契约

本机卡片、子代理卡片与已配对对端卡片归一进同一个抽象寻址空间，规范字符串 `agent_ref` 只有两种形式：

- `local:<card_id>`：当前执行调用的 infer 实例中 `Registry` 的本地卡片 `<card_id>`。
- `peer:<peer_id>/<card_id>`：已配对设备 `<peer_id>` 上共享给本机的卡片 `<card_id>`；`<peer_id>` 为 32 位小写 hex（设备 Ed25519 公钥 SHA-256 的前 16 字节）。

规则：

1. `local:` 与 `peer:` **相对于执行解析的那台机器**：在 A 上 `local:writer` 是 A 的卡；A `delegate` 到 B 后 B 再执行 `local:writer` 指的是 **B** 的卡。A 的模型要调 B 的卡必须用 `peer:<B 的 peer_id>/writer`。
2. 输入参数（如 `delegate.target`、新建会话的 `agent_ref`）允许裸 `<card_id>` 作为 `local:<card_id>` 的简写；持久化、API 返回与工具输出一律写规范 `agent_ref`。
3. 同一个 `agent_ref` 在三种场景复用：聊天窗口的会话目标、`agent_list` / `delegate` 的目标、对端 ACL 判断的目标（对端目标 ACL 仍只看本地卡 id，远端不直接拿本机 `agent_ref` 字符串当权限凭据）。

## 4. 元数据与身份契约（跨组件统一口径）

1. **会话标识走 A2A `message.contextId`**。不存在 `iris.contextId` metadata 键；任何组件不得把会话 id 写到虚构的 `iris.contextId` 里。
2. **已固化的 A2A metadata 键**（常量定义在 `crates/core/src/protocol.rs`，新增键落地时同步加常量）：
   - `iris.mcp`（`META_MCP`）：值为 **`Vec<McpConfig>` JSON 数组**（不接受 `{servers:[...]}` 包装或单对象）。
   - `iris.system_instructions`（`META_SYSTEM_INSTRUCTIONS`，目标新增）：非纯空白 UTF-8 字符串，字节长度 ≤ 65,536（64KB）。仅内部可信 `external_router`（Bearer 为本机内存 `infer_token`）保留透传；用于宿主按请求注入临时附加系统指令（如 A2UI 响应式的 Express 提示词片段）。`core::Inference` 只在每次请求的临时 `messages` 列表中插入（不写 `self.context`，故不进 `infer.db` 持久化历史与折叠账本），下一轮未带即失效。门控入站一律剥除；`delegate` 子任务与跨机出站一律不携带。
   - `iris.parent_task_id`（`META_PARENT_TASK_ID`）：父任务 id 字符串（子任务谱系，校验归属主体）。**只在同一个 infer 实例内有效**：本机内部 UDS `delegate` 会写入它；跨机器 A2A 调用（包括对端端口入站和 `delegate` 到 `peer:...` 出站）**一律不携带**该键，对端入口也必须剥掉外部传来的该键。
   - `iris.trace_id`（`META_TRACE_ID`，目标新增）：跨机/跨代理调用链追踪 id，推荐 16 字节随机 hex（32 位小写 hex），最长 64 字符且只允许 ASCII 字母数字与 `-`。**只做日志、审计与界面链路关联，不参与鉴权、任务归属或父任务存在性校验**；本地与远端 `delegate` 均透传（没有则由服务端生成），对端网关只放行格式合法的该值。
   - `iris.usage`（`META_USAGE`）：模型用量 JSON，由 `infer` 在终态 status/artifact metadata 写出，khala 读取；对端门控删除入站同名键防伪造。
   - `iris.tool_event`（目标新增，只写在 A2A `StatusUpdate` 事件的顶层 `metadata` 里，不进模型消息上下文）：JSON 对象 `{id, name, state: "input-available"|"output-available"|"output-error", input?, output?, errorText?}`，用于 infer 原生工具（`delegate`、`agent_list` 等）向宿主界面报告工具卡生命周期（契约见 `infer.md` 4.4）。
   - `khala.node_id` / `khala.attempt` / `khala.agent_id` / `khala.role` / `khala.node_mcp` / `khala.graph_token`：khala 节点谱系与节点作用域凭据（凭据类键不进持久化 Task metadata）。
3. **鉴权与主体**：
   - 本地组件 TCP 入口一律 `Authorization: Bearer <token>`（常量时间比较），失败返回 `401` + `WWW-Authenticate: Bearer`。
   - 对端 HTTPS 端口上的 A2A 路由同样使用每设备独立的 `Authorization: Bearer <token>`，外加固定叶子证书指纹的 TLS（见 `peer.md`）；配对路由在 PAKE 完成前没有 Bearer token。
   - 本地 UDS 入口不依赖 Bearer：靠套接字权限位（`0660`）与 `SO_PEERCRED` uid。
   - `Principal`（主体）取值：
     - 独立 infer UDS 或外部客户端直连 UDS：`uid:<n>`；其中 `uid` 等于 infer 自身 euid 的是进程内部调用（`internal`，包括本地 `delegate` 与当前同进程 UDS 客户端）。
     - infer 自带单 token 对外入口：`token:<sha256 前8字节 hex>`（保留兼容）。
     - 对端 HTTPS 端口认证通过后由宿主网关注入：`peer:<peer_id>`（32 位小写 hex）；**绝不由外部 `x-iris-principal` 头决定**。
     - 桌面 `app` 本地主对话经宿主回环 `/infer` 调用时使用宿主内存 `infer_token`，主体为 `token:<infer_token 摘要>`（本机主用户主体）。
   - 桌面 `app` 嵌入时各本机模块 token 均由宿主启动时随机生成、只驻内存、不落盘；**对端配对 token 例外**（按 `peer.md` 的规则存哈希或 0600 token 文件）。

## 5. 工具命名与重名规则（实现口径）

- 聚合层与推理层**不静默合并同名工具**：`core::Inference` 开始前发现重名直接以 `InferError::DuplicateTool` 终止本轮（对外表现为 `TaskState::Failed`，文案含工具重名）。
- 命名空间约定（宿主侧）：本机工具 `local_*`；记忆工具 `memory_*`；设置与策略 `settings_*` / `policy_*`；卡片管理 `card_*`（`card_list`、`card_get`、`card_create`、`card_update`、`card_delete`）；界面编辑 `ui_*`（`ui_get`、`ui_update` 恰好 2 个，在宿主 `/api/mcp`，仅 `LocalConversation` 可见，对端恒 `off`，且 `ui_update` 只在 `ui.mode="a2ui_responsive"` 时挂载）；浏览器工具 `browser_*`（清单见 `browser.md`）；沙箱生命周期 `sandbox_*`；沙箱内执行工具保持裸名 `shell` / `fs_*`；上游 `skill` 用 `skill*` / `skills_list`（精确匹配，不做前缀通配）；`khala` 工具为裸名，与宿主内置工具无交集。
- infer 原生 A2A 编排工具名固定为 **`delegate`** 与 **`agent_list`**（仅在卡片 `allow_delegate=true` 时注入，不来自 MCP，不占 `card_*`/`local_*` 前缀）。兼容保留的 `allow_self` 工具沿用 `A2aCardBuilder` 的 `a2a_<卡片名规范化>` 命名，默认关闭。
- 工具策略对原生编排工具的适用：`agent_list` 与 `delegate` 默认放行；宿主策略集把 `delegate` 或 `agent_list` 配为 `off` 时，本轮任务对这两个工具不注入（`ask` 不在委派动作本身弹审批，因为被委派代理内部的危险工具仍走各自会话的 `ask` 审批）。
- `McpConfig.prefix_tools` 按上游配置给 MCP 工具名加前缀，合并发生在前缀之后。

## 6. 上下文与持久化所有权（数据落点表）

| 数据 | 唯一真源归属 | 其他方不得做的事 |
| --- | --- | --- |
| 模型推理上下文 | 本地目标归本地 `infer`（`infer.db`，按「主体+卡片+contextId」会话键存 rig-memory）；远端目标归**远端机器的 infer** | `app` 不得伪造模型上下文；宿主会话文件只是界面快照与 `contextId`/`taskId` 指针 |
| 卡片与 provider 配置 | `infer`（`cards.db`）；运行时 API key 写 `cards_db` 同目录 `provider.key`（桌面为 `<数据目录>/infer/provider.key`，0600） | `config.json`、前端存储不得落 API key 明文 |
| 任务与任务归属 | `infer`（`tasks.db`） | — |
| 界面消息快照、`agent_ref`、`contextId`/`taskId` 指针、策略集、折叠配置、界面主题 `ui.mode` | `app`（`config.json`、按会话划分的会话快照存储） | 推理循环不把界面消息快照当模型上下文；模型工具不能修改 `ui.mode` |
| A2UI 主窗口工作区 `main` 重放消息序列与 `revision` | `app`（`<数据目录>/ui-workspace.json`，0600，原子写） | 模型只能经 `ui_update`（受策略、模式与作用域门控）修改；模型终端工具被 Landlock 禁止直写；推理上下文不直接读它 |
| 设备身份、TLS 私钥与已配对设备 | `app`（`<数据目录>/peer/`，身份种子/TLS 私钥/出站 token 文件 0600，`peers.db` 只存入站 token 哈希） | 不进 `config.json`、不进日志；局域网对端永远读不到 |
| 话题归档 Markdown | `app` 管理目录 `memory/` | — |
| 浏览器实例与 profile、密码库 | `app` 管理（`<数据目录>/browser-profiles/<instance_id>/` 0700、`<数据目录>/browser/secrets.json` 0600）；浏览器进程由宿主在主机 OS 拉起 | 不进沙箱容器；不进 `config.json`；Landlock 禁止 `local_shell` 读取这两个目录；密码明文不回模型 |
| 图、经验、方法 | `khala`（`graphs.db`、`experiences.db`、`methods.db`） | 其他组件只能通过 khala MCP 或会话接口读写 |
| 技能正文与索引 | 正文在各根目录 `SKILL.md`；`skill` 索引库只存元数据 | 索引库不得存技能正文本体 |
| 沙箱工作目录与容器状态 | 容器引擎 + `boxes/workspaces/<tenant>` | 容器内路径必须限制在 `/workspace` |

## 7. 取消与预算不变量（实现口径）

1. 取消统一使用 `tokio_util::sync::CancellationToken`（`core::Cancel`），不自造标志位拼通道。
2. 推理循环**不设步数、回合数、深度、token、上下文窗口或单任务总时长的硬上限**；只响应显式取消与调用方断流（断流等价取消）。
3. 取消时的上下文自洽规则：已完成模型回复整块入栈、**半截流式回复不入栈**、**每个未完结 tool call 补齐对应结果**（取消/中断结果），保持调用与结果数量配对。
4. 连接超时/单次请求无响应超时与推理预算无关，由 provider `timeout_secs`（0 = 不限）与 MCP 超时单独控制。

## 8. 子契约索引与契约验收方式

- `docs/prd/infer.md`：`infer` A2A / 卡片（含默认卡不可删）/ `delegate` / provider / 上下文 / 取消契约。
- `docs/prd/peer.md`：对端 HTTPS 端口、mDNS 发现、6 位 PIN 配对（A 发起、B 显示、A 输入）、互信 token/证书固定与 ACL。
- `docs/prd/iris-app.md`：桌面宿主装配、多目标会话与选择器、`card_*` 工具、策略审批与归档。
- `docs/prd/browser.md`：主机原生 Chromium/Chrome 多开与多标签、CDP 启动与 `chromiumoxide` 控制、`/api/browser/mcp` 的 17 个 `browser_*` 工具、证书/PIN/密码/刷脸人在回路与内嵌面板/原生窗口协同。
- `docs/prd/khala.md`：`khala` 图谱 / 工具面 / 节点作用域 / A2A 调用契约。
- `docs/prd/skill.md`：`skill` 技能库 / 工具面 / 只读默认 / 并发写入契约。
- `docs/prd/boxes.md`：`boxes` 沙箱 / 容器后端 / 工具参数 / 回收契约。

契约验收统一要求：

1. 路由级契约用真实 `rmcp` 客户端 / HTTP 请求验证（401/200/404 与工具清单），禁止用手写假 JSON-RPC 脚本代替。
2. 工具数量与名称用常量表 + 单元测试断言（如 khala 读 15 / 写 26 / 节点 3，skill 4/7/8，boxes 8，宿主卡片管理工具 5，浏览器工具 17，infer 原生编排工具 `delegate`/`agent_list`）锁定，防止悄悄漂移。
3. 序列化字符串（`ToolState`、任务状态、`ToolError` 代码、状态码字符串、`agent_ref` 解析规则）用 `serde_json` 往返或解析单测锁定。

## 9. 历史实现基线与参考（非产品需求）

写本版契约时核实的实现基线（落地前不得误判为已实现）：内嵌桌面 infer 目前未绑 UDS（`allow_self` 与 khala UDS 派发不可用）、无 `delegate`/`agent_list`/`card_*`、默认 `iris` 卡可删且模型未配时不建、无对端端口/配对/免密开关/引荐/TLS/mDNS、宿主仍是单一 `session.json` 会话、`/api/*` 尚无 CSRF Content-Type/Origin 校验、`local_shell` 的 Landlock 目前仍放行 `/` 全只读。以上全部为当轮 PRD 的目标变更，详细条目见 `docs/design/contracts/infer.md` 末尾的历史基线段落。

口径规则：修改任何对外路由、metadata 键、MCP 工具名/参数、状态字符串、文件布局或鉴权规则，必须同步修改对应 PRD 与契约测试。
