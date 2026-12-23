# iris-app PRD（终态）

> 本文描述完整终态，不拆简化版 v1。每节给出「要求 / 现状 / 还差什么 / 验收方式」。
> 参考：Vercel AI Elements（shadcn/ui 的 AI 组件）与 billion-context 的上下文归档思路。
> 组件对外接口契约已拆出并固化（修改接口须同步更新）：
> - 总纲：`docs/prd/components.md`
> - 子契约：`docs/prd/infer.md`、`docs/prd/khala.md`、`docs/prd/skill.md`、`docs/prd/boxes.md`
> - 当前代码架构现状梳理：`docs/design/app-architecture.md`

## 一、终态一句话

`iris-app` 是一个超级简约的本地桌面智能体：**一个会话、一个输入框、没有导航**。
前端是 React 19 + Vite + Tailwind 4 + shadcn/ui + AI Elements；后端就是这一个 Tauri 应用本身：`app` 对应 `crates/desktop`（包名与二进制 `iris-app`），
宿主 `host` 直接作为它的 Rust 模块内嵌在 Tauri crate 里，把 `infer`（推理）、`khala`（图谱）、
`boxes`（沙箱）、`skill`（技能）四个 crate 作为库挂在**同一个回环端口、不同路径前缀**下，
不再单独维护 `app-host` crate 或独立宿主 CLI 二进制。所有能力都接进会话，由
模型调工具完成；模型能做什么由用户选的**策略集**决定，`allow / ask / off`（开 / 审查 / 关）逐工具配置，
`ask` 的工具在会话里弹审批卡片。上下文放不下时归档进本地的 `memory/` 目录，模型可以
按需检索。

## 二、不变量

1. **只有一个会话**。界面没有侧边栏、没有导航、没有会话列表、没有多标签；不能新建、
   不能切换，「清空会话」等于重开（只删活上下文，不动 `memory/` 归档）。
2. **所有能力接入会话**。工具、沙箱、图谱、技能、记忆、设置全部由模型在会话里通过
   工具调用完成；界面不出现针对单个能力的页面。交互只有「人 ↔ 模型」这一条。
3. **四个模块是库，不是进程**。`infer` / `khala` / `boxes` / `skill` 在一个宿主进程的
   tokio 运行时里跑，经回环 TCP + 路径前缀对外（`/infer`、`/khala`、`/boxes`、`/skill`），
   统一 `Authorization: Bearer`（`infer` 用内存 token 常量时间比较，`khala`/`skill` 用 `EndpointToken`，`boxes` HTTP 用 `HttpToken`）；不另起子进程、不各开端口。
4. **推理归 infer，界面状态归 app**。智能体卡片（提示词、模型、温度、工具开关、MCP）、
   会话上下文、任务、模型 provider 配置都归 `infer` 存；app 只存界面消息流、
   contextId / taskId、当前策略与工具开关、策略集定义。
5. **策略只能由人应用**。模型可以新建策略集，但只能落进待选列表，是否生效由用户在工具
   弹窗里选；模型不能改自己正在用的策略。
6. **策略文件不经终端改写**。本机 `shell` 与文件工具所在的环境**不能写**数据目录里的
   `config.json`、策略与密钥；只有带权限前置审计的工具调用（`settings` / `policy_*`，
   受策略管、可要求审批）才能改。
7. **本机与外部写默认要审批，沙箱内执行默认开放**。本机层（`local_*`）与 `settings_set`
   默认 `ask`；沙箱容器内的 `shell` / `fs_*` 默认放行，并可用可选参数 `sandbox` 指定
   目标沙箱名（默认 `default`；宿主校验租户名后路由到对应 `/boxes/tenants/<名>/mcp`，
   转发前剥掉 `sandbox`）。外部组件写操作（skill 的 `skill_create`/`skill_write`/
   `skill_write_file`/`skill_delete` 与 khala 的 26 个写工具）在 `standard` 与 `strict`
   默认策略集下均为 `ask`（只读工具如 `skills_list`/`skill_load`/`list_graphs` 仍 `allow`）。
   沙箱 `default` 永远存在且不可删；其他沙箱由模型用 `sandbox_*` 工具管理。
8. **密钥不是配置**。API key 写 `<数据目录>/provider.key`（0600），`config.json` 不含
   任何密钥；Bearer 凭据只在进程内存里生成、不落盘，`Debug` 脱敏。
9. **不设上限，只做取消**。没有步数、回合、上下文窗口、token 预算、单任务超时的硬
   上限；上下文快满时归档而非截断；只有用户显式取消（A2A `CancelTask`）。
