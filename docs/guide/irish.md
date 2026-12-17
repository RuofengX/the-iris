# irish 用户指南

`irish` 是 the-iris 的人机对话入口：一个 bash 语义的登录 shell，外加行首冒号的 AI 路由。普通行就是 shell 命令；行首写 `:` 或 `::` 才进 AI。irish 自己不跑模型、不持密钥，AI 请求经 A2A 交给 `infer`。

本文按当前代码写：`crates/irish/src/{main.rs,cli.rs,route.rs,chat.rs,host_mcp.rs,interactive.rs,tui/mod.rs,config.rs,shell.rs,stream.rs}`、`crates/irish/tests/{cli.rs,local_chain.rs}`、`crates/e2e/tests/irish_shell.rs`、`docs/design/config.md`、`irisos/`。

## 1. 定位

- 外壳直接复用 `brush-core` + `brush-builtins` + `brush-interactive`（bash 语义：管道、重定向、内建、`-c`、脚本、非 TTY、登录壳、作业控制与 readline 风格行编辑），不自写最小 shell，也不 `exec` 回退 bash（`crates/irish/src/shell.rs`）。
- 角色是登录 shell（`/usr/bin/irish`，见第 7 节），所以启动普通 shell 不依赖模型与 infer：不读密钥、不建模型客户端、启动时不连 infer（`crates/irish/src/interactive.rs` 模块注释与 `run()`）。
- AI 侧只有一件事：按引导符准备本轮的 MCP 配置、把问题和配置经 A2A 发给 infer、把流里的增量交给界面、Ctrl-C 时发 `CancelTask`（`crates/irish/src/chat.rs`）。
- 只有交互壳（stdin 是终端）才解析 AI 前缀；`-c`、脚本、`-s`、非 TTY 全部只走 shell（`crates/irish/src/main.rs:10,69-76`）。

## 2. 命令行参数

参数解析照 shell 习惯，不用 GNU 选项风格（`crates/irish/src/cli.rs` 模块注释）：`argv[0]` 以 `-` 开头即登录壳，短选项可合写（`-lc`），`-` 与 `--` 结束选项，碰到第一个位置参数就不再当选项。

| 写法 | 语义 |
| --- | --- |
| `irish` | 交互壳（stdin 不是终端时退回读标准输入，见 `main.rs:70-77`） |
| `irish -c 命令 [名字 [参数...]]` | 跑一段命令就退出；`-c` 后第一个参数当 `$0`，没给就用启动时的 `argv[0]`，其余是 `$1` 起的位置参数；不解析 AI 前缀 |
| `irish 脚本 [参数...]` | 跑脚本文件；文件找不到返回 127，没权限 126；不解析 AI 前缀 |
| `-s` | 从标准输入读命令；命令与命令要读的数据（`cat`、`read`）共用同一个标准输入 |
| `-l`, `--login` | 登录壳：读 profile |
| `argv[0]` 形如 `-irish` | 等价于登录壳 |
| `-i`, `--interactive` | 解析但无额外效果：与不带参数等价，仍需终端才会进入交互（`cli.rs:203-205`） |
| `-p 问题`, `--print 问题` | 调一次 AI，答案流式写标准输出；位置参数按空格拼成问题，缺问题报错 |
| `--local` | 只与 `-p` 一起用：走本机智能体（`::` 那侧）而不是沙盒（`:` 那侧）；单独用报错 |
| `-h`, `--help` | 打印用法 |
| `-V`, `--version` | 打印版本 |

其他细节：

- `-c` 的值可紧跟在同一词里（`-cecho hi`）；`-c` 后面的参数全部算位置参数，`-l -x` 不会被当选项（`cli.rs` 测试「减_c_后面以横线开头的参数也算位置参数」）。
- 不认识的选项缺值/缺命令：stderr 打错误与用法，退出码 2（`main.rs:37-44`、`tests/cli.rs`）。
- 退出码：shell 命令/脚本原样带出；`-p` 正常完成 0、未正常完成或出错 1、被 Ctrl-C 中断 130（`main.rs:192-214`）；内部错误 1。
- `mcp` 不是子命令：`irish mcp ...` 按脚本名解析（`cli.rs` 测试）。

## 3. 输入路由规则

路由只看行首，实现在 `crates/irish/src/route.rs`：

