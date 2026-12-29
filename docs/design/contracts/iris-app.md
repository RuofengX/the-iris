# iris-app 技术与接口契约参考

> 性质：技术与接口契约参考（非 PRD）。产品需求、行为规则与验收标准以 `docs/prd/iris-app.md` 为准；本文件承接原 PRD 中的接口、配置、协议与界面实现约束细节，供设计与实现参考。与代码现状冲突处以代码及最新审计为准。注意：原 PRD 中关于「侧边栏 bento/时间倒序索引、归档后 reset、阈值自动归档写回、只有一个 main 窗口」等旧目标已被 `docs/prd/session-workspace.md` 及新 `iris-app.md` 取代，本文件对应章节仅作历史接口记录，实施前须按新 PRD 更新。
>
> **本轮优先契约**：双界面主题（`preset_compact` / `a2ui_responsive`）、A2UI 主工作区存储与 `/api/ui/*` 路由、`ui_*` 工具与全组件离线约束以 **第 12.1 节** 为准，优先于第一至十一节中旧单窗口/旧侧栏/旧归档条款。

**来源与范围**：本文件由原 `docs/prd/iris-app.md`（改写为纯 PRD 之前）的实现细节整体迁移而来，章节结构沿用原 PRD 并重新编号；原「当前实现基线与本轮待做缺口」整表搬到文末第十二节。原文件引用关系照旧有效：

- 组件总纲与子契约：`docs/prd/components.md`、`docs/prd/infer.md`、`docs/prd/khala.md`、`docs/prd/skill.md`、`docs/prd/boxes.md`、`docs/prd/peer.md`、`docs/prd/browser.md`、`docs/prd/session-workspace.md`
- 调研依据：`docs/research/context-and-windows.md`
- 架构现状：`docs/design/app-architecture.md`（部分旧描述以各 PRD 的当前基线章节为准）

**章节编号说明**：原 PRD 第一至第十节的实现内容按原顺序迁移为一至十一节（原「六点五」升为第七节「桌面壳与打包」，原 6.5 生成式 UI 收为其下的 7.1），原第七节的监听器与路由改为第八节，原第八至第十节相应后移；文内交叉引用已按新编号更新（原指向 3.3、6.4、7.2、4.4 的引用分别对应本文件 3.4、6.4、8.2、4.4）。

**与代码/新 PRD 不一致时的处理**：按 `docs/design/app-architecture.md` 与代码最新审计为准；涉及产品行为的部分以新 `docs/prd/iris-app.md` 与 `docs/prd/session-workspace.md` 为准。

---

## 一、产品组成与技术映射（迁移自原 PRD 第一节）

`iris-app` 是一个桌面与局域网协作智能体：**顶栏 + 左侧「智能体与会话」常驻侧栏（可收起）+ 聚焦会话流 + 输入框**（右侧可选内嵌浏览器面板）。
用户可以在对话时选择跟本机默认卡 `iris`、其他本地智能体卡、或已配对对端 Iris App 的共享卡对话；
所有智能体共享统一的 `agent_ref` 寻址空间，每个启用了 `allow_delegate` 的智能体都具备 `agent_list` 与 `delegate` 工具，
既能开子代理，也能与其他本地卡或已配对远端卡对话。卡片创建/配置、策略与设置都在对话中通过工具完成；
默认卡 `iris` 永远存在、不可删除。模型能做什么由**会话作用域绑定的策略集**决定，`allow / ask / off` 逐工具配置，
`ask` 的工具在对应会话或来源明确的协作审批区弹审批。上下文放不下时归档进 `memory/`。

前端是 React 19 + Vite + Tailwind 4 + shadcn/ui + AI Elements；后端就是唯一 Tauri 应用 `crates/desktop`（包名与二进制 `iris-app`，库 `iris_app`）。
`infer`、`khala`、`boxes`、`skill` 作为库挂在同一宿主进程的回环端口下；另有一个**独立的对端 HTTPS 监听器**专门服务局域网配对后的 A2A 协作。

## 二、不变量的技术映射（迁移自原 PRD 第二节）

1. **单条聚焦会话流，但可切换/新建对话对象与多个会话**。界面左侧为**字面意义上的常驻「智能体 + 会话」侧边栏**（默认展开，可用顶栏小按钮收起并记住折叠状态）；不设多标签栏。每条会话记录绑定一个规范 `agent_ref` 和该会话自己的 `contextId`（本地卡上下文在本地 infer，远端卡上下文在远端 infer）。支持新建会话、切换历史会话与清空**当前这一条**会话，不再限制「全应用只能有一个会话」。
2. **所有能力优先接入对话**。工具、沙箱、图谱、技能、记忆、卡片配置（`card_*`）、策略与配对协作能力都能通过工具或会话内入口完成；卡片的新建、改提示词/模型/温度/MCP/共享开关走对话里的 `card_*` 工具。配对 PIN 输入、敏感审批与设备解绑确认必须提供清晰的人机确认弹窗/卡片（不能只靠模型一句文本就自动输 PIN 或自动解绑）。
3. **四个业务模块仍是库；端口边界只有两个层级**。`infer` / `khala` / `boxes` / `skill` 在一个宿主进程的 tokio 运行时里跑；本地回环监听器按前缀挂 `/infer`、`/khala`、`/boxes`、`/skill` 并强制只绑回环地址。局域网对端只连宿主另开的**对端 HTTPS 监听器**（见 `peer.md`），上面不挂任何本地管理或业务 MCP 路由。宿主还会启动 `infer` 的本机 UDS（`serve_uds`），供内部 `delegate`、`allow_self` 与 khala 派发使用。
4. **推理与上下文归 infer，界面快照归 app**。
   - 本地卡会话：模型上下文与任务归本地 `infer`（`infer.db` / `tasks.db`）；
   - 远端卡会话：模型上下文与任务归**远端机器的 infer**，本地宿主只是官方 A2A 客户端，不伪造或中转本地上下文；
   - app 只存按会话划分的界面消息快照、`agent_ref`、`contextId`/`taskId` 指针、当前策略与归档设置。
5. **策略只能由人应用，且按作用域隔离**。模型可以新建策略集，但只能落进待选列表，由用户在弹窗里选；模型不能切换自己正在用的策略集。「本会话始终允许」的审批记忆**绑定到具体会话作用域**（本机 `conversation_id` 或对端 `peer:<peer_id>` + 会话标识），重启失效，绝不跨会话或对端共享。
6. **密钥与身份不被终端读写**。API key、设备身份种子、TLS 私钥与对端 token 文件落 0600；`config.json` 不含任何密钥。`local_shell` 的 Landlock 必须同时限制**写**与对敏感密钥目录的**读**（见 6.4），不能只靠文件权限位防同用户模型 shell 读取。
7. **本机与外部写默认要审批，沙箱内执行对本机默认开放，对远端从严默认**。本机层（`local_*`）与 `settings_set` 默认 `ask`；本机会话的沙箱 `shell`/`fs_*` 默认放行，`sandbox` 参数指定沙箱名（默认 `default`）。卡片管理 `card_list/card_get` 默认 `allow`，`card_create/card_update/card_delete` 默认 `ask`；删除 `iris` 即使策略 `allow` 也被 infer 拒绝。沙箱 `default` 永远存在且不可删。
   **对端会话不适用本机默认放行**：对端会话使用服务端注入的独立工具作用域与对端策略（见 4.4，`tool_policy` 默认 `{"*":"off"}`），**默认不挂载任何宿主 MCP 工具**（`local_*`、`memory_*`、`settings_*`、`policy_*`、`sandbox_*`、`skill_*`、khala 裸名工具一律默认不给，`card_*` 永不挂载）；原生 `delegate`/`agent_list` 是否给由 `allow_delegate` 单独控制。
8. **密钥与凭据的分工清晰**。API key 写 `<数据目录>/infer/provider.key`（0600，实际 `cards_db` 同目录）；`peer/` 下身份种子、TLS 私钥、出站 token 文件均 0600；入站对端 token 在 `peers.db` 只存 SHA-256 哈希。本机模块 Bearer 凭据只在内存生成、不落盘。
9. **不设推理预算，只做取消与入口准入**。没有步数、回合、上下文窗口、token 预算、单任务超时的硬上限；上下文快满时归档而非静默截断；用户或对端显式取消走 A2A `CancelTask`。对端监听器按 peer 限制同时运行任务数属于入口准入，不改变单次任务预算规则。
10. **不造轮子**。界面组件用 shadcn/ui 与 AI Elements；A2A 用 `a2a-lf` / `a2a-server-lf` / `a2a-client-lf` 与 `core::a2a`、`A2aCardBuilder`；MCP 用 `rmcp`；TLS 用 `a2a-server-lf::tls`；发现用 mDNS（`mdns-sd`）；PIN 用 SPAKE2 PAKE 实现；不自造协议或密码学原语。
11. **Linux 优先验收**。验收在 Linux（Fedora）上做；对端 TLS 与标准 A2A 客户端本身保持跨平台结构，其他平台支持随宿主 Tauri 目标后续验证。

## 三、界面实现约束

### 3.1 布局与视觉参数

顶栏下方主区域为左右分栏：**左侧常驻侧边栏（默认展开，宽度 `clamp(200px, 20vw, 244px)`，`relative` 正常文档流、`bg-background/72 backdrop-blur-md` 透光磨砂底，`AmbientDotField` 铺满整个窗口底层含顶栏与左栏背后，可通过顶栏最左侧小按钮收起）**；右侧主列保持原有的纵向结构：**会话流（占满剩余高度，`min-w-0` 不溢出，内容宽上限约 760px 居中）→ 输入框（底部固定）**；右侧可选展开内嵌浏览器面板。**左栏在包括窄窗口在内的任何宽度下都必须使用正常文档流布局（`relative` flex 子项，禁止 `absolute`/`fixed` 浮层或遮罩），绝不模态遮挡右侧主会话区；窄窗口下左栏自适应收窄，需要更大空间时由用户点顶栏按钮主动收起左栏**。设备配对仍通过顶栏「设备」按钮打开弹窗，不提供「智能体与会话」模态弹窗。

- **顶栏**：应用名「Iris」、连接状态点、**收起/展开左栏小图标按钮 + 当前智能体名称与来源标签**（点击在左栏收起时重新展开左栏）、**浏览器面板开关**（在主窗口内展开/收起内嵌浏览器视图，默认所有浏览器画面与 Tab 1/2/3 都渲染在 Iris 这同一个窗口里）、当前模型名（远端目标时显示「对端推理」并提示模型归对端管）、工具与策略按钮、**设备与配对按钮**（打开设备弹窗：顶部是**「允许局域网直接配对（免 PIN）」开关**及开启时的警示文案，下面是「附近的 Iris / 待连接候选」（mDNS 发现 + 对端引荐导入，支持勾选后「一键连接」与「从对端导入设备」）与「已配对设备」列表（权限、解绑、查看该对端的对端列表））、设置按钮（打开模型 provider 配置表单）、归档当前话题按钮、清空当前会话按钮。
- **会话流**：展示当前会话（按 `conversation_id` 标识）的消息。用户消息右对齐方框片段，助手消息左对齐，含思考块、过程分段（Segment）自动折叠与 Delta 式摘要：仅模型直接输出的正文永久展示；连续思考与工具合并为过程分段，只有流式进行中的末尾分段临时展开；折叠态与展开触发器均为无边框无底色纯文本短语行（精简为「调用了 N 次工具，思考了 M 次 ›」，箭头紧跟文字），思考只是纯文本下拉加内容缩进、不套卡片，分段结束（正文出现或回合结束）立刻 A→B 收成一行；运行中的工具横向多列并排体现并行感，完成即自动占满整行（手动点开详情也占整行），位置重排用 motion FLIP 平滑过渡；偏好折叠可手动展开，未决审批强制可见；小圆角磨砂工具灯箱（卡片 6px、按钮 4px）+ `tail -1`，代码与 JSON 采用单色主题墨色染色（靠字重区分键名，不用多色语法高亮），审批在卡内底边呈现。流式输出时自动吸底，离底时出现「回到底部」按钮。
  - **对端会话进统一列表（不跑隐藏后台黑盒）**：对端通过 A2A 调本机共享卡时，宿主以 `(peer_id, contextId)` 为键建立或复用一条正式会话记录（`origin="peer"`、`peer_id`、`peer_name`），与「我的会话」一起出现在同一个会话列表中。用户点开这条会话即可实时看到对方的任务消息、本机模型的思考与正文、工具卡；其中触发 `ask` 的工具审批直接渲染在该会话的工具卡内（复用 `Confirmation`），不再使用独立审批弹窗。
- **输入框**：textarea + 发送（当前会话流式中变停止）。Enter 发送、Shift+Enter 换行。输入框为空且会话为空时，上方显示四枚建议胶囊（例如「列出可用的子代理和远端智能体」「新建一个负责写测试的子代理卡片」「附近有哪些已配对的 Iris」）。

### 3.2 组件映射与视觉参数表（shadcn/ui + AI Elements）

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
| 左侧栏（本机/远程 Radio + bento + 会话） | `<aside>`（`relative` 正常流、透光磨砂底）+ `ui/Button` 实现的 `role="radiogroup"`/`radio` + bento 网格（34px 卡高、`max-h-[114px]` 约 3 行内滚动、副标题不显示原始 `default` 值）+ `+ 新建` 按钮 + 按 `updated_at` 纯倒序会话行（固定 6px 状态点占位槽保证标题左轨全行对齐、右侧「外」小提示与时间、`hover/focus-within` 垃圾桶绝对定位替换并内联二次确认） |
| 设备与配对弹窗 | `Dialog` + 紧凑分段按钮切换（配对发现 / 已配对设备）+ `ui/switch`（免密开关）+ `ui/checkbox`（候选与 delegate）+ `ui/select`（引荐导入来源与 ACL 权限预设）+ `Badge`；UI 原语的 `cn` 统一走 `@/lib/utils`（`twMerge`）保证 `className` 覆盖生效；内嵌浏览器实例切换与策略集切换均用 `ui/select`；工具三态切换用 `ui/button-group` |
| PIN 显示与输入弹窗 | `Dialog` + 大号等宽 PIN 展示 / `InputOTP` 或 6 位数字 `Input`（限 6 位 ASCII 数字）+ 倒计时 |
| 会话选择面板中的对端待批角标 | 会话行内 `Badge`（如「待审批 1」）+ 顶栏小型待确认入口按钮（点击直接跳到对应会话） |

主题与视觉语言：shadcn/ui 中性色板（暗色略偏冷深底），CSS 变量写进 `src/index.css` 的 `:root` 与 `.dark`，亮/暗默认跟随系统，顶栏提供深浅色手动切换按钮（记住用户选择到 localStorage）。全界面采用克制小圆角仪器风（卡片/弹窗 `6px`、按钮与输入控件 `4px`、气泡 `6px`，光效画布圆角同步跟随卡片圆角），按钮整体收小一档（常规按钮 26–28px 高、图标钮 22–26px、顶栏图标钮 26×26px），**精细、紧凑、极简**（字号 12px 主信息 / 11px 次级信息、克制留白、无冗余说明段落与徽章堆砌）。**所有二次确认**（免密开启、批量配对、解绑设备、清空会话）一律用界面内非阻塞确认（行内确认小条、行内二次确认或小型 `Dialog`），禁用原生 `window.confirm`/`alert`（Tauri WebView 兼容性差且会阻塞 JS 线程）。**图标统一采用 MingCute 圆润线性（`mingcute` 的 `-line` 变体，非实心 `-fill`）**，通过 `src/components/icons.tsx`（底层 `@iconify/react` 本地内联渲染 `src/lib/icon-data.json`）导出统一组件，不走外网 CDN（工具提示符保留矢量 `>_` SVG，不使用字体字符 `➜`）。

### 3.3 AI 组件统一迁移与防原生控件

**AI components 统一迁移与防原生方框**：界面组件统一基于 `src/components/ai-elements/`（`message`、`reasoning`、`tool`、`confirmation`、`prompt-input`、`suggestion`、`shimmer`、`code-block`、`conversation`）与 `src/components/ui/`（button、badge、select、dropdown-menu、dialog、command、input-group 等）承载，不自造平行重复控件；**全界面禁止露出原生 `<select>` 方框**（下拉菜单/下拉框一律用样式化 Radix Select 或 DropdownMenu/Command 弹层）。

