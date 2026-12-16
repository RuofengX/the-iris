# irish 调研报告：交互 shell、A2A 默认工具与 skill/khala 加载

> 历史调研：本书记录当时的调研结论；当前实现与决策以代码和 [`overview.md`](overview.md) 为准。

基线：the-iris `master` `8efb8c3`（当前 worktree）。证据标记：`【核实】` 表示直接读取代码、本机文件、依赖源码或官方文档；`【建议/待确认】` 表示设计判断或尚未实现、尚未实测。本次只读，未修改任何文件。

---

## 0. 结论先行

1. **【核实】irish 已有可复用骨架，但当前不是 shell，而是编码助手 TUI。** `Context`/`FileStore`、`Inference` 推理循环、`DynamicTool`/`Toolbox`、MCP 客户端、流式 TUI、协作取消与重试都可以继续用；冲突集中在系统提示、CLI 语义、启动依赖、会话路径、输入层和命令执行层。
2. **【建议】A2A 默认工具应当是 `core` 的“AgentCard 即 DynamicTool”机制，而不是另写一个通用 `a2a` 工具，也不建议默认包成 MCP。** irish 启动时发现 infer 的 AgentCard，每张卡片生成一个 `DynamicTool`；模型按卡片名称、描述和 skills 选择委托。`Inference` 循环无需为 A2A 特判，基本同步调用可以直接走现有工具链路。
3. **【核实】A2A 库应选 `a2a-lf` 0.4.x + `a2a-client-lf` 0.3.x。** 两者分别提供 v1.0 类型和异步 JSON-RPC/REST/SSE 客户端，仓库已有 `reqwest 0.13.5`，版本能对上。`~/Coding/a2a_gateway/gateway` 虽然声明了 `a2a-lf = "0.3"`，但源码没有使用它，而是手写 JSON-RPC/SSE 和一张旧形状的 Agent Card，不能直接当模板。
4. **【核实】当前仓库没有 `infer` 服务。** 工作区只有 `core`、`irish`、`khala` 三个 crate；infer 的 AgentCard 地址、认证、`supportedInterfaces`、流式能力和任务语义都未实现，必须作为待确认项。
5. **【核实】skill 必须渐进披露。** 本机两个用户技能根下共有 22 个唯一顶层 `SKILL.md`，合计 248,267 字节；若整份装入上下文约 6.2 万 token，而只列 `name + description + 路径` 约 2.8k token。本机最大的单个 `SKILL.md` 为 30,970 字节，且技能目录还含大量 `references/`、`scripts/`、`assets/`。
6. **【核实 + 建议】khala 保持 MCP 服务；skill 更符合 irisOS 的独立 skill 服务方向，但需要分两期接：** 一期用 MCP 兼容工具（`skills_list` / `skill_load` / `skill_read`）让当前 irish 直接可用；二期利用 `rmcp` 已内置的 SEP-2640 skills 协议（`rmcp 3.13.0`）注入目录和原生加载。
7. **【核实 + 建议】irish 当前不能直接设为登录 shell。** 启动即要求模型名和 API key；没有 `-c`/脚本/非 TTY 语义；TUI 会直接进入 raw mode；没有历史、补全和普通命令执行。最低可行方案是增加 shell 分发入口：交互 TTY 且无参数进入 irish TUI，其余情况 `exec` 回退到真实 shell（如 `/bin/bash`）。

---

## 1. irish 现状

### 1.1 入口与配置

**入口参数**【核实】：`irish --allow-shell`（是否给模型 shell 工具，默认关闭）；`irish --print/-p`（一次性执行，必须带提示词）；其余位置参数全部拼成提示词，进入 TUI 时作为第一句提问（`crates/irish/src/main.rs:35-47`）。没有 POSIX shell 的 `-c`、`-l`、`-i`，不区分脚本路径。

**配置路径与生成**【核实】：
- 配置遵循 XDG：`$XDG_CONFIG_HOME/iris/config.toml`，否则 `~/.config/iris/config.toml`；irish 自己重写了路径函数，没有 `--config`，与 `Config::default_path()` 重复（`main.rs:193-199`、`config.rs:268-274`）。
- `Config::load` 合并 `Toml::file` 与 `Env::prefixed("IRIS_").split("__")`；环境变量优先于文件（`config.rs:230-237`）。
- `load_or_create` 在文件不存在时按默认值生成；默认 `provider.model` 为空、`mcp.servers` 为空、`storage.chats_dir = "~/.agents/chats"`（`config.rs:244-256,135-147`）。
- 配置包含 `[provider]`、`[providers.<name>]`、`[agent]`、`[storage]`、`[[mcp.servers]]`、`[daemon]`（`config.rs:45-60`）。
- **注意**：`irish` 的 `Session::build` 直接使用默认 `config.provider`，不解析 `[providers.<name>]`；`core` 已有 `Config::resolve_model` 与 `Config::build_model` 可复用（`main.rs:140-159`、`config.rs:276-339`）。
- `provider.timeout_secs` 当前没有接入 `Session::build` 的模型客户端构造；`agent.system_prompt` 若填写会完全覆盖自动生成的提示词（`main.rs:168-172`）。

**启动依赖**【核实】：`main` 先加载配置、连接 MCP、构建 `Session`（要求模型名和密钥），然后才创建 chats 目录并分支到 `--print` / TUI（`main.rs:68-105,149-151`）。缺少模型或密钥时，连 `--print` 和普通 shell 场景都无法启动。

### 1.2 工具装配与系统提示

**工具装配**【核实】：
- `Toolbox` 只是按顺序保存 `Vec<DynamicTool>` 的容器，提供 `push`、`shell`、`extend`、`mcp`、`into_tools`（`tool/mod.rs:20-77`）。
- irish 的 `build_tools` 手写 MCP 连接循环：遍历 `config.mcp.servers`，`McpServer::connect`，再 `tools(prefix)` 包成 `DynamicTool`；连不上只向 stderr 警告（`main.rs:110-137`）。
- `McpConfig` 支持 stdio / streamable HTTP、headers、authorization、env、cwd、`prefix_tools`、`timeout_secs`；默认工具调用超时 120 秒（`mcp.rs:45-70,27-31`）。
- 当前 MCP 适配只取 `connection.tools()`，没有暴露 resources、prompts、skills；`connection` 是私有字段（`mcp.rs:230-255`）。
- `McpServer::connect` 的握手没有显式超时；`build_tools` 在 TUI 启动前同步连接，某个外部 MCP 命令挂起会拖住启动。

**`Inference` 工具执行**【核实】：
- `Inference` 持有静态 `Vec<DynamicTool>`；`run_streaming_with_tools` 在模型回复后按顺序执行工具，把 `ToolResult` 写回 `Context`，再调用 `on_tool`（`infer.rs:346-473`）。
- 工具按名称执行，`run_tool` 用 `find` 取第一个同名工具。`with_tools` 注释写“同名工具以后注册的为准”，与实现不一致；接入多张 A2A 卡片时需要保证工具名唯一（`infer.rs:273-277,489-506`）。
- 【历史结论，已被新决策取代】原书指出推理循环是 `loop {}` 且建议自调用前补 `max_steps`；现行决策明确不设步数/深度/预算硬上限（见 `overview.md` 决策 3、4），只保留取消与检查点（当前 `Inference` 已在工具执行期间响应取消）。不再建议补步数上限。