| 输入 | 去向 | 说明 |
| --- | --- | --- |
| `ls -la`、`  ls` 等普通行 | shell | 原样交回 brush（含前导空白） |
| `: 问题`、`：问题`、`:你好` | 沙盒智能体（`Guide::Sandbox`） | 行首一个冒号；引导符与问题之间不必有空白 |
| `:: 问题`、`:：问题`、`：:问题`、`：：问题`、`::你好` | 本机智能体（`Guide::Local`） | 行首两个冒号，半角/全角任意组合 |
| ` : 问题`（前面有空白） | shell | 引导符只认行首 |
| `?`、`! 问题`、`!!`、`~`、`^`、`/bin/ls` | shell | 保持 shell 原义；**没有 `?` 切换模式**（`route.rs` 测试「非行首冒号与旧引导符都保持 shell 原义」把 `?`、`!` 明确断言为 shell） |
| 空行或只有空白 | 不进任何一边 | 重新显示提示符，不进历史 |

- 只认前两个冒号，正文里的冒号保留：`: 解释 a:b` 的正文是 `解释 a:b`；`:：: 三个冒号` 走本机、正文是 `: 三个冒号`（`route.rs` 测试）。
- 只输了引导符（如 `:`、`::`、`:   `）：去向仍是 AI、正文为空，调用方提示 `✗ 需要问题：: 问题`（`interactive.rs:117-121`）。
- 被拦下来的 AI 行会先记进 shell 历史（Up 能翻到，`interactive.rs:78-80,257-263`）。
- 提示符就是 shell 自己的 `PS1`，不加装饰或引导符说明（`interactive.rs:243-250`）；环境里没给 `PS1` 时用 bash 默认 `[\u@\h \W]\$ `（`shell.rs:114-118`）。
- 每轮 AI 行跑完后会重新从 shell 取一次 PS1/PS2 再显示提示符（`interactive.rs:257-285`）：`::` 的本机 shell 工具改了目录、环境变量或 `PS1` 时，下一个提示符立刻反映出来（测试「双冒号本机工具改了目录后下一个提示符跟着变」）。`PROMPT_COMMAND` 不会因为 AI 行或空行而重跑，只在下一次交互循环外层取提示符时执行。
- 行编辑、历史、补全、多行续行、Ctrl-C 清行由 brush 的交互循环与 reedline 提供（`interactive.rs` 模块注释）。

## 4. AI 对话行为

### 4.1 与 infer 的接线

- A2A 只走本机 Unix 域套接字（默认 `/run/iris/sockets/infer.sock`，配置见第 6 节）。irish 先经 UDS 取 infer 的根卡片，再按卡片能力决定流式还是非流式（`crates/irish/src/chat.rs:213-236`）。
- 协议客户端、传输协商与 SSE 用官方 SDK；流式/非流式收敛与取消守护复用 `core::a2a::call`，事件累积（artifact 合并、答案取舍、思考分离）复用 `core::a2a::Assembly`（`chat.rs` 模块注释）。
- 每侧（`:` 与 `::`）一个会话（`Chat { sessions: BTreeMap<Guide, Session> }`，`chat.rs:106-119`）：连接、`context_id`、非终态 `task_id` 各自记，两侧互不共享上下文。
- `:` 与 `::` 共用 infer 的根卡片（`route.rs:38-41`），区别只在本轮请求 metadata 里的 MCP 配置（4.2）。

### 4.2 `iris.mcp` 只放请求顶层 metadata

- 本轮 MCP 配置以 `iris.mcp` 写进 A2A 请求的**顶层** `params.metadata`，不写进 `Message.metadata`（`chat.rs:242-256`）：避免它随 `Task.history` 回传给调用方（可能含本机套接字路径等本地配置）。
- 单冒号给 boxes 的 HTTP MCP：`{"name":"boxes","url":"http://localhost/tenants/<tenant>/mcp","socket":"<boxes.sock>"}`；boxes 套接字不存在时明确报错，不静默降级（`chat.rs:259-276`）。
- 双冒号给本机 shell MCP：`{"name":"irish","url":"http://localhost/mcp","socket":"<随机 sock>"}`（`chat.rs:280-289`）。
- 没有 MCP 时不设 metadata（`chat.rs:248-250`）。

### 4.3 流式增量与界面

更新类型（`chat.rs:61-73`）：`Text`（追加）、`Replace`（整段替换）、`Reasoning` / `ReplaceReasoning`（思考通道，与回答分开）、`Progress`（服务端干活状态）。