**蓝色柔光重点色与「透光」质感**：
- 蓝色发光不再只给工具卡：作为统一重点色延伸到侧栏当前选中会话行、radio 激活段、左栏 bento 选中智能体卡、主按钮 focus/active、浏览器面板开启态等重点组件。
- 复用 `src/index.css` 的 `--glow-a` 变量与 `focus-atmosphere.tsx` 光效体系（UI 重点色浅色固定 `#5b8def`、深色 `#6ec6ff`，由 `GLOW_CONFIG.accentLight/accentDark` 提供；派生变量 `--glow-border`/`--glow-border-strong`/`--glow-shadow`/`--glow-shadow-soft`/`--glow-inner` 与共享类 `.btn-glow`（`Button` `variant="glow"`）/`.iris-glow-selected`/`.iris-glow-row`/`.top-icon-active` 为全界面统一蓝光来源；工具运行画布灯膜色温仍由 `lightColor`/`darkColor` 控制，禁止全局 `border-radius: ... !important` 覆盖），**降低突出度、不突兀**：边框混入低比例光色（如 15–22% `color-mix`）、外/内光晕低透明度柔和扩散，浅色模式同样用低饱和清透蓝柔光；不做硬亮边、强阴影或呼吸闪烁；`input-available` 运行中工具灯膜保留并与之协调。
- **透光感**：顶栏、左栏、卡片、弹窗与下拉弹层背景适度半透明并配轻微 `backdrop-blur`（如 `/80`–`/95` 透明度底色、`backdrop-blur-md`），边框细而淡（`border-border/50`–`/70`），让底层点阵与柔光隐约透出，同时文字对比度保持清晰可读；静止后停止后台绘制循环的节能约束不变。只有 `input-available` 运行中的工具卡显示灯膜，色温随模式对应：**深色模式用冷色灯膜（默认 `#6ec6ff` 冰蓝青），浅色模式用暖色灯膜（默认 `#ffbe7a` 琥珀暖）**，均为单色明暗、不做互补色渐变（外雾 0.28/32px/blur28、内导光 0.15/13px/blur12、切边线 0.24、呼吸幅度 0.18/速度 0.7、关闭蚀刻微点）。周围常驻波点按当前模式的灯色交叉淡化点亮（强度 0.24、半径 180px，不闪烁）。展开/收起与完成收起均直接 A→B 切换内容高度，无弹簧补间；全部静止后停止后台绘制循环。
中文界面；字体 `Noto Sans SC`（正文）+ `Geist Mono`（代码、工具名）。

### 3.4 交互实现约束

- **首次打开且模型未配置**：本地会话流里出现模型配置表单（模型名、base URL、API key），保存后开始本地会话。即使模型未配，默认卡 `iris` 也已存在于本地目录；选择未配好 provider 的本地卡发送消息会得到明确的「模型未配置」提示。
- **左侧栏（本机/远程 Radio + bento + 会话列表）**（已作废：侧边栏改为围绕主工作台的导航，见本文件第十二节第 1 项与新 `docs/prd/iris-app.md` 3.2；以下为历史记录）：
  - **Radio 语义（定稿）**：**「本机」= 我自己发起的会话**（`origin !== "peer"`，无论目标是谁）；**「远程」= 别的电脑在我这台电脑上跑起来的会话**（`origin === "peer"`，对方通过 A2A 调我的共享卡产生）。只有「本机」模式显示本机智能体 bento 与「+ 新建」按钮；「远程」模式只显示简短说明与远程会话列表。
  - **远端智能体不是独立会话**：我调用外部电脑的智能体统一走本地会话里的 `delegate` 子代理工具（工具卡展示目标 `agent_ref` 与返回结果）；`POST /api/conversations` 拒绝 `peer:` 目标（返回 400 提示改用 `delegate`）。
  - **谁执行谁审批**：对方在我这台电脑上跑远程会话时，能用哪些本机工具、哪些需要审批，全部由**我这台执行方**在设备弹窗里为该对端配置（「会话权限」三态 `ToolBento`，`fallback="off"`，保存到 `PUT /api/peers/{peer_id}` 的 `tool_policy`，并实时同步到运行中的对端作用域）；`ask` 工具在该远程会话的工具卡内由我批准，外部调用方只等结果。
  - **收起与展开**：默认展开（宽 `clamp(200px, 20vw, 244px)`，`relative` 正常流、`border-r border-border/55`、`bg-background/72 backdrop-blur-md` 透光磨砂底）；顶栏左侧 `PanelLeft` 小图标按钮切换并写入 `localStorage`（快捷键 `Ctrl/Cmd+B`）。
  - **第一层：Radio 切换「本机 / 远程」**：侧栏最上方为 `role="radiogroup"` 的两段 radio（「本机」「远程」），复用紧凑分段样式（整宽均分）。「本机」= 我发起的会话（`origin !== "peer"`），下方 bento 只列本机智能体（`kind !== "peer"`）；「远程」= 别的电脑在我这台电脑上跑的会话（`origin === "peer"`），不显示 bento 与新建按钮，只显示说明与远程会话列表。打开某会话时 radio 跟随它的来源；手动切 radio 只改变筛选，不关闭当前会话。
  - **第二层：紧凑 bento 智能体选择 + 新建按钮（禁原生下拉框）**：radio 下方**禁止原生 `<select>` 下拉框**，改为紧凑的 **bento 小卡片网格**展示当前 radio 组的智能体（1–2 列自适应紧凑排布，每卡只显示智能体名称与极短副说明，尺寸约 30–36px 高，最多显示前若干张或限高内滚动 `max-h-[150px]`，不堆多个徽章）。点击 bento 卡**只选中「待新建的目标智能体」**（低浓度蓝色柔光描边高亮），**不创建也不切换会话**；其下/旁常驻一个极简「+ 新建」按钮，点击才用选中的 `agent_ref` 调 `POST /api/conversations` 新建会话并切到它。当前打开某会话时 bento 选中卡同步指向该会话的智能体；切 radio 只改左栏筛选与 bento 范围，不关闭当前会话。
  - **第三层：纯时间倒序会话列表**：再往下是**一整条按 `updated_at` 倒序排列**的会话列表（不再按我的/对端拆成两组打断时间顺序），过滤当前 radio 对应的来源（本机= `origin !== "peer"`，远程= `origin === "peer"`）。每行单行：小状态点（仅待审批琥珀点或运行中绿点时出现）+ 标题（截断）+ 右侧来源设备名（远程会话）+ `N 分钟前` 小时间；**不再出现可点击跳转的智能体行**。删除图标平时隐藏、悬停替换时间位置出现，点击后行内二次确认。
  - **「会话」列表规则补充**：会话列表保持纯时间倒序、只负责打开；智能体选择只在上方 bento 区与「新建」按钮中完成，不在列表里混入智能体按钮。
- **发送消息**：前端调宿主 `POST /api/chat`，body 为 `{"conversation_id": string, "text": string}`（目标智能体由该会话记录里的 `agent_ref` 决定，前端不能在同一 `conversation_id` 中途偷换目标；要换目标需新建会话）。响应为 SSE，事件带 `conversation_id`，界面只把属于当前打开 `conversation_id` 的事件渲染进当前流，其余会话的事件更新其后台状态/未读提示。本地卡与远端卡的具体路由见第八节。
- **取消**：点停止调 `POST /api/chat/cancel`，body `{"conversation_id": string}`，只取消该会话当前正在跑的任务（向本地或远端 infer 发 `CancelTask`）。
- **审批（本机会话内）**：模型调用处于 `ask` 的工具时，宿主向该会话的 SSE 推 `approval` 事件并保存该会话作用域的待审批状态；该工具的 `Tool` 卡片下显示 `Confirmation`，按钮对应线上的 `Decision` 序列化值 `once` / `session` / `deny` 回 `POST /api/approval/{id}`（body `{"decision": ...}`）。拒绝时把 `{"error":"用户拒绝"}` 作为工具结果回给模型继续推理。「本会话始终允许」只对该会话作用域生效。
- **审批（对端会话，会话内就地处理）**：对端任务作为一条 `origin="peer"` 的正式会话写入统一会话存储（按 `(peer_id, context_id)` 复用），其工具卡、思考与正文都写入这条会话自己的 `messages`（绝不写进本机主人的其他 `conversation_id`）。触发 `ask` 的工具在该会话内将 `ToolPart` 置为 `approval-requested` 并附随机 `approval.id`，界面渲染标准 `Confirmation` 卡，用户选 `once`/`session`/`deny` 后 `POST /api/approval/{id}`，工具结果回到正在等待的对端推理循环。顶栏与会话列表只额外显示「待审批 N」计数角标（点击跳到对应会话），不另设审批中心弹窗。
- **围观、介入与取消对端会话**：前端每 1.5–2 秒轮询会话摘要列表（获取新出现的对端会话、`pending_approvals`、`running` 状态），并在当前查看 `origin="peer"` 会话且本地未在 SSE 流式时轮询 `GET /api/conversations/{id}` 更新消息快照。本机主人点「停止」调 `POST /api/chat/cancel` 取消该对端任务；本机主人也可以在该会话输入框发消息介入（作为该会话的一条用户消息标注 `[本机操作员]` 进入模型上下文，**仍使用该对端会话原作用域与 `tool_policy`**，绝不因主人插话而把会话升级成本机全权工具；需要全权本机工具请在自己的「我的会话」里操作）。删除一条对端会话记录会先取消其在跑任务，对端下次发起新 `contextId` 会建立新会话记录。
- **工具卡统一为终端格式**：第一行是命令（`shell` 直接显示真实命令，参数跟在命令后，空参数 `{}` 不占行），下面是 stdout（JSON 行内着色，洗掉协议标签）。运行中展开实时输出并发光；完成后收成 `tail -1` 一行结果且光效退场；审批中的工具只显示一行命令，下方挂 `Confirmation`，不加光效。`delegate` 工具卡额外显示目标 `agent_ref` 与返回的 `context_id`/`task_id` 摘要，方便看出它在跟哪个智能体说话。
- **卡片管理**：不在界面提供复杂的卡片字段表单页；卡片的新建、提示词/模型/温度/MCP/共享开关修改、非主卡删除由对话里的 `card_*` 工具完成（`card_create/update/delete` 默认 `ask`）。顶栏选择器在每次卡片变更后刷新本地卡列表。
- **配对交互（先看本机/对方开关）**：
  - **免配对码开关**：设备弹窗顶部有「允许局域网直接配对（免配对码）」开关，默认**关**（`peer.open_pairing=false`）。打开后显示醒目警示「开启期间局域网内任何设备都能直接与你配对，建议组网完成后关闭」；只有人点这个开关才生效（模型工具不能改它）。
  - **对方要求 PIN（对方开关关闭，`mode="pin"`）**：
    - 作为**发起方 A**：A 弹出 PIN 输入框与 120 秒倒计时，提示「请输入对方屏幕上的 6 位数字」→ 用户输入并确认 → 前端调**本机回环** `POST /api/peers/pair/{pair_id}/pin` → SSE/轮询获取结果。
    - 作为**被配对 B**：B 弹出配对卡片**显示 6 位 PIN**、A 自报名称与公钥短指纹、剩余有效时间与「取消配对」按钮；B 无需输入数字，验证通过自动变为「已与 A 配对」。
  - **对方允许直接配对（对方开关打开，`mode="open"`）**：手动单台配对时 A 弹出「直接配对（无需配对码）」确认按钮，点击后调 `POST /api/peers/pair/{pair_id}/confirm-direct` 自动完成握手；B 不弹 PIN 框，只在通知区显示非阻塞的「`<设备名>` 已通过直接配对加入」提示（可在设备列表解绑）。
- **一键导入与批量互连**：
  - 在已配对某台设备 B 上点「查看它的设备列表」或「导入它的对端」→ 宿主调 `POST /api/peers/import` 把 B 的对端引荐写入候选列表（界面立刻多出这些待连接设备，标注「由 `<B名>` 引荐」和预估的「免密直连 / 需配对码」徽标；预估仅来自公开描述提示，最终以握手为准）。也有「一键导入（同步所有已配对设备的引荐）」按钮。
  - 用户勾选候选设备（或点「一键连接全部未配对」）后，界面弹**一次**批量确认框列出目标数量与预计需要输 PIN 的数量 → 确认后调 `POST /api/peers/batch-pair`：开免密的目标自动直连配对成功；没开免密的目标在其自己屏幕弹出各自 PIN，并在 A 的**批量配对面板**里集中出现一排「目标名称 + 6 位 PIN 输入框」供用户逐个填入提交。
  - 五六人组网完成后，各自把免配对开关关掉，已建立的互信和卡片连接不受影响。
- **清空当前会话**：确认后调 `POST /api/conversations/{id}/reset`：取消该会话在跑任务，清掉该会话界面消息并把 `context_id`/`task_id` 置空（下一条消息开新上下文），不动其他会话、不动 `memory/`。默认卡 `iris` 本身不会被清空操作删除。

## 四、工具路由与参数契约

### 4.1 工具总表（MCP 业务/管理工具 + infer 原生编排工具）

本地会话的业务工具经会话作用域 MCP 提供给 infer（请求 `iris.mcp` 指向回环 MCP，并带**本会话专属作用域凭据**）；
`agent_list` 与 `delegate` 是 infer 原生注入的 A2A 编排工具（不经 MCP，所有 `allow_delegate=true` 的卡默认都有）。

| 层 | 提供方 | 工具 | 参数与规则 |
| --- | --- | --- | --- |
| 沙箱层 | `boxes`（租户 MCP `/boxes/tenants/<sandbox>/mcp`） | `shell`、`fs_read`、`fs_write`、`fs_list`、`fs_stat`、`fs_mkdir`、`fs_remove`、`fs_edit` | 沙箱内 `/workspace`；宿主为 `boxes` 工具注入可选 `sandbox` 参数（本机会话默认 `default`）；转发前剥掉该参数并按作用域路由校验 |
| 沙箱管理 | 宿主内置（进程内 `boxes::service::Service`） | `sandbox_list`、`sandbox_create`、`sandbox_info`、`sandbox_delete` | `sandbox_create(name)`：创建沙箱与工作目录；`sandbox_delete(name)` 删除非 `default` 沙箱；**不对对端会话开放** |
| 本机层 | 宿主内置（`local_tools` / `core::dir_ops`） | `local_shell`、`local_fs_read`、`local_fs_write`、`local_fs_edit`、`local_fs_list`、`local_fs_stat`、`local_fs_mkdir`、`local_fs_remove` | `local_shell` 受 Landlock 写与读双重白名单限制（见 6.4）；`local_fs_*` 限在本机工作目录根内；**默认只对本地会话作用域开放** |
| 记忆层 | 宿主内置 | `memory_write`、`memory_search`、`memory_read` | 见第五节（写本机 `memory/`；对端会话默认不开放） |
| 技能层 | `skill`（`/skill/mcp`，`Dangerous` 面） | `skills_list`、`skill_load`、`skill_read`、`skill_validate`、`skill_create`、`skill_write`、`skill_write_file`、`skill_delete` | 默认四根 `writable=false`，所以 4 个写/删工具虽在面内但会因只读根拒绝；写/删在 `standard`/`strict` 默认 `ask` |
| 图谱层 | `khala`（`/khala/mcp` 读 15 个、`/khala/write/mcp` 写 **26** 个） | 读 15 + 写 26（`list_graphs`、`create_graph`、`add_node`、`run_graph` 等） | 与 `docs/prd/khala.md` 工具表一致；写 26 在 `standard`/`strict` 默认 `ask`；节点作用域不自动挂这些面 |
| **浏览器层（目标新增，共 17 个）** | 宿主浏览器 MCP **`/api/browser/mcp`**（内部用 CDP 控制主机原生 Chromium/Chrome，不进沙箱） | `browser_open`、`browser_list`、`browser_close`、`browser_focus`、`browser_tabs`、`browser_open_tab`、`browser_switch_tab`、`browser_close_tab`、`browser_goto`、`browser_read`、`browser_click`、`browser_type`、`browser_press`、`browser_screenshot`、`browser_handoff`、`browser_fill_password`、`browser_cdp` | 经 `iris.mcp` 追加 `McpConfig` 下发；多实例独立 profile、实例内多 Tab；U盾/摄像头/控件走主机原生能力；详见 `docs/prd/browser.md` |
| 设置与策略 | 宿主内置 | `settings_get`、`settings_set`、`policy_list`、`policy_get`、`policy_create` | `policy_create` 只新建不改 `active`；对端会话**默认全不开放**（含 `settings_get`，仅在该对端 `tool_policy` 显式设为 `allow`/`ask` 时才挂载） |
| **卡片管理（目标新增，共 5 个）** | 宿主作用域 MCP 内置（底层调本地 infer `Registry`/`/cards`） | `card_list`、`card_get`、`card_create`、`card_update`、`card_delete` | 仅 `card_admin=true` 的会话作用域可见（本机主会话默认 true；对端会话恒为 false）。详见 4.4 |
| **A2A 编排（infer 原生，各 1 个）** | `infer`（`allow_delegate=true` 时按任务动态注入） | `agent_list`、`delegate` | 参数与目标 ACL 见 `docs/prd/infer.md` 5.2；本机各张卡（含子代理卡）、本卡自委派以及已配对远端卡与远端子智能体都通过 `target` 寻址 |

本机层一律 `local_` 前缀，沙箱层保留裸名，二者不撞名。原生 `delegate`/`agent_list` 不与任何 MCP 工具重名；若用户给卡片配置了同名 MCP 工具会按 `DuplicateTool` 明确失败。

### 4.2 工具与策略（顶栏弹窗）

右上角「工具与策略」按钮打开弹窗（管理**本机本地会话**的策略集；对端权限在设备弹窗里单独配置）：

