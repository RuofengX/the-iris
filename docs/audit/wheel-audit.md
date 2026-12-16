# the-iris 自造轮子审计

> 历史审计（2026-12-14，基线 `3553097`，当时还是单 crate 的 `src/`）。之后项目重构为 `crates/*`（core/infer/irish/khala/skill/boxes）并改了很多代码，文中的文件名、行号与结论不再对应当前代码。其中「建议恢复步数上限」**未被采纳**：决策是不设步数/回合数上限（见 [`docs/research/overview.md`](../research/overview.md) 决策 3）。

- 审计对象：`/var/home/ruofeng/Coding/the-iris`，`src/` 全部 16 个文件，4713 行。
- 规则依据：仓库根 `AGENTS.md` 的硬规则「永远不要造轮子」。判断顺序为依赖内是否已有、能否直接调用、能否组合、最后才自研。
- 审计时间：2026-12-14 17:35 CST。HEAD 为 `3553097`，工作树有未提交改动（`Cargo.toml`、`bin/iris.rs`、`config.rs`、`infer.rs`、`lib.rs`，新目录 `src/tui/`）。
- 说明：审计期间另一会话正在改这棵树（`src/infer.rs` 17:34、`src/tui/markdown.rs` 17:35 有写入）。本文行号以 17:35 的磁盘内容为准。若行号对不上，按函数名检索。
- 只读审计。未改源码，未跑 cargo，未改 git 状态。

## 一、结论摘要

### 必须替换（重复实现了上游已有能力，且改动小、收益明确）

1. `src/tui/markdown.rs` 整文件（244 行）：手写 Markdown 到 ratatui `Line` 的渲染器。现成 crate `tui-markdown` 0.3.15 提供 `from_str`。
2. `src/tool/mcp.rs` 的工具包装层（`wrap`、`Connection::call`、`result_text`、`describe`、前缀、超时，约 150 行）：重复了 `rig-rmcp` 0.46.0 的 `McpTool` 与 `TryFrom<McpTool> for DynamicTool`。
3. `src/config.rs:247 expand_home`：手写 `~` 展开，只认 `HOME` 与 `~/` 前缀。现成 `shellexpand::tilde` 或 `dirs::home_dir` 已覆盖，且当前实现在 `~` 单独出现与 Windows 上都会失效。
4. `src/infer.rs:404 tool_calls`、`src/infer.rs:384` 的参数转换、`src/tui/mod.rs:122` 的同一转换：rig-core 已有 `AssistantMessage::tool_calls()` 与 `ToolFunction::arguments_value()`。

### 建议替换（有现成方案，收益中等，需接受行为或依赖变化）

1. `src/bin/iris.rs:71 parse_args`：手写命令行解析。`clap` 4.6.10 更合适。
2. `src/config.rs:172 apply_env` 加 `:202 set_path`：手写环境变量覆盖与类型转换。`figment` 0.10.19 原生支持。
3. `src/tui/mod.rs` 事件循环（`event::poll(16ms)`、`task.is_finished()`、`sleep(20ms)`）：`crossterm` 0.29 的 `EventStream` 加 `tokio::select!` 可替代。
4. `src/tui/mod.rs:330 wrapped_height`：`Paragraph::line_count` 是上游同类实现，但需开启 unstable feature。
5. `src/infer.rs:311 stop.is_failure()` 的失败判定：rig 有统一的 `turn_failure` 规则。
6. `src/infer.rs:415 join` 与 `Step::text`、`Step::reasoning`：可换 `AssistantMessage::text()`，但分隔符语义不同。
7. `src/tool/shell.rs:585 find`（仅 Windows）：`which` 8.0.6 可替代。
8. `src/bin/iris.rs:187 config_path`：`dirs::config_dir()` 可替代手写的 XDG 判断。

### 确认该自研（依赖没有等价能力，或只是薄胶水）