**系统提示**【核实】：
- `build_prompt` 写死“运行在 iris 里的编码助手，负责查看文件、执行命令、修改代码”，并列出所有工具的第一行摘要（最多 200 字符）；有 `shell` 工具时才追加 shell 使用规则（`prompt.rs:8-44,47-58`）。
- 优点：新增 `DynamicTool` 会自动出现在提示词里。缺点：编码助手定位、规则偏文件/磁盘/进程；不包含当前工作目录、系统 shell、skill 目录等；自定义 `agent.system_prompt` 会整体绕过自动工具/skill 目录。

### 1.3 上下文与会话存储

- `Context<S: TextStore>` 以 JSONL 保存 rig 的 `Message`，追加 O(1)，插入/删除/替换才整段重写（`context.rs:48-51,148-152`）。`FileStore` 按 100 ms 间隔合并落盘，Drop 时同步补写（`store/mod.rs:21`、`file.rs:97-125`）。
- irish 每次启动在 `~/.agents/chats/` 新建 `chat-{Unix秒}.jsonl`；只有上下文为空时才写入系统提示（`main.rs:202-219`）。
- **风险**：同一秒内启动两次会打开同一个文件；如果文件里已有内容，新会话不会写入系统提示，可能串会话。没有 resume/list 功能；`--print` 也会创建聊天文件。

### 1.4 TUI：流式、取消、重试

- 内联视口 `Viewport::Inline(rows - 1)`，已定稿内容用 `insert_before` 写入终端 scrollback，画布只保留活跃块（`tui/mod.rs:483-494,747-790`）。
- 流式通道：`Update::Event(Item<StreamEvent>)` 和 `Update::Tool(ToolResult)` 共用无界 mpsc；`run_task` 在后台跑 `Inference`，界面不杀任务，而是共享 `Cancel` 协作取消（`tui/mod.rs:68-106`）。
- 活跃块状态机只有 `Idle` / `Text` / `Tool`；工具结果按到达顺序对应调用，不按 call id 对应（`tui/mod.rs:124-149,268-288`）。
- 重试：只在 `Inference` 返回 `Err` 时退避重试，指数翻倍封顶 60 秒；不重试 `End::Failed` / `UnresolvedToolCalls`，也不在 `--print` 中重试（`tui/mod.rs:50-66,597-623`）。
- 按键：Ctrl-C 首次取消并 arm，再次直接退出；Esc 在空闲时直接退出；Ctrl-D 直接退出；`exit`/`quit` 只有在队列里完全匹配且没有 pending 时才退出（`tui/mod.rs:542-544,671-742`）。
- 输入层是 `Vec<char>`，支持左右/Home/End/Backspace/Delete/Ctrl-A/E/U/W；没有 Up/Down 历史、Tab 补全、Ctrl-R、括号粘贴、Resize 处理（`tui/mod.rs:330-369`）。
- 没有挂起/恢复 TUI 的机制；运行 `vim`、`top`、`ssh` 这类交互程序会破坏 raw mode 或内联视口。

### 1.5 非交互 `--print`

- `--print` 必须带提示词；执行 `one_shot`，只打印 `StreamEvent::Text` 增量，不打印工具调用/结果，最后补换行；没有文本时向 stderr 打印结束原因（`main.rs:83-88,222-247`）。
- 没有从 stdin 读提示词、没有 JSON 事件输出、没有 `--session`/`--continue`、没有独立退出码约定；仍会创建 chats 文件并构建完整 Session。

### 1.6 可复用与冲突清单

| 方面 | 可直接复用 | 与新定位冲突/需要改 |
| --- | --- | --- |
| 配置 | `Config`、`IRIS_*` 覆盖、模型/密钥解析、`[[mcp.servers]]` | irish 忽略命名 provider；无系统配置/启动参数源；启动即要求模型和 key |
| 上下文/存储 | `Context`/`FileStore` 的 JSONL、原子追加、落盘 | `~/.agents/chats/chat-{秒}.jsonl` 语义不适合 shell；同秒冲突；无 resume |
| 推理 | `Inference` 循环、流式回调、工具结果回填、取消检查点、重试 | 无 step 上限；工具执行不可中断；同名工具查找与注释不一致 |
| 工具 | `Toolbox`、`DynamicTool`、`McpServer`、`ShellTool` | 没有 A2A/skill；MCP 启动同步且无握手超时；只支持 MCP tools |
| 提示词 | 按实际工具生成、工具描述截断 | “编码助手”定位；没有 cwd/skill 元数据；自定义 prompt 会绕过自动列表 |
| TUI | 内联视口、流式渲染、工具树、协作取消、退避重试 | 无 shell 模式、历史、补全、粘贴、交互子进程挂起；退出键语义是聊天语义 |
| 非交互 | `--print` 流式纯文本输出 | 没有 stdin/JSON/工具事件；不能执行 shell 命令；仍依赖模型配置 |

---

## 2. A2A 作为默认工具：AgentCard 即 DynamicTool

### 2.1 结论：用“卡片即工具”，不要另写通用 A2A 工具，也不要默认接 MCP

【建议】把 A2A 客户端和卡片适配放在 `core`，由 `irish` 在启动/刷新时发现 AgentCard，并把每张卡片包成一个 `DynamicTool`：

| 方案 | 做法 | 评价 |
| --- | --- | --- |
| A. 内置卡片工具（推荐） | `core::a2a` 提供 `AgentCard -> DynamicTool`；irish 自动发现 infer 卡片并放入 `Toolbox` | 与现有 `Inference`、`Toolbox`、`prompt.rs`、TUI 最自然；模型看到的是“一个可委托的子代理”；复用 `a2a-lf`/`a2a-client-lf` |
| B. A2A 接 MCP | 写一个 A2A MCP 服务，在 `[[mcp.servers]]` 配置 | 多一个进程和配置；当前 `McpServer` 只能取 tools，流式/取消/进度无法直接进 TUI；没必要作为默认 |
| C. 单个通用 `a2a` 工具 | schema 暴露 `agent` / `operation` / `message` | 工具少但模型要自己记 agent 名单和操作；与补充需求“卡片即工具”相反 |

补充需求里的“把 irish/infer 自己的 AgentCard 当作可调用的子代理工具”也落在这里：**卡片来源是远程还是本地不重要，产出统一是 `DynamicTool`**。`Inference` 只需要做两件事就能承载：保持 `DynamicTool` 列表即可；`run_tool` 改用 rig 的 `run_with`，通过 `ToolContext` 的 runtime scope 传入 `Cancel` 和进度 sink（见 2.5）。

### 2.2 发现、配置与装配

【建议】新增最小配置（名字可调整，注意不要和现有 `Toolbox` 概念冲突）：

```toml
[a2a]
infer_url = "http://127.0.0.1:<port>"
token_env = "IRIS_INFER_TOKEN"   # 只存环境变量名，不落密钥值
timeout_secs = 120

[[a2a.agents]]
name = "infer"
url = "http://127.0.0.1:<port>"
token_env = "IRIS_INFER_TOKEN"

[a2a.self]
enabled = false
```

发现流程：读取配置，HTTP GET 卡片 URL（A2A v1.0 标准位置 `/.well-known/agent-card.json`）；用 `a2a-lf` 的 `AgentCard` 反序列化，不另造字段结构；需要认证时用 `a2a-client-lf` 的 `AuthInterceptor::bearer` / 自定义 header，`token_env` 指向环境变量或系统 credential；每张卡片生成一个 `DynamicTool` 加入 `Toolbox`；连接失败只警告，不阻止 shell/AI 启动，最好异步发现或按需重试；会话中途刷新卡片时需同步更新 `Context` 里的系统提示（`open_chat` 只在上下文为空时写系统提示，`main.rs:212-217`）。