- 顶部：策略集切换（`strict` / `standard` / `relaxed` / `open` + 自定义）与「另存为策略集」。
- 主体：可滚动的工具长列表，分组标题为：本机 / 沙箱 / 沙箱管理 / 卡片管理 / 浏览器 / 记忆 / 技能 / 图谱 / 设置。每行：工具名、说明、右侧三态切换；每分组可批量「全设开 / 全设审查 / 全设关」。
- 三态：`allow`（直接执行）、`ask`（弹审批）、`off`（不进该作用域 MCP 的 `tools/list`，调用也拒）。原生 `delegate`/`agent_list` 也在此列表显示（`off` 时通过 infer 工具过滤钩子不注入；`ask` 对委派动作本身按放行处理并在界面注明「内部工具仍按各自策略审批」）。
- 状态存 `<数据目录>/config.json` 的 `policy.sets`（`config.json` 版本升级时把新增的 `card_*` 与 `delegate`/`agent_list` 键按预设补齐，不覆盖用户已显式修改的键，沿用 `upgrade_builtin_entries` 机制）。

### 4.3 沙箱命名空间

- 一个沙箱 = 一个 `boxes` 租户 = 一个容器 + 一个工作目录（`<数据目录>/boxes/workspaces/<name>`）。
- `default` 沙箱永远存在：应用启动时确保其容器就绪（`reconcile`），退出不自动删除，下次启动接管；宿主 `sandbox_delete("default")` 永远拒绝。
- 本机多个本地会话默认可共用 `default` 沙箱，也可在会话作用域配置默认沙箱名；不同会话共用同一沙箱时 `/workspace` 文件互相可见，界面在沙箱标签上显示当前默认沙箱名。
- 沙箱工具默认不弹审批（本机作用域下 `boxes` 层策略为 `allow`）。

### 4.4 卡片管理工具、会话作用域 MCP 与对端工具策略

#### `card_*` 工具契约（恰好 5 个，计数测试锁定）

| 工具 | 参数 | 行为契约 |
| --- | --- | --- |
| `card_list` | `query?`（可选过滤） | 返回 `{cards:[{...脱敏InferAgent, revision}]}`（`revision` 为 infer 返回的整数版本号） |
| `card_get` | `id*` | 返回单张脱敏后的 `InferAgent` 与 `revision`；不存在返回工具错误 |
| `card_create` | `id*`, `name?`, `description?`, `model?`, `system_prompt?`, `temperature?`, `allow_delegate?`（默认 true）, `shared?`（默认 false）, `mcp?` | `default` 恒为 false（显式传 `true` 报错）；`allow_self` 默认 false；校验同一卡内 `mcp[].name` 不重复；底层调 infer 创建并校验；成功后返回脱敏 spec 与 `revision` |
| `card_update` | `id*`, `patch*`, `remove_mcp?`, `expected_revision?` | `patch` 为部分 `InferAgent` 字段（禁止含 `id` 或含了与 `id` 不同则报错；`id=iris` 时 `default:false` 被拒）。`patch.mcp` 若给，是**按 `mcp.name` 合并的补丁列表**：同名更新/新增、未提及的旧 MCP 保留不动；`remove_mcp` 是要删除的 server name 列表（在合并后执行）。给 `expected_revision` 则调 infer `PATCH` 乐观校验，不符返回 409 工具错误；成功返回脱敏新 spec 与新 `revision` |
| `card_delete` | `id*` | 先取消该卡相关运行任务再由 infer `Registry::delete` 删除；`id="iris"` 即使策略 `allow` 也返回错误（说明默认卡不可删） |

- **凭据脱敏与 `"***"` 还原硬规则**：
  - 输出脱敏统一调 infer 的 `redact_card_spec`：`mcp[].authorization` 与 `mcp[].headers` 各 value 变为 `"***"`；`url` 中的 userinfo 密码去掉或打码，query 参数名含 `token`/`key`/`secret`/`auth`（大小写不敏感）的值打码为 `"***"`。
  - `card_update` 合并 `patch.mcp` 时按 **`mcp.name`** 找回旧列表中的同名元素：该元素 `authorization == "***"` → 保留旧 `authorization`；其 `headers` 中某个 key 值为 `"***"` → 保留旧元素同 key 的值（若是**新出现的 key** 却给 `"***"` 则报参数错误，无从恢复）；字符串 `""`（空串）表示**清除**该项凭据；其他非 `"***"` 值按新值使用。新加的 server 若给 `"***"` 同样报参数错误。这样既不泄露秘密也不靠数组下标猜对应关系。
  - `revision` 是数据库单调递增整数版本，**不是** spec 或秘密的哈希，模型拿到它无法离线穷举验证秘密。
- `card_*` 只在本机作用域 MCP（loopback）提供，且要求该 MCP 作用域凭据绑定 `card_admin=true`；对端端口永不挂载它。

#### 会话作用域 MCP（解决多会话与多对端混用）

- **地址与凭据固定形式**：所有会话作用域共用回环地址 `http://127.0.0.1:<本地端口>/api/mcp`，凭据放在 `McpConfig.authorization = "Bearer <scope_token>"`（32 字节随机不可猜测 token）。**禁止**把 `scope_token` 放进 URL path 或 query（`McpConfig` 的 URL 打印不脱敏）。作用域只能由服务端根据该 Bearer token 查出，模型与外部请求参数都不能自报身份切换作用域。
- 每个 MCP 作用域在内存 `ScopeRegistry` 中绑定：`{scope_id: String（"sc_<16hex>" 全局唯一）, kind: LocalConversation(conversation_id, context_epoch) | PeerSession(peer_id, context_id), token: String, card_admin: bool, tool_policy_map: BTreeMap<String, PolicyValue>, sandbox_allow: Option<Vec<String>>（None=不限定名，Some=只准列表内）, default_sandbox: String, session_allowed: BTreeSet<String>, inheritable: bool}`。浏览器 MCP `/api/browser/mcp` **复用同一个会话 `token`** 查 `ScopeRegistry`（只允许 `LocalConversation`），再按实例上的 `allowed_scopes`（存 `scope_id`）过滤可操作的浏览器实例（见 `browser.md` 第 4 节）。
  - 只有上述两种 `kind`（**没有单独的 `Subagent` kind**）：本地 `delegate` 子代理**直接复用父会话的同一个作用域 token**，权限与 `session_allowed` 完全继承父会话，不升权也不另立审批策略。
  - **对端 scope 缓存键与 contextId**：对端门控在 `SendMessage`/`SendStreamingMessage` 进 infer 前已保证 `message.contextId` 非空（空则生成新随机值写入标准字段），故作用域字段 `context_id` 在首条请求起就确定；对端 scope 以 `(peer_id, context_id)` 为键缓存复用同一 token，跨轮「本会话始终允许」不丢。
  - **本机会话 reset/删除**：调 `POST /api/conversations/{id}/reset`（或删除该会话）时，递增该会话 `context_epoch`、使旧 `scope_token` 在 `ScopeRegistry` 中失效，并**清空该会话全部 `session_allowed`**，确保新上下文不带旧放行记忆。重启时所有 `ScopeRegistry` 与 `session_allowed` 全部清空重建。
- **可继承标记只在服务端账本**：本地会话注入的宿主 MCP 在 `ScopeRegistry` 里标 `inheritable=true`；对端会话的作用域 MCP 标 `inheritable=true`（子代理继承父会话受限范围）但 `card_admin=false`；khala 的节点 MCP 与外部调用方自报的 MCP **不在 `ScopeRegistry` 注册**，infer 查表查不到就绝不继承给子代理（对应 `infer.md` 5.2）。
- **工具事件归因**：infer 为本任务连接服务端 `iris.mcp` 时自动带上内部头 `X-Iris-Task-Id` / `X-Iris-Context-Id`（仅回环 MCP 可见，且只用于把 `tools/call` 归到哪个任务下显示，**不**改变权限）。工具卡、运行状态与 `ask` 审批写入该 scope 对应的会话账本：本机会话与对端会话都写入各自 `conversation_id` 的 `messages` 快照（附 `task_id` 供把子代理工具折叠到对应委派下）；区别只在于会话列表里 `origin="local"` 归入「我的会话」、`origin="peer"` 归入「对端会话」并带来源设备徽标。

#### 对端会话默认工具策略

- 对端通过 A2A 调本机共享卡时，服务端为该 `(peer_id, contextId)` 注入专属 MCP 作用域（`card_admin=false`、`tool_policy_map` 取自 `peers.tool_policy`，默认 `{"*":"off"}`）：
  - **默认宿主 MCP `tools/list` 为空**：`local_*`、`memory_*`、`settings_*`（含 `settings_get`）、`policy_*`、`sandbox_*`（含管理工具与沙箱 `shell`/`fs_*`）、`skill_*`（含只读 `skills_list`/`skill_load`）与 khala 裸名工具**默认一个都不挂载**；`card_*` 与 `sandbox_create`/`sandbox_delete`/`sandbox_list`/`sandbox_info` 管理工具**即使在 `tool_policy` 里误配为 allow 也强制不挂载**（沙箱管理工具永不开放给对端，见 `boxes.md`）。
  - 只有当 `tool_policy` 把某个具体工具名显式设为 `"allow"` 或 `"ask"`（或在 `"*":"off"` 下显式列名覆盖）时才挂载对应工具并应用该三态；权限收窄按 `peer.md` 第 6 节规则取消该 peer 在跑任务。
  - 被授予沙箱 `shell`/`fs_*` 时，`sandbox_allow` 固定为 `Some(vec![peer.sandbox])`（`peer.sandbox` 默认 `peer-<peer_id 前12位>`，永不为 `"default"`）：省略 `sandbox` 参数用 `default_sandbox`（= 该沙箱）；显式传 `sandbox` 不等于该沙箱名直接返回参数越权错误。宿主授予时确保该沙箱已创建。
  - 原生 `delegate`/`agent_list` 不来自此 MCP：仅当 `peers.allow_delegate` 与卡片 `allow_delegate` 均为 true 时由 infer 注入（对端 ACL `allow_delegate` 经 `scope_allow_delegate` 传给 infer），目标仍受 `infer.md` 5.1 的 ACL 过滤。

#### 本机会话的沙箱白名单规则（与 `boxes.md` 一致）

- 本机会话作用域默认 `sandbox_allow=None`（不限制合法沙箱名，省略 `sandbox` 时用 `default_sandbox`，初始 `"default"`）；若给某会话配置了受限 `sandbox_allow=Some(list)`，则显式 `sandbox` 不在 `list` 内同样返回参数越权错误，省略时用 `list` 里的 `default_sandbox`。

## 五、上下文、记忆与归档接口（部分已被新 PRD 取代）

> 本章部分条款已被 `docs/prd/session-workspace.md` 取代，下文对应处以「已作废（历史记录）」标注。

- **多会话记录**：每条会话记录为 `ConversationFile`：`{id: "conv_<16hex>", agent_ref: "local:iris" | "peer:<peer_id>/<card_id>", title: string, context_id: string|null, task_id: string|null, messages: [ChatMessage...], created_at: i64, updated_at: i64}`。
  - 存放于 `<数据目录>/conversations/<id>.json`（目录 `0700`、文件 `0600`、临时文件原子 rename）；`<数据目录>/conversations/index.json` 存 `{"active_id": string, "order": [string...]}`。
  - **旧 `session.json` 迁移**：启动若发现旧 `session.json` 且尚无对应迁移记录，读取其 `messages`/`contextId`/`taskId` 生成一条绑定 `local:iris` 的会话并设为 `active_id`，落盘成功后将旧文件改名 `session.json.migrated` 留作备份（不直接删除用户数据）。
  - 本地卡会话的 `contextId` 对应的模型上下文在本地 `infer.db`（会话键含本地用户主体与卡片 id）；远端卡会话的 `contextId` 由远端 infer 管理，本地 `conversations/<id>.json` 只是界面快照与指针。两端都遵循「推理只读 infer 上下文，不读界面快照」。
- **记忆归档目录** `<数据目录>/memory/`：每个话题一个 Markdown 文件，索引 `memory/index.md` 由 app 维护（标题 + 摘要 + 时间 + 文件）。`memory_write(topic, title, content)` 写/追加并更新索引，`memory_search(query, limit?)` 关键词检索，`memory_read(topic, offset?, limit?)` 分段读取。
- **归档与上下文关系**：
  - **已作废（历史记录）的旧目标**：原「手动归档当前话题后对该会话 reset 换新上下文」与「按估算占比阈值由宿主调用 `infer` 受控会话压缩/裁剪接口把旧段压成摘要写回 `infer.db`」两条，已被 `docs/prd/session-workspace.md` 取代——手动动作改为「存入长期记忆」（只写 `memory/`、不清空会话），自动机制改为每个会话默认开启的模型驱动底层上下文折叠（只折叠发给模型的临时视图、不改写 `infer.db` 原文、不清空 `context_id`）；对应设置项 `archive_threshold` 作废。
  - **远端卡上下文边界（按新 PRD 待更新）**：本地宿主不能直接裁剪远端机器的 `infer.db` 这一条保留；但「归档后清空本会话 `context_id`/`task_id` 开新远端对话」的动作随旧阈值归档机制一起作废，具体行为按新 `docs/prd/iris-app.md` 与 `docs/prd/session-workspace.md` 重述。

## 六、策略与审批实现约束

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
- 未列出的工具按策略集里的 `"*"` 默认值处理（预设里用 `"*"` 写默认值）。**策略键只做精确工具名匹配加 `"*"` 通配，不做 `skill_*` 这类前缀通配匹配**（例如 `skill_write` 只命中 `skill_write`，匹配不到 `skills_list`）。

### 6.2 预设（四套，默认 `standard`，作用于本地会话作用域）

| 策略集 | 本机 `local_*`（精确名） | `memory_*`、`sandbox_*`、技能工具、khala 工具 | 沙箱 `shell`/`fs_*` | 卡片 `card_*` 与编排 `delegate`/`agent_list` | `settings_*` / `policy_*` |
| --- | --- | --- | --- | --- | --- |
| `strict` | 写/删/`shell` 为 `off`；`local_fs_read`/`list`/`stat` 为 `ask` | `memory_*` 与 `sandbox_list`/`info`/`create`/`delete` 为 `allow`；skill 写删 4 + khala 写 26 为 `ask` | `allow` | `card_list`/`card_get`/`delegate`/`agent_list` `allow`；`card_create`/`card_update`/`card_delete` `ask` | `settings_get`/`policy_list`/`policy_get` `allow`，`settings_set`/`policy_create` `off` |
| `standard` | 全部 `ask` | `memory_*` 与沙箱管理 `allow`，skill/khala 写工具 `ask` | `allow` | 读与 `delegate`/`agent_list` `allow`，`card_create`/`card_update`/`card_delete` `ask` | `settings_get`/`policy_list`/`policy_get`/`policy_create` `allow`，`settings_set` `ask` |
| `relaxed` | 全部 `allow` | 全部 `allow` | `allow` | 全部 `allow` | `settings_get`/`policy_list`/`policy_get`/`policy_create` `allow`，`settings_set` `ask` |
| `open` | 全部 `allow` | 全部 `allow` | `allow` | 全部 `allow`（删 `iris` 仍被后端硬拒） | 全部 `allow` |

- 用户可以在任一预设上改单条并「另存为」自己的策略集。模型可用 `policy_create` 新建策略集但不能改 `policy.active`。
- **浏览器工具（17 个）默认策略**：`browser_cdp` 在 strict/standard/relaxed/open 中**默认都为 `off`**；`browser_fill_password` 在 strict/standard/relaxed 为 `ask`（open 为 `allow`）；其余 15 个在 strict 中 `click`/`type`/`press`/`goto` 为 `ask`、其余 `allow`，在 standard/relaxed/open 中全为 `allow`（见 `browser.md` 5.1）。`browser_*` 只对 `LocalConversation` 作用域挂载，对端会话一律不挂载 `/api/browser/mcp`。
- 上表分组标签只是给人看的归类；落进 `config.json` 的键仍是每个工具的**精确全名**（如 `skills_list`、`skill_write`、`create_graph`），查表规则按 6.1 的「精确匹配 + `"*"`」执行。对端会话不使用上面这张本机预设表，使用 `peers.db` 中该 peer 的 `tool_policy`（格式相同，默认 `{"*":"off"}`）。
- 「本会话始终允许」只记在**该会话作用域**的内存集合里，重启失效。

### 6.3 审批交互

`ask` 的工具被调用时，宿主在对应**会话作用域**挂起工具 future，把审批信息写入该会话 `conversation_id` 的消息快照（`ToolState::ApprovalRequested`），本机会话同时推 SSE `tool`/`approval` 事件，对端会话由前端轮询快照拿到。界面在该工具卡内用 `Confirmation`（工具名、参数 JSON、来源会话/设备徽标、风险提示、三个按钮）让用户选 `once`（允许一次）/ `session`（本会话始终允许）/ `deny`（拒绝），前端 `POST /api/approval/{id}`（128 位随机不可猜测 hex id，处理时校验仍属未决状态；线上 body 使用 `Decision` 序列化值 `once`/`session`/`deny`）。宿主执行或拒绝并把结果作为工具结果返回正在等待的推理循环。

待审批项不落盘；应用关闭、会话清空、对端解绑或对应任务取消时，该作用域的未决审批一律按拒绝唤醒，绝不遗留永久阻塞的工具调用。

### 6.4 密钥、策略与身份不被终端读取或改写

数据目录里的 `config.json`、`conversations/`、`peer/`（身份种子、TLS 私钥、`peers.db`、token 文件）、`infer/provider.key`、`memory/` 只允许宿主进程改写。