10. **不造轮子**。界面组件用 shadcn/ui 与 AI Elements；A2A 用 `a2a-lf` /
    `a2a-client-lf` + `core::a2a`；MCP 用 `rmcp`；流式事件透传 rig 的类型；模型层用
    rig 的 `DynModel`、工具层用 `DynamicTool`。自研只限本文写明的编排（宿主装配、
    工具聚合、策略与审批、归档）。
11. **Linux 原型**。验收只在 Linux（Fedora，内核 7.3）上做；Windows 跟随四个 crate 的
    Unix 依赖平台化之后另行支持。

## 三、界面

### 3.1 布局

整屏只有一个纵向列：**顶栏（一行）→ 会话流（占满剩余高度）→ 输入框（底部固定）**。
没有侧边栏、没有左栏、没有导航条、没有会话列表。宽度上限约 760px 居中，超宽屏留白。

- **顶栏**：应用名「Iris」、连接状态点（后端运行中 / 模型未配置）、当前模型名、
  工具与策略按钮（打开工具弹窗：策略集切换 + 工具长列表，每个工具三态：开 /
  审查 / 关）、设置按钮（打开模型配置表单）、归档按钮、清空会话按钮。
- **会话流**：用户消息右对齐方框片段，助手消息左对齐，含思考块、过程分段（Segment）自动折叠与 Delta 式摘要：仅模型直接输出的正文永久展示；连续思考与工具合并为过程分段，只有流式进行中的末尾分段临时展开；折叠态与展开触发器均为无边框无底色纯文本短语行（精简为「调用了 N 次工具，思考了 M 次 ›」，箭头紧跟文字），思考只是纯文本下拉加内容缩进、不套卡片，分段结束（正文出现或回合结束）立刻 A→B 收成一行；运行中的工具横向多列并排体现并行感，完成即自动占满整行（手动点开详情也占整行），位置重排用 motion FLIP 纯 tween 平滑过渡（无 spring 回弹）；偏好折叠可手动展开，未决审批强制可见；小圆角磨砂工具灯箱（卡片 6px、按钮 4px）+ `tail -1`，代码与 JSON 采用单色主题墨色染色（靠字重区分键名，不用多色语法高亮），审批在卡内底边呈现，与正文 Markdown、消息动作（复制等）。流式输出时自动吸底，离底时出现「回到底部」按钮。
- **输入框**：textarea + 发送（流式中变停止）。Enter 发送、Shift+Enter 换行。输入框
  为空且会话为空时，上方显示四枚建议胶囊。

### 3.2 组件映射（全部走 shadcn/ui + AI Elements）

`iris-app/src/components/ui/` 放 shadcn/ui 基础件，`iris-app/src/components/ai-elements/`
放 AI Elements 组件，全部通过 `shadcn` CLI 的 `@ai-elements` 注册表安装到源码里
（不是装一个 npm 包）：

| 界面元素 | 组件 |
| --- | --- |
| 会话滚动与吸底 | `Conversation`（`ConversationContent`、`ConversationScrollButton`） |
| 一条消息 | `Message`、`MessageContent`、`MessageResponse`（Streamdown 渲染 Markdown） |
| 思考块 | `Reasoning`（`ReasoningTrigger`、`ReasoningContent`、`isStreaming`） |
| 工具调用卡片 | `Tool`、`ToolHeader`、`ToolOutput`、`ToolInput`（底层复用 shadcn/Radix `Collapsible` 与 `motion`；统一终端排版） |
| 工具审批 | `Confirmation`（请求、允许一次 / 本会话始终允许 / 拒绝） |
| 消息动作 | `MessageActions`、`MessageAction` |
| 输入框 | `PromptInput`（`PromptInputTextarea`、`PromptInputFooter`、`PromptInputTools`、`PromptInputSubmit`） |
| 建议胶囊 | `Suggestions`、`Suggestion` |
| 工具与策略弹窗 | `Dialog` + 可滚动长列表（按类分组，每行：工具名、说明、三态切换 开/审查/关） |
| 上下文用量 | `Context`（token 用量与归档阈值） |
| 模型配置表单 | `Dialog` + `Field` + `Input` |