**注意**：当前仓库没有 infer 服务（`Cargo.toml` 只有 core/irish/khala），infer 的地址、认证、卡片形状和流式语义都未核实。

### 2.3 工具 schema 应暴露哪些操作

【建议】MVP 的模型可见接口尽量小：**一个卡片一个工具，只有一个“委托”动作**。同步/流式由宿主按卡片能力选择，不把 `SendStreamingMessage` 做成独立模型参数。

| 操作 | 是否暴露给模型 | 建议 |
| --- | --- | --- |
| `SendMessage` | 核心，隐藏在卡片工具里 | 卡片不支持 streaming 或流式失败时使用 |
| `SendStreamingMessage` | 不作为单独操作暴露 | 卡片 `capabilities.streaming == true` 时宿主默认选它 |
| `GetTask` | 默认不暴露 | 流异常、返回长任务或续接时由宿主内部调用 |
| `CancelTask` | 默认不暴露 | 用户 Ctrl-C / 超时 / 关闭会话时由宿主调用 |
| `SubscribeToTask` | 默认不暴露 | 断线续流由宿主内部处理，MVP 可不做 |
| 发现 AgentCard | 不暴露 | 宿主启动/刷新时 GET；另设 `/agents` 之类的命令查看 |
| 列出 skills | 不暴露 | 把卡片 `skills` 摘要写进工具描述 |
| 委托/派发 | 是 | 卡片工具本身就是委托动作 |
| `ListTasks`、push config | 不暴露 | 首版不需要 |

**单卡片工具 schema 草案**：

```json
{
  "type": "object",
  "properties": {
    "message": { "type": "string", "description": "要委托给该智能体的任务或问题。" },
    "context_id": { "type": "string", "description": "可选。继续已有 A2A 上下文时，填上次结果里的 context_id。" },
    "task_id": { "type": "string", "description": "可选。续接已有任务时，填上次结果里的 task_id。" }
  },
  "required": ["message"]
}
```

- 不暴露 `stream` 布尔开关：宿主根据 `AgentCard.capabilities.streaming` 自动选择。
- 不暴露 `skill` 选择参数：A2A 标准 `SendMessage` 没有这个字段。
- 若以后需要模型主动管理长任务，再加窄工具/动作 `a2a_tasks {action: get_task|cancel_task|subscribe_to_task, agent, task_id}`；不要一开始把 5 个 RPC 方法全暴露。

**工具结果草案**（作为 `ToolOutput::text` 或 JSON 文本进入 `ToolResult`）：

```json
{
  "agent": "infer",
  "task_id": "…",
  "context_id": "…",
  "state": "completed",
  "text": "最终回答…",
  "artifacts": [ { "name": "…", "parts": [ { "text": "…" } ] } ]
}
```

- 大产物可截断或只返回 URI/摘要；TUI 的 `result_nodes` 当前只展示最多 10 行（`tui/mod.rs:895-925`）。
- A2A 失败转成 `ToolExecutionError`，`Inference` 会作为失败的 `ToolResult` 回填，模型可继续处理（`infer.rs:488-505`）。

**工具名称与描述**：名称来自配置别名或卡片 `name`，做 ASCII 清洗，必须唯一；建议用 `a2a__infer` 或直接 `infer`，避免与 `shell`、`skill`、`graph`、`graphs` 及未来 MCP 工具撞名。描述第一行要短（`prompt.rs` 的系统提示摘要只取第一行并截到 200 字符）；建议形如：`委托给 infer 推理服务（子代理）。<card.description> 可用技能：<skill 名称与一句话说明>。` 卡片 `skills` 最多列前 N 个并截断；不要把每个 skill 变成独立工具。

### 2.4 模型如何选择委托，以及结果如何进对话与 TUI

**模型选择**【建议】：复用 `prompt.rs` 的自动工具列表，让模型从工具名/描述中选择；在系统提示里加一条中性规则即可；卡片描述里写明“子代理/委托”和适用任务；多个卡片用不同名称和描述区分。当前一个模型回复里若请求多个工具，`Inference` 是串行执行的（`infer.rs:441-453`）。

**结果进对话**：卡片工具返回 `ToolOutput`，`Inference` 把 `ToolResult` 写回 `Context`，TUI 通过 `on_tool` 收到 `ToolResult` 并渲染工具树；模型下一轮能看到结果。工具返回的 `task_id` / `context_id` 会留在 tool result 消息里，模型后续可以带回来续接。不建议把 A2A 任务表作为 `Inference` 隐藏状态。

### 2.5 流式 A2A 事件如何映射到 TUI

**不要直接把 A2A 事件伪造为 `rig::StreamEvent`。** 原因：`Inference::run_streaming_with_tools` 的 `on_event` 只接收外层模型流的 `Item<StreamEvent>`；`StreamEvent::Text` 会被 TUI 当成助手回答文本，`Part` 下标属于外层 completion（`infer.rs:315-353`、`tui/mod.rs:204-266`）。工具执行在流结束后由 `run_tool` 直接 await，期间没有事件回调；`on_tool` 只在整批工具结果写回后触发（`infer.rs:386-459`）。A2A 的流事件不是 token 级增量：`StreamResponse` 有 `Task`、`Message`、`StatusUpdate`、`ArtifactUpdate` 四种（`a2a-lf 0.4.3 event.rs:17-24`）。

**推荐两条路径**：
1. **MVP（最省改动）**：工具内部消费 A2A 流，只返回最终 `ToolOutput`；TUI 只显示工具调用头 + 旋转动画 + 最终结果树。复用全部现有 TUI，不改 `StreamEvent`。
2. **有进度显示（推荐后续）**：利用 rig 已有的 `DynamicTool::new_with_context` 与 `ToolContext` scope：定义运行时 scope（`Cancel` + `mpsc::UnboundedSender<A2AProgress>`）；`Inference::run_tool` 创建 `ToolContext::new().with_scope(...)` 并调用 `tool.run_with(...)`；A2A 工具通过 `context.scope::<...>()` 读取取消标记和进度 sink；TUI 的 `Update` 增加 `ToolProgress` 变体，`Call` 增加 call id，在工具树下方显示状态行/子任务文本；工具最终结果仍走 `Update::Tool`。依据：rig 的 `ToolContext::with_scope`/`scope` 是运行时 scope（不参与序列化，`rig-core-0.46.0/src/tool/context.rs:209-231`）；`DynamicTool::new_with_context`（`tool/contextual.rs:182`）；`run_with`（`:292`）。

**A2A 事件映射建议**：`Task` 记录 task_id/context_id 和初始状态；`StatusUpdate` 更新状态行（`WORKING`、`INPUT_REQUIRED` 等）；`Message` 可能是最终回答或中间消息；`ArtifactUpdate` 按 `append`/`last_chunk` 累积或替换 artifact 文本，最终结果优先取 completed task 的 artifacts/status message；终态 `FAILED`/`REJECTED`/`CANCELED` 转成工具错误或明确状态；`INPUT_REQUIRED`/`AUTH_REQUIRED` 返回状态与 task/context id。当前 TUI 的 `Live::Tool` 只能显示一批调用和结果，需要扩展 `Call` / `result_nodes` 或加独立 `ToolProgress` 渲染。

### 2.6 自己调用自己与取消