1. `src/infer.rs:273 run_streaming` 的推理循环。rig-core 0.46 没有运行时，运行时在独立 crate `rig-agent`，与本项目「上下文是唯一状态」的不变量冲突。
2. `src/context.rs` 与 `src/store/`。rig 的 `Conversation` 状态序列化成单个 JSON，不满足「一行一条消息的可读文本镜像」。
3. `src/prompt.rs:9 build_prompt`。上游只有 preamble 字符串，没有按工具生成提示词的辅助。
4. `src/tool/mod.rs:24 Toolbox`。rig-core 0.46 没有 `ToolSet`，这是 20 行的 Vec 包装。
5. `src/tool/terminal.rs`。`vt100` 与 `pty-process` 的用法正确，没有自造屏幕缓冲。
6. `src/tool/shell.rs` 的脚本拼装、会话表、`tail`、`report`。没有等价上游，`shell-words` 与 `os_pipe` 都不适用。
7. `src/tui/mod.rs:66 Screen` 与 `:78 setup`。`ratatui::run` 是同步闭包形状，装不下 async 主循环。
8. `src/bin/iris.rs:195 open_chat` 的时间戳文件名。没有做时间格式化，只用 epoch 秒。

## 二、逐项表

### 2.1 必须替换

| 位置 | 现在做了什么 | 上游现成方案（含证据） | 判定 | 成本 | 风险 |
| --- | --- | --- | --- | --- | --- |
| `src/tui/markdown.rs` 全文件，244 行 | 用 `pulldown-cmark` 的 `Parser::new_ext` 遍历事件，自己维护粗体/斜体/缩进/前缀栈，产出 `Vec<Line<'static>>`。覆盖标题、段落、列表、引用、代码块、行内代码、分隔线 | crate `tui-markdown` 0.3.15，API 为 `pub fn from_str(input: &str) -> Text<'_>` 与 `pub fn from_str_with_options<'a, S>(...)`；还有 `StyleSheet` trait 与 `Options`、`CodeTheme`。依赖 `ratatui-core ^0.1.2`、`pulldown-cmark ^0.13.5`。证据：`https://docs.rs/tui-markdown/0.3.15/tui_markdown/`、`.../fn.from_str.html`、`https://crates.io/api/v1/crates/tui-markdown/0.3.15/dependencies`（访问 2026-12-14） | 必须替换 | 小到中 | 默认 feature `highlight-code` 会拉入 `syntect` 与 `ansi-to-tui`，二进制变重。要控体积就 `default-features = false`。视觉会变：现用的 `▎`、`•`、`⎿` 前缀与 `tui-markdown` 的样式表不同，需要调 `Options`/`StyleSheet` 或接受新观感。表格与图片行为更全 |
| `src/tool/mcp.rs:263 wrap`、`:351 Connection::call`、`:385 result_text`、`:410 describe`，加前缀与超时逻辑 | 把 `rmcp` 的 `Tool` 包成 `DynamicTool`：自己拼前缀工具名、自己 `peer.call_tool`、自己 `timeout`、自己拼文本块与结构化内容、自己把 `ServiceError` 翻成人话 | crate `rig-rmcp` 0.46.0。`McpConnection::new<S: Service<RoleClient>>(service: RunningService<RoleClient, S>)`、`McpConnection::tools(&self) -> Result<Vec<McpTool>, McpClientError>`、`impl TryFrom<McpTool> for DynamicTool`（`type Error = EmptyToolName`）、`McpTool::with_name(self, name: ToolName)`、`McpTool::with_timeout(self, timeout: impl Into<Option<Duration>>)`、函数 `mcp_result_output`、常量 `DEFAULT_MCP_TOOL_TIMEOUT`。门面 `rig` 0.46.0 通过 feature `rmcp` 重导出：`rig-0.46.0/src/lib.rs:154-159`、`Cargo.toml:171`、`Cargo.toml:306-308`。证据：`https://docs.rs/rig-rmcp/0.46.0/rig_rmcp/`、`.../struct.McpConnection.html`、`.../struct.McpTool.html`（访问 2026-12-14） | 必须替换 | 中 | 新增依赖，当前 `Cargo.lock` 没有它，未编译验证。行为会变：有输出 schema 的工具只回结构化内容，`is_error` 转成失败调用，还带 liveness 探针。`stdio_transport`（`:307`）与 `http_config`（`:328`）仍要自己写，`rig-rmcp` 只接管已连接的客户端 |
| `src/config.rs:247 expand_home` | 只处理 `~/` 前缀，家目录只读 `HOME` | `shellexpand` 3.1.2：`pub fn tilde<SI: ?Sized>(input: &SI) -> Cow<'_, Xstr>`，见 `~/.cargo/registry/src/*/shellexpand-3.1.2/src/funcs.rs:673`。`dirs` 6.0.0：`pub fn home_dir() -> Option<PathBuf>`，见 `dirs-6.0.0/src/lib.rs:74` | 必须替换 | 小 | `tilde` 连 `~other/` 也展开，比现在宽。当前实现是缺陷：`chats_dir = "~"` 不展开，Windows 上 `HOME` 常缺失 |
| `src/infer.rs:404 tool_calls` | 遍历 `AssistantContent`，筛出 `ToolCall` 并 clone | `AssistantMessage::tool_calls(&self) -> impl Iterator<Item = &ToolCall>`，见 `/tmp/rig-core-0.46.0/src/completion/message.rs:109` | 必须替换 | 小 | 上游返回借用迭代器，项目要 `Vec<ToolCall>`，需加一次 `cloned().collect()` |
| `src/infer.rs:384` 与 `src/tui/mod.rs:122` | `serde_json::Value::Object(call.function.arguments.clone())` 手写参数转换 | `ToolFunction::arguments_value(&self) -> serde_json::Value`，见 `message.rs:698` | 必须替换 | 小 | 无。语义一致：都是把 `arguments` Map 包成 `Value::Object` |