- 流式路径：服务端分片直接当增量发，任务快照只当进度（`chat.rs:336-362`）；收尾用 `Emitter::finish` 与最终回答对齐，只补差额、不重复发（`chat.rs:368-397`）。
- 非流式路径：`SendMessage` + `GetTask` 轮询，事件交给 `Assembly` 合并后再折成增量（`chat.rs:311-312`、测试「非流式卡片用 return_immediately 与轮询」）。
- `:` 沙盒走 TUI（`tui::run`）：内联视口、raw mode、等待动画、思考显示在等待行不拼进回答；Ctrl-C 或 Esc 只置位取消标记（`tui/mod.rs:272-331,422-443`）。终端不支持内联视口时退回纯文本等结果（`tui/mod.rs:410-419`）。
- `::` 本机不走 raw mode，用顺序输出（`stream.rs:178-229`）：模型文本增量直接写终端，工具命令输出走同一个 `LineWriter`，两者按发生顺序交错；思考不占主输出；进度压成一行 `[..]`；Ctrl-C 用临时 SIGINT 处理器（`interactive.rs:166-186,367-414`）。
- `-p` 标准输出只给最终回答：思考与进度不写进去（`main.rs:186-187`）；提示写 stderr。

### 4.4 取消

- `-p`：Ctrl-C 置位取消标记（`main.rs:169-190`）。
- `:`：TUI 收到 Ctrl-C/Esc 置位取消标记。
- `::`：临时 SIGINT 处理器置位取消标记，离开作用域恢复旧处理器（`interactive.rs:374-414`）；测试「双冒号收到 sigint 时取消远端任务并恢复信号处理器」用探针处理器验证安装期间吞掉 SIGINT、Drop 后还原，同时远端收到 `CancelTask`。
- 取消后向 infer 发 `CancelTask`。取消确认失败给 `ChatError::CancelUnconfirmed`（「取消没能确认，任务可能还在远端跑」），`-p` 退出 1；已流出去的内容保持原样，不再拿旧内容覆盖（`main.rs:203-208`、`stream.rs` 测试「取消不调用收尾」）。
- 交互模式的取消说明是灰字/警告「已中断，本轮内容已保留」（`tui/mod.rs:56-61`、`interactive.rs:215-218`）。
- 提示符上的 Ctrl-C（`ReadResult::Interrupted`）不结束交互壳：brush 把 `$?` 置 130 后继续读下一行，再 EOF 退出时退出码就是 130（`interactive.rs` 测试「提示符上的 ctrl_c 透传且会话继续」「提示符上的 ctrl_c 后 eof 的退出码是 130」）。

### 4.5 上下文续接

- 服务端给的 `contextId` 记入会话，下一句带上；服务端没给时**保留上一次**的上下文，不清空（`chat.rs:201-210,238-245`）。
- 只有服务端回到 `InputRequired` / `AuthRequired` 时才记 `taskId`，下一句带 `task_id` 续接（`chat.rs:96-102,205-210`）。
- 交互壳里 `:` 与 `::` 各有一条上下文（4.1）；`-p` 每次进程启动都是新会话（会话只在内存里，不落盘）。

## 5. `::` 的本机 shell MCP

### 5.1 套接字与权限

懒启动：第一次 `::` 才起服务，交互壳里整个会话复用同一个（`interactive.rs:87-114`）；`-p --local` 每轮起一次（`main.rs:129-165`）。每次启动新建随机专用目录与随机套接字名（`crates/irish/src/host_mcp.rs:92-196`）：

- 首选 `IRIS_IRISH__HOST__SOCKET_DIR`（默认 `/run/iris/sockets`）：专用目录 `<root>/irish-<8 位十六进制随机>` 权限 `2710`（setgid，属主可读写进入、组只能穿过不能列目录），套接字 `<32 位十六进制随机>.sock` 权限 `0660`、属组由共享目录 setgid 继承（`host_mcp.rs:69-78`）。
- 回退顺序：`$XDG_RUNTIME_DIR/iris`，再是 `/tmp/iris-<uid>`；回退目录与套接字收紧为 `0700` / `0600`，只适合同 uid 本地调试（`host_mcp.rs:120-139,307-330`）。
- 回退时句柄带一句说明（「只有本 uid 能连，跨 UID 的 infer 连不上」）；`-p` 写到 stderr，交互壳把同一句直接印在终端（`host_mcp.rs:168-174`、`main.rs:141-145`、`interactive.rs:188-192`）。
- 完整路径只经本轮 A2A metadata 的 `iris.mcp` 传给 infer；`HostMcp` drop 时中止服务并删除套接字与本次专用目录（`host_mcp.rs:212-231`）。