`local_shell` 与 `local_fs_*` 的边界目标：
- `local_fs_*` 继续按 `core::dir_ops` 限定在 `workspace/` 根下（拒绝 `..` 与 symlink 逃逸），碰不到上述目录；`sandbox/<沙箱名>/` 前缀经 `SaveSpace` 委托给 boxes 连接器写入目标沙箱。
- `local_shell` 用 Linux Landlock 沙箱：**Landlock 是白名单机制，不支持黑名单**，因此目标规则从当前的「`/` 全可读 + 工作区可写」改为「只给明确列出的系统只读目录（如 `/usr`、`/lib`、`/lib64`、`/bin`、`/etc` 的非敏感配置、`/proc`/`/dev` 必要项）授读权限，数据目录中只授 `workspace/`（以及允许访问的沙箱工作目录）可读写，**不授** `<数据目录>/peer/`、`<数据目录>/infer/`、`<数据目录>/conversations/`、`<数据目录>/browser-profiles/`（含登录 Cookies）、`<数据目录>/browser/`（密码库）等敏感目录的任何读写权限」。可写根仍只有工作区与 `/tmp`。
- 这样模型即使被提示词注入诱导执行 `cat ~/.local/share/iris-app/peer/identity.seed` 或 `cat .../provider.key` 也会被内核拒绝，而不是只靠同用户 POSIX 权限位（同 uid 挡不住同 uid 的 `cat`）。
- 内核不支持所需 Landlock ABI 时 `local_shell` 直接不可用并给出明确提示，不静默降级。

## 七、桌面壳与打包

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

### 7.1 生成式 UI 实现契约（AI 自写卡片，原 6.5）

工具结果不止文本与终端卡：**模型可以自己编写一张卡片的 HTML/CSS（及少量交互脚本）作为结果，界面直接把这张由 AI 编写的卡片渲染出来**，而不是预先写死若干业务卡片组件。

- **纯展示工具 `render_ui`**：模型调用 `render_ui`，参数 `{title?: string, html: string}`（`html` 必填非空、上限 200KB；`title` 可选 ≤80 字），`additionalProperties: false`，默认策略为 `allow`（不执行外部网络请求，卡片由模型根据已知信息编写）。宿主 `agent_mcp.rs` 校验后把 `{title, html}` 结构化 JSON 写入 `ToolPart.output` 与 SSE `tool` 事件 `output`；回给模型的 MCP 文本是简短确认（不重复回传整段 HTML 占上下文）。
- **前端识别与 AI SDK 语义兼容**：`src/lib/generative-ui.ts` 的 `resolveGenerativeToolName` 同时识别 `name="render_ui"` 与 AI SDK 风格 `part.type === "tool-renderUi"`（以及 `render_card` 别名）。`input-streaming`/`input-available` 显示紧凑骨架（「AI 正在编写界面卡片…」）；`output-available` 校验出 `{title, html}` 后渲染卡片；`approval-requested`/`output-error`/`output-denied` 或解析失败一律回退现有标准工具卡/审批卡（**绝不吞掉未决审批，绝不因卡片数据异常崩掉对话页**）。
- **安全沙箱渲染（绝不把模型代码 eval 进宿主窗口）**：前端用 `<iframe sandbox="allow-scripts" referrerPolicy="no-referrer">`（**不带 `allow-same-origin`**，隔离源、读不到宿主 DOM/localStorage/Cookie）渲染 `srcDoc`，并注入严格 CSP：`default-src 'none'; connect-src 'none'; img-src data: blob:; style-src 'unsafe-inline'; script-src 'unsafe-inline'; font-src data:; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'`——卡片脚本**完全无法联网外发数据**，也不能嵌套外站或弹窗。
- **预置 Iris 原生基底样式与主题同步**：iframe 内预注入宿主当前真实 CSS 变量（`--background`、`--foreground`、`--card`、`--muted`、`--border`、`--glow-a` 等）与一套紧凑小圆角基础类（`.card`、`.row`、`.col`、`.grid-2/3`、`.metric`、`.badge`、`.btn`、`.kv`、`.bar` 等），AI 写简洁语义 HTML 即得到与 Iris 一致的极简透光观感；主题切换时宿主通过 `postMessage({type:"iris:ui-theme"})` 增量更新变量，不重载 iframe。
- **宿主 ↔ 卡片白名单 postMessage**：宿主只处理 `event.source === 当前卡片 iframe.contentWindow` 的消息，且只放行两种：
  1. `{type:"iris:ui-height", height}`：自适应卡片高度（夹在 44–720px 之间，防塌陷或无限撑高）；
  2. `{type:"iris:ui-send", text}`：卡片按钮调用 `window.irisCard.send("指令")`（非可写不可配置属性），宿主将其作为**用户可见消息**经正常 `POST /api/chat` 发到当前会话（绝不静默触发隐藏工具调用），模型后续回复继续流式显示在当前对话。
- **消息流挂载位置**：`render_ui` 工具片段在消息流里作为**独立展示块**直接渲染（不折进「调用了 N 次工具」过程分段，也不被随后的正文收起），其余工具与思考仍按过程分段规则折叠。前端通过 `GenerativeUIProvider` 将卡片 `send_message` 回传接到当前会话的 `sendMessage`（作为可见用户消息）。
- **卡片外围样式**：沿用全局低浓度蓝色柔光描边与半透明磨砂底（`backdrop-blur`），卡片主体完全由 AI 的 HTML 呈现（外围不加重复标题条），底部只放一条极细的「AI 生成卡片 · 沙箱隔离」小字与可折叠「查看代码」（默认收起），干净克制。
- **扩展边界**：不为特定业务写死卡片组件（不设专门的天气卡/股票卡组件）；卡片长相完全由 AI 按内容自写，前端只维护原生基底样式与安全桥接。

## 八、服务装配（宿主进程）

宿主直接集成在唯一 Tauri crate `crates/desktop`（包名与二进制 `iris-app`，库 `iris_app`）；前端源码在 `iris-app/`（React），构建产物 `iris-app/dist` 由该 crate 打包。

### 8.1 监听器与路由

**本地回环监听器**：默认 `127.0.0.1:0`（随机空闲端口；`IRIS_APP__LISTEN` 若给非回环 IP 一律拒绝启动）。挂法：

```text
/               构建好的前端静态文件（dev 时由 Vite 代理 /api）
/api/*          宿主自己的回环管理 API（清单见 8.2；只绑回环、校验 Host 头）
/api/mcp         宿主主作用域聚合工具 MCP（按会话作用域凭据鉴权；仅回环）
/api/browser/mcp 浏览器 MCP（17 个 browser_* 工具，复用会话 scope_token；仅 LocalConversation 可用，仅回环）
/api/browser/*  浏览器实例查询/聚焦/接管交还/共享/内嵌画面 stream 与输入/密码库管理（回环 + CSRF + ticket 或会话凭据）
/infer/*        infer 本地 HTTP（/cards、/provider、/agents/<id>/*、/.well-known/agent-card.json）
/khala/*        khala 读/写 MCP（/khala/mcp 读、/khala/write/mcp 写）
/boxes/*        boxes 回环 HTTP（/boxes/tenants/<t>/mcp、/boxes/sandboxes*）
/skill/*        skill MCP（/skill/mcp）
```

- 本机模块 Bearer 凭据由宿主启动时随机生成（24 字节随机 hex，驻内存不落盘）。
- `infer` 同时通过 `serve_uds` 绑定 `<数据目录>/infer/infer.sock`（`0660`），UDS 路由根为 `/agents/...`。

**对端 HTTPS 监听器**：绑定 `peer.listen`（默认 `0.0.0.0:47620`），只挂 `docs/prd/peer.md` 2.2 列出的配对路由、公开描述和受控共享卡 A2A 路由；卡片目录与分发通过 `infer` 的 `gated_agents_router` / 宿主对等实现挂载，且按 `shared=true` 与该 peer ACL 双重过滤。

### 8.2 宿主回环 `/api` 路由契约（目标）

除 `/api/mcp`（rmcp 协议与作用域 Bearer）外，`/api/*` 只在回环监听，并统一执行 `peer.md` 2.1 的三条防护：① `Host` 头白名单；② 非 GET 必须 `Content-Type: application/json`（否则 415）；③ 拒绝 `Sec-Fetch-Site: cross-site`（403）和不等于本回环源的 `Origin`（403）。为配合多会话、卡片目录与配对，路由契约更新为：

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/api/state` | 返回配置、策略集、`runtime`、`peer_open_pairing`（布尔）、当前激活会话摘要、`agents`（统一智能体目录摘要） |
| GET | `/api/agents` | 统一智能体目录：`{agents:[{ref, name, description, kind: "local"\|"peer", card_id, peer_id?, peer_name?, shared?, model?, online}]}`；本地卡来自 infer，远端卡来自已配对目录缓存（可后台刷新） |
| GET / POST | `/api/conversations` | 列出会话（返回摘要列表，含 `origin: "local"\|"peer"`、`peer_id?`、`peer_name?`、`pending_approvals`、`running`；我的会话与对端会话在同一列表返回，前端分组展示）/ 新建我的会话：body `{agent_ref: string, title?: string}`，解析并规范化 `agent_ref`（裸卡 id 解析为本地卡）后生成 `ConversationFile`（`origin="local"`） |
| GET / PATCH / DELETE | `/api/conversations/{id}` | 读取单条会话快照 / 修改标题等元数据 / 删除一条本地会话记录（先取消其在跑任务；删会话记录**绝不删除卡片本身**；`iris` 卡片不受任何会话删除影响） |
| POST | `/api/conversations/{id}/reset` | 清空该条会话活上下文指针与界面消息、取消在跑任务，并作废该会话旧 `scope_token`、清空它的 `session_allowed`（规则见 3.4 与 4.4） |
| POST | `/api/chat` | body `{conversation_id, text}`，SSE 流式返回该会话事件（所有事件带 `conversation_id`） |
| POST | `/api/chat/cancel` | body `{conversation_id}`，只取消该会话当前任务 |
| POST | `/api/approval/{id}` | 提交审批决定（body `{decision}`，`once` / `session` / `deny`） |
| PUT | `/api/provider` | 写本地 infer `/infer/provider`；成功后无需重建 `iris` 记录（infer 新任务即时解析模型），返回最新状态 |
| GET / PUT / DELETE | `/api/peers...` | 见下 |
| GET | `/api/peers` | 已配对设备列表（含名称、ACL、`last_seen_at`、在线提示；**绝不返回 token 明文/哈希或私钥**） |
| GET | `/api/peers/pairing-sessions` | 当前未完结配对会话列表 `[{pair_id, role: "initiator"\|"responder", peer_name, pin: string\|null, state, error: string\|null, expires_in_secs}]`（`pin` **只在 responder 即本机为 B 时返回给本机界面显示**；供 PIN 弹窗每秒轮询，稳定可靠） |
| GET | `/api/peers/discovered` + SSE `GET /api/peers/events` | 获取/订阅 mDNS 附近设备与配对状态变更（配对状态 SSE 供 PIN 弹窗实时更新，也可用轮询兜底） |
| POST | `/api/peers/pair/start` | A 手动单台发起：body `{address: string}` 或 `{peer_id: string}`（可带期望公钥），宿主调目标 `/pair/start`，按对方返回 `mode` 返回 `{pair_id, mode:"pin"\|"open", status:"awaiting_local_pin"\|"awaiting_direct_confirm"}` |
| POST | `/api/peers/pair/{pair_id}/confirm-direct` | A 在界面对手动单台 open 目标点「直接配对」确认后调用，宿主执行 open finish；成功返回已配对设备摘要 |
| POST | `/api/peers/pair/{pair_id}/pin` | A 本机输入 PIN：body `{pin: string}`（6 位数字），宿主用 `attempt` 序号发 pake1/finish；若上次输错可原会话换 attempt 重试（最多 5 次）；结果与剩余次数经 SSE/查询给出 |
| POST | `/api/peers/pair/{pair_id}/cancel` | A 或 B 本机取消配对：本地会话立即作废，并向对端 best-effort 发 `POST /pair/cancel` 让对面立刻关 PIN 弹窗 |
| PUT | `/api/peers/open-pairing` | 切换本机免配对码开关：body `{"enabled": bool}`，写 `config.json` `peer.open_pairing` 立即生效（仅人工界面调用，不进模型工具） |
| GET | `/api/peers/candidates` | 候选/待连接设备列表（mDNS、手动地址与引荐导入合并结果及来源） |
| GET | `/api/peers/{peer_id}/referrals` | 拉取指定已配对设备 B 的对端引荐列表（宿主带 token 调 B 的 `/peers/referrals`）并合并入候选缓存 |
| POST | `/api/peers/import` | 一键导入引荐到候选列表（只导入不配对）：body `{"from_peer_ids":[...], "all_paired":false}` 或 `{"all_paired":true}`，契约见 `peer.md` 7.3 |
| POST | `/api/peers/batch-pair` | 一键批量连接所选候选：body `{"targets":[...]}`，开免密自动直连、关免密转各目标 `awaiting_local_pin` 队列，状态经 `/api/peers/events` 推送，契约见 `peer.md` 7.3–7.4 |
| PUT / DELETE | `/api/peers/{peer_id}` | 修改对端 ACL / 解绑（规则见 `peer.md` 第 6 节） |

- 兼容说明：旧 `POST /api/session/reset` 重定向到「当前激活会话的 reset」或返回 308 兼容说明；前端新代码只用 `/api/conversations/{id}/reset`。
- 不新增通用无保护的 `/api/cards` 代理：卡片读取走 `GET /api/agents`（供选择器），卡片增删改在对话里由 `card_*` 工具做（策略与审计统一）。若未来给界面加卡片编辑弹窗，再单独定义受策略约束的 API。

### 8.3 模型配置、默认卡与模块入口

- 模型配置：首次表单或设置弹窗写 `PUT /api/provider` → 转发 infer `PUT /infer/provider`：`model`/`base_url` 落 `infer/cards.db` 的 `settings`，`api_key` 写 `<数据目录>/infer/provider.key`（0600）；`GET` 不回传密钥。
- **默认卡 `iris`**：由 `infer` 启动时负责保证存在（`id="iris"`、`default=true`、`allow_delegate=true`、`shared=true`、其余字段默认；提示词为空用 infer `default_prompt`，`model` 为空用默认 provider）。宿主原来的 `ensure_iris_card` / `rebuild_iris_card` 懒建与强制 PUT 重建逻辑移除，改为只读查询确保 provider 可用（模型更新由 infer 每次任务解析，无需换 `instance`）。用户改主卡提示词、温度、MCP、`shared` 用对话里的 `card_update` 或 `PATCH /infer/cards/iris`（受本机策略约束），但 `default` 与存在性由 infer 保底。
- 模块嵌入入口现状与目标：

| 模块 | 当前实际入口 | 本轮目标变动 |
| --- | --- | --- |
| infer | `Config::into_embedded` + `http_router()`（宿主 `.nest("/infer", ...)`），未绑 UDS | 补 `serve_uds` 并启动 UDS；修 UDS 路径前缀；`Registry` 保护 `iris`；新增 `agent_list`/`delegate`、`PATCH /cards/{id}`、公开 `Principal` 与 `gated_agents_router`、按任务解析模型 |
| khala | `App::from_config` + `Handler` + `mcp_router`，`nest` 在 `/khala`；`khala_cfg.a2a.socket` 指向 infer UDS | 保持路由；infer UDS 绑定后验证 khala 桌面节点 A2A 派发能真实连通 |
| boxes | `Service::new` + `http_router` nest `/boxes` | 保持不变（仍只挂回环） |
| skill | `Library::open` + `scan_all` + `SkillHandler::with_surface(Dangerous)` + `mcp_router` 挂在 `/skill` | 保持不变（`mcp_router` 与 `serve_mcp_tcp` **已经实现**，不再列为需补）；默认四根仍只读 |

### 8.4 一轮会话的路由（本地卡 vs 远端卡）

`turn.rs` 改为按会话记录的 `agent_ref` 分派，**不再硬编码 `agents/iris`**，也不再共用单一 `context_id`：

1. **本地目标 `local:<card_id>`**：
   - 宿主用 `core::a2a::resolve_card` + `client_from_card`（或 UDS 客户端）请求本地 `/infer/agents/<card_id>`，Bearer 为内存 `infer_token`；消息写标准字段 `contextId`/`taskId`（Rust 字段 `message.context_id`/`message.task_id`），HTTP 请求带 `a2a-version: 1.0`（官方 SDK 客户端已自动带）。
   - metadata `iris.mcp` 默认传一个主作用域 `McpConfig`（固定回环 URL `/api/mcp`、`authorization: "Bearer <会话 scope_token>"`）；当会话启用了任一 `browser_*` 工具时，**再追加一个 `browser` MCP 的 `McpConfig`**（URL `/api/browser/mcp`、`authorization` 用同一个会话 `scope_token`），组成数组下发给 infer。这两个本机会话 MCP 配置都登记进 `ScopeRegistry`（`inheritable=true`）供本地 `delegate` 继承；浏览器实例对子代理可见由同一个 `scope_id` 自动延续；`iris.trace_id` 有则带上。
   - 宿主折叠 A2A 流为 SSE 事件并写入该 `conversation_id` 的快照：既消费宿主 MCP 回调产生的本机工具卡，也消费 `infer` 通过 `StatusUpdate` 顶层 metadata `iris.tool_event` 发来的原生 `delegate`/`agent_list` 工具事件（按 `id` 归并成同一套 `tool` SSE，详见 `infer.md` 4.4）。
2. **远端目标 `peer:<peer_id>/<card_id>`**：
   - 宿主用钉证书 + `token_a_calls_b` 的自定义 `reqwest::Client`（**强制 `redirect::Policy::none()`**）创建官方 `A2AClient`（复用官方 transport factories）。卡片 `AgentCard.supportedInterfaces` 的 origin **不盲信**：统一重写为已验证 `peers.base_url`（或当次已验证连通的地址 origin）再拼固定卡片路径，防恶意卡片把 Bearer 引到第三方 host。
   - 直接向 `https://.../agents/<card_id>/jsonrpc`（或 `rest`）发 A2A `SendStreamingMessage`，带 `token_a_calls_b` 的 `Authorization: Bearer` 拦截器，标准 `message.context_id` / `message.task_id` 续接。
   - **绝不**在请求中附带本机 `iris.mcp`、`host_token`、本机 `/infer` token 或 `iris.parent_task_id`；可附带 `iris.trace_id` 用于链路对账。
   - 远端返回的 `context_id`/`task_id` 存进本会话记录；模型上下文保存在**远端机器的 infer**。本地工具（`card_*`、本机 shell 等）不会被这次远端调用自动执行——除非对端自己的模型调用它自己那边的工具。