**自调用的两种情况**：远程 infer 卡片（普通 A2A 客户端 → HTTP/SSE；若 infer 又暴露“调用 irish”的卡片，需要调用链/深度控制）；irish 自己的 AgentCard（需要可执行的 A2A 服务端，可用 `a2a-server-lf 0.6.0` 暴露 loopback HTTP/JSON-RPC+SSE，或为本地自调用实现进程内 executor，绕过 HTTP，但仍使用同一套 `AgentCard` 类型和 `DynamicTool` 适配）。

**必须加的防护**（原草案里的 `max_steps`/`max_depth` 建议已被现行决策取代：不设步数/深度/预算硬上限，自调用默认关闭）：
1. **取消与默认关闭**：不设 `max_steps`/`max_depth` 硬上限；自调用卡片默认关闭（`allow_self=false`），需要时按智能体配置显式开启，依靠取消传播与显式 `CancelTask` 收手。
2. **工具集收敛**：嵌套的子推理默认不暴露 A2A/self 卡片工具，或只允许明确白名单；至少禁止同一调用链再次调用自己。
3. **调用链标识**：在工具参数/metadata 中携带 trace/parent 标识，拒绝同一 `task_id`/调用链的递归。
4. **独立上下文**：自调用应使用全新 `Context`（不把父对话整段带入），只接收任务描述；续接通过 `context_id`/`task_id` 显式返回。

**UI 表现**：嵌套调用在外层只表现为一个工具调用；内层状态通过 `ToolContext` 进度 sink 显示在工具树下，内层最终文本不直接混入外层助手文本。若内层返回 `INPUT_REQUIRED`，MVP 可把它作为状态返回给父模型；真正向用户提问的 UI 交互需要另行设计。

**取消**：当前 `Cancel` 只在外层推理的步界、流项和工具执行前后检查；工具一旦开始执行，外层无法中断它（`infer.rs:439-452`）。A2A 工具需要接收同一个 `Cancel`：本地自调用把 `Cancel` 传给内层 `Inference.with_cancel`；远程 A2A 取消时向远端发送 `CancelTask`，中止 SSE 读取，并有界宽限后返回“已中断”错误结果；外层必须保证 tool call 与 tool result 数量相等，未执行或中断的调用应像 `interrupted()` 一样补错误结果（`infer.rs:509-514`）。当前 TUI 第二次 Ctrl-C 会直接退出，哪怕还有 pending 推理（`tui/mod.rs:673-689`）；接入自调用/长 A2A 后应改为等待收手/确认退出。

### 2.7 A2A 库评估

| 库 | 版本/来源 | 结论 |
| --- | --- | --- |
| `a2a-lf` | 本机缓存 0.4.3；Apache-2.0，Rust 1.85 | 首选类型库：`AgentCard`、`AgentInterface`、`Message`、`Task`、`StreamResponse`、RPC 方法常量等齐全。`AgentCard` 必填 `version`、`supportedInterfaces`、`capabilities` 等，字段 camelCase |
| `a2a-client-lf` | 最新 0.3.0 | 首选客户端：异步 JSON-RPC / REST 传输，按 AgentCard 的 `supportedInterfaces` 协商，SSE 流式解析；提供 `send_message`、`send_streaming_message`、`get_task`、`cancel_task`、`subscribe_to_task`、`get_extended_agent_card`；`AuthInterceptor::bearer` 支持 Bearer，`A2AClientFactoryBuilder::with_interceptor` 可加自定义 header。依赖 `reqwest ^0.13`，与本仓库 `reqwest 0.13.5` 对齐 |
| `a2a-server-lf` | 本机缓存 0.6.0 | 仅在 irish 需要对外暴露自己的 AgentCard（HTTP/JSON-RPC/SSE）时使用；只做自调用可先走进程内 executor |
| Gateway 的 `a2a-lf 0.3` | `~/Coding/a2a_gateway/gateway/Cargo.toml:17`、`Cargo.lock:69-73` | **不要照抄**：声明了依赖但源码未使用；`gateway.rs:1039-1069` 手写的卡片是旧形状（顶层 `protocolVersion`、`url`，没有 `version` 和 `supportedInterfaces`）。`a2a-lf 0.3.0` 和 0.4.3 的 `AgentCard` 都要求 `version`/`supportedInterfaces`，反序列化会失败 |

**已核实的协议事实**：A2A v1.0 的 AgentCard 发现位置为 `/.well-known/agent-card.json`；方法名包括 `SendMessage`、`SendStreamingMessage`、`GetTask`、`ListTasks`、`CancelTask`、`SubscribeToTask`、`GetExtendedAgentCard`（`a2a-lf 0.4.3/src/jsonrpc.rs:139-149`）。`SendMessageResponse` 是 `Task` 或 `Message`；`StreamResponse` 是 `Task`/`Message`/`StatusUpdate`/`ArtifactUpdate`（`types.rs:522`、`event.rs:17-24`）。**实现细节陷阱**：`a2a-lf` 的传输协议常量是大写字符串 `JSONRPC`、`HTTP+JSON`、`GRPC`、`SLIMRPC`（`types.rs:754-758`）；`a2a-client-lf` 的 default factory 用精确字符串做 key 查找，卡片里写小写 `jsonrpc` 可能匹配不到。

**infer 卡片的最小形状（按 a2a-lf 0.4.3，供对接核对）**：

```json
{
  "name": "infer",
  "description": "本地推理服务",
  "version": "0.1.0",
  "supportedInterfaces": [
    { "url": "http://127.0.0.1:<port>/", "protocolBinding": "JSONRPC", "protocolVersion": "1.0" }
  ],
  "capabilities": { "streaming": true },
  "defaultInputModes": ["text/plain"],
  "defaultOutputModes": ["text/plain"],
  "skills": []
}
```

---

## 3. 加载 skill 与 khala

### 3.1 khala：保持 MCP 服务

【核实】当前 khala 已是标准 MCP 服务：`khala serve` 常驻 Unix 套接字；`khala mcp` 是 stdio 薄代理；对外只有 `graphs` 和 `graph` 两个工具，参数统一 `{"op": ..., "args": ...}`。irish 在配置中加：

```toml
[[mcp.servers]]
name = "khala"
command = "khala"
args = ["mcp"]
prefix_tools = true   # 建议：避免 graphs/graph 与未来工具撞名
```

若 `khala serve` 未启动，`khala mcp` 非零退出；irish 只警告不退出，但模型没有这两个工具。irish 与 khala 共用配置时，`khala serve` 会自动跳过指向自身的 `khala mcp` 条目（`daemon/tools.rs:59-81`）。khala 当前不支持 HTTP 传输，也不支持 socket activation；`khala mcp` 是每个客户端按需起的 stdio 代理。当前 irish 在 TUI 前同步连接 MCP；对默认 shell，建议懒连接/异步连接并在失败时只在需要时提示。

### 3.2 skill：MCP 服务还是内置？

【建议】**优先作为独立 skill MCP 服务，但分两期接入 irish**；如果要先让 irish 单机可用，内置扫描可作为过渡，但不要长期维护两套。