主题：shadcn/ui 中性色板（暗色略偏冷深底），CSS 变量写进 `src/index.css` 的 `:root` 与 `.dark`，亮/暗默认跟随系统，顶栏提供深浅色手动切换按钮（记住用户选择到 localStorage）。全界面采用克制小圆角仪器风（卡片/弹窗 `6px`、按钮与输入控件 `4px`、气泡 `6px`，光效画布圆角同步跟随卡片圆角），按钮整体收小一档（常规按钮 28px 高、图标钮 22–26px、顶栏图标钮 26×26px），图标统一细线矢量风格（stroke 1.5~1.8，工具提示符为矢量 `>_` SVG，不使用字体字符 `➜`）。只有 `input-available` 运行中的工具卡显示灯膜，色温随模式对应：**深色模式用冷色灯膜（默认 `#6ec6ff` 冰蓝青），浅色模式用暖色灯膜（默认 `#ffbe7a` 琥珀暖）**，均为单色明暗、不做互补色渐变（外雾 0.28/32px/blur28、内导光 0.15/13px/blur12、切边线 0.24、呼吸幅度 0.18/速度 0.7、关闭蚀刻微点）。周围常驻波点按当前模式的灯色交叉淡化点亮（强度 0.24、半径 180px，不闪烁）。展开/收起与完成收起均直接 A→B 切换内容高度，无弹簧补间；全部静止后停止后台绘制循环。
中文界面；字体 `Noto Sans SC`（正文）+ `Geist Mono`（代码、工具名）。

### 3.3 交互规则

- 首次打开且模型未配置：会话流里出现一张配置表单（模型名、base URL、API key），
  保存后开始会话；之后只能从顶栏设置按钮改，改完立即生效（不需要重启）。
- 发送消息：写进会话流 → 调宿主 `POST /api/chat`（SSE）→ 流式更新同一条消息的
  reasoning / tool / text 片段 → 结束落盘。
- 审批：模型调用处于 `ask` 的工具时，该工具的 `Tool` 卡片下出现 `Confirmation`；
  三个按钮分别回 `approve-once` / `approve-session` / `deny`。拒绝时把
  `{"error":"用户拒绝"}` 作为工具结果回给模型继续推理。
- 工具卡统一为终端格式：第一行是命令（`shell` 直接显示真实命令，参数跟在命令后，空参数 `{}` 不占行），下面是 stdout（JSON 行内着色，洗掉 `标准输出:`/`(空)` 等协议标签）。运行中展开实时输出并发光；完成后自动收成 `tail -1` 一行结果且光效退场，点命令行展开完整输出或格式化 JSON。审批中的工具只显示一行命令，下方挂 `Confirmation`，不加光效。
- 清空会话：确认后调用宿主 `POST /api/session/reset`，删 `session.json` 与活上下文
  （infer 的 `contextId` 换新），不动 `memory/`。

## 四、工具层

### 4.1 两层，一套工具

每轮请求由宿主把当前可用工具拼成 infer 的 `iris.mcp`（`McpConfig` 数组）。工具只有
**一套**，沙箱靠调用参数指定，不按沙箱复制工具定义：

| 层 | 提供方 | 工具 | 参数约定 |
| --- | --- | --- | --- |
| 沙箱层 | `boxes`（租户 MCP `/boxes/tenants/<sandbox>/mcp`） | `shell`、`fs_read`、`fs_write`、`fs_list`、`fs_stat`、`fs_mkdir`、`fs_remove`、`fs_edit` | 由宿主按本轮沙箱路由到对应租户端点；模型看到的工具描述里写明「当前沙箱是 `<name>`」 |
| 沙箱管理 | 宿主内置（调 `boxes` 的 `/boxes/sandboxes*`） | `sandbox_list`、`sandbox_create`、`sandbox_info`、`sandbox_delete` | `sandbox_create(name, purpose)`：起容器并建工作目录；`sandbox_delete(name)`：停容器并删工作目录；`default` 不可删 |
| 本机层 | 宿主内置（直接复用 `core::safe_fs` 与进程执行） | `shell`、`fs_read`、`fs_write`、`fs_list`、`fs_stat`、`fs_mkdir`、`fs_remove`、`fs_edit` | 限定在「本机工作目录」根下（`<数据目录>/workspace/` 之外由策略决定，默认只读）；`shell` 在受限环境里跑（见不变量 6） |
| 记忆层 | 宿主内置 | `memory_write`、`memory_search`、`memory_read` | 见第五节 |
| 技能层 | `skill`（`/skill/mcp`） | `skills_list`、`skill_load`、`skill_read`、`skill_validate`、`skill_create`、`skill_write`、`skill_write_file`、`skill_delete` | 默认根只读自动导入（`~/.agents/skills`、`~/.claude/skills`、`~/.pi/agent/skills`、`~/.codex/skills`），写工具要显式配可写根 |
| 图谱层 | `khala`（`/khala/mcp` 读、`/khala/write/mcp` 写） | 读 15 个、写 25 个（`list_graphs`、`create_graph`、`add_node`、`run_graph` 等） | 与现有 khala 工具面一致 |
| 设置层 | 宿主内置 | `settings_get`、`settings_set`、`policy_list`、`policy_get`、`policy_create` | 不能改策略应用状态（不变量 5）；`settings_set` 可改工具开关与引擎，受策略与审批约束 |