3. **取消**：`POST /api/chat/cancel {conversation_id}` 置位该会话本轮 `Cancel`（`core::a2a` 取消守护向对应本地或远端 infer 发 `CancelTask`），同时该会话未决审批按拒绝唤醒。

### 8.5 配置与数据目录布局

`config.json`（`version` 升到 3）新增可选 `peer` 节（不含私钥/token 明文）：

```json
{
  "peer": {
    "enabled": true,
    "listen": "0.0.0.0:47620",
    "public_url": "",
    "name": "",
    "open_pairing": false
  },
  "browser": {
    "executable": "",
    "default_headless": false,
    "pkcs11_modules": [],
    "camera_allowed_origins": []
  }
}
```

- `peer.name` 为空时用系统主机名；`peer.public_url` 为空时按 `peer.md` 2.2 规则推导（优先 `https://<默认路由出口局域网IPv4>:<对端实际端口>`，无默认路由 IP 时回落 `https://<主机名>.local:<对端实际端口>`；非空时校验为纯 `https` origin、无 userinfo/query/fragment，存盘去尾部 `/`）；`peer.open_pairing` 默认 `false`（需 PIN），只能由回环 `PUT /api/peers/open-pairing` 切换。
- `browser.executable` 为空时按 `browser.md` 3.1 从 PATH 找 `chromium`/`chromium-browser`/`google-chrome`；`pkcs11_modules` 是宿主 U盾 PKCS#11 `.so` 绝对路径列表（由用户在配置/设置中填，模型工具改不了）。
- 启动迁移：`version < 3` 的旧配置补齐 `peer` 默认节（含 `open_pairing:false`）、`browser` 默认节与新工具（`card_*`、`delegate`/`agent_list`、`browser_*`）策略键后写回；保留用户原有策略集自定义项。

数据目录默认 `<XDG_DATA_HOME>/iris-app/`（`IRIS_APP_DATA_DIR` 可覆盖）：

```text
<数据目录>/
  config.json                    app 配置（version 3：策略集、归档阈值、peer 非密配置）
  session.json.migrated          旧单会话文件迁移后的备份（迁移成功才有；原 session.json 不再读写）
  conversations/                 0700
    index.json                   active_id 与排序（0600）
    <conversation_id>.json       单条会话界面快照 + agent_ref + contextId/taskId（0600）
  memory/                        话题归档 Markdown + index.md
  workspace/                     local_* 工具默认根（local_shell 的 cwd 与主要可写根）
  infer/                         infer.db、cards.db、tasks.db、provider.key（0600）、infer.sock（0660，运行期存在）
  peer/                          0700：identity.seed（0600）、tls_cert.pem、tls_key.pem（0600）、peers.db、tokens/<对端peer_id>.token（0600）
  browser-profiles/<instance_id>/   0700：每个主机浏览器实例独立的 --user-data-dir（含 Cookie，Landlock 禁读）
  browser/secrets.json           0600：宿主密码库（Landlock 禁读，明文只由宿主注入不回模型）
  khala/                         khala 三库与 node-sockets
  boxes/workspaces/<sandbox>/    沙箱工作目录（含对端专属沙箱 peer-<...>）
  skill/                         skill 索引库
```

## 九、infer 契约与协作边界

`infer` 的完整目标接口与当前缺口已固化在 `docs/prd/infer.md`。与桌面宿主直接相关的重点：

- 会话上下文只由 infer 读写（本地目标在本地 `infer.db`，远端目标在远端 `infer.db`）；宿主只存 `conversations/<id>.json` 的界面快照与指针。
- `iris` 主卡不可删、`default=true` 恒成立由 infer `Registry` 保证；宿主不再承担「建 `iris` 卡」的职责，也不能提供绕过 infer 删主卡的接口。
- 本地 `delegate` 走已绑定的 infer UDS，子任务通过 `iris.parent_task_id` 继承原调用方主体；跨机器 `delegate` 不带 `iris.parent_task_id`。
- 保留的真实边界（目标上线后仍存在）：崩溃前的非终态任务重启标 `Failed` 不自动续跑；终态任务除每卡 256 条上限外无长期 TTL GC；push notification 与扩展卡上游返回不支持；`iris.mcp` 只接受 `Vec<McpConfig>` 数组。
- 远端卡会话的上下文裁剪不在本机权限内：归档后开新 `contextId`（见第五节），不在本地篡改远端状态。

## 十、前端 `iris-app/` 结构

```text
iris-app/
  package.json        react 19、vite 8、tailwindcss 4、@iconify/react + @iconify-json/mingcute（MingCute -line 图标本地内联渲染）、streamdown、shadcn 相关依赖（含 cmdk）
  components.json     shadcn 配置（style: new-york，css: src/index.css，别名 @/*）
  index.html
  vite.config.ts      React + tailwind 插件；/api 代理到本地回环宿主地址
  src/
    main.tsx
    index.css         Tailwind 4 + 主题变量（亮/暗）
    App.tsx           TopBar + 左侧栏（可折叠 AgentSidebar）+ 当前 Conversation + Composer（右侧可选 BrowserPanel）；维护多会话缓存与对端会话快照轮询
    components/ui/    shadcn/ui 基础组件（button、dialog、popover、command、tabs、badge、field、input 等）
    components/ai-elements/  AI Elements（conversation、message、reasoning、tool、confirmation、prompt-input、suggestion、context）
    components/
      top-bar.tsx         顶栏（左栏开关与当前智能体标签、当前模型/对端标识、待审批跳转按钮、工具与策略、设备配对、设置、归档、清空当前会话）
      icons.tsx           MingCute -line 线性图标统一组件导出（本地内联，不走外网）
      generative-ui/index.tsx  AI 自写卡片（render_ui）沙箱 iframe 渲染、主题同步与白名单 postMessage 桥
      sidebar.tsx          左侧常驻侧边栏（本机/远程 Radio + 智能体 bento 网格 +「新建」按钮 + 按时间倒序的会话列表）
      conversation.tsx    当前会话流（消息、思考块、工具卡、会话内统一审批 Confirmation；delegate 卡显示目标 agent_ref）
      composer.tsx        输入框
      tool-dialog.tsx     工具与策略弹窗（策略集切换 + 分组工具三态，含 card_* 与 delegate/agent_list）
      model-dialog.tsx    模型 provider 配置表单
      peer-dialog.tsx     设备与配对弹窗（免配对码开关与警示、附近/候选设备、一键导入引荐、批量配对与 PIN 队列、手动地址、已配对 ACL 与解绑）
      pair-pin-dialog.tsx PIN 显示（B 侧）与 PIN 输入（A 侧）弹窗、倒计时、状态机与错误展示
      browser-panel.tsx     主窗口内嵌浏览器视图（默认在 Iris 同一窗口渲染 Tab 1/2/3 与实时画面；默认锁定键鼠、悬停显示「禁止操作」遮罩、点击遮罩解锁、解锁期间模型全部 browser_* 工具立即报「目前用户正在操作，请稍等」、点「重新锁定并交还模型」按钮恢复）
    lib/
      api.ts              上述回环 /api 客户端（按 conversation_id 收发 SSE 与 REST）
      sse.ts              fetch + ReadableStream SSE 解析
      types.ts            与宿主对齐的 AgentRef / ConversationFile / Peer / PairEvent 等类型
```

- 消息与多会话状态由 app 前端自己持有（不依赖 AI SDK 的 `useChat`；后端是 A2A 折叠后的 SSE 协议），组件用 AI Elements 与 shadcn/ui。切换当前查看的 `conversation_id` 时保留各会话已收到的消息与未决审批提示，后台 SSE 流继续写入各自会话缓存。
- 主题变量沿用 `--background` / `--foreground` / `--muted` / `--border` / `--primary` / `--secondary` 等。

## 十一、验收技术命令与协议清单（技术门禁部分，迁移自原 PRD 第十节）

统一要求：协议测试用真实 `a2a-client-lf` / `rmcp` 客户端与官方服务路由，不用 Python 手写 JSON-RPC 假服务器；构建和测试进 nix devShell。

1. **静态门禁**：`cargo test --workspace --locked`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo fmt --check` 全过；`npm run build` 于 `iris-app/` 通过。
2. **默认卡与卡片 CRUD**：
   - 未配置模型 provider 启动桌面宿主：本地目录与 `GET /api/agents` 已含 `local:iris`；调 `DELETE /infer/cards/iris`（带本地 token）返回 409；`PUT` 把 `default` 改 false 返回 409。
   - 配置模型后在主对话调 `card_create` 建一张 `writer` 卡（`standard` 下先 `ask` 审批）→ 下一条 `agent_list` 立即可见 `local:writer` → `delegate` 能调用它且返回 `agent_ref="local:writer"` 与新 `context_id`；再 `card_update` 改 `temperature` 不换 `instance` 且字段不被清空；`card_list` 输出不含 MCP token 明文。
3. **多目标会话与上下文隔离**：
   - 顶栏可切换 `local:iris`、另一张本地卡与远端卡，新建各自会话；两条本地会话并发跑回合互不打断（不再互相 `turn_cancel`），同一 `contextId` 重复串接不串上下文；
   - 对某会话点「清空当前会话」只清该会话，其他会话与 `iris` 卡、沙箱 `default`、`memory/` 均保留；旧 `session.json` 启动迁移到 `conversations/` 并留 `.migrated` 备份。
4. **本地子代理与工具继承**：
   - 主对话让子代理执行任务，子任务继承本地用户主体；本机作用域沙箱工具可被子代理使用（通过可继承宿主 MCP）；子代理的事件归属正确；
   - 桌面内嵌 infer 的 `infer.sock` 真实监听，`allow_self=true` 的旧自调用路径与 khala 节点 UDS 派发在桌面内嵌模式下真实连通（不再 404/拒绝连接）。
5. **发现、PIN 配对与互信（两台及以上独立宿主进程实测）**：
   - 开关默认关闭：A 发起配对 → PIN 只在 B 侧显示 → A 提交 PIN 后成功；错 PIN、5 次烧毁、120 秒过期、重放均失败。
   - 打开 B 的「允许直接配对」开关：B 生成 `open_pairing=true` 后，A 无需输 PIN 完成直接配对（手动单台在 A 点一次「直接配对」确认，批量确认后自动完成）；在 open 握手进行中关掉 B 的开关，未完成的 finish 被拒，已配对的旧连接不受影响。
   - **引荐与批量**：C、D 两台先与 B 配对，A 与 B 配对后通过 B 的对端列表一键导入 C、D 到 A 的候选列表；C 开免密时一键批量自动配对成功，D 关免密时不会被绕过 PIN，而是 D 屏幕出 PIN、A 批量面板填入后成功；5 台节点按 `peer.md` 7.4 流程全部互连且互调 200。
   - mDNS 能找到真实端口；关 mDNS 后手动 `IP:端口` 同样可配对；证书指纹不符或解绑后旧 token 立刻 401 且任务被取消；`IRIS_APP__LISTEN=0.0.0.0` 被拒；对端端口访问 `/cards`、`/api/state`、`/api/mcp`、`/khala/mcp` 均 404。
6. **远端对话与远端子代理**：
   - A 在本机聊天窗口选择 `peer:<B_id>/iris` 直接对话 → 请求直达 B 的 HTTPS A2A（A 上下文写在 B 的 `infer.db`、主体为 `peer:<A_id>`），A 的 `infer.db` 不为该对话建本地推理上下文，B 拿不到 A 的本机 token；
   - B 的 `iris` 配置 `local_fs_write` 为 `ask` 且对端策略允许时 → B 的统一会话列表「对端会话」分组中出现一条来源为 A 的会话，消息流里含该工具卡与 `Confirmation`；B 在会话内批准后继续执行，A 收到 A2A 结果，且该消息不混进 B 自己原有的任何「我的会话」
   - A 的本地智能体用 `delegate(target="peer:<B_id>/writer")` 调 B 的子代理卡 → B 的该卡在其机器上再 `delegate` 到 B 的另一张 `local:` 子卡 → 跨机与跨卡结果合并返回，取消 A 的任务能取消链路；解绑后不可再调。
7. **Landlock 与沙箱边界**：`local_shell` 下 `cat <数据目录>/peer/identity.seed`、读 `browser-profiles/` 与 `browser/secrets.json`、写 `config.json` 均失败；对端被授予沙箱工具时不能通过 `sandbox="default"` 进入主人默认沙箱。
8. **主机浏览器与 CDP MCP（按 `browser.md` 11 验收）**：17 个 `browser_*` 工具经 `iris.mcp` 下发且真实 `rmcp` 客户端可列；两个会话多开实例 profile 与 Cookie 互不可见、各开 Tab 1/2/3 可切换；跨会话拿别人 `instance_id` 调用被拒而子代理共享父会话实例可用；U盾 PIN 通过 `browser_handoff` 弹原生 Chrome 窗口由人输入、密码框值不进 `browser_read`。
9. **文档同步**：实现落地后同步更新 `README.md`、`docs/plan/final-state.md`、`docs/design/app-architecture.md` 与本套 PRD 的「当前实现基线」章节，`scripts/verify.sh` 门禁通过。

## 十二、新 PRD 引入能力的接口契约（待补，实施前必须与本文件对齐）

`docs/prd/session-workspace.md` 与新 `docs/prd/iris-app.md` 引入的以下能力在原 PRD 中没有对应技术契约，实施前必须补入本文件或各自组件契约；补写时须与「不改底层数据架构、会话归 `infer` 管、UI 由底层驱动」三条原则一致：

### 12.1 界面主题与 A2UI 工作区契约（本轮定稿）

#### 12.1.1 术语与模式存储

- `ui.mode` 是**一级界面主题**（界面布局模式），枚举值：`"preset_compact"`（预设紧凑，默认）与 `"a2ui_responsive"`（A2UI 响应式）。它与亮暗颜色主题（`light`/`dark`）、Lumon 外观皮肤（`ui-skin.json`）正交，也与**底层上下文折叠**（`config.compact` / `core::compact`）无关——禁止把界面模式写进 `config.compact` 节。
- `ui.a2ui_style` 是**二级「A2UI 风格」**配置，内置 **14 个**可选值（snake_case 枚举）：`"iris"`（Iris 原生，默认）、`"basic"`（官方 Basic）、`"shadcn"`（ShadCN 极简 / Xpert 风）、`"lobehub"`（LobeHub 扩展产品风）、`"m3e"`（Material 3 Expressive）、`"copilotkit"`（CopilotKit 工作流风），以及 8 个 Voidable 主题 `"void_default"`、`"void_aurora"`、`"void_capsule"`、`"void_console"`、`"void_dune"`、`"void_iris"`、`"void_orbit"`、`"void_paper"`（Voidable 自带的 `iris` 主题用 `void_iris` 前缀命名，避免与一级皮肤 `iris` 撞名）。仅在 `ui.mode == "a2ui_responsive"` 时显示并生效；在 `preset_compact` 下保留记忆但不作用于预设紧凑界面。
- `AppConfig` 增加 `pub ui: UiSection`（`#[serde(default)]`），`UiSection { pub mode: UiMode, pub a2ui_style: A2uiStyle }`；`UiMode` 用 `#[serde(rename_all = "snake_case")]`；`A2uiStyle` 对应变体 `Iris`/`Basic`/`Shadcn`/`Lobehub`/`M3e`（`M3e` 变体显式加 `#[serde(rename = "m3e")]` 防自动改名规则歧义）/`Copilotkit`/`VoidDefault`/`VoidAurora`/`VoidCapsule`/`VoidConsole`/`VoidDune`/`VoidIris`/`VoidOrbit`/`VoidPaper` 并加 `#[serde(rename_all = "snake_case")]`。`config.json` 的 `CONFIG_VERSION` 从 3 升到 4：启动迁移补 `ui.mode = "preset_compact"`、`ui.a2ui_style = "iris"` 并把 `ui_get`/`ui_update` 按预设默认补齐进 `policy.sets`（`upgrade_builtin_entries` 只补缺失键，不覆盖用户已显式改过的策略值），`version` 写为 4。
- `ui.mode` 与 `ui.a2ui_style` 都存服务端 `config.json`（`0600`），**不存 `localStorage`**（桌面页面 origin 为 `http://127.0.0.1:<随机端口>`，端口变化会导致 localStorage 丢失）。两者只能分别由 `PUT /api/ui/mode` 与 `PUT /api/ui/style` 修改（仅人工界面调用，不进模型工具）。