### 5.2 服务与 `shell` 工具

- 随机 UDS 上的 Streamable HTTP MCP，路径固定 `/mcp`（`host_mcp.rs:234-250`）；实现用 `rmcp` 的 Streamable HTTP 服务端与 `axum`，套接字绑定复用 `core::daemon`。
- 只暴露一个工具 `shell`（参数 `command`，`deny_unknown_fields`）：直接在当前交互 shell 上执行（`Shell::run_string`），所以 `cd`、环境变量等状态会保留；命令不解析行首冒号引导符（`host_mcp.rs:332-374`）。
- 执行前把「提示符+命令+换行」写到终端，像用户自己输入并回车；stdout/stderr 合并后一边实时写到同一个终端、一边捕获返回给模型（`host_mcp.rs:401-468`）。
- 并发工具调用串行执行（执行互斥）；等锁期间也响应取消。取消由 rmcp 请求取消令牌触发：丢弃命令 future（brush 的 `kill_external_commands_on_drop` 结束直接子进程），尽量终止终端前台进程组（SIGTERM，50ms 后 SIGKILL）并把终端前台还给 irish，返回明确错误「命令已取消」；任何退出路径都经 `Capture` 的 RAII 守卫恢复 fd、关闭管道写端、限时结束读线程（`host_mcp.rs:388-495,502-595`）。
- 后台进程持续输出不会让工具无限期卡住：停止后读线程最多再排空 200ms（`host_mcp.rs:392-393`、测试「后台持续输出不会让工具调用无限期卡住」）。

### 5.3 「当前交互会话」在 infer 侧的暴露形态

`docs/plan/final-state.md` 里提到「把当前 irish 会话登记为 infer 卡片的动态工具」。按当前实现的语义，这条已由本机 shell MCP + 每请求 `iris.mcp` 完成，没有另外的卡片注册接线：

- 每次 `::` 的 A2A 请求在**顶层** `params.metadata` 带 `iris.mcp`（4.2 节），infer 在本轮推理的工具列表里接上这个 MCP；模型调 `shell` 时执行的是**当前交互 shell 实例**，`cd`、环境变量、函数、作业等会话状态都在，天然就是「当前会话即工具」。
- 不把 irish 会话写进 infer 的卡片库（`POST /cards`/`cards.db`）：本机 UDS 入口没有 `/cards`，卡片 `mcp` 是持久配置且对所有请求生效；按请求 `iris.mcp` 才是 infer 的动态工具入口，且会与 default_mcp、卡片 mcp、自调用工具合并（重名本轮 `FAILED`）。
- MCP 工具面只有 `shell` 一个工具，没有「历史/作业/会话管理」类额外工具；模型通过 shell 命令读 `history`、`jobs` 等属于 shell 自身能力。
- `-p --local` 走同一 `iris.mcp` 形状，但执行体是临时非交互 shell（不是某个交互会话），请求结束即 drop 并清理套接字。
- 如果将来要跨请求把某个 irish 会话持久登记成卡片工具，需要新增 infer 的会话/卡片注册 API；当前语义边界到「按请求提供当前 shell」。

### 5.4 `-p --local` 的输出通道

- 用一个临时的、非登录非交互的 brush shell 当执行体（`Settings::new(false, "irish", vec![])`，`main.rs:129-138`），不用当前进程的登录 shell 状态，也不读 profile。
- 模型回答流式写标准输出；本机 shell 工具把命令与输出也印到终端（同一个 `LineWriter`）；提示（如回退说明）写 stderr；最终退出码按 4.4/2 节。

## 6. 配置变量