### 2.2 建议替换

| 位置 | 现在做了什么 | 上游现成方案（含证据） | 判定 | 成本 | 风险 |
| --- | --- | --- | --- | --- | --- |
| `src/bin/iris.rs:71 parse_args` | 手写遍历 `std::env::args()`，处理 `--`、`--allow-shell`、`-h`、`-V`，其余拼成提示词。帮助文本是内嵌字面量 | `clap` 4.6.10：`Arg::trailing_var_arg(self, yes: bool)` 见 `clap_builder-4.6.10/src/builder/arg.rs:580`；`Arg::allow_hyphen_values` 同文件；`Command::version`、`Command::about` 生成帮助与版本。derive 写法本机未核对 | 建议替换 | 小 | 行为变化：clap 默认拒绝未知参数并退出，现实现把未知参数当提示词。要保留「`iris 查看下磁盘` 直跑」必须用 `trailing_var_arg` 加 `allow_hyphen_values`。derive 属性名未验证 |
| `src/config.rs:172 apply_env` 与 `:202 set_path` | 扫 `IRIS_` 前缀变量，按 `__` 拆层，按原 TOML 值的类型逐个转换，目标键不存在就报错。约 80 行 | `figment` 0.10.19：`Toml::file(path)` 加 `Env::prefixed("IRIS_").split("__").lowercase(bool)`，方法签名见 `https://docs.rs/figment/latest/figment/providers/struct.Env.html`（`prefixed`、`split`、`lowercase`、`only`、`ignore`、`map`，访问 2026-12-14） | 建议替换 | 中 | 两个行为会丢：一是「拼错变量名报错」，figment 合并后多余键被 serde 忽略，需自己保留白名单检查；二是字符串到数字的强制转换细节未验证。若要保住严格性，收益会打折 |
| `src/tui/mod.rs:145 run` 的事件循环 | `event::poll(16ms)` 加 `try_recv` 取事件，加 `task.is_finished()` 判完成，空闲时 `sleep(20ms)`。每轮最多 20 毫秒空等 | `crossterm` 0.29.0 的 `EventStream`：`pub use stream::EventStream;` 见 `crossterm-0.29.0/src/event.rs:132`，feature 名 `event-stream` 见同 crate `Cargo.toml:57`。配 `tokio::select!` 同时等键盘、通道、`JoinHandle` | 建议替换 | 中 | 要加 `event-stream` feature 与 `futures-core`。`select!` 里 `JoinHandle` 需要 `&mut` 加 pin。改后输入延迟从最多 20 毫秒降到即时 |
| `src/tui/mod.rs:330 wrapped_height` | 按 `line.width()` 除以宽度向上取整，估算折行后的高度 | `Paragraph::line_count(&self, width: u16) -> usize`，见 `ratatui-widgets-0.3.2/src/paragraph.rs:332`。它走真正的 `WordWrapper`，还把 `Block` 的边框算进去。需开启 feature `unstable-rendered-line-info`，见 `ratatui-0.30.2/Cargo.toml:137` | 建议替换 | 小 | 上游把这个 API 标为 unstable，设计可能变。现有代码的注释已说明「不稳定接口，只能自己算」，这是有意的取舍。另外按字符宽度估算与按词折行的结果会差一两行 |
| `src/infer.rs:311 stop.is_failure()` 分支 | 只看 `StopReason` 是否为失败，据此把 `End` 设为 `Failed` | `turn_failure(choice: &[AssistantContent], stop: Option<&StopReason>, finish: Option<&FinishReason>) -> Option<String>`，见 `message.rs:151`；它统一了「被截断、被过滤、失败但带回答」等规则，同文件 `turn_delivered_no_answer`（`:138`）。配套 `CompletionResponse::finish_reason()`，见 `src/completion/request.rs:437` | 建议替换 | 小 | 上游规则更严：输出被截断且没有回答也算失败。本项目现在会当成功。接受更严的判定才能换 |
| `src/infer.rs:415 join`、`Step::text`、`Step::reasoning` | 取同类块，块之间用换行拼接 | `AssistantMessage::text(&self) -> String`，见 `message.rs:117`。它把文本块直接相连，没有分隔符 | 建议替换 | 小 | 语义不同：上游无 `\n` 分隔。现在的中文注释写明「块之间换行」，属有意选择。不换也可，理由是分隔符 |
| `src/tool/shell.rs:585 find` | 仅 Windows：遍历 `PATH`，在每目录里找一组可执行文件名 | `which` 8.0.6：`which::which(name)` 与 `which_all` | 建议替换 | 小 | 本机无 Windows，改后无法在本机验证。收益只对 Windows 用户可见 |
| `src/bin/iris.rs:187 config_path` | 读 `XDG_CONFIG_HOME`，缺省拼 `~/.config/iris/config.toml` | `dirs` 6.0.0：`pub fn config_dir() -> Option<PathBuf>`，见 `dirs-6.0.0/src/lib.rs:98`。`directories` 6.0.0 的 `ProjectDirs::from("", "", "iris").config_dir()` 更对口 | 建议替换 | 小 | macOS 下 `dirs::config_dir()` 给 `~/Library/Application Support`，与现在的 XDG 语义不同。跨平台取舍需先定 |
| `src/bin/iris.rs` 的 `Session::build` 里 provider 装配 | 手读 `api_key_env`，`OpenAIConfig::new(key).with_base_url(...)`，再 `provider.completion(model).erase()` | `Catalog::builtin().connect_with(reference, ConnectOptions::new().api_key(..).base_url(..))`：`connect` 见 `/tmp/rig-core-0.46.0/src/catalog/connector.rs:303`，`ConnectOptions` 见 `src/providers/registry.rs:939`（`api_key` `:955`、`base_url` `:989`） | 未验证，低优先 | 中 | 需要模型的 `vendor/model` 在 models.dev 生成表里，自建网关的模型名可能查不到。`Catalog::builtin()` 内嵌 1 MB 数据，二进制变大。当前 12 行手写代码已够用 |