#### 12.1.2 回环 `/api` 路由（避开上游已占用的 `/api/workspace*`）

上游 `context_api.rs` 已占用 `/api/workspace`（返回主会话身份、折叠配置与窗口列表）和 `/api/workspace/compact`。A2UI 主工作区接口**一律挂在 `/api/ui/*` 下**，绝不复用或改变 `/api/workspace` 的现有响应结构：

| 方法 | 路径 | 请求与行为契约 |
| --- | --- | --- |
| PUT | `/api/ui/mode` | body `{"mode":"preset_compact"\|"a2ui_responsive"}`；非法值 400。在配置锁内更新 `AppConfig.ui.mode` 并调用 `state.save_config`（不在持锁时嵌套获取配置锁，防与 `settings_set` 读改写互相覆盖），写盘后立即生效并向工作区 SSE 广播 `{type:"mode", mode}`，返回 `{"mode":...}` |
| PUT | `/api/ui/experimental` | body `{"experimental": true\|false}`；非布尔 400。更新 `AppConfig.ui.experimental` 落盘并广播 `{type:"ui_experimental", experimental}`，返回 `{"experimental":...}` |
| PUT | `/api/ui/style` | 二级 A2UI 风格切换：body `{"style": <A2uiStyle 14 值之一>}`（`iris`/`basic`/`shadcn`/`lobehub`/`m3e`/`copilotkit`/`void_default`/`void_aurora`/`void_capsule`/`void_console`/`void_dune`/`void_iris`/`void_orbit`/`void_paper`）；非法值 400。更新 `AppConfig.ui.a2ui_style` 并经 `state.save_config` 落盘，向同一 SSE 通道广播 `{type:"ui_style", style}`，返回 `{"style":...}`；**只改皮肤配置，不改 `ui-workspace.json` 与布局 revision** |
| GET | `/api/ui/workspace` | 返回 `{ "schema_version": 2, "surface_id": "main", "revision": number, "messages": [AgentToRendererMessage...] }`；`messages` 第一条为当前完整快照 `createSurface`（含 `surfaceId:"main"`、Iris `catalogId`、完整扁平 `components` 与当前 `dataModel`）。启动恢复时若磁盘存档 `schema_version < 2`（旧版仅含 `ConversationView`），自动迁移到新版默认简陋骨架（`SidebarView` + `MessageStreamView` + `ComposerView`，保留原 revision）并落盘 |
| POST | `/api/ui/workspace/messages` | 人工界面操作写 `main`（顶栏浏览器开关、拖 `Split` 比例回写）：body `{"expected_revision":number,"messages":[...],"reason"?:string}`；`ui.mode != "a2ui_responsive"` 返回 409 `{"error":"ui_mode_inactive"}`，`expected_revision` 不符返回 409 `{"error":"revision_conflict","revision":...}`；与 `ui_update` 走同一个 `WorkspaceStore::commit` 校验与原子落盘，广播时 `source.kind = "user"` |
| POST | `/api/ui/workspace/undo` | 人工撤销上一批已提交变更：宿主内存保留最近 50 份已提交工作区快照（栈空返回 409 `{"error":"nothing_to_undo"}`），把上一快照作为新消息提交，**`revision` 继续加 1 不回退**，写盘并广播 `source.kind = "undo"` |
| POST | `/api/ui/workspace/reset` | 人工恢复默认 `main`（未装修简陋骨架：`Row(children=[sidebar, Column(children=[stream, composer])])`，含 `SidebarView`、`MessageStreamView` 与 `ComposerView`）：以新 `revision` 写快照、清空内存撤销栈并广播 `source.kind = "reset"`；不动会话、消息、上下文折叠或 `ui.mode` |
| GET | `/api/ui/workspace/events` | 常驻 SSE（`Sse::new(...).keep_alive(KeepAlive::default())`，独立 `tokio::sync::broadcast` 通道容量 512）：连接即发 `hello` 事件携带 `{mode, a2ui_style, revision}`；后续推 `mode`、`ui_style`（`{type:"ui_style", style}`）与 `workspace` 事件（`{type:"workspace", base_revision, revision, messages, source, reason?}`） |

- 以上路由挂在现有 `/api/*` 层下自动经过 `api_guard`（回环 Host、拒绝跨站 `Sec-Fetch-Site` 与非回环 `Origin`、写请求 JSON Content-Type）；不新增自定义 Tauri command，不修改 `capabilities/default.json`（当前已覆盖 `"main"` 与 `"win-*"`）。
- `GET /api/state` 响应增加 `ui: {"mode":..., "a2ui_style":..., "workspace_revision":...}`，供前端首屏同步。

#### 12.1.3 `ui_*` 工具与策略门控（恰好 2 个，计数测试锁定）

- `tools.rs` `builtin_specs()` 新增 `ui_get`、`ui_update`（`group_of` 归 `"ui"`，前端 `lib/policy.ts` 的 `GROUP_LABELS`/`GROUP_ORDER` 加「界面」）；`agent_mcp.rs` `execute_tool` 分发 `name.starts_with("ui_")` 到 `ui_tools::call_ui(state, &scope, name, input).await`，审批、工具卡记录与 SSE 由现有 `run_scoped_call` 统一处理。
- `ScopeRegistry::policy_value` 硬门控：
  1. `!snap.is_local_conversation`（对端 `PeerSession`）→ 所有 `ui_*` 恒 `PolicyValue::Off`（即使对端 `tool_policy` 误配 `allow`）。
  2. `tool == "ui_update"` 且当前 `AppConfig.ui.mode != A2uiResponsive` → 强制 `PolicyValue::Off`（预设紧凑下不出现在 `tools/list`、调用也拒绝）。
  3. 注意 `std::sync::Mutex` 不可重入：读 `config.ui.mode` 在独立短作用域内克隆枚举后立即释放锁，再调用会内部锁 `self.config` 的 `policy_map_for`。
- 预设默认：`ui_get` 在 strict/standard/relaxed/open 全 `allow`；`ui_update` 在 `strict` 为 `ask`，在 `standard`/`relaxed`/`open` 为 `allow`。
- `settings_get` 返回增加只读 `"ui_mode"`；`settings_set` 参数 JSON Schema 改为 `{"type":"object","additionalProperties":false,"properties":{}}`（拒绝任何参数键，模型不能借它改 `ui.mode`）。

**`ui_get`**：入参 `{"type":"object","additionalProperties":false,"properties":{"include_summary":{"type":"boolean"}}}`（默认 true）。返回 `{ok, mode, a2ui_style, revision, surface_id:"main", summary, last_error}`（`a2ui_style` 为当前二级风格只读字符串，供模型了解用户所选密度风格，但模型不可写它）；`summary` 只给从 `root` 可达节点的 `id`/`component`/`children`（或子引用）/静态短标题或文本摘要/绑定路径，**不返回整份 dataModel**；`last_error` 为最近一次提交/前端拒绝的 `{code, message(≤1000字)}` 或 `null`。

**`ui_update`**：入参：

```json
{
  "type": "object",
  "additionalProperties": false,
  "required": ["expected_revision", "messages"],
  "properties": {
    "expected_revision": { "type": "integer", "minimum": 0 },
    "reason": { "type": "string", "maxLength": 200 },
    "messages": { "type": "array", "minItems": 1, "maxItems": 100, "items": { "type": "object" } }
  }
}
```

- `messages[i]` 必须是 A2UI **v1.0** `agent_to_renderer` 信封（`version: "1.0"`），除 `version` 外恰好一个消息键，且只许 `createSurface`、`updateComponents`、`updateDataModel`、`deleteSurface` 四类（**禁 `callRendererFunction` / `agentFunctionResponse`**）。所有消息内层 `surfaceId` 必须等于 `"main"`，**禁对 `"main"` 发 `deleteSurface`**。
- 返回给模型的文本与 `ToolPart.output` 只写紧凑摘要 `{"ok":true,"revision":<新>,"applied":<条数>}`（`agent_mcp.rs` 仿 `render_ui` 加短文本分支），不把整份组件树回显进模型上下文；审批卡展示 `input`（UI 折叠 JSON）。

#### 12.1.4 `WorkspaceStore` 校验与原子持久化

宿主 `HostState` 持有 `WorkspaceStore`（互斥锁串行提交，状态 `{ revision, messages }` 落 `<数据目录>/ui-workspace.json`，权限 `0600`、目录 `0700`、随机后缀临时文件 + `rename` 原子替换）：

1. 校验 `expected_revision == store.revision`（不符报 `revision_conflict:`）。
2. 用 Rust `jsonschema` crate（新增直接依赖，启动时编译一次缓存，Draft 2020-12）按导出的 v1.0 信封与目录合并 JSON Schema 逐条校验；组件类型在白名单、catalogId 缺省补齐后校验、props 满足 `.strict()` schema，`createSurface.theme` 与未知信封字段拒绝（对应前端 `STRICT_VALIDATION`）。
3. 整批应用到候选重放序列与候选影子组件树（`updateComponents` 按组件 id upsert，`updateDataModel` 按 v1.0 JSON Pointer 规则写 `dataModel`，只校验整批最终态）：`root` 存在且 `id=="root"`；可达引用无环；可达组件 ≤ 1000、深度 ≤ 16；**可达树至少含一个 `MessageStreamView` 或 `ConversationView`，且至少含一个 `ComposerView`**；所有 `action` 仅为白名单 `event`（拒绝 `functionCall` 与非白名单事件名）；单批序列化 ≤ 128KB、单值 `dataModel` ≤ 256KB、压缩后存档 ≤ 1MB。失败整批不落盘、revision 不变，报带前缀的错误码（`catalog_validation_failed:` / `workspace_invariant_violation:` / `workspace_limit_exceeded:`）并记 `last_error`。
4. 通过则落盘、内存 `revision + 1`、广播 SSE。增量序列超过 100 条或 512KB 时折叠成「一条内嵌完整 `components` 与 `dataModel` 的 `createSurface` 快照 + 后续增量」再存盘，保证文件有界。
5. 前端 `mp_workspace`（`MessageProcessor` 配 `{version:"1.0", validationConfig: STRICT_VALIDATION}`）只通过 `rs_workspace = RendererState.of(mp_workspace)` 接收消息（禁止绕过 `rs_workspace` 调 `mp.processMessages`）。挂载时先开 SSE 缓存事件、再 `GET /api/ui/workspace` 重放快照、再补 `base_revision` 连续的缓存批次；跳号重新拉快照。若 `rs_workspace` 拒绝已落盘消息，前端重新拉快照并在顶部显示非阻塞错误条（带「恢复默认界面」按钮），绝不自动清空用户布局。
6. `local_shell` / `local_fs_*` 的 Landlock 可写根不含 `ui-workspace.json`，模型不能用终端工具绕过校验直写该文件。

#### 12.1.5 窗口绑定与前端渲染位置（适配多窗口模型）

- **主窗口**（URL 无参数或 `window_role=main`，`App` 主分支）：`TopBar`（标题栏）与全局系统弹窗永久固定在外壳，不受 `ui.mode` 或画板修改影响；在 `preset_compact` 下渲染固定左侧栏、会话视图、底部输入框与可选 `browserOpen` 浏览器面板；在 `a2ui_responsive` 下标题栏以下整个区域只挂载 `A2uiWorkspace`（`<A2uiSurface>` 对应 `mp_workspace` 的 `"main"`），侧栏、消息流、输入框与浏览器全部由画板组件渲染。
- **顶栏「界面更新中」胶囊**：`TopBar` 居中渲染 `role="status"`（`data-ui-updating-pill`）胶囊，左侧旋转 SVG、右侧文字「界面更新中」。纯函数 `computeUiUpdating`（`src/lib/a2ui/ui-update-status.ts`）在以下任一条件成立且处于 A2UI 模式时返回 true：最近一条含 `ui_update` 的 assistant 消息中工具参数尚在流式/待执行、`output-available` 的 `revision` 高于前端当前已对齐的 `workspaceRevision`、或该消息仍在流式收尾；已有画板时控制器正在重拉快照（`loading`）；或前端本地 `updating` 提交进行中。对齐完成后自动熄灭。
- **实验性功能开关与设置「装修」入口**：`ui.experimental`（默认 `false`）存于 `AppConfig.ui`，通过 `PUT /api/ui/experimental`（body `{"experimental": bool}`）修改并广播 SSE `{type:"ui_experimental", experimental}`，`GET /api/state` 的 `ui.experimental` 同步返回；仅当该开关开启时，设置弹窗才渲染「界面主题」（预设紧凑 / A2UI 响应式、A2UI 风格）与「让 AI 装修界面」「撤销上次界面调整」「恢复默认界面」入口。标题栏（TopBar）**不加入装修/撤销/恢复按钮**，只保留居中「界面更新中」状态胶囊。`WorkspaceController.requestDecorations()` 通过 `windowContext.sendVisibleMessage(DECORATE_UI_PROMPT)` 发送带「【界面装修请求】」的用户可见消息，模型收到后自行用 `ui_get`/`ui_update` 装修画板。
- **副会话窗口**（`window_role=conversation`，`ConversationWindow`）：**固定渲染其 URL 绑定的 `agent_ref` + `context_id` 的完整会话视图**（现有 `ConversationWindow`/`ContextSessionView` + 自己的输入框与内嵌浏览器），不随 `ui.mode` 替换布局、不被主窗口工作区改动覆盖。
- **窗口级上下文 `WorkspaceWindowContext`**：`A2uiWorkspace` 由主窗口挂载时注入 `{ agentRef, contextId, sendVisibleMessage(text), switchConversation(conversationId), openBrowserInstance(instanceId) }`，全部绑定**本窗口当前显示的会话身份**：
  - `MessageStreamView` / `ConversationView`（旧别名）渲染当前会话流，支持 `layout`（`bubble`/`compact`/`card`/`log`）、`showTools`、`showReasoning`、`compactTools`、`headerText`、`emptyText` 等展示参数；**待审批工具卡（`state==="approval-requested"` 或未决 `approval`）强制过滤豁免始终显示**。不接受 `conversation_id` 身份参数。
  - `SidebarView` 渲染宿主 `AgentSidebar`（宽 160..=720，缺省 272px）；`ComposerView` 渲染宿主 `Composer` 输入框。顶栏侧栏开关与浏览器开关在 A2UI 模式下分别通过 `setSidebarViewVisible` / `setBrowserViewVisible`（`POST /api/ui/workspace/messages`）控制 `main` 树中的 `SidebarView` / `BrowserView`。
  - `ContextSessionView` 的 `onBrowserAutoOpen` 回调在 A2UI 模式下改为向 `main` 提交固定模板插入 `BrowserView`（用户操作通道 `POST /api/ui/workspace/messages`），保持「模型调 `browser_open` 自动展开本窗口画面」的上游规则；顶栏浏览器开关在 A2UI 模式下同样通过插入/移除 `main` 树中的 `BrowserView` 控制。
  - 按钮 `send_message` 调 `windowContext.sendVisibleMessage`（走该窗口输入框相同的直聊发送函数，如 `POST /api/contexts/{context_id}/chat`），**绝不使用全局 `active_id`**；目标会话正忙时按该会话既有忙碌规则非阻塞提示。

#### 12.1.6 A2UI 依赖、自定义 catalog 与 Compact Chrome 1.0 映射