同名的 `shell` / `fs_*` 来自本机层与沙箱层，**工具名不重复**：本机层加 `local_` 前缀
（`local_shell`、`local_fs_read` …），沙箱层保留裸名（`shell`、`fs_read` …），因为
沙箱是默认安全层、本机是危险层。策略集按这些最终工具名逐条配。

### 4.2 工具与策略（顶栏弹窗）

右上角「工具与策略」按钮打开弹窗，工具开关与安全策略合成一个窗口：

- 顶部：策略集切换（`strict` / `standard` / `relaxed` / `open` + 自定义）与「另存为
  策略集」。
- 主体：可滚动的工具长列表。每类工具一个大标题（本机 / 沙箱 / 记忆 / 技能 / 图谱 /
  设置），下面一行一个工具：工具名、说明文字、右侧三态切换。
- 三态：**开**（`allow`，直接执行）、**审查**（`ask`，调用前弹审批）、**关**（`off`，
  不交给模型）。三态就是策略值：工具的状态来自当前策略集，改它就改当前策略集。
- 每个分组标题右侧有「全设开 / 全设审查 / 全设关」批量按钮。
- 状态存 `<数据目录>/config.json` 的 `policy.sets`，重启保留。`off` 的工具不进入
  `iris.mcp`，模型看不到也调不到。

### 4.3 沙箱命名空间

- 一个沙箱 = 一个 `boxes` 租户 = 一个容器 + 一个工作目录（`<数据目录>/boxes/workspaces/<name>`）。
- `default` 沙箱永远存在：应用启动时确保其容器就绪（复用 `boxes` 的 `reconcile`），
  退出不自动删除，下次启动接管。
- 新建沙箱时由模型起名，提示词鼓励语义化（如 `build-iris-app`、`scrape-docs`）；
  名字规则与 `boxes::tenant::validate_tenant` 一致。
- 模型看到的 `shell` / `fs_*` 默认路由到当前沙箱；`sandbox_*` 工具管理生命周期，可以
  在参数里指定其它沙箱名，从而跨沙箱执行（`shell(sandbox="work", ...)`）。
- 沙箱工具永远不弹审批（`boxes` 层策略固定为 allow）。

## 五、上下文与归档

- 只有一个会话：`contextId` 由 app 生成并在 `session.json` 里保存，infer 的活上下文
  按它落在 `infer.db`。
- `<数据目录>/memory/` 是归档目录；每个话题一个 Markdown 文件（模型写，文件名即
  话题名），索引文件 `memory/index.md` 由 app 维护（标题 + 摘要 + 时间 + 文件）。
- `memory_write(topic, title, content)`：写或追加归档文件并更新索引；
  `memory_search(query, limit)`：在归档里检索（先用文件名/标题/正文的全文匹配，命
  中片段返回）；`memory_read(topic, offset?, limit?)`：读归档文件的一段。
- 自动归档：当下一轮请求估算超过模型窗口的 80%（默认阈值，可配）时，宿主让 infer 的
  模型对最早的若干轮做摘要，写进 `memory/`（`memory_write` 同样的文件格式），然后把
  已归档段从活上下文裁剪。裁剪只针对活上下文，不改界面消息流。
- 用户也可以手动「归档现在的话题」：输入框旁的按钮，等效于让模型写一条归档并开新
  活上下文（同一个 `contextId` 下换新段，不新建会话）。
- `memory_*` 默认开放，属于安全层（只读写 `<数据目录>/memory/`）。

## 六、策略与审批

### 6.1 策略模型

`config.json` 里：

```json
{
  "policy": {
    "active": "standard",
    "sets": {
      "standard": { "local_shell": "ask", "local_fs_write": "ask", "settings_set": "ask", "...": "allow" }
    }
  }
}
```