### 2.3 确认该自研

| 位置 | 现在做了什么 | 上游核对结果（含证据） | 判定 | 成本 | 风险 |
| --- | --- | --- | --- | --- | --- |
| `src/infer.rs:273 run_streaming`、`:254 run`、`run_tool` `:373` | 自己写「请求、整块入栈、执行工具、回填结果、再请求」的循环，不设步数上限 | rig-core 0.46 没有 agent 运行时：`src/lib.rs:45-113` 里没有 `agent` 模块，文档注释明确运行时在兄弟 crate（`rig-agent`）。本机 cargo 缓存只有 `rig-agent-0.44.0`，0.46 的 API 未验证；0.44 的 `AgentBuilder` 与 `Agent` 自己持有历史，与「上下文是唯一状态」不变量冲突。循环体只有 60 行 | 确认该自研 | 大 | 【历史审计结论，已被新决策取代】当初把删除 `max_steps`/`End::MaxSteps` 标成「安全边界回归」并建议恢复；现行决策是不设步数/深度/上下文/token 预算硬上限（见 `overview.md` 决策 3、4）。实现改为在检查点与工具执行期间响应取消（`select!`）；`infer.rs` 文档注释已同步，不再声称存在步数上限 |
| `src/context.rs` 全文件与 `src/store/` 三个文件 | 消息列表加文本镜像。每条消息一行 JSON，`FileStore` 按 100 毫秒节流追加，`Drop` 里同步补齐 | rig-core 的 `Conversation` 能承载消息列表：`Conversation::from_messages` 见 `src/conversation/mod.rs:515`，`messages()` 见 `:524`，`push` 见 `:696`，且实现 `Serialize`/`Deserialize`。但它的 serde 形态是单个状态对象（entries、asides、halt），没有「可读的一行一条」。另提供 `conversation::pairing::validate`、`pair`、`pending_calls`（`src/conversation/pairing.rs`） | 确认该自研 | 大 | 建议采纳 `pairing::validate`：目前 `Context::parse` 不检查工具调用与结果是否配对，坏了也照收，等回放到厂商才报错 |
| `src/prompt.rs:9 build_prompt` | 按 `DynamicTool::definition()` 的 name 与 description 生成工具清单，再追加固定规则 | rig-core 没有按工具生成提示词的辅助。`rig-agent` 只有 `AgentBuilder::preamble("...")` 这类纯字符串入口（`rig-agent-0.44.0/src/agent/builder.rs`，0.46 未验证） | 确认该自研 | 小 | 无。属项目自己的提示词策略 |
| `src/tool/mod.rs:24 Toolbox` | `Vec<DynamicTool>` 上的 builder，提供 `push`、`shell`、`extend`、`mcp`、`into_tools`、`tools`、`len`、`is_empty` | `grep -rn "ToolSet" /tmp/rig-core-0.46.0/src` 无结果，rig-core 0.46 没有 `ToolSet`（`ToolSet` 在 `rig-agent`） | 确认该自研 | 小 | 可与 `Vec<DynamicTool>` 合并，减一层概念。但不是重复实现上游 |
| `src/tool/terminal.rs` 全文件 | `pty_process::open()` 开一对 pty，`resize`，`into_split`，`command.spawn(pts)`，读端 8 KB 缓冲喂给 `vt100::Parser`，`Mutex` 保护 | 用法与上游签名一致：`Parser::new(rows: NonZeroU16, cols: NonZeroU16, scrollback_capacity: usize)`，见 `vt100-0.18.1/src/parser.rs:33`；`pty_process::open()` 见 `pty_process-0.5.4/src/pty.rs:12`，`Pty::resize(crate::Size)` 见 `:45`，`into_split()` 见 `:62` | 确认该自研 | 小 | 没有自造屏幕缓冲，读循环是必要的胶水。可选改进：`ROWS`/`COLS` 固定 50x160，不跟真实终端尺寸 |
| `src/tool/shell.rs:194 Shell::command`、`:185 flags`、`:456 spawn_background`、`:553 tail`、`:566 report` | 按外壳类型拼参数（`-lc`、`-NoLogo -NoProfile -Command`、`/C`），后台把 stdout/stderr 重定向到日志文件，输出按行数与字节上限截断 | `shell-words` 1.1.1 解析 argv，不拼脚本，用不上。`os_pipe` 多余：`tokio::process::Command` 的 `Stdio::piped` 已够。日志重定向用 `std::fs::File` 加 `try_clone` 是标准做法 | 确认该自研 | 小 | 无 |
| `src/tui/mod.rs:66 Screen` 与 `:78 setup` | 开 raw mode、内联视口、`Drop` 里关 raw mode 与恢复光标 | `ratatui::run`（`ratatui-0.30.2/src/init.rs:318`）是同步闭包形状 `F: FnOnce(&mut DefaultTerminal) -> R`，装不下 async 主循环。`ratatui::init()`（`:365`）已装 panic hook，但不负责正常返回路径 | 确认该自研 | 小 | 与 `init()` 的 panic hook 有重叠，不是重复实现 |
| `src/bin/iris.rs:195 open_chat` | 用 `SystemTime::now()` 的 epoch 秒做文件名 `chat-<secs>.jsonl` | 没有任何时间格式化，也就没有格式化轮子。若改要可读时间，`jiff` 1.x 或 `time` 0.3 可用（本机缓存有 `jiff-0.2.38`、`time-0.3.55`） | 确认该自研 | 小 | epoch 秒文件名对人不可读。这是可读性改进，不是轮子 |
| 全仓库检索：重试、退避、通道、锁、ID 生成 | 无重试与退避；超时用 `tokio::time::timeout`（`shell.rs:442`、`mcp.rs:358`）；通道用 `tokio::sync::mpsc::unbounded_channel`（`tui/mod.rs:276`）；锁用 `tokio::sync::Mutex`（`shell.rs:220`、`mcp.rs:161`）与 `std::sync::Mutex`（`terminal.rs:44`）；ID 只有测试里的 `call_1` | 全部是依赖的现成实现，没有自造 | 确认该自研 | 小 | 无 |