- 依赖锁版本：`@a2ui/web_core@0.19.1`、`@a2ui/react@0.17.3`、`@a2ui/agent@0.4.1`、`zod@3.25.76`，分隔条组件 `react-resizable-panels@4`（v4 API `Group`/`Panel`/`Separator`）。只用协议 `"1.0"` 与 `STRICT_VALIDATION`，不引 AG-UI / CopilotKit / `json-render` / `@json-render/mcp` / Node sidecar。不调用 `A2uiGenerator` 的模型调用接口（推理归 `infer`）。
- 目录 ID `https://iris.local/catalogs/iris-main/v1/catalog.json`，`themeSchema = z.object({}).strict()`，分 `irisPromptCatalog`（纯 schema 无 React/CSS，供 Node 导出 prompt 与 JSON Schema）和 `irisReactCatalog(style: A2uiStyle)`（**同一份超集 schema**，按 `A2uiStyle` 14 值返回带对应 React 实现的 `Catalog` 工厂）。
- **视觉基准分两层**：固定外壳（标题栏、全局系统弹窗）永远遵循 `docs/design/compact-ui-spec.md`（Compact Chrome 1.0）；**A2UI 全画板内组件（含 SidebarView/MessageStreamView/ComposerView）**按所选皮肤自身的圆角/密度/字体/色板 token 渲染（外壳仍保持不变，模型仍不能传任何样式参数）。Compact Chrome 1.0 基准细节：按钮、输入框、卡片与徽标圆角 `4px`（`--control-radius`），消息气泡 ≤ `6px`；列表行与标签触发条 `0` 圆角平铺；间距 2/4/6/8/10/12/16px；标准按钮/输入 `26px`（`h-action`）；本地字体栈 `"Iris Noto Sans"` / `"Iris Noto Sans SC"` / `"Iris Noto Mono"`。
- **超集组件白名单（14 套皮肤共享同一份组件 schema，保证任意切换不出现未知组件）**：在基础交互与宿主组件之上补齐各风格展示所需的通用数据/步骤组件：
  - 基础与宿主组件：`Split`（自定义：`direction?: "horizontal"|"vertical"`、`children: ChildList`、`sizes?: number[] | {"@path": string}`，容器宽 <760px 时横向自动纵向堆叠；`sizes` 缺省读写 dataModel `/_host/splits/<组件id>`，用户拖动防抖 300ms 经 `/api/ui/workspace/messages` 持久化，组件卸载/切模式清理定时器）、`Row`/`Column`/`List`（Basic 同名 API schema）、`Tabs`（Basic `Tabs` schema，本地 `ui/tabs.tsx` Radix 实现）、`Card`（`child: ComponentId`、可选 `title?: DynamicString`）、`Text`（`text: DynamicString`、`variant?: "caption"|"body"|"title"`）、`Button`（Basic schema，本地 `ui/Button`）、`TextField`（Basic schema，`ui/Input`）、`CheckBox`（`ui/Checkbox`）、`Switch`（`value: DynamicBoolean`、可选 `label`、禁原生自定义不可控状态，用 shadcn CLI 补装的 `ui/switch.tsx` Radix Switch）、`ChoicePicker`（`ui/Select`，禁原生 select）、`Divider`（`ui/Separator`）、`ConversationView`（同 MessageStreamView）、`MessageStreamView`（可选 `layout`/`showTools`/`showReasoning`/`showTimestamps`/`compactTools`/`headerText`/`emptyText`/`weight`）、`SidebarView`（可选 `width`/`weight`）、`ComposerView`（可选 `placeholder`/`weight`）、`BrowserView`（可选 `instanceId`/`weight`，渲染本窗口 `BrowserPanel` canvas 与锁定状态机）。
  - 展示扩展组件（全部纯本地渲染、无网络资源，14 套皮肤各有实现）：
    - `StatGroup`（`children: ChildList`，横向或栅格指标组）与 `Stat`（`label: DynamicString`、`value: DynamicString`、`trend?: "up"|"down"|"flat"`、`deltaText?: DynamicString`）：承载 LobeHub / 仪表盘风指标卡。
    - `Trend`（`kind?: "line"|"bar"`、`label?: DynamicString`、`points: number[]` 或 `{"@path": string}`、`maxPoints?: number`）：**本地内联 SVG 趋势折线/柱状小图**（纯 SVG `<polyline>`/`<rect>` + 网格基线，禁止渲染外部图片 URL）。自研最小评估：现成 `@lobehub/charts` 拉整套图表/地图生态且偏重量，`recharts` 对纯趋势微图引入过重；这里只做百行内的纯展示 SVG 坐标映射（坐标换算抽纯函数单测），符合 AGENTS.md「最小自研」并在提交信息注明评估。
    - `StepList`（`items: Array<{ title: string; status?: "pending"|"running"|"done"|"error"; detail?: string }>`）：工作流步骤列表，承载 CopilotKit 风步骤卡与其他风格的任务进度展示。
    - `DataTable`（`columns: Array<{ key: string; label: string }>`、`rows: Array<Record<string, string|number|boolean|null>>` 或 `{"@path": string}`，行数上限 200 由宿主截断）：本地语义 `<table>`，不引在线 DataGrid。
    - `Badge`（`text: DynamicString`、`tone?: "neutral"|"primary"|"success"|"warning"|"error"`）：徽标/Chip（`iris` 下 4px 直角小圆角，M3E/capsule 等风格下自然渲染成胶囊形态）。
  - 实现需要的 `ui/card.tsx`、`ui/tabs.tsx`、`ui/switch.tsx` 用 shadcn CLI 安装，不自造平行控件。
- **不进目录（14 套皮肤一律不放，含 LobeHub 风也不放）**：`Modal`、`Image`、`Video`、`AudioPlayer`、`Slider`、**`MapView` 或任何地图瓦片组件**（LobeHub 默认拉 OpenFreeMap 在线瓦片，违反不变量 16 离线硬底线）、任何带外链媒体 URL 的组件；`openUrl` 函数；所有组件 `className`/`style`/`html`/`color`/`fontSize`/`fontFamily`/`borderRadius` 样式注入 props；`functionCall` action；agent 主动 `callRendererFunction`。函数只留本地纯计算白名单：`required`/`regex`/`length`/`numeric`/`email`/`formatString`/`formatNumber`/`and`/`or`/`not` 与系统 `@index`。
- **动作白名单（`outboundListener`）**：仅处理 `action` 消息且 `event.name` 属于：`send_message`（文本取 `userMessage` 或 `context.text`，非空且 ≤4000 字，调 `windowContext.sendVisibleMessage`）、`switch_conversation`（`context.conversation_id` 存在则只切**主窗口当前查看会话**，不动副窗口）、`open_settings`（打开固定设置弹窗）、`open_tools`（打开工具与策略弹窗）。其他一律忽略并记脱敏日志。
- **构建期导出（无需运行时 Node）**：`iris-app/scripts/export-a2ui-contract.mjs`（`npm run a2ui:export`）读取 `irisPromptCatalog`（超集 schema 唯一真源，与皮肤无关）导出并提交：
  1. `crates/desktop/assets/a2ui-express-prompt.md`：`new A2uiRequestProcessor([irisPromptCatalog], A2UI_LAYOUT_EXAMPLES, new ExpressFormatFactory()).promptSnippet`（0.4.1 第一参数直接传 `Catalog[]`，不包 `CatalogConfig`）。`instructions` 内嵌规则：子列表用 `[...]`；改主工作区用 `ui_update` 工具提交 JSON `messages`（全量装修推荐 `createSurface` 整体替换 `main`，小改用 `updateComponents`）；正文内联卡片推荐 `surface("card_<唯一后缀>")`；可选位置参数跳过用 `_`；**禁止指定配色/字体/圆角/类名或修改标题栏，组件视觉完全由宿主二级风格决定**。
  2. `crates/desktop/schemas/a2ui-catalog.schema.json`：官方 v1.0 `agent_to_renderer` 信封 schema 与 `irisPromptCatalog.validationSchema` 的合并校验文档。契约测试校验导出产物与 TS 超集目录不漂移。

- **14 套二级 A2UI 风格皮肤实现契约（同内核、同一超集 schema、只换 React 皮肤实现）**：
  - **统一协议内核，不混装第三方旧运行时**（这是把对比网页全部风格装进 Iris 的关键取舍）：全部 14 个皮肤都跑在同一个 `@a2ui/web_core@0.19.1` + 官方 `@a2ui/react@0.17.3` 上。**不**直接安装 `@xpert-ai/a2ui-react`（拖 Lit 0.8 链）、`@lobehub/a2ui`（锁 `web_core@0.16.1` 并带 maplibre 在线瓦片）、`@copilotkit/a2ui-renderer`（锁 `0.15.0` 内核与 `@copilotkit/shared`）或 `@voidable/a2ui`（Lit Light DOM、全局 `@layer` 与 Tailwind 4 冲突、内部原生 `<select>`）作为运行时——否则一个 WebView 里会同时存在 4 个不同版本的 A2UI 协议处理器和互相污染的样式。皮肤本质是官方 `createComponentImplementation(api, RenderFn)` 传入不同本地 React `RenderFn`：组件名、props Zod schema、catalog ID、提示词和 wire 消息 100% 相同，只有视觉映射不同。
  - **复用评估（遵守不造轮子硬规则）**：复用官方 `createComponentImplementation` 渲染胶水 + 本地已装或 shadcn CLI 补装的 `ui/*`（Radix Button/Input/Select/Checkbox/Switch/Tabs/Separator/Card）+ 本地 MingCute 内联 SVG 图标 + 本地打包 `fonts.css` 字体。皮肤只是给这些现成原语传不同的固定 Tailwind 类/CSS 变量组合，不重造按钮、下拉、开关、表格或弹窗控件。
  - **样式与色板隔离规则**：每套皮肤的实现类名或 CSS 变量全部收拢在皮肤根容器类 `.a2ui-skin-<id>`（且外层容器带 `data-a2ui-style="<id>"`）下定义；**禁止修改全局 `body`/`*` 样式、禁止向文档全局注入无作用域 `<style>` 或第三方全局 CSS**。`basic` 皮肤的 `--a2ui-*` 变量直接写在 `.a2ui-skin-basic` 作用域里，不调用会把样式注入全局的 `injectBasicCatalogStyles()`（若复用官方样式文本则改写为 `.a2ui-skin-basic` 前缀本地插入一次）。色板同时给亮色与暗色两套变量（随宿主 `light`/`dark` 切换；`void_console` 保持终端深底专属色板）。模型传 `theme` 一律被校验拒绝。
  - **14 个皮肤 ID 与真实 token 对照表**（与对比网页 `docs/design/a2ui-style-comparison.html` 的 A–G 及 G 内 8 个主题一一对应）：

| `A2uiStyle` 枚举值 | 设置显示名（对应网页项） | 皮肤视觉与映射要点（固定参数，模型不可覆盖） |
| --- | --- | --- |
| `iris` | Iris 原生（默认，A） | Compact Chrome 1.0：4px 圆角控件/卡片、0 圆角平铺行、禁 999px 胶囊、26px 控件高、本地 Noto 字体栈、颜色取宿主主题变量 |
| `basic` | 官方 Basic（B） | 官方 Basic 组件结构与 `--a2ui-*` 默认参数（4px 圆角、正文 16px、官方蓝 `--a2ui-color-primary` 参考色板，亮暗两套），作用域内定义不污染外壳 |
| `shadcn` | ShadCN 极简（C） | 对应 Xpert ShadCN 中性风：zinc 灰阶中性色（浅 `zinc-50/950`、深 `zinc-950/50` 对比黑白主按钮）、卡片 `8px` 圆角与细边框、控件 14px 字号、标准留白（非紧凑 4px） |
| `lobehub` | LobeHub 扩展产品风（D） | 本地 CSS 点阵背景（`radial-gradient` 生成点阵，0 图片请求）+ 12px 独立圆角卡片与卡片轻阴影 + 胶囊按钮（999px）+ `StatGroup`/`Trend`/`DataTable` 默认采用卡片化丰富呈现；色板用 LobeHub 品牌蓝/紫调（适配亮暗），**不放 `MapView`** |
| `m3e` | Material 3 Expressive（E） | 公开 M3E token：主色 `#6750a4`（暗色 `#d0bcff`）、Tonal secondary/surface 色块容器、全胶囊按钮与输入框、卡片 16–24px 大圆角、`Badge` 映射 M3 Chip、`Switch` 映射 M3 形态滑块、内嵌本地 SVG 图标；字体用本地 Noto 栈，**不请求 Google Fonts/Roboto** |
| `copilotkit` | CopilotKit 工作流风（F） | 品牌蓝 `#007bff`、浅灰画布底（亮 `#f6f8fa` / 暗 `#0d1117` 类）、白底/深底工具工作流步骤卡与蓝色细描边、8px 圆角；`StepList` 作为默认重点展示组件，图标全部本地 SVG |
| `void_default` | Voidable · 默认（G/void） | 中性 hue 250 / chroma 0 色板、4px 圆角、density 1.0、常规无衬线本地字体 |
| `void_aurora` | Voidable · 青绿（G/aurora） | hue 162 / chroma 0.19 青绿色板、8px 圆角、density 1.0、纯 CSS 极光色边缘点缀（无图片） |
| `void_capsule` | Voidable · 胶囊（G/capsule） | hue 270 / chroma 0 色板、999px 全胶囊圆角控件与按钮、density 1.05 |
| `void_console` | Voidable · 终端（G/console） | hue 155 终端绿色板、0px 直角、density 0.8 紧凑密度、终端深色底（亮暗均保持终端深底辨识度），等宽字体栈（本地打包 `"Iris Noto Mono"` + 系统 monospace，中文回退 `"Iris Noto Sans SC"`） |
| `void_dune` | Voidable · 琥珀（G/dune） | hue 40 / chroma 0.15 暖琥珀色板、10px 圆角、density 1.12 舒展留白 |
| `void_iris` | Voidable · 紫（G/iris） | hue 288 / chroma 0.17 紫罗兰色板、6px 圆角、density 1.0（配置 key 带 `void_` 前缀防与 `iris` 冲突） |
| `void_orbit` | Voidable · 锐利（G/orbit） | hue 250 / chroma 0 冷灰色板、2px 锐利小圆角、density 0.95 |
| `void_paper` | Voidable · 纸张（G/paper） | hue 258 低饱和暖纸色板（米纸底深墨字，亮暗可切暗纸色）、2px 圆角、density 1.04；标题用本地/系统衬线回退栈（`Georgia, "Songti SC", "Noto Serif", serif`，缺字回退本地 Noto，**绝不联网拉衬线字体**） |

  - 各 `void_*` 色板的 OKLCH 值以对比网页实测参数（`hue`/`chroma` 与 L 基准）生成为固定常量并附带 hex 兜底，或直接用 hex 常量写入 CSS 变量，避免不同 WebKitGTK 版本对 `oklch()` 支持差异。
  - **前端切换风格流程（14 套之间任意切换均适用，零模型调用、不丢数据）**：宿主广播或本地 `PUT /api/ui/style` 成功后，前端先从当前 `mp_workspace` 的 `main` 读出最新 `dataModel` 全量快照（保留用户刚在 `TextField`/`Switch`/`ChoicePicker` 输入的本地值），用目标风格的 `irisReactCatalog(style)` 新建 `MessageProcessor` 与 `RendererState.of(...)`，重放宿主持久化工作区消息序列，再追加应用一条 `{"version":"1.0","updateDataModel":{"surfaceId":"main","path":"/","value":<最新 dataModel 快照>}}` 后替换 `mp_workspace`/`rs_workspace` 引用；同时把主工作区根容器 `data-a2ui-style` 属性改为目标风格并解除旧处理器订阅。由于 14 套皮肤共享同一超集组件 schema，扩展组件（`Stat`/`Trend`/`StepList`/`DataTable`/`Switch`/`Badge` 等）在任一套皮肤中都有实现，切换不会出现未知组件或属性不匹配。整个切换**组件树、组件 ID、布局 revision 和持久化文件都不变**，不调用 `ui_update` 工具。

#### 12.1.7 内联 `<a2ui>` Express 与提示词临时注入（与上下文折叠兼容）

- **临时提示词注入**：`core/src/protocol.rs` 新增 `META_SYSTEM_INSTRUCTIONS = "iris.system_instructions"`。
  - 上游现在有两条发推理请求的代码路径，必须抽一个共享函数 `a2ui::prompt_metadata(state, is_local_target) -> Option<String>` 在两处同时挂接：旧会话路径 `turn.rs`（约 219 行构造 `metadata` 处）与新会话直聊路径 `context_api.rs::execute_context_call`（约 1090 行构造 `metadata` 处，给该函数显式传 `target_kind: Local | RemotePeer` 参数区分本地卡与远端对端卡）。仅当 `ui.mode == "a2ui_responsive"` 且目标为本机本地卡会话（非对端会话 scope）时返回 `include_str!("../assets/a2ui-express-prompt.md")`（≤64KB），写入 `metadata["iris.system_instructions"]`。远端会话、对端会话与 `preset_compact` 一律不写。
  - `core::Inference` 新增 `with_ephemeral_system(String)` 字段与方法：在 `core/src/infer.rs` 的 `request(&self, ...)`（每次请求构造 `messages` 处：折叠开启走 `render_view(&self.context, config)`，否则克隆 `self.context`）里，把该临时 `RigMessage::system` 插入首条 system 消息之后返回给模型；**绝不写进 `self.context`**。这样它与 `with_compact` 投影完全兼容（每个 step 请求都带，折叠投影不会把它折掉），而 `with_step_hook` 保存的是 `self.context`，临时指令**永不落 `infer.db`**，下一轮未带即自动消失。
  - `infer` 门控 `server.rs` 在入站 metadata 保留键删除列表中加入 `iris.system_instructions`（仅内部可信 `external_router` 允许保留透传）；`executor.rs` 读取并校验该键为非纯空白字符串且 UTF-8 ≤65,536 字节（否则 `INVALID_PARAMS`），调用 `Inference::with_ephemeral_system`；`delegate.rs` 构造子任务 metadata 时不携带它。
- **前端内联编译**：仅 `a2ui_responsive` 下对每条流式 assistant 消息建立独立的 `MessageProcessor` + `RendererState` 与 `openStream({ afterRejectedBlock: "continue" })`，SSE `text` 增量喂入、`close()` 收尾；`TextPart` 走现有 Markdown（Streamdown），`A2uiPart` 渲染在该消息气泡下方的隔离 `<A2uiSurface>` 内，`ErrorPart` 显示可展开错误的小占位条且不中断后续正文/UI。快照回放用 `parseResponse(content, { state })` 重建。
  - **隔离硬规则**：内联流的消息只进该消息自己的隔离 `MessageProcessor`，即使含 `surfaceId == "main"` 也只改消息内本地副本并在卡片底部标注「消息内卡片；改主工作区请用界面编辑工具」，绝不写 `mp_workspace`、绝不调 `/api/ui/*` 接口，彻底避免绕过 `ui_update` 的 `ask` 审批。
  - `preset_compact` 下不挂载内联编译器；历史文本含 `<a2ui>...</a2ui>` 时用纯标签边界函数折叠成「A2UI 片段已收起（切到 A2UI 响应式查看）」占位，不裸露 DSL。