- 每条策略 = `工具名 → allow | ask | off`（开 / 审查 / 关）。`allow` 直接执行；
  `ask` 弹审批卡片；`off` 不出现在 `tools/list` 里，直接调用时返回
  `{"error":"工具已关闭"}` 给模型。（旧配置的 `deny` 读成 `off`。）
- 未列出的工具按策略集里的 `"*"` 默认值处理（预设里用 `"*"` 写默认值）。

### 6.2 预设（四套，默认 `standard`）

| 策略集 | 本机 `local_*` | `memory_*`、`skill_*`、`khala_*`、`sandbox_*` | `shell`/`fs_*`（沙箱） | `settings_*` / `policy_*` |
| --- | --- | --- | --- | --- |
| `strict` | `off`（`local_fs_read` / `local_fs_list` 为 `ask`） | `allow` | `allow` | `settings_get` allow，`settings_set` off，`policy_list`/`policy_get` allow，`policy_create` off |
| `standard` | `ask`（`local_fs_read` / `local_fs_list` 为 `ask`，其余 `ask`） | `allow` | `allow` | `settings_get` allow，`settings_set` ask，`policy_create` allow |
| `relaxed` | `allow` | `allow` | `allow` | `settings_get` allow，`settings_set` ask，`policy_create` allow |
| `open` | `allow` | `allow` | `allow` | 全部 allow |

- 用户可以在任一预设上改单条并「另存为」自己的策略集。
- 模型可以 `policy_create` 新建策略集（写进 `config.json` 的 `policy.sets`），但**不能
  把 `policy.active` 改成它**；新的策略集出现在工具弹窗的策略集列表里等用户选。
- 审批卡片「本会话始终允许」只记在内存（一个会话级集合），重启失效。

### 6.3 审批交互

`ask` 的工具被调用时，宿主暂不执行、向 SSE 流推一个 `approval` 事件；界面在该工具
卡片下显示 `Confirmation`（工具名、参数 JSON、风险提示、三个按钮）。用户选择后前端
`POST /api/approval/{id}`，宿主执行或拒绝并把结果作为工具结果回给模型继续推理。
待审批项不落盘；会话关闭时未决的审批按拒绝处理。

### 6.4 策略文件不被终端改写

数据目录里的 `config.json`、`policy`、`provider.key`、`memory/` 只允许宿主改写。
本机 `local_shell` 与 `local_fs_*` 运行在受限环境里：用 Linux Landlock 拒绝对
`<数据目录>` 下 `config.json` / `policy` / `provider.key` / `infer/` / `memory/` 的写
与执行（以及 `local_fs_*` 本就按 `core::safe_fs` 限定在 `workspace/` 根下）。内核不
支持 Landlock 时 `local_shell` 直接不可用并提示，不静默降级。

## 六点五、桌面壳与打包

`crates/desktop` 就是唯一的桌面应用 `app`（Tauri 2，包名与二进制 `iris-app`，
库 `iris_app`），把宿主、四个集成组件与窗口装进同一个进程：

- **同一个宿主**：宿主源码直接位于 `crates/desktop/src/`（`host.rs`、`api.rs`、
  `agent_mcp.rs` 等由 `src/lib.rs` 导出），窗口生命周期在 `src/desktop.rs`；`main.rs`
  只做「设 `GDK_BACKEND` → 调 `iris_app::run_desktop()`」。宿主监听 `127.0.0.1:0`
  （随机空闲端口，避免与已运行的实例冲突），`on_ready` 拿到 `base_url` 后窗口指向它。
  浏览器联调可直接在测试或临时脚本里调 `iris_app::host::run` 起 HTTP 服务。
- **没有 Tauri 命令与插件**：前端就是普通 web 应用，与浏览器里打开同一个页面
  一致。唯一的 Tauri 依赖是自绘标题栏的 5 条窗口命令（`start-dragging`、
  `minimize`、`toggle-maximize`、`is-maximized`、`close`），权限写在
  `crates/desktop/capabilities/default.json`，`remote.urls` 只放行
  `http://127.0.0.1:*`（页面来自宿主回环地址，不是 tauri:// 协议）。
- **自绘标题栏**：Linux / Windows 上 `decorations(false)`，顶栏顶替原生标题栏——
  空白处 `mousedown` 拖窗口（`startDragging`），右端三个窗口按钮（最小化 / 最大化
  / 关闭）。macOS 保留系统红绿灯（`TitleBarStyle::Overlay` + `hidden_title`），
  顶栏左侧留出 76px、不画自绘按钮。浏览器里打开同一页面时不画按钮、不拦截拖拽
  （`lib/desktop.ts` 用 `isTauri()` 判断）。