理由：目标架构中已有 `skill` 用户服务的位置；`rmcp` 3.12/3.13 已内置 SEP-2640 Skills 扩展的类型、服务端/客户端方法（本仓库 `Cargo.lock` 解析为 `rmcp 3.13.0`；`rmcp-3.13.0/src/model/skill.rs:38,152,237`、`service/client.rs:1698,1728,2293`）。但当前 `core` 的 MCP 客户端只暴露 `tools()`，没有 resources/skills；`rig-rmcp 0.46.0` 的 `McpConnection::peer()` 可拿到 `ServerSink`，理论上可直接调用 `list_all_skills` / `get_skill` / `read_resource`。上游 `rmcp::SkillCatalog` 不能直接当本地多根索引：单根、跳过隐藏目录、拒绝 symlink、单 skill 512 文件/16 MiB 硬限、全量字节快照、无 watch/写回（`rmcp-3.13.0/src/handler/server/skill_catalog.rs:113,116,160`；`docs/research/skill.md`）。本机 `~/.pi/agent/skills` 有 12 个 symlink，`design-taste-frontend`/`impeccable`/`police-skills` 会超限，所以应复用 `rmcp` 协议类型/方法，但自研多根聚合、symlink、去重、信任和预算这一层。SEP-2640 明确规定：通过 `resources/read` 读 `SKILL.md` 不等于激活技能；宿主必须走技能加载路径、校验 manifest/digest 并按需批准；技能内容是 untrusted input，需显示来源，代码执行/`allowed-tools` 需逐 skill 批准。

**分期建议**：
- **一期（兼容当前 irish）**：skill MCP 服务暴露只读工具 `skills_list`、`skill_load`、`skill_read`；irish 不改 MCP 客户端即可用。可选 `skill_validate`，写工具默认不暴露。`skills_list` 只返回顶层 skill 的 `name`、`description`、`uri`/`source`；`skill_load` 返回 `SKILL.md` 正文 + 元数据 + 文件清单（不预读 resources）；`skill_read` 按 manifest 读单个支持文件，拒绝 `..`、绝对路径、symlink 逃逸，有大小限制。
- **二期（原生 host 能力）**：`core` 暴露基于 `rmcp` `Peer` 的 skills 客户端；irish 调用 `list_all_skills` 获取元数据，注入系统提示的 `<available_skills>`，激活时校验并加载正文；技能元数据不占 MCP 工具定义，预算更可控。
- **内置扫描过渡**：若暂时没有 skill 服务，可在 `core`/irish 做只读多根扫描（`~/.agents/skills`、项目 `.agents/skills`、可选 `~/.pi/agent/skills`），通过 `skill` 工具加载；但会重复服务端逻辑，只作为临时开关。

### 3.3 真实语料与上下文预算

**本次扫描结果**【核实】（`~/.agents/skills` 与 `~/.pi/agent/skills`，按 canonical path 去重）：

| 指标 | 数值 | 说明 |
| --- | --- | --- |
| 唯一顶层 `SKILL.md` | 22 个 | `~/.pi/agent/skills` 有 12 个 symlink 指回 `~/.agents/skills`，部分断链；需按 realpath 去重并跳过断链 |
| 全部 `SKILL.md` 字节数 | 248,267 字节 | 按 `字节数 / 4` 粗略估算约 **62k token**，不能全部常驻上下文 |
| `description` 总字节 | 9,795 字节 | 加 name 与路径后约 **2.8k token**（粗估） |
| 最大单个 `SKILL.md` | 30,970 字节 | `design-taste-frontend/SKILL.md`，约 7.7k token；还有 30,284 字节的 `tower`、22,768 字节的 `ui-ux-pro-max` |
| 技能目录其他文件 | 3,143 个，约 106 MB | `references/`、`scripts/`、`assets/` 等；只能按需读 |

**规范与真实语料的差距**：规范要求 `name` 是 1-64 字符的小写字母/数字/连字符、与父目录名一致；`description` 1-1024 字符；`allowed-tools` 是空格分隔字符串。本机语料存在 `description` 超过 1024、`allowed-tools` 为 YAML 列表、`compatibility` 为列表、`disable-model-invocation`、`hooks` 等扩展；应**读取宽松 + 诊断**，不要因为严格校验拒绝真实技能。写回时保留原始文本，不要整段 YAML→JSON→YAML 重排。

**渐进披露建议**：第 1 层系统提示只列顶层技能的 `name`、截断后的 `description`、来源根/URI，总预算设上限（例如 50 个技能或 4k token）；第 2 层模型调用 `skill`/`skill_load` 才读 `SKILL.md` 正文，建议单次上限 32 KiB（约 8k token），超限截断并提示剩余部分/文件路径，不预读 `references/`；第 3 层通过 `skill_read` 或 shell/文件工具按需读取。过滤 `disable-model-invocation: true` 的技能；隐藏嵌套技能；对项目级技能加信任门；来源/服务器标识必须可见；不要自动执行 `scripts/`/`hooks`。

### 3.4 工具接口草案：skill

若走内置/宿主 `skill` 工具：

```json
{ "type": "object", "properties": { "name": { "type": "string", "description": "系统提示里 available_skills 列出的技能 name。" } }, "required": ["name"] }
```

返回示例（参考 opencode 的 `skill` 工具输出格式）：

```text
<skill_content name="archify">
# Skill: archify
...SKILL.md 正文...
Base directory for this skill: /var/home/ruofeng/.agents/skills/archify
Relative paths in this skill (e.g., scripts/, references/) are relative to this base directory.
<skill_files>
/var/home/ruofeng/.agents/skills/archify/references/authoring-contract.md
...
</skill_files>
</skill_content>
```

- 文件清单只采样/有上限，不预读文件内容。
- 若 `name` 不存在，错误里列出可用 name；若重名，要求用 `uri`。
- 若走 skill MCP 一期，工具名用 `skills_list`/`skill_load`/`skill_read`，语义与上面一致；写工具不暴露给模型。

### 3.5 与 A2A、khala 的统一装配

【建议】所有工具仍由 `Toolbox` 汇总：A2A 卡片每张一个 `DynamicTool`（默认 infer）；khala 两个 MCP 工具（`khala__graphs`/`khala__graph` 或 `graphs`/`graph`）；skill 用内置 `skill` 工具或 skill MCP 兼容工具，二期原生技能元数据进入系统提示；shell 保留现有 `ShellTool` 给模型用。系统提示构建器改为接收 `tools + skills + cwd` 或等价结构；当前 `prompt.rs::build_prompt(tools)` 只能看工具，需要扩展，且要处理 `agent.system_prompt` 覆盖时的合并/禁用策略。

---

## 4. 作为交互 shell 的 UX

### 4.1 当前差距

【核实】当前 irish 离“默认登录 shell”还差一整层：