irish 只从 `IRIS_IRISH__*` 环境变量读配置：没有配置文件、没有 `--config`、不生成默认配置、不认识的变量忽略（`crates/irish/src/config.rs`）。变量表与 `docs/design/config.md` 一致：

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_IRISH__A2A__SOCKET` | infer 的 Unix 套接字路径（`:` 与 `::` 都走这一张根卡片）；空串回退默认 | `/run/iris/sockets/infer.sock` |
| `IRIS_IRISH__BOXES__SOCKET` | boxes 的 Unix 套接字（HTTP MCP 经它连接） | `/run/iris/sockets/boxes.sock` |
| `IRIS_IRISH__BOXES__TENANT` | URL 路径 `/tenants/<tenant>/mcp` 选中的租户 | `iris` |
| `IRIS_IRISH__HOST__SOCKET_DIR` | 本机 shell MCP 套接字的父目录；留空表示没有默认目录（直接走回退） | `/run/iris/sockets` |

- 路径支持 `~` 展开（`config.rs:60-64,83-89,107-114`）。
- 启动普通 shell 不读配置；只有真要走 AI 时才读：交互壳读失败时打一条警告并按默认值继续（`interactive.rs:318-326`），`-p` 读失败直接报错退出 1（`main.rs:104-110`）。
- 本机 MCP 的套接字权限不配置：共享目录下 `2710` / `0660`，回退 `0700` / `0600`（与 `docs/design/config.md` 一致）。

## 7. 登录 shell 集成

irisOS 里 `iris` 与 `root` 的登录 shell 都是 `/usr/bin/irish`，break-glass 管理员 `iris-admin` 保留 `/bin/bash`（`irisos/README.md`、`docs/guide/irisos.md`）。具体落点：

- `/etc/shells`：`provision.sh` 的 `ensure_shells_entry` 幂等追加 `/usr/bin/irish`（`irisos/provision.sh:190-199`）。
- 登录 shell 判定：`/etc/passwd` 里的 shell 为 `/usr/bin/irish` 时，`ssh`/`getty`/`su -`/`sudo -i` 按登录壳启动（`argv[0]` 前导 `-`）；`ssh host 命令`、`scp`、`sftp` 走 `irish -c`，只走 shell、不解析 AI 前缀、不要求 infer 就绪（`tests/cli.rs`、`irisos/README.md` 验收表）。
- `/etc/profile.d/60-iris-irish.sh`：`provision.sh` 调用 `irisos/render-config.py` 把 `irisos.toml` 的 `[irish]` 渲染成 `export IRIS_IRISH__*`，权限 0644（`render-config.py:437-460`）；该服务没有任何环境变量时文件会被删除以清掉旧残留。
- 登录壳按 bash 语义读 profile（`shell.rs` 用 brush 的 `.login(settings.login)`；`tests/cli.rs` 测试「登录壳读 profile 普通壳不读」）。Fedora 的 `/etc/profile` 会 source `/etc/profile.d/*.sh`，所以 `60-iris-irish.sh` 在登录壳里生效；**bootc 真机上这条链路待上机确认**。
- 交互壳的提示符用 shell 自己的 `PS1`（不注入引导符说明）。

## 8. 已知边界与限制

代码层面能确认的边界：

- 非交互路径（`-c`、脚本、`-s`、非 TTY）没有 AI：行首 `:` 仍是 shell 内建、`!` 取反、`!!` 当命令名、`~` 展开（`tests/cli.rs` 测试「非交互不解析 AI 前缀」）。
- 交互壳只有 `:` 与 `::` 两种引导符，**没有模式切换开关**（`?` 仍是 shell 原义）。`docs/plan/final-state.md` 里提到的「`?` 切换模式」在当前代码里不存在（见本文末「与文档的出入」）。
- `--local` 必须和 `-p` 一起用；没有「`irish --local` 进交互壳默认走本机」这种选项。
- `-i`/`--interactive` 不改变行为（与不带参数相同）。
- `--print` 每次都是新会话：不续接历史，也不落盘；交互壳里 `:` 与 `::` 各一条独立上下文。
- 连不上 infer（套接字不存在）：交互壳仍可当普通 shell 用，只在 AI 行报错；`-p` 直接报 `找不到 infer 套接字：请检查 IRIS_IRISH__A2A__SOCKET...` 并退出 1（`chat.rs:38-45`、`main.rs:103-115`）。
- `:` 需要 boxes 套接字存在，否则报错并提示检查 `IRIS_IRISH__BOXES__SOCKET` 或 iris-boxes 服务；不静默降级为无工具对话（`chat.rs:259-276`）。
- `::` 回退到私有目录时只有本 uid 能连，跨 UID 的 infer 连不上；原因会直接告诉用户（`host_mcp.rs:99-101,168-174`）。
- `::` 把当前 shell 的执行能力交给模型（工具 `shell`），风险比 `:` 高；每次 `::` 带什么工具由本轮 `iris.mcp` 决定。
- 本机 MCP 只提供 Streamable HTTP（UDS 上 `/mcp`），没有 stdio 子进程桥接；旧文档里的 `irish mcp` 子命令已移除，`irish mcp ...` 按脚本名解析（`cli.rs`、`tests/cli.rs`）。
- infer 端不设 MCP 白名单；irish 传什么 MCP 就给模型提供什么工具（`docs/design/config.md`、`crates/infer/src/server.rs` 安全边界注释）。

测试与验证边界（来自 `docs/audit/current-version.md` 与 `docs/plan/final-state.md`）：

- `crates/irish` 有路由、参数解析、聊天（假 A2A 服务端）、本机 MCP（假客户端）、流式对齐、TUI 单元测试；`tests/cli.rs` 覆盖二进制层面的 `-c`、脚本、非 TTY、管道（含管道里的行首 `:` 仍当 shell 内建）、登录壳、`-p` 缺配置与错误参数；`tests/local_chain.rs` 用真实 irish 本机 MCP + 官方 `a2a-server-lf` 假 infer 覆盖 `::` 全链路、`-p --local` 输出纯净度，以及单冒号 `-p` 的 stdout 只有最终回答且请求带 boxes `iris.mcp`；`crates/e2e/tests/irish_shell.rs` 覆盖 infer 经 UDS MCP 调 irish 本机 shell 的端到端场景。
- 交互循环自动化测试在 `crates/irish/src/interactive.rs` 的 `tests` 模块：把行编辑后端换成脚本化 `InputBackend`，驱动真实 `InteractiveShell::run_interactively` 与 `IrisInput` 路由循环（不依赖真实终端），覆盖普通命令输出与退出码、空行/EOF/多行、`ReadResult::Interrupted` 透传与 130 退出码、`:` 发 boxes `iris.mcp`、`::` 懒启动本机 MCP 并由假 infer 经 MCP 调 `shell`（同会话复用套接字、drop 清理专用目录、命令回显/输出/模型文字按序交错）、`::` 工具改目录后下一轮提示符重取、`::` 回合中 SIGINT 触发 `CancelTask` 且 `CtrlCGuard` Drop 还原信号处理器。
- **未覆盖**：`CancelUnconfirmed` 路径；真实 TTY/PTY 下的 reedline 行编辑、补全、历史按键与 TUI raw mode 渲染（自动化测试用脚本输入后端，不驱动真实终端）；交互输入里 `:` 后的正文若含未闭合引号等 shell 语法不完整内容，仍由 reedline 的 shell 完整性校验决定是否续行（引导符路由发生在读完一行之后），要即时发送时需补闭合符号或 Ctrl-C 清行；作业控制与补全等 bash 细节的兼容性清单仍未整理。
- irisOS 里 `irish` 的登录 shell 场景（getty/sshd 会话、scp/sftp）**未在 bootc 主机验证**；libvirt VM 里验证过 `irish -c` 与 `irish -p '你好'`（`irisos/README.md`「校验与未验证项」）。

## 附：与现有文档的出入

写本文时对照代码发现的出入（不改动原文件，仅在此记录）：

1. `docs/plan/final-state.md` 第 87 行写「`?` 切换模式」，当前 `route.rs` 没有该功能；`irisos/README.md` 的 `irish` 一节也明确写「没有模式切换开关」，两处文档互相矛盾。
2. `docs/design/config.md` 第 133-152 行的 irish 变量表与行为描述与代码一致；其中「回退目录 `$XDG_RUNTIME_DIR/iris` 或临时目录收紧为 `0700` / `0600`」对应 `host_mcp.rs:120-139`，确认无误。
3. `docs/research/irish.md` 是调研报告（记录旧形态），不代表当前实现；当前实现以 `crates/irish` 与本文为准。
4. `docs/plan/final-state.md` 第 124-128 行仍把 irish 交互循环自动化与「当前 irish 会话登记为 infer 卡片动态工具」列为还差；交互循环自动化已在 `crates/irish/src/interactive.rs` 补齐（本文第 8 节），「会话即工具」按每请求 `iris.mcp` 的现有语义落地（本文 5.3 节）。本次改动范围限制在 `crates/irish` 与 `docs/guide/irish.md`，未修改 `final-state.md`。