- **X11 后端**：WebKitGTK 2.54 在 GNOME Wayland 的 1.5 倍分数缩放下会把视口
  算成非法值（实测 `innerWidth=-108288`、`devicePixelRatio=-0.0208`），页面被挤
  成窄列。`main` 开头在 GTK 初始化之前把 `GDK_BACKEND` 默认设成 `x11`（走
  XWayland；用户显式设了或会话没有 `DISPLAY` 就不改）。前提是系统有 XWayland。
- **打包目标**（按平台，Tauri 的平台配置文件与主配置合并）：
  - Linux：`tauri.conf.json` 的 `targets` 是 `["appimage"]`（唯一目标），
    用 `bash scripts/package-appimage.sh` 构建 —— 它把 FHS 环境、pkg-config
    改写、gschema 收集、漏收集库补齐都封在里面（见该脚本头部注释），产物
    `$CARGO_TARGET_DIR/release/bundle/appimage/Iris_*_amd64.AppImage`（约 130 MB）。
  - macOS：`tauri.macos.conf.json` 的 `targets` 是 `["app", "dmg"]`，
    `minimumSystemVersion` 11.0。
  - Windows：`tauri.windows.conf.json` 的 `targets` 是 `["nsis", "msi"]`。
  - 前端产物以资源形式打进包（`../../iris-app/dist` → `dist`）；图标含
    `icon.icns`（macOS）与 `icon.ico`（Windows），由 `cargo tauri icon` 生成。
- **构建依赖**：`flake.nix` 的 devShell 补了 `pkg-config`、`gtk3(.dev)`、
  `libsoup_3(.dev)`、`webkitgtk_4_1(.dev)`、`librsvg`、`cargo-tauri`；Linux 上
  链接 Tauri 需要 WebKitGTK 4.1 的 pkg-config 文件。

## 七、服务装配（宿主进程）

宿主直接集成在唯一 Tauri crate `crates/desktop`（包名与二进制 `iris-app`，库 `iris_app`）；
前端源码在 `iris-app/`（React），构建产物 `iris-app/dist` 由该 crate 打包。宿主用 axum 在**一个回环端口**（默认 `127.0.0.1:4173`，
可配 `IRIS_APP__LISTEN`）上按路径前缀挂四个模块与 app 自己的 API：

```text
/               构建好的前端静态文件（dev 时由 Vite 代理 /api）
/api/*          app 自己：会话、配置、策略、审批、归档、清空
/infer/*        infer 对外 HTTP（/cards、/agents/<id>/*、/healthz）
/khala/*        khala 读/写 MCP（/khala/mcp 读、/khala/write/mcp 写）
/boxes/*        boxes 回环 HTTP（/boxes/tenants/<t>/mcp、/boxes/sandboxes*）
/skill/*        skill MCP（/skill/mcp）
```

- 每个模块的 Bearer 凭据由宿主启动时随机生成（进程内存，不落盘），经各 crate 的嵌
  入入口注入；宿主自己的 `/api/*` 只绑回环、不鉴权（单用户桌面）。
- 模块入口（已具备 / 需补）：

| 模块 | 现有入口 | 需补 |
| --- | --- | --- |
| infer | `Config::into_embedded` + `http_router()`（宿主 `.nest("/infer", ...)`）；`/cards`、`/provider` 均已实现 | 无（运行时 provider 生效后命名 provider 表为空是已登记边界，见 `docs/prd/infer.md`） |
| khala | `mcp_router` 已为 `pub`（内部路径 `/mcp`），宿主用 `merge` + `nest("/write", ...)` 挂到 `/khala/mcp` 与 `/khala/write/mcp` | 无 |
| boxes | `embed::serve_tcp_embedded`、`daemon::http_router`、`HttpToken::memory`、`HttpTenants` | 无；`.nest("/boxes", http_router(...))` |
| skill | `Library::open` + `scan_all`、`SkillHandler::with_surface`、`daemon::serve_unix` | **`daemon::mcp_router(handler, auth)` 与 `serve_mcp_tcp`**（TCP + 可选 `EndpointToken` Bearer），默认根全部只读 |

- 模型配置：app 首次配置表单写到 infer 的 `GET/PUT /infer/provider`（新增接口）：
  请求 `{ model, base_url, api_key }`，infer 更新内存里的 provider 表（`RwLock<Provider>`，
  `build_model` 下次读新值，无需重启），把 `model` / `base_url` 存进 `cards.db` 的新表
  `settings`，`api_key` 写 `<数据目录>/infer/provider.key`（0600），并把它设成默认
  provider 的 `api_key_file`。`GET` 返回 `{ model, base_url, has_key }`（不回传密钥）。