| 需求 | 现状 | 影响 |
| --- | --- | --- |
| 无模型/无密钥也能登录 | `main` 启动即 `Session::build`，缺模型或 key 直接失败（`main.rs:70-88`） | 无网络/无密钥时无法使用 shell |
| 普通命令执行 | 用户输入全部发给模型，只有 `--allow-shell` 后模型才能调 shell 工具 | `ls`、`cd` 都无法直接执行 |
| `-c`/脚本/非 TTY | 没有 `-c`、`-l`；无 TTY 时 `enable_raw_mode()`/内联视口失败（`tui/mod.rs:483-512`） | `ssh host ls`、`scp/sftp`、脚本全部不可用 |
| 管道/重定向/作业控制 | 没有用户 shell 执行层；`ShellTool` 只服务模型，内部 `sh -lc`（`shell.rs:184-191`） | 需要复用真实 shell，不应重写 POSIX shell |
| 退出 | 只有 `exit`/`quit` 精确匹配且无 pending；`exit 1` 会发给模型（`tui/mod.rs:542-544`） | 不符合 shell 语义 |
| Ctrl-C | 首次取消并 arm，第二次直接退出；空闲时 Esc 直接退出（`tui/mod.rs:671-701`） | shell 中 Ctrl-C 应中断当前命令/清行，不应退出 |
| 历史/补全 | 无 Up/Down、无 Tab、无 Ctrl-R（`tui/mod.rs:329-369`） | 默认 shell 几乎不可用 |
| 交互子进程 | TUI 一直 raw mode，没有 suspend/restore | `vim`、`top`、`ssh`、`sudo` 等无法正常运行 |
| 工作目录 | prompt 不包含 cwd；`ShellTool` 每条命令单独 `-lc`，`cd`/env 不持久 | 模型看不到当前目录；用户 `cd` 不生效 |
| 会话存储 | 启动即写 `~/.agents/chats/chat-{秒}.jsonl`，同秒冲突 | 普通 shell 命令不应产生聊天文件 |
| `$SHELL` | `Shell::detect` 优先 `$SHELL`（`shell.rs:125-130`）；若登录 shell 是 irish，可能递归调用自身 | 必须排除自身路径，使用 `IRIS_FALLBACK_SHELL` 或 `/bin/sh` |

【核实】当前 irish 没有调用 git，也没有假设 cwd 在 git 仓库内；非 git 目录本身不是问题。问题在于系统提示是编码助手定位、没有 cwd 上下文，以及未来按 pi 风格做技能祖先扫描时不能以 git root 为停止条件。

### 4.2 登录 shell 兼容：推荐“分发器”方案

【建议】`docs/research/irisos.md` 的方案比较结论与当前代码核实一致：直接把 `/usr/bin/irish` 设为登录 shell 当前不可行（`sshd` 对 `ssh host cmd` 会调用用户 shell 的 `-c`，`scp/sftp/rsync`、`su`、脚本都经过登录 shell；root 管理员改坏会被锁死）。

【历史草案，已被新决策取代】当前实现是 `irish` 直接 shell 化（brush），不做 bash 分发器；`/etc/passwd` 的 shell 直接指向 `/usr/bin/irish`。以下方案 B 仅作历史对照：

推荐方案 B：`/etc/passwd` 的 shell 指向 `irish`（或包装器），但 `irish` 做分发：
- 交互 TTY、无参数、`TERM != dumb` → 进入 irish TUI；
- 有参数 / `-c` / 非 TTY / `TERM=dumb` → `exec` 回退到真实 shell（`/bin/bash` 或 `/bin/sh`）并原样转发参数，保留退出码；
- `--print/-p` 作为显式 AI 非交互入口，不参与 shell `-c` 语义；
- `argv[0]` 可能以 `-` 开头（login shell），需要识别并正常处理；
- 现行部署：`iris` 与 `root` 的登录 shell 都是 `/usr/bin/irish`，break-glass 管理员 `iris-admin` 保留 `/bin/bash`；`/etc/shells` 同时保留 `/bin/bash`、`/bin/sh` 并加入 `/usr/bin/irish`；否则 `su/chsh/pam_shells` 会把它当 restricted shell。
- 回退 shell 选择：`IRIS_FALLBACK_SHELL` > 用户原 shell（如果 `$SHELL` 不指向 irish）> `/bin/bash` > `/bin/sh`；避免 `$SHELL` 指向 irish 导致递归。
- TUI 初始化失败、无 TTY、无配置/密钥时，回退到真实 shell，至少不能让用户无法登录；AI 不可用时显示简短提示即可。

**CLI 草案**：

```text
irish                       # TTY: 混合式 TUI；非 TTY: exec 回退 shell
irish -p/--print "问题"     # AI 一次性；支持 stdin（无参数时）；stdout 只输出答案
irish -c "命令"             # shell 命令；exec 回退 shell -c
irish script.sh [args...]   # exec 回退 shell script.sh ...
irish -l / argv0 "-irish"   # 登录 shell 处理；非 TTY 回退真实 shell
irish --shell               # 显式退出 AI 外壳，exec 真实 shell（救援入口）
```

**破坏性变更**：当前 `irish 查看下磁盘` 是把位置参数当 AI 提示词；作为登录 shell 后，裸位置参数应优先按脚本路径处理，AI 调用改为 `-p` 或显式前缀。需要产品确认。

### 4.3 普通命令、管道、重定向与状态

【建议】不要自研 POSIX shell 解析器。分两层：
1. **用户 shell 命令**：把命令行交给真实 shell 执行，保留管道、重定向、变量展开、通配符、作业控制语义。MVP 可以让 `cd`、`export`、`unset`、`exit`、`pwd` 作为宿主内建处理，维护 `cwd`/环境/上一条退出码；其余命令/管道通过回退 shell 执行。更完整的方案是持久 shell 进程（或 PTY 代理），以保留 `cd`、env、alias、函数、`$?`、作业控制；这属于 P2。脚本/非 TTY/`-c` 一律 `exec` 回退 shell。
2. **模型发起的 shell 工具**：保持现有 `ShellTool` 的捕获/截断/后台/PTY 语义，不要和用户直接执行混在一起。

**交互程序与 TUI 挂起**：用户命令尽量通过“挂起 TUI → 恢复终端 cooked mode → 子进程继承 stdin/stdout/stderr 运行 → 等待退出 → 重新初始化 TUI”的方式执行。这样 `vim`、`top`、`ssh`、`sudo`、分页器和管道都能正常工作，输出直接进入终端 scrollback。当前 `Screen` 只在 Drop 时恢复 raw mode/shows cursor（`tui/mod.rs:472-480`），需要新增 `suspend`/`resume`。

### 4.4 退出、Ctrl-C、历史、补全、粘贴

- **退出**：`exit [code]`、`logout`、空行 Ctrl-D 退出并返回码；非空输入时 Ctrl-D 按编辑语义处理（或删除字符），不要无条件退出。
- **Ctrl-C**：有前台命令时向子进程/进程组发 SIGINT 并清空当前输入；无命令时清行并回到新提示符，不退出；AI 推理中 Ctrl-C 取消推理，收手后回到 shell 提示符。第二次 Ctrl-C 也应在无活动任务时才考虑退出。
- **Esc**：不要作为空闲退出键；可作为取消当前 AI 轮次或退出补全菜单。
- **历史**：持久化到 `$XDG_STATE_HOME/iris/history`（或 `~/.local/state/iris/history`），与聊天文件分离；支持 Up/Down、Ctrl-R 搜索；shell 与 AI 历史可分文件/加前缀。
- **补全**：MVP 至少支持 PATH 命令名和当前目录文件路径补全；AI 模式下可补全 `/skills`、`/agents` 之类命令。
- **粘贴/多行**：启用 bracketed paste；`Event::Paste` 与 `Event::Resize` 当前都被忽略（TUI 只匹配 `Event::Key`，`tui/mod.rs:659-665`）；AI 输入的多行用 Shift-Enter / Ctrl-J 或换行快捷键。
- **极简界面**：默认只显示提示符（例如 `$ cwd >` 或 `?` 表示 AI 模式），不显示欢迎语、常驻状态栏或无行动价值的统计；工具进度/错误按需出现。

### 4.5 非交互 `--print` 与脚本场景