#### 12.1.8 全组件离线可用硬契约与主窗口 CSP

1. **零外网运行时依赖**：所有第三方包（A2UI、分隔条、shadcn/Radix、Streamdown、MingCute 图标数据）静态打包进 Vite 本地 bundle，禁止运行时从 CDN/`https://` 动态 `import` 或加载 `<script>`/`<link>`；禁止 Google Fonts 与任何远程 `@font-face`。
2. **字体**：只使用 `src/fonts.css` 中已随包本地打包的 `assets/fonts/*.woff2`（SIL OFL 1.1，`OFL.txt` 同目录已附带）以及系统兜底栈；A2UI 自定义组件不得声明其他需要下载的字体名。第三方渲染器若默认带 `--font-family: "Roboto"` 等名称，我们的自定义 catalog 实现只写本地 `"Iris Noto Sans"` 栈，不引第三方全局样式覆盖。
3. **图标**：只使用 `components/icons.tsx` 的本地内联 SVG（`icon-data.json` 本地打包），不使用在线 iconfont、SVG sprite URL 或图片 URL。
4. **内容源限制**：目录已剔除 `Image`/`Video`/`AudioPlayer`/`openUrl`；Markdown 渲染禁用原始 HTML 并拦截外链图片（仅允许 `data:image/` 内嵌资源或同源本地资源，外链图片替换为文字链接文本且不自动发起请求）；图表如需展示用本地内联 SVG 组件实现（不引拉远程 tile/字体的地图库）。
5. **主窗口 CSP 响应头（落在 axum，不在 Tauri 配置空写）**：当前 Tauri 窗口通过 `WebviewUrl::External(http://127.0.0.1:<port>)` 加载 axum `serve_static` 的页面，`tauri.conf.json` 的 `security.csp` 只作用于 Tauri 本地资产协议，不会自动加到回环 HTTP 响应上。已落地在 `host.rs::serve_static` 对全部静态响应加 `Content-Security-Policy`：
   `default-src 'self'; script-src 'self' 'sha256-<桥接脚本哈希>'; worker-src 'self' blob:; connect-src 'self' ws://127.0.0.1:* ws://localhost:* wss://127.0.0.1:* wss://localhost:*; img-src 'self' data: blob:; font-src 'self' data:; style-src 'self' 'unsafe-inline'; frame-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'self'`
   - `srcdoc` iframe 会继承父页 CSP，因此不能用 `script-src 'unsafe-inline'`。官方固定桥接脚本 `BRIDGE_SCRIPT` 的精确 SHA-256 哈希由 `npm run a2ui:export` 导出到 `crates/desktop/assets/card-bridge-script-hash.txt`，`host.rs` 以 `include_str!` 读入并只放行这一个哈希；模型自写在 iframe 里的其他内联脚本仍被父页 CSP 拦截（测试页实测 `window.__evilScriptExecuted` 未被置位、而桥接脚本正常执行）。
   - 模型推理请求由 Rust 后端发起，不经过页面 `fetch`；浏览器画面 WebSocket 为本机回环可在 `connect-src` 放行。
   - `style-src` 中的 `'unsafe-inline'` 仅为兼容分隔条与 Radix 的内联尺寸样式；严禁给 `script-src` 开 `unsafe-inline`、`unsafe-eval` 或 `data:`/`blob:`。
6. **离线验收测试**：在拒绝一切非回环外连的网络环境/测试代理下启动桌面应用，分别切换 `preset_compact` 与 `a2ui_responsive`，并在 `a2ui_responsive` 下**遍历全部 14 个 `ui.a2ui_style` 值**逐一渲染同一棵含扩展组件的工作区树，断言：WebView 发出的非 `127.0.0.1`/`localhost`/`data:`/`blob:` 请求数为 0（无 LobeHub 在线瓦片请求、无 Google Fonts/Roboto 请求、无外部图片或 iconfont 请求）、所有字体请求均为打包 `.woff2`、每个皮肤下组件均正常渲染无未知组件报错、且各皮肤的圆角/胶囊样式只作用于 `.a2ui-skin-<id>` 内部不外溢到固定外壳。

#### 12.1.9 设置弹窗与 `render_ui` 对齐改动

- 设置弹窗继续扩展 `components/model-dialog.tsx`（不另建平行弹窗）：模型未配置的强制弹窗只渲染原 provider 表单；已配置时在现有「模型配置」「上下文折叠」表单之外新增紧凑「界面主题」区块（`border-t border-border/50 pt-3`，无额外套盒），用 4px 圆角按钮或 `role="radiogroup"` 二段分段按钮展示「预设紧凑」「A2UI 响应式」，遵循 Compact Chrome 1.0 高度与间距。**仅当一级选「A2UI 响应式」时**，其下方再显示二级「A2UI 风格」选择器：复用现成的 `components/ui/select.tsx`（Radix `Select`，禁原生 `<select>`，遵守 Compact Chrome 1.0 高度与边框刻度），下拉分两组用 `SelectGroup` + `SelectLabel` 列出全部 14 项——第一组「A2UI 与套件风格」6 项，第二组「Voidable 主题系列」8 项，每项左侧可带一个纯 CSS 圆角色点提示该风格主色，标签用 12.1.6 对照表中的中文显示名；切到预设紧凑时隐藏该二级控件（保留已选值）。下方在 A2UI 模式下提供「撤销上次界面调整」「恢复默认界面」（行内非阻塞确认）按钮。一级切换调 `PUT /api/ui/mode`，二级切换调 `PUT /api/ui/style`（切换后立即本地换肤，无需重新加载页面或调用模型），失败显示 `FieldError` 并保持原值。
- `render_ui` 沙箱卡前后端 `html` 上限统一 200KB（UTF-8 字节）；主题监听同时观察 `<html>` 的 `class` 与 `data-*` 属性（解决仅换 Lumon 配色时 iframe 不刷新）；白名单 `postMessage` 增加第三种 `{type:"iris:ui-switch-agent", agent_ref}`（桥接 `window.irisCard.switchAgent`），宿主校验目标本地卡存在后切/建会话；`send_message` 回传目标改为卡片所在窗口当前显示的会话而非全局激活会话。

#### 12.1.10 紧凑界面浏览器面板三处修正与集成期样式隔离（本轮已实现代码，非待办）

以下改动已在本轮直接落地到代码（同时写入 `docs/prd/browser.md` 与 `docs/design/contracts/browser.md`）：

1. **锁定态禁切标签、禁碰地址栏**：
   - 前端 `iris-app/src/components/browser-panel.tsx`：标签切换、新建标签、关闭标签按钮在 `inputState !== "unlocked"` 时 `disabled`，对应 handler 首行用 `inputStateRef` 再查一次锁态；地址栏 `InputGroupInput` 与「前往」按钮在锁定态 `disabled`，`onChange`/`onFocus`/`onKeyDown(Enter)`/`handleNavigate` 均检查锁态；切到锁定态的 `useEffect` 清 `addressFocusedRef` 并把 `address` 回显为当前标签 URL（丢弃未提交半截输入）。纯判断抽在 `src/lib/browser-panel-guards.ts` 的 `canUseBrowserChrome`。
   - 后端 `crates/desktop/src/browser/http.rs`：界面 HTTP 接口 `create_tab`、`activate_tab`、`close_tab`、`navigate` 在 `!instance.unlocked()` 时返回 **409** JSON `{"error":"当前窗口已锁定，请先点击画面解锁后再..."}`。模型 MCP（`browser/mcp.rs`）直接调 `manager.activate_tab`/`create_tab`/`goto`/`close_tab`，不经过这些 handler，因此**模型在锁定态照常工作**。
2. **填满窗口使用真实分辨率**：
   - 后端 `manager.rs`：`desired_viewport` 改为存 `ViewportSpec { width, height, scale_factor }`（`normalize_viewport` 尺寸限 40–8192、DPR 限 0.5–4.0 三位小数）；`resize_viewport` 接收 `scale_factor` 并在 `Emulation.setDeviceMetricsOverride` 传真实 `deviceScaleFactor`（替换原先两处写死的 `deviceScaleFactor: 1`）；`Page.startScreencast` 去掉固定 `maxWidth: 2560` 上限，让推流帧按真实物理像素输出。`http.rs` 的 `ViewportBody` 增加可选 `device_scale_factor`（缺省 1.0 向后兼容）。
   - 前端：`computeBrowserViewport`（`browser-panel-guards.ts`）按舞台实测 CSS 尺寸与 `window.devicePixelRatio` 计算视口与物理像素；`browserSetViewport` 传 `device_scale_factor`；视口同步失败改为**最多 4 次递增退避重试**（修复首次失败后因面板不再触发 ResizeObserver 而永久卡在 1280×800 启动小视口的问题），并监听窗口 `resize` 以响应跨屏 DPR 变化。`lastSentViewportRef` 同时比对 DPR，DPR 变化时重发。组件卸载时取消重试定时器。
3. **移除浏览器「前置 / 置前」按钮**：删除 `browser-panel.tsx` 工具栏中 `aria-label="弹出窗口"`、提示「将原生浏览器窗口置前」的按钮及 `handleFocus` 函数、未再使用的 `ExternalLinkIcon` 与 `browserFocus` 前端导入。后端 `/api/browser/instances/{id}/focus` 接口、前端 `api.ts` 中的 `browserFocus` 导出和模型工具 `browser_focus` 均保留不动（原生证书/PIN 弹窗仍由 `browser_handoff` 等交接流程自动浮出）。

**本轮验证结果**：`npm test`（43 项含新增 4 项视口/锁态测试）通过；`npm run build` 通过；`cargo test -p iris-app --lib browser:: --locked`（7 项含新增 3 项 409/DPR 参数测试）通过；`cargo clippy -p iris-app --lib --locked -- -D warnings` 通过；修改的两个 Rust 文件单独 `rustfmt --check` 通过（工作区 `cargo fmt --check` 仅报上游原有的 `context_api.rs` 与 `state.rs` 两处未格式化差异，未顺手改无关文件）。真实窗口里启动 Chromium 切标签与高分屏填满窗口的端到端手测未在本轮执行。

### 12.2 其余待补接口（实施前按新 PRD 对齐）

1. **侧边栏与主工作台**：
   - 主工作台入口、任务段、子代理、已打开窗口、历史与远程会话分组的查询接口（数据直接派生自底层会话、委派记录与折叠块，宿主不另建子会话账本）。
   - 「本机/远程 Radio + bento + 时间倒序索引」相关旧接口与字段（含 `active_id` 语义、旧 `POST /api/session/reset` 兼容路径）的处置说明。
   - 主工作台不可删的接口硬规则；首次升级沿用最近活跃本机 `iris` 会话的选取规则。
2. **底层上下文折叠**：
   - `compress` / `decompress` / `search_context` / `context_status` 的参数与返回结构、折叠块的持久化与确定性恢复（账本是否随对话记录重建）、层级谱系与检索索引。
   - 折叠视图对模型上下文的投影规则与安全保护底线（工具调用/结果配对、最新意图与最近现场保护、首条目标保留、不自指折叠、受保护内容、失败不中断）在实现层的落点。
   - 「查看块原文」只读语义；折叠提醒的临时注入与重启不堆积；清空会话后折叠块不混入新上下文。
   - 设置项：上下文窗口大小与折叠总开关（不提供折叠工具审批档位）。
   - 移除项：`archive_threshold`（旧的按百分比自动归档阈值作废）、阈值触发后的归档写回与 reset 清空、`config.json` 中对应字段与迁移处置。
3. **会话多窗口**：
   - 窗口生命周期接口（开窗、聚焦、幂等去重、关窗不中断、主窗口关闭后的重建入口、最后窗口关闭才退出）、重启只开主窗口。
   - 按底层会话标识的实时流与工具审批转发（多窗口观看同一会话保持一致、审批跨窗同步）、按 `conversation_id` 的事件多路分发。
   - 委派卡片「新窗口打开」的早期点击（子会话标识尚未产生时的挂起与自动开窗）、失败回退。
   - 副窗口向远端子上下文（含跨机委派）直接续接的路径与权限/审批归属。
   - 内嵌浏览器面板仅主窗口的约束在接口上的表达（副窗口聚焦回主窗口的入口）。
4. **工具与会话作用域**：
   - 本地 `delegate` 子代理复用一个父会话作用域 token（不新增子代理 kind）时，侧边栏「子代理」列表与子会话窗口如何由委派记录驱动。
   - 折叠工具与 `render_ui` 在会话作用域 MCP 与策略集里的登记、默认值补齐（新增内置工具策略键的 `upgrade_builtin_entries` 机制）。
5. **旧条目勘误（实施前按新 PRD 更新本文件对应段落）**：
   - 3.1–3.4 中侧边栏 bento、Radio、时间倒序列表、`clamp(200px, 20vw, 244px)` 等布局与组件描述：已被主工作台导航取代。
   - 4.4 会话作用域 MCP 与 7.2 路由表中的单 `active_id` 与旧会话切换语义：需按多窗口/主工作台重述。
   - 五节「归档与上下文关系」中的阈值折叠与远端归档后重置 `context_id` 条款：仅保留「远端上下文不由本地裁剪」的精神，具体动作按新 PRD 更新。
   - 第七节（原六点五）桌面壳与打包及基线表中「宿主只有一个 main 窗口」的描述：已被多窗口取代。

---

## 十三、当前实现基线与本轮待做缺口（写本版 PRD 时核实，迁移自原 PRD 第十一节）

> 阅读提示：本表是写上一版 PRD 时核实的实现基线，属于历史快照。其中「对端会话并入统一列表 / 会话内就地审批」「宿主单一 main 窗口」「会话列表按我的会话 / 对端会话分组」等条目，已被 `docs/prd/session-workspace.md` 与新 `docs/prd/iris-app.md` 的「主工作台导航 + 会话多窗口 + 底层上下文折叠」取代，实施前须按新 PRD 重述本表并补齐第十二节列出的接口契约。

| 项 | 当前代码真实情况 | 本轮目标缺口 |
| --- | --- | --- |
| 前端 | `iris-app/src/` 已有单会话聊天界面与本轮已合入的多会话/选择器/配对/浏览器面板组件 | 对端会话并入统一列表（我的会话 / 对端会话分组）、会话内就地审批替代独立审批弹窗 |
| infer | 多卡片注册表、`/cards` CRUD、`/provider` 已实现；A2A 双绑定 + SQLite 上下文/任务存储；单 token 主体；`allow_self` 已有但未在桌面生效 | 默认 `iris` 不可删且启动无条件落库、`serve_uds` 与 UDS 路径修复、`agent_list`/`delegate` 与远端目录接口、`shared`/`allow_delegate`、`PATCH` 与非 MCP 更新不换 `instance`、按任务解析模型、公开 `Principal` 与 `gated_agents_router` |
| 宿主会话与 `/api` | 全局单一 `session.json` 与单一 `turn_cancel`，硬编码调 `agents/iris`；`/api/*` 无鉴权（只依赖回环），`/api/cards` **不存在**；`/api/mcp` 工具卡与 `session_allowed` 全局共享 | 按 `conversation_id` 的多会话存储、切换与本地/远端双路 A2A 客户端；会话作用域 MCP（独立账本与审批）；`Host` 头校验与非回环监听拒绝；conversations 与 peers API；`Landlock` 读白名单收紧 |
| 局域网与互信 | 完全未实现（无 mDNS、无 TLS、无配对、无 peer 存储、无免密开关、无引荐） | 独立对端 HTTPS 监听器、`mdns-sd`、可切换免配对开关 `peer.open_pairing`（默认关，仅人工可切）、SPAKE2 PIN 配对与 X25519+Ed25519 open 配对、Ed25519 身份、证书固定、每对端 token/ACL/解绑、对端 `/peers/referrals` 与一键导入/批量互连 |
| 主机浏览器与 CDP MCP | 完全没有浏览器模块、浏览器工具或 CDP 客户端；宿主只有一个 `main` Tauri 窗口 | 新增 `browser` 管理模块、主机 Chrome 多开与多标签、`/api/browser/mcp` 17 个工具与 `iris.mcp` 下发、`browser-panel.tsx` 内嵌面板、密码库与原生交接状态机（契约见 `docs/prd/browser.md`） |
| khala | 读 15 / 写 26 / 节点 3 已实现，`mcp_router` 已挂进宿主；`a2a.socket` 指向未绑定的 infer UDS | 代码工具面无需改；随 infer UDS 修复验证桌面节点派发连通，并遵守节点凭据不被 `delegate` 继承 |
| skill | `mcp_router`/`serve_mcp_tcp` 已实现并挂 `/skill/mcp`（`Dangerous` 面）；默认四根只读；`standard`/`strict` 已对 4 个 skill 写工具设 `ask` | 代码无需为配对改接口；保持 `/skill/mcp` 只在回环暴露，对端工具按 `tool_policy` 显式授权 |