- 默认卡片：启动时若 `cards.db` 里没有 `iris` 则创建一张（`id: "iris"`、`default: true`、
  `system_prompt` 为空用 infer 的 `default_prompt`，`mcp: []`，`model: ""` 即默认
  provider）；卡片由前端经 `/api/cards` 代理到 `/infer/cards` 读写（智能体提示词、
  模型、`allow_self`、`mcp` 都在卡片上）。
- 会话请求路径：前端 `POST /api/chat { text }` → 宿主（`crates/desktop/src/turn.rs`）读卡片 AgentCard
  后用 A2A `SendStreamingMessage` 请求 `/infer/agents/iris`；会话与任务续接写 A2A 标准字段
  `message.context_id` 与 `message.task_id`（**不存在** `iris.contextId` metadata 键），请求 metadata
  带 `iris.mcp: [McpConfig { url: "<base>/api/mcp", authorization: "Bearer <host_token>", ... }]`。
  宿主把 A2A 流折叠为前端 SSE（`reasoning` / `text` / `tool` / `approval` / `error` / `done`）。
- 取消：前端 `POST /api/chat/cancel` → 宿主 `Call::cancel`（`CancelTask`）。
- 数据目录默认 `<XDG_DATA_HOME>/iris-app/`，可用 `IRIS_APP_DATA_DIR` 覆盖：

```text
<数据目录>/
  config.json        app 配置（version 当前 2，旧版启动只补缺失默认键迁移）：策略集、工具开关（不含密钥）
  session.json       界面消息流、contextId、当前 taskId
  provider.key       模型 API key（0600，实际由 infer 写）
  workspace/         本机层工具默认根（local_shell 的 cwd）
  memory/            上下文归档（话题 .md + index.md）
  infer/             infer.db、cards.db、tasks.db
  khala/             khala 三库与 node-sockets
  boxes/workspaces/<sandbox>/   沙箱工作目录
  skill/             skill 索引库
```

## 八、infer 契约与剩余缺口

`infer` 的完整接口与状态契约已固化在 `docs/prd/infer.md`（`GET/PUT /provider`、`/cards` CRUD、A2A 双绑定、`iris.mcp`、取消语义、存储布局均已实现并写明）。仍需留意的真实缺口（详见该文档第 8 节）：

1. 崩溃/重启后处于 `working` 的非终态任务没有自动续跑或清理，会一直显示 `working`。
2. 除每卡片 256 条终态任务回收外，会话上下文与任务没有长期 GC。
3. push notification 与扩展 AgentCard 未配置（上游返回不支持错误）。
4. `PUT /provider` 设置运行时 provider 后，命名 provider 表传空导致 `fast/chat` 形式引用解析不到。
5. 卡片 `mcp` 连不上会让 `infer` 启动失败；`iris.mcp` 只接受 `McpConfig` 数组，不支持 `{servers:[...]}` 包装。

## 九、前端 `iris-app/` 结构

```text
iris-app/
  package.json        依赖：react 19、vite 8、tailwindcss 4、@tailwindcss/vite、
                      lucide-react、streamdown、class-variance-authority、clsx、tailwind-merge
  components.json     shadcn 配置（style: new-york，css: src/index.css，别名 @/*）
  index.html
  vite.config.ts      React + tailwind 插件；/api 代理到 127.0.0.1:4173
  src/
    main.tsx
    index.css         Tailwind 4 + 主题变量（亮/暗）
    App.tsx           单会话布局：TopBar + Conversation + Composer
    components/ui/            shadcn/ui 基础组件（button、dialog、field、input、
                              dropdown-menu、tooltip、scroll-area 等）
    components/ai-elements/   AI Elements（conversation、message、reasoning、tool、
                              confirmation、prompt-input、suggestion、context）
    components/
      top-bar.tsx         顶栏（状态点、模型名、工具与策略、设置、归档、清空）
      conversation.tsx    会话流（消息、思考块的抽屉、工具卡片、审批）
      composer.tsx        输入框
      tool-dialog.tsx     工具与策略弹窗（策略集切换 + 可滚动工具长列表）
      tool-bento.tsx      工具长列表（分组大标题 + 每行工具与三态切换）
      model-dialog.tsx    模型配置表单
    lib/
      api.ts              /api 客户端（SSE 流解析）
      sse.ts              自写 SSE 解析（fetch + ReadableStream）
      types.ts            与宿主对齐的消息 / 事件类型
```