- `irish -p "问题"`：stdout 只输出答案文本；工具进度/警告走 stderr；模型/工具错误返回非零；不要输出 TUI 转义序列。
- 没有位置提示词时从 stdin 读提示词；可选 `--json` 输出结构化事件。
- 不创建聊天文件，或只在显式 `--session` 时创建；避免 `--print` 污染 `~/.agents/chats`。
- 非 TTY 且没有 `--print` 的 `irish` 应该 `exec` 回退 shell，而不是进入 `--print` 或报 raw mode 错误。

### 4.6 pi/opencode/codex 对比结论

| 项目 | 交互模式 | 非交互/脚本 | shell 模式 | skill 处理 | 对 irish 的启示 |
| --- | --- | --- | --- | --- | --- |
| pi-rs | 默认 TUI；无 TTY 且无 `-p` 报错 | `-p/--headless` 单轮；支持 `--resume` | 没有作为登录 shell 的 shell 模式 | 扫描项目 `.pi/skills`、祖先 `.agents/skills`、全局 `~/.pi/skills`、`~/.agents/skills`；含 `SKILL.md` 即止 | 非交互和 TUI 分离值得复用；祖先扫描不应要求 git root |
| opencode | `opencode run` 默认非交互；`--format json`、`--continue/--session`；`--mini` 是 split-footer 交互 | `run` 单条 prompt 流式输出；`--command` 可跑 slash 命令 | TUI 有显式 Shell mode（默认 AI，切换 shell），不是登录 shell | 系统提示放 `<available_skills>`，`skill` 工具加载正文 + base dir + 文件清单 | “AI/Shell 明确切换”比启发式猜命令更可靠；但默认登录 shell 应反过来：默认 shell、显式 AI |
| codex | 内联视口 + scrollback，稳定行/尾部分离 | 不在本次范围 | 不是 shell | 不在本次范围 | 现有 irish 已用内联视口；可借鉴按键/历史插入，不必重写渲染架构 |

**结论**：pi/opencode/codex 都不是“系统默认登录 shell”；opencode 的显式 Shell mode 和 pi 的 headless/TUI 分离最值得借鉴。作为登录 shell，irish 必须默认能执行普通命令，并用显式前缀（建议 `?` 或可配置符号）或按键切到 AI，而不是让所有输入先走模型。

---

## 5. 改造清单、优先级与接口草案

### 5.1 改造清单与优先级

| 优先级 | 改造项 | 主要落点 | 说明 |
| --- | --- | --- | --- |
| **P0** | Shell 分发入口 + 延迟 AI 初始化 | `crates/irish/src/main.rs` | TTY 无参数进 TUI；`-c`/脚本/非 TTY 回退真实 shell；缺模型/key 不阻止 shell；`--print` 独立 |
| **P0** | 中性系统提示 + 动态 cwd | `prompt.rs`、`main.rs` | 去掉“编码助手”硬编码；注入 cwd/shell；保留工具列表；处理 `agent.system_prompt` 覆盖 |
| **P0** | `core` A2A 卡片工具 MVP | 新 `crates/core/src/a2a/` | 使用 `a2a-lf`/`a2a-client-lf`；`AgentCard -> DynamicTool`；发现/认证/命名/结果/错误/超时；不暴露通用 `a2a` 工具 |
| **P0** | irish 接入 infer 默认卡片 | `main.rs`、`config.rs` | 新增 `[a2a]` 配置；启动/异步发现；失败不阻塞；与 MCP/shell 一起放入 `Toolbox`；用 `Config::build_model` 替代重复模型构造 |
| **P0** | Shell 命令执行 MVP | `crates/irish/src/` | 默认执行普通命令；行首 `:`/`::` 显式进 AI（早期草案写作 `$`/`?`，已废弃）；宿主内建 `cd/export/exit`；管道/重定向由真实 shell 处理；`$SHELL` 排除自身 |
| **P0** | 会话/存储分离 | `main.rs`、`core` | 普通 shell 命令不创建 chat 文件；chat 文件名用唯一 ID；XDG state 存历史；`--print` 不落聊天（或显式开启） |
| **P0** | 技能接入（先一期） | skill MCP / `core`/`irish` | skill MCP 提供 `skills_list`/`skill_load`/`skill_read`；irish 系统提示说明；或内置只读扫描作为临时开关；不列嵌套全部 |
| **P0** | khala 默认配置/懒连接 | `config.rs`、`main.rs` | `[[mcp.servers]]` 默认/示例条目；MCP 连接异步或有超时；连不上只提示；`prefix_tools` 统一策略 |
| **P1** | A2A 进度流与取消 | `core`/`irish` TUI | `ToolContext::with_scope` 传 `Cancel`/进度 sink；`Inference::run_tool` 改用 `run_with`；TUI 增加 `ToolProgress`；Ctrl-C 发 `CancelTask` |
| **P1** | 自调用卡片与递归防护 | `core`/`irish` | 本地 executor 或 loopback A2A server；自调用默认关闭（`allow_self=false`），不设 `max_steps`/`max_depth` 硬上限；嵌套去掉 self/A2A 工具；调用链防环；取消传播；UI 嵌套进度 |
| **P1** | TUI 输入/终端补齐 | `crates/irish/src/tui/` | 历史（Up/Down/Ctrl-R）、Tab 命令/路径补全、bracketed paste、Resize、TUI suspend/resume、修 Esc/Ctrl-D/exit 语义 |
| **P1** | skill 原生 SEP-2640 二期 | `core` MCP 客户端 / skill 服务 | 暴露 `McpConnection::peer()`；`list_all_skills`/`get_skill`/`read_resource`；元数据注入系统提示、digest/审批/来源；预算控制 |
| **P1** | `--print` 完善 | `irish/src/main.rs` | 支持 stdin；stdout/stderr 分离；可选 JSON；错误退出码；不依赖 MCP 阻塞 |
| **P2** | 完整 shell 语义/作业控制 | shell 集成 | 持久 shell/PTY、alias/函数/`$?`/`jobs/fg/bg`、登录 profile；或明确回退真实 shell 的边界 |
| **P2** | irish 自己的 A2A 服务面 | `a2a-server-lf` 或本地 transport | 只有需要被外部 A2A 对端调用时才做；loopback/Unix socket 与鉴权待定 |
| **P2** | 并行工具/沙箱/审批 | `Inference`、工具策略 | 当前工具串行；模型 shell/A2A 调用的审批、沙箱、工具权限；与未来 toolbox 服务对接 |

### 5.2 接口草案汇总

**1）A2A 卡片工具**

```rust
// 思路；使用上游类型，不包装 AgentCard
use a2a_lf::AgentCard;
use a2a_client_lf::client::A2AClient;
use rig_core::tool::DynamicTool;

fn card_tool(
    card: AgentCard,
    client: Arc<A2AClient<Box<dyn a2a_client_lf::transport::Transport>>>,
    name: rig_core::message::ToolName,
    timeout: Duration,
) -> DynamicTool;
```

- JSON schema：见 2.3 的 `message` + 可选 `context_id`/`task_id`。
- 工具描述：第一行简短，附 `description` 与 skills 摘要，总长受控。
- 工具执行：读取 `ToolContext` 的 `Cancel`/进度 scope；流式消费 `StreamResponse`；超时/取消调用 `CancelTask`；返回 JSON 文本结果。
- `Inference` 侧改动最小：`run_tool` 构造带 scope 的 `ToolContext` 并调用 `DynamicTool::run_with`；工具执行期间响应取消（`select!` / `Cancel`），不设 `max_steps`/`max_depth` 硬上限。