## 三、按收益排序的替换计划

1. `src/tui/markdown.rs` 换 `tui-markdown`。改动：`Cargo.toml` 加依赖（建议 `default-features = false`），`src/tui/mod.rs` 的 `markdown::render(&answer)` 改成 `tui_markdown::from_str(&answer)`，删掉 `src/tui/markdown.rs` 与 `mod markdown;`。收益：删 244 行自维护渲染器，换来表格、图片、语法高亮的现成支持。验收要点：`src/tui/mod.rs` 的两条测试（`回答按markdown出块`、`截断保留前缀`）要按新视觉改写。
2. `src/tool/mcp.rs` 包装层换 `rig-rmcp`。改动：`Cargo.toml` 加 `rig-rmcp = "0.46"`，`src/tool/mcp.rs` 把 `McpServer` 底层换成 `McpConnection`，`tools()` 改成 `McpConnection::tools()` 加 `McpTool::with_name` 加 `try_into::<DynamicTool>()`，删 `wrap`、`call`、`result_text`、`describe`。保留 `stdio_transport`、`http_config`、`McpConfig`。收益：删约 150 行协议胶水，白拿结构化内容、liveness、`_meta`。
3. 三处手写小工具换 rig 现成方法。改动：`src/infer.rs:404` 删 `tool_calls`，改用 `AssistantMessage::tool_calls()`；`src/infer.rs:384` 与 `src/tui/mod.rs:122` 改用 `ToolFunction::arguments_value()`。收益：删 12 行，行为与上游同源。风险最低，可先做。
4. `src/config.rs` 的路径与环境变量。改动：`Cargo.toml` 加 `shellexpand`（或 `directories`），`src/config.rs:247 expand_home` 换成 `shellexpand::tilde` 的薄包装（保留 `PathBuf` 返回形状），`apply_env`/`set_path` 视需要换 `figment`。收益：修掉 `~` 与 Windows 的展开缺陷，减少 80 行类型分派。`figment` 那一步要单独验证「未知键报错」与「字符串转数字」两个行为。
5. `src/bin/iris.rs:71 parse_args` 换 `clap`。改动：`Cargo.toml` 加 `clap`（derive 或 builder），`src/bin/iris.rs` 换成 `Parser`/`Command`，提示词位置参数用 `trailing_var_arg(true)` 加 `allow_hyphen_values(true)`。收益：帮助、版本、错误提示、后续 `--model`、`--config` 这类参数都是白拿。改动只在一个文件。

不建议现在动的：`src/infer.rs` 的推理循环、`src/context.rs` 与 `src/store/`、`src/prompt.rs`、`src/tool/terminal.rs`。上游没有等价能力，或换掉会破坏「上下文是唯一状态」与「可读文本镜像」两条项目不变量。

## 四、附注

- 【已废弃】原审计称 `src/infer.rs:23` 写着「步数上限一定存在」而循环无上限、把删除 `max_steps` 与 `End::MaxSteps` 标为安全边界回归并建议尽快恢复。按现行决策（不设步数等推理硬上限，只做取消）该建议未被采纳；当前代码已改为不设上限的 `loop {}` 并在工具执行期响应取消，文档注释也已同步。
- `src/config.rs:8` 的文档示例仍写 `IRIS_AGENT__MAX_STEPS`，该键已不存在，按现在的严格检查会报「配置里没有这个键」。属文档漂移。
- 审计期间工作树被另一会话改动。若 `src/infer.rs`、`src/tui/`、`src/config.rs` 又有变化，本文的行号与 `Step`/`End` 结构描述需复核。