- 消息状态由 app 自己持有（不依赖 AI SDK 的 `useChat`；后端是 A2A 流不是 AI SDK 协议），
  但组件全部用 AI Elements 的，喂它们 `UIMessage-like` 的数据形状。
- 主题变量与组件一致用 shadcn/ui 的 `--background` / `--foreground` / `--muted` /
  `--border` / `--primary` / `--secondary` 等。

## 十、验收

1. `cargo test --workspace --locked`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo fmt --check` 全过。
2. `crates/desktop`（库 `iris_app`）测试：装配（四个模块挂同一端口、凭据注入）、`/api/config` 与
   `/api/policy` 往返、`/api/chat` 用 `e2e` 的 `MockCompletionModel` 走通一轮带
   `reasoning` + `tool_call` + `approval` + `text` 的流；本机 `local_shell` 被 Landlock
   挡住写 `config.json`。
3. `skill` 新增 `mcp_router`/`serve_mcp_tcp` 的 Bearer 测试（无 token 401、有 token 200）；
   `khala` 只改可见性不新增测试。
4. `infer` 新增 `PUT /provider` 测试：写入后 `build_model` 用新配置、`GET` 不回传 key、
   key 文件权限 0600。
5. 手动验收（Linux，podman 可用，配置真实模型 key）：
   - `npm install` 于 `iris-app/`，`npm run build`；运行 `iris-app`（或调 `iris_app::host::run` 指定 `listen`）后打开
     对应回环地址：只有一个会话，无侧边栏；
   - 首次配置表单保存 → 顶栏显示模型名与运行状态；桌面壳里顶栏同时是可拖动
     的标题栏，右端是窗口按钮；
   - 发「帮我看看沙盒里 podman 的状态」→ 出现思考块、`shell` 工具卡片（不弹审批，因为
     是沙箱）、正文回答；点工具卡片能展开参数与结果；
   - 让模型 `sandbox_create` 一个语义化名字的沙箱，再在其中 `shell`；`sandbox_delete`
     能删掉它，`default` 删不掉；
   - 让模型调 `local_shell`（`standard` 策略下）→ 弹审批卡片；拒绝 → 模型收到拒绝并
     改道；允许一次 → 执行；「本会话始终允许」→ 同一工具再调不弹；
   - 顶栏切策略到 `open` 再切回 `standard`，工具开关存盘重启保留；
   - 长对话触发归档：`memory/` 出现话题文件与 `index.md`；`memory_search` 能查回；
   - 清空会话后 `session.json` 清空而 `memory/` 保留；
   - 关掉应用再开：会话恢复，上下文继续（同一 `contextId`）。
6. 文档：`README.md`、`AGENTS.md`、`docs/plan/final-state.md` 指向本文；`scripts/verify.sh`
   仍六步通过（`VERIFY_SKIP_CARGO=1`）。

## 十一、现状与缺口

| 项 | 现状 | 缺口 |
| --- | --- | --- |
| 前端脚手架 | `iris-app/` 已有 Vite + React 19 + TS + Tailwind 4 配置与 `package.json`，`src/` 为空 | 全部界面代码、AI Elements 组件安装、`components.json` |
| infer | 对外 HTTP `/cards` 全量 CRUD、A2A 双绑定 + SSE、嵌入模式、provider 环境配置 | `GET/PUT /provider` 运行时配置；provider 表需支持运行时更新 |
| khala | `serve_embedded`、`serve_mcp_tcp`、读 15 / 写 26 / 节点作用域 3 工具，`mcp_router` 已为 `pub` | 无；契约见 `docs/prd/khala.md` |
| boxes | `serve_tcp_embedded`、`http_router`（`/tenants/{t}/mcp`、`/sandboxes*`） | 无（宿主直接 `.nest`） |
| skill | `Library`/`SkillHandler`/`mcp_router`/`serve_mcp_tcp`/`serve_unix`、默认四个根全部只读 | 无；契约见 `docs/prd/skill.md` |
| 宿主 | 已集成进 `crates/desktop`（`iris_app` 库）：装配、`/api/*`、A2A 流桥、工具聚合、策略与审批、归档、Landlock 限制 |
| 文档 | 旧 `docs/guide/iris-app.md`、`docs/plan/iris-app.md` 已删；README/AGENTS/final-state 已指向本文 | — |
| 旧产物 | `design/`、`.agents/skills/open-pencil` 已删 | — |