**2）skill 工具**：内置/宿主 `skill { name }`；返回 `<skill_content>` + base dir + 文件清单。skill MCP 一期：`skills_list { query?, source? }`、`skill_load { uri? | name? }`、`skill_read { uri, path }`；写/验证工具不暴露给模型。二期：SEP-2640 `skills/list`、`skills/get`、`resources/read`、可选 `resources/directory/read`。

**3）其他内置工具**：`shell` 保留现有 `ShellTool` 的 `action`/`mode`/`session`/`timeout_secs`/`raw`/`lines` 接口（`shell.rs:500-541`）；khala 的 `graphs`/`graph` MCP 工具不变，配置里建议 `prefix_tools = true` 得到 `khala__graphs`/`khala__graph`；保留 `Toolbox` 现有名字作为进程内工具列表，未来容器沙箱服务不要复用同名。

**4）装配示意**：

```rust
let mut toolbox = Toolbox::new();
toolbox = toolbox.extend(a2a_card_tools).await;      // infer 等 AgentCard
toolbox = toolbox.extend(skill_tools);               // 或由 skill MCP 提供
toolbox = toolbox.extend(khala_mcp_tools);           // khala mcp
if allow_shell {
    toolbox = toolbox.shell();
}
let tools = toolbox.into_tools();
```

### 5.3 待确认问题

1. **infer 的边界**：`infer` 是独立系统服务还是 irish 内模块？若 infer 独占 API key，irish 的主对话模型走什么接口（OpenAI 兼容 endpoint 还是 A2A）？A2A 卡片是“子代理工具”还是主推理通道？当前仓库没有 infer 代码。
2. **infer AgentCard 细节**：基地址/端口或 Unix socket、`supportedInterfaces`（JSONRPC 还是 HTTP+JSON，大写）、认证方式/token 来源、`streaming` 能力、`SendMessage` 返回 `Message` 还是 `Task`、`INPUT_REQUIRED`/多轮续接语义、事件形状。
3. **自调用的定义**：要暴露 irish 自己的 AgentCard 给谁？只给 irish 自己当子代理，还是给其他 A2A 对端？前者可进程内 executor，后者需要 `a2a-server-lf` HTTP 服务。现行决策是自调用默认关闭（`allow_self=false`）、不设递归深度/步数硬上限，需要时按智能体配置开启。
4. **A2A 模型可见面**：MVP 是否只暴露单卡片 `message`（含 `context_id`/`task_id`）；`GetTask`/`CancelTask`/`SubscribeToTask` 是否永远由宿主控制，还是后续加 `a2a_tasks` 工具？卡片数量上限与命名规则？
5. **A2A 网络/鉴权**：infer 监听 loopback TCP 还是 Unix socket？`a2a-client-lf` 基于 HTTP 客户端，Unix socket 需要额外代理或自定义 transport；多用户/系统服务与用户 irish 之间的权限如何做？
6. **skill 的服务形态**：独立 `iris-skill` MCP 服务（推荐，符合 `rmcp` SEP-2640）还是 irish 内置扫描？是否允许读取 `~/.pi/agent/skills` / `~/.codex/skills`？项目级技能的 trust 规则？是否执行 skill 里的 `scripts/`？
7. **skill 预算/安全**：系统提示最多列多少技能、description 截断多少、单次 SKILL.md 上限多少？是否逐 skill 用户批准？`allowed-tools`/hooks 是否完全忽略？
8. **shell 模式交互**：默认 shell 下 AI 触发用行首 `:`/`::`（已实现）还是快捷键？未知命令是否提示“询问 AI”？是否支持 `exit 1`、`$?`、后台作业；MVP 能接受“宿主内建 + 真实 shell 执行”还是要求持久 shell？
9. **登录 shell 细节**：`/etc/passwd` 直接指向 `/usr/bin/irish`（已实现，不用包装器）；是否读取 `/etc/profile`/`~/.profile`？`/etc/shells` 的内容；现行部署为 `iris` 与 `root` 都是 irish、`iris-admin` 保留 `/bin/bash` 作为 break-glass。
10. **khala 生命周期**：irisOS 是否默认启动 `khala serve` 用户服务？irish 默认配置是否包含 khala 条目；MCP 连接失败是否静默/懒重连；`prefix_tools` 默认值。
11. **存储与配置兼容**：新增 `[a2a]`/skill 配置字段；聊天目录是否从 `~/.agents/chats` 迁移到 XDG state/data；历史文件路径；是否保留 `~/.agents/chats` 兼容；`--print` 是否落会话。
12. **安全边界**：模型发起 shell/A2A 调用的审批与沙箱；远程 AgentCard/skill 内容的提示注入防护；取消传播与自调用默认关闭（不设 `max_steps`/`max_depth` 硬上限）；A2A token 不进配置文件；自调用失败/取消后的上下文一致性。

---

## 6. 主要来源与核实边界

**仓库代码（本次已读）**：`README.md`、`docs/guide/khala.md`；`crates/irish/src/{main.rs,lib.rs,prompt.rs,tui/mod.rs,tui/markdown.rs}`；`crates/core/src/{config.rs,context.rs,infer.rs,lib.rs,store/*,tool/*}`；`crates/khala/src/{main.rs,daemon/*}`；`docs/research/codex-tui.md`、`docs/research/rig-streaming.md`。

**本地外部参考（只读）**：`~/Coding/a2a_gateway/gateway/Cargo.toml`、`Cargo.lock`、`crates/a2a-gw/src/gateway.rs`；`~/Coding/a2a_gateway/docs/IRIS-A2A-接入指南.md`、`DESIGN.md`；`~/Coding/pi-rs`；`~/Coding/opencode`；`~/.agents/skills/*/SKILL.md`、`~/.pi/agent/skills/*/SKILL.md`；`~/.cargo/registry/src/.../a2a-lf-0.4.3`、`rmcp-3.13.0`、`rig-core-0.46.0`、`rig-rmcp-0.46.0`。

**官方文档 / 包来源 URL**：
- A2A Protocol v1.0 规范：https://a2a-protocol.org/latest/specification/
- A2A Quick Reference：https://a2a-protocol.org/llms-reference.txt
- A2A v1.0 变更：https://a2a-protocol.org/latest/whats-new-v1/
- a2a-rs Rust SDK：https://github.com/a2aproject/a2a-rs
- a2a-lf：https://crates.io/crates/a2a-lf
- a2a-client-lf：https://crates.io/crates/a2a-client-lf
- A2AClient docs：https://docs.rs/a2a-client-lf/latest/a2a_client/client/struct.A2AClient.html
- A2AClientFactory docs：https://docs.rs/a2a-client-lf/latest/a2a_client/factory/struct.A2AClientFactory.html
- AuthInterceptor docs：https://docs.rs/a2a-client-lf/latest/a2a_client/auth/struct.AuthInterceptor.html
- Agent Skills 规范：https://agentskills.io/specification
- Agent Skills 客户端实现指南：https://agentskills.io/client-implementation/adding-skills-support
- Skills over MCP（SEP-2640）：https://modelcontextprotocol.io/extensions/skills/overview
- SEP-2640：https://modelcontextprotocol.io/seps/2640-skills-extension

**核实边界**：未运行 `cargo build`/`cargo test`；未在项目内编译新增 A2A 依赖；`a2a-client-lf` API 来自 docs.rs 源码/文档，未在本仓库实际运行。`infer`、skill service、toolbox service 当前均未实现；相关接口和流程属于设计建议。本机技能统计为字节/4 粗略 token 估算。
