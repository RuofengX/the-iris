# khala 用户指南

khala 是 the-iris 项目里的图推理框架：图是唯一状态，节点是一次任务，节点绑定的模型通过工具读写图、产出结果；它通过 MCP 对外提供服务，一个常驻进程里同时跑多张计划图。

仓库是一个 Cargo 工作区，分三个 crate：

- `crates/core`：公用抽象，上下文 `Context`、推理 `Inference`、文本存储 `TextStore`、工具与 MCP 客户端、共享配置与模型构造。
- `crates/irish`：聚焦人机对话的编码助手，带 TUI 与基础 agent loop；不依赖 khala，也不启动 khala。
- `crates/khala`：本指南的主角，图推理框架，二进制 `khala` 提供 `serve` 与 `mcp` 两个子命令。

irish 与 khala 互不依赖，只共同依赖 `core`。在 irish 里使用 khala 的方式是用户在 irish 配置中用 `[[mcp.servers]]` 以 stdio 调 `khala mcp`（见「在 irish 配置里接入 khala」）。最终的系统集成发生在 the-iris OS / 裸金属项目中。

本文按当前代码整理，覆盖 `khala` 的构建运行、配置、MCP 接口、节点智能体、存储恢复与完整示例。示例配置见 [`docs/examples/khala.toml`](../examples/khala.toml)。

## 1. khala 是什么

- 一张图包含目标、验收标准、智能体、节点、边、上下文条目、经验与写日志，可以序列化成 TOML（`crates/khala/src/graph/model.rs`）。
- 一个 `khala serve` 进程里可以有多张图；每张图有独立的 tokio 会话任务，独立调度、独立落盘，图之间不共享可变状态。
- 节点绑定的智能体有角色（planner、scout、worker、deliverer、system）与模型；节点执行时调用模型，模型可以调用角色 `graph` 工具和按白名单开放的外部 MCP 工具。
- 外部客户端通过 MCP 工具 `graphs` 与 `graph` 管理图和读写节点。外部 MCP 客户端等同 `system` 角色。

### 一个二进制，两种角色

| 子命令 | 作用 |
| --- | --- |
| `khala serve` | 守护进程。绑定 Unix 域套接字，持有图注册表与全局模型并发信号量，监听 MCP 会话。 |
| `khala mcp` | 薄代理。把标准输入输出桥接到正在运行的 `khala serve`，客户端只需要会说 stdio MCP。 |

- 两个子命令读取同一份配置（见「配置路径与首次生成」），使用同一个 `daemon.socket_path`。
- 套接字文件默认权限为 `0660`（旧接口 `bind_unix` 仍保留 `0600`），可通过 `[khala].socket_mode` 与 `socket_group` 配置；`khala serve` 会创建父目录并清理上次崩溃留下的旧套接字（见「故障排查」）。
- `khala mcp` 没有守护进程时以非零码退出，并提示先运行 `khala serve`。
- 标准输出是 MCP 协议通道（尤其是 `mcp` 子命令）；日志、警告与错误都写到标准错误。

### 结构

```text
MCP 客户端（irish、其他 MCP 客户端）
        | stdio（换行分隔的 JSON-RPC）
   khala mcp（薄代理，不做协议解析）
        | Unix 域套接字（同一套 MCP 协议，默认权限 0660，可配）
   khala serve（守护进程）
     |- App：配置、全局模型并发信号量、图注册表
     |- 每张图一个会话任务：消息通道串行处理读写、调度节点、落盘
     |- 节点：Context<FileStore> + Inference + 工具白名单
```

## 2. 构建与运行

### 构建

项目要求进入 nix devShell 构建（容器里没有 `cc`，且 rig 0.46 要求较新的 rustc）：

```sh
nix develop        # 如果已配置 direnv，进入目录会自动加载 devShell
cargo build
```

### 启动守护进程与代理

```sh
# 启动守护进程（前台运行；监听日志写到 stderr）
cargo run --bin khala -- serve

# 指定配置文件
cargo run --bin khala -- --config /path/to/config.toml serve

# 启动 stdio 代理（需要 serve 已在运行）
khala mcp
khala --config /path/to/config.toml mcp
```

`khala serve` 启动成功后会在 stderr 打印 `khala 正在监听 <socket 路径>`。如果配置里连了外部 MCP 服务器但连不上，会先打印警告，然后继续启动。

`khala serve` 收到 Ctrl-C 或 SIGTERM 时，会停止接受新连接、关闭所有图会话（在飞节点取消并标 `cancelled`）、删除套接字文件后正常退出。被强杀（SIGKILL）时来不及清理，下次启动会自动清掉遗留套接字文件，残留的 `running` 节点在启动扫描时标为 `interrupted`。

### 配置路径与首次生成

`khala` 的配置路径优先级：

1. 命令行全局参数 `--config <path>`（写法如 `khala --config <path> serve` 或 `khala --config <path> mcp`）。
2. 环境变量 `XDG_CONFIG_HOME` 存在时：`$XDG_CONFIG_HOME/iris/config.toml`。
3. 缺省：`~/.config/iris/config.toml`。

`irish` 没有 `--config` 参数，使用同一套 XDG/缺省路径规则。

两个二进制首次运行（配置文件不存在）时都会：

- 自动创建父目录；
- 按默认值生成配置文件；
- 在 stderr 打印 `已生成配置：<路径>`；
- 再把文件与环境变量合并成生效配置。环境变量只覆盖生效值，不会写进新生成的文件。

首次生成的配置里 `provider.model` 为空，需要编辑填上模型名和密钥环境变量后才能跑节点。

## 3. 配置

### 示例配置

完整示例见 [`docs/examples/khala.toml`](../examples/khala.toml)，包含 `[provider]`、`[providers.fast]`、`[agent]`、`[daemon]` 与 `[[mcp.servers]]`。可以直接复制后改模型、密钥环境变量和 MCP 服务器命令。

### `[provider]` 与 `[providers.<name>]`

`[provider]` 是默认提供方；`[providers.<name>]` 是命名提供方，字段与 `[provider]` 相同：

| 字段 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `model` | string | `""` | 模型名。默认提供方的 `model` 也是智能体 `model` 留空或只写模型名时的兜底。 |
| `base_url` | string，可省略 | 无 | OpenAI 兼容接口地址。留空或空串使用 rig 的官方地址。 |
| `api_key_env` | string | `"OPENAI_API_KEY"` | 从哪个环境变量读密钥。 |
| `timeout_secs` | integer | `120` | 字段保留。当前节点模型请求未把它接到 rig 客户端上（见「已知边界」）。 |
| `context_window` | integer | `128000` | 模型上下文窗口。当前由 irish 在模型不在 rig 目录里时用于界面窗口；khala 节点输入上限固定 32000 token，不使用此字段。 |

所有提供方都按 OpenAI 兼容协议构造客户端（`OpenAIConfig`）。密钥从所选提供方的 `api_key_env` 指定的环境变量读取。构造客户端时只建对象，不发网络请求；缺少密钥会在节点执行时变成节点失败原因。

### 模型引用解析

智能体的 `model` 字段（包括 `graphs create` 的 `model` 参数、`add_agent` 的 `model` 参数）按 `Config::resolve_model` 解析：

| 写法 | 选中的提供方 | 最终模型名 |
| --- | --- | --- |
| `fast/chat-model` | `[providers.fast]` | `chat-model` |
| `fast/org/model` | `[providers.fast]`（按第一个 `/` 切分） | `org/model` |
| `chat-model` | 默认 `[provider]` | `chat-model` |
| `/chat-model` | 默认 `[provider]` | `chat-model` |
| `fast/` | `[providers.fast]` | 该提供方自己的 `model` |
| 空串 `""` | 默认 `[provider]` | 默认提供方的 `model` |

- 引用未知的提供方会报错，错误消息里会列出已配置的提供方名。
- 最终模型名为空会报缺失模型名。
- `graphs create` 创建的默认 `planner` 智能体、`add_agent` 未写 `model` 的智能体，`model` 都是空串，因此默认使用 `[provider].model`。

### `[agent]`

| 字段 | 默认值 | 在 khala 里的作用 |
| --- | --- | --- |
| `retries` | `3` | 节点失败后的重试次数，总尝试次数为 `retries + 1`。 |
| `backoff_secs` | `5` | 当前只用于 irish 的模型失败重试等待；khala 节点重试不等待。 |
| `system_prompt` | `""` | 当前只由 irish 使用；节点系统提示由执行器按角色与可用工具自动生成。 |
| `temperature` | 无 | 当前只由 irish 使用；节点推理未设置温度。 |

### `[daemon]`

| 字段 | 默认值 | 说明 |
| --- | --- | --- |
| `socket_path` | `"~/.agents/khala.sock"` | Unix 域套接字路径，`~` 展开成家目录。`serve` 绑定它，`mcp` 连接它。 |
| `graphs_dir` | `"~/.agents/graphs"` | 图文档目录，`~` 展开成家目录。每张图一个子目录。 |
| `max_graphs` | `16` | 注册表里同时保留的图数量上限；只限制新建图，启动时磁盘上已有的图会全部读回，即使数量超过它。小于 1 按 1 处理。 |
| `max_parallel_nodes` | `4` | 每张图同时运行的节点数上限。小于 1 按 1 处理。 |
| `model_concurrency` | `8` | 全局同时进行的模型调用数上限，跨图共享一个信号量；一次节点推理尝试（含多步工具循环）持有许可，释放后再允许其他尝试进入。小于 1 按 1 处理。 |

### `[khala]` 套接字配置

控制端点沿用 `[daemon].socket_path`；`[khala]` 中的套接字相关配置项如下（不配时使用默认值，路径仍在 `~/.agents`）：

| 字段 | 默认值 | 说明 |
| --- | --- | --- |
| `socket_mode` | `"0660"` | 控制端点（读/写）套接字权限，八进制，也可写成数字 `0o660`。 |
| `socket_dir` | `""` | 可选；非空时替换控制端点套接字目录，文件名仍取 `daemon.socket_path` 的文件名。 |
| `socket_group` | `""` | 可选；套接字所属组（组名或数字 gid）。 |
| `node_socket_mode` | `"0660"` | 每尝试的节点作用域 MCP 套接字权限。 |
| `node_socket_group` | `""` | 可选；节点套接字所属组。 |
| `node_socket_dir_mode` | `"0700"` | 节点套接字目录权限；跨 UID 访问时可设 `"0750"`。 |

要让以另一个 UID 运行的系统服务 `iris-infer` 访问，应把 `socket_dir` 配到
`/run/iris/khala/`（节点套接字用 `node_socket_dir = "/run/iris/khala/node-sockets"`），
并设 `0660` + `socket_group = "iris"`（需要目录可穿过时把 `node_socket_dir_mode` 设为 `0750`）。

### `[[mcp.servers]]`

`[mcp].servers` 是外部 MCP 服务器列表。`khala serve` 启动时逐个连接，把取到的工具提供给节点（按 `Agent.tools` 白名单过滤）；`irish` 也读取同一个 `[mcp]` 配置块，把工具交给自己对话里的模型。连不上或列工具失败只向 stderr 打警告，不影响启动。

每条 `[[mcp.servers]]` 对应 `McpConfig`，字段如下：

| 字段 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `name` | string | `""` | 服务器名；`prefix_tools = true` 时用作前缀；为空时退回命令或 URL。 |
| `transport` | `"stdio"` 或 `"http"` | `"stdio"` | 连接方式。 |
| `command` | string | `""` | stdio 模式的启动命令，必填。 |
| `args` | string 数组 | `[]` | 命令参数。 |
| `env` | 字符串表 | `{}` | 追加给子进程的环境变量。 |
| `cwd` | string，可省略 | 无 | 子进程工作目录。 |
| `url` | string，可省略 | 无 | HTTP 模式的端点 URL，`transport = "http"` 时必填。 |
| `headers` | 字符串表 | `{}` | HTTP 模式的附加请求头。 |
| `authorization` | string，可省略 | 无 | HTTP 模式的 `Authorization` 头值。 |
| `prefix_tools` | bool | `false` | 为真时工具名加 `<服务器名>__` 前缀，例如 `fs__read`。 |
| `timeout_secs` | integer，可省略 | `120` | 单次 MCP 工具调用的超时秒数。 |

khala 本身只提供 Unix 套接字与 stdio 代理，不支持 HTTP 传输；给 irish 配 khala 时用默认的 `stdio` 与 `khala mcp`。

### 环境变量覆盖

配置加载用 figment 的环境变量提供器：前缀 `IRIS_`，层级用双下划线 `__`。环境变量优先级高于配置文件；值是字符串，按目标字段类型解析；未知变量被忽略。

示例：

```sh
IRIS_PROVIDER__MODEL=deepseek-chat
IRIS_PROVIDER__BASE_URL=https://api.example.com/v1
IRIS_PROVIDER__API_KEY_ENV=MY_API_KEY
IRIS_PROVIDERS__FAST__MODEL=fast-chat
IRIS_DAEMON__SOCKET_PATH=/tmp/khala.sock
IRIS_DAEMON__GRAPHS_DIR=/tmp/graphs
IRIS_DAEMON__MAX_GRAPHS=8
IRIS_DAEMON__MAX_PARALLEL_NODES=2
IRIS_DAEMON__MODEL_CONCURRENCY=4
IRIS_AGENT__RETRIES=1
IRIS_STORAGE__CHATS_DIR=/tmp/chats
```

- 嵌套表字段同样用 `__` 连接，例如 `IRIS_PROVIDERS__FAST__MODEL` 对应 `[providers.fast].model`。
- 环境变量只覆盖生效配置，不会写进首次生成的默认配置文件。
- `khala serve` 与 `khala mcp` 都要看到一致的 `socket_path` 来源：如果用 `IRIS_DAEMON__SOCKET_PATH` 改路径，启动 `mcp` 的进程也要有同一环境变量（irish 启动子进程默认继承自己的环境；也可以在 `[[mcp.servers]]` 的 `env` 里显式传），或者两边都用 `--config` 指向同一文件。
- 数组形式的配置（如 `[[mcp.servers]]`）建议写在文件里，不要依赖环境变量。

### 当前实现范围

以下字段或行为在当前代码里有限制，写配置时不要按未实现的能力理解：

- `provider.timeout_secs` 没有接到节点模型请求上；`provider.context_window` 不用于 khala 的节点输入预算。
- 节点上下文 token 上限固定在 `32000`，不能通过配置改（`ExecutorConfig::new` 的默认值）。
- 节点系统提示按角色与工具自动生成，不使用 `[agent].system_prompt` 与 `[agent].temperature`。
- 节点重试没有等待间隔，`[agent].backoff_secs` 在 khala 里不生效。

## 4. 在 irish 配置里接入 khala

irish 不启动 khala，也不依赖 khala crate；两者是工作区里平级的两个 crate，只共同依赖 `core`。用户自己在 irish 读取的配置（缺省 `~/.config/iris/config.toml`）里加一条 `[[mcp.servers]]`，以 stdio 调 `khala mcp`：

```toml
[[mcp.servers]]
name = "khala"
command = "khala"
args = ["mcp"]
prefix_tools = false
```

要点：

- `command` 是 `khala` 可执行文件名，需要在 irish 的 `PATH` 里；找不到时写绝对路径，或用 `cwd` 指定工作目录。
- `args = ["mcp"]` 启动 stdio 代理。若 `khala` 的配置不在默认路径，改成 `args = ["--config", "/绝对路径/config.toml", "mcp"]`；若只是用了默认路径和默认套接字，`["mcp"]` 就够了。
- `prefix_tools` 默认 `false`，irish 拿到的工具名就是 `graphs` 与 `graph`。设为 `true` 时名字变成 `khala__graphs` 与 `khala__graph`，此时模型调用要用带前缀的名字。
- 先启动 `khala serve`，再启动 irish。irish 启动时会调用 `McpServer::connect` 连接该条目并取工具列表，成功后 stderr 打印 `MCP khala：接入 2 个工具`，模型看到 `graphs`、`graph` 两个工具（或带前缀的名字）。
- 如果 `khala serve` 没启动，irish 只打印警告（类似 `警告：MCP khala 连不上：...`），不阻止 irish 启动，但模型没有这两个工具。
- irish 还有自己的 `--allow-shell` 开关，与 khala 节点的工具白名单无关。

注意：`khala serve` 会把同一份配置文件里的 `[[mcp.servers]]` 也当作节点可用的外部工具，在启动时逐个连接。irish 与 khala serve 可以共用缺省配置：`khala serve` 会识别并跳过指向自身的条目（`command` 文件名为 `khala`/`khala.exe`，或 `args` 同时含 `khala` 与 `mcp`，例如 `args = ["mcp"]`），并在 stderr 打印 `警告：跳过 khala 自身条目 khala（khala serve 不能通过 MCP 连自己，避免启动死锁）`，不会因连接自己而卡住启动。其余 `[[mcp.servers]]` 条目仍会在启动时同步连接，连不上只打印警告并继续。

如果不想共用配置，也可以把 khala serve 的配置单独放一份（例如 `~/.config/iris/khala.toml`，包含 `[provider]`、`[providers.<name>]`、`[daemon]` 和外部工具 `[[mcp.servers]]`，但不含 `khala` 自条目），用 `khala --config ~/.config/iris/khala.toml serve` 启动；irish 的缺省配置里只放 `[[mcp.servers]]` 的 `khala` 条目。如果改了 `socket_path`，记得在 irish 的 `khala` 条目里加 `--config ~/.config/iris/khala.toml`，让 `khala mcp` 读到同一个套接字路径。

## 5. MCP 接口参考

### 通用约定

khala 暴露两个 MCP 工具：`graphs`（全局掌握）与 `graph`（单图读写与运行）。参数统一是 `op` 加可选的 `args` 对象：

```json
{"op": "操作名", "args": {"字段": "值"}}
```

- `args` 省略或为 `null` 时当空对象；`args` 不是对象返回 `bad_args`。
- 成功时工具结果是一段格式化 JSON 文本。
- 失败时是工具结果里的错误（`CallToolResult::error`），文本是 JSON：

```json
{"error": "错误码", "message": "给人读的说明"}
```

版本冲突时额外带当前版本：

```json
{"error": "rev_conflict", "message": "版本冲突：期望 rev 0，实际 rev 2", "rev": 2}
```

失败不会抛 JSON-RPC 协议错误，客户端直接读工具结果里的错误码即可。

### 图 id 是写凭据（读即写）

秘密图 id 是「持有即能写」的能力凭据：拿到图 id 就能在写端点调用 `add_node`、
`submit_node`、`delete_graph` 等写操作。读端点的 `list_graphs`、`get_graph` 等目前
仍会列出图 id，所以**能访问读端点就等于能写图**（读即写）；不要把读端点或图 id
分享给不应修改图的人。节点尝试的 A2A 请求不再携带图 id：A2A `contextId` 是每次
尝试随机生成并持久化在节点状态里的会话 id，消息/请求 metadata 只带节点与尝试
信息。

### `graphs` 工具

| op | args | 返回 |
| --- | --- | --- |
| `list` | 无 | `{"graphs": [summary, ...]}`，按图 id 字典序。 |
| `create` | `id`、`goal` 必填；`criteria`（默认 `""`）、`model`（默认 `""`）可选 | `{"id": "...", "rev": 2}` |
| `get` | `id` | 完整图 JSON（字段同 `graph get`）。 |
| `close` | `id` | `{"id": "...", "closed": true}` |
| `delete` | `id` | `{"id": "...", "deleted": true}` |

`graphs create`：

- 只建图、默认 `planner` 智能体（角色 `planner`，`model` 取参数 `model`，`tools` 为空）与 `goal` 节点（标题「目标」，绑定 `planner`，`payload` 是 `goal` 文本，`pending`）。因此初始 `rev` 为 2（加智能体一次、加节点一次）。
- 计划节点与 worker 等智能体由 planner 或外部客户端后续用写操作加入。
- 图 id 校验：1 到 64 个字符，只允许 ASCII 字母、数字、`.`、`_`、`-`，不能是 `.` 或 `..`；不合法返回 `bad_graph_id`。
- 已存在返回 `graph_exists`（注册表里有，或磁盘目录已存在）。
- 注册表里的图数量已达 `daemon.max_graphs` 返回 `limit_exceeded`。
- 并发的 `graphs create` 串行执行：同一 id 只有一个成功，其余返回 `graph_exists`；并发创建不同 id 也不会绕过 `max_graphs`。

`graphs list` 每项的 summary 字段：`id`、`goal`、`status`、`rev`、`seq`、`criteria_passed`、`nodes`（各状态计数）、`contexts`、`lessons`、`paused`、`running`、`in_flight`、`last_error`。注意 summary 里的 `running` 表示自动推进（`run`）是否处于开启状态，不是运行中的节点数；`graph ready` 用 `auto` 表示同一含义，它的 `running` 才是运行中节点 id 数组。`last_error` 是最近一次调度/启动/写回的错误说明（无错为 null）。

`graphs close`：

- 停止该图会话任务并等待收尾：先取消在飞推理、最多等约 1 秒收结果，超时后中止节点任务，仍 `running` 的节点标 `cancelled`（备注「图已关闭，在飞节点取消」）并落盘；随后移出注册表。图文件与日志保留在磁盘上。
- 释放 `max_graphs` 名额；之后对该图调用 `graph` 工具会得到 `graph_not_found`。
- 因为目录还在，`graphs create` 用同一个 id 会得到 `graph_exists`；要重建先用 `graphs delete` 删掉目录。
- 守护进程重启后，磁盘上的这张图会被重新扫描加载，所以 `close` 不是永久删除。

`graphs delete`：停止会话（同样等待收尾）、移出注册表，并删除该图目录（目录已不存在时忽略）。删除后重启也不会加载。

### `graph` 工具：读操作

外部 MCP 的 `graph` 工具所有操作都在 `args` 里要求字符串 `graph`（图 id）；以下读操作不需要 `rev`。

| op | args | 返回 |
| --- | --- | --- |
| `get` | `graph` | 完整图 JSON：`id`、`goal`、`status`、`rev`、`seq`、`criteria`、`agents`、`nodes`、`edges`、`contexts`、`lessons`、`log`。 |
| `tree` | `graph` | `{"graph", "nodes": [{id, title, agent, status, needs, joins, context}], "edges": [{from, to, kind}], "order": [...]}`；`order` 是稳定的拓扑序。 |
| `node` | `graph`、`node`（兼容 `id`） | 单个节点 JSON。 |
| `context` | `graph`，可选 `node`（兼容 `id`） | `{"graph", "node", "entries"}`；不给 `node`/`id` 返回全部条目，给了就返回该节点 `context` 引用的条目。 |
| `ready` | `graph` | `{"graph", "ready", "running", "in_flight", "paused", "auto", "last_error"}`。`ready` 是 `pending` 且 `needs` 全部 `done` 的节点 id（按声明顺序）；`running` 是状态为 `running` 的节点 id；`in_flight` 是会话在飞节点数；`paused` 是否暂停；`auto` 是否在自动推进；`last_error` 是最近一次调度/启动/写回错误说明（无错为 null）。 |
| `log` | `graph`，可选 `since`（非负整数） | `{"graph", "seq", "log"}`；返回 `seq` 大于 `since` 的日志条目（`since = 0` 等价于全部；非整数返回 `bad_args`）。 |
| `stats` | `graph` | 见下。 |

`stats` 返回：

- `graph`、`status`（`open` 或 `finished`）、`rev`、`seq`；
- `nodes`：`total`、`pending`、`running`、`done`、`failed`、`cancelled`、`superseded`、`interrupted`；
- `agents`、`contexts`、`lessons` 数量；
- `criteria`（`text`、`passed`、`by`）；
- `usage`：所有节点用量的累计（未上报的字段不出现）；
- `in_flight`、`paused`、`auto`；
- `last_error`：最近一次调度/启动/写回错误说明，无错为 null；新一次 `run`/`step` 开始时清空。
- `limits`：`nodes`、`contexts`、`log` 各自的 `used` 与 `max`。

### `graph` 工具：运行控制

| op | args | 返回 | 说明 |
| --- | --- | --- | --- |
| `run` | `graph` | `{"graph": "...", "running": true}` | 立刻返回，开始/继续自动推进：清掉暂停、打开自动调度，尽量填满每图并行槽位。当没有前沿且在飞节点为 0 时自动停下（`auto` 回到 false）；之后新增的节点需要再次 `run` 或 `step`。`step` 正在进行时返回 `busy`。 |
| `pause` | `graph` | `{"graph": "...", "paused": true}` | 立刻返回。只停调度，在飞节点自然结束并写回结果。暂停后 `step` 返回 `paused`；`run` 会恢复调度。 |
| `step` | `graph` | `{"graph", "started", "done", "failed", "cancelled", "usage", "rev"}` | 跑一轮前沿并等到在飞节点为 0 再返回。最多启动每图并行上限个节点；这一轮新解锁的节点不会连锁执行，留给下一次 `step`/`run`。没有可启动节点时立刻返回空数组与当前 `rev`。图正在 `run` 时返回 `busy`；已有 `step` 在进行也返回 `busy`；图已暂停返回 `paused`。 |

`run` 立刻返回，进度靠 `get`、`stats` 或 `ready` 轮询。`step` 适合测试与手动逐步推进，返回本轮 `started`（本轮启动的节点）、`done`（本轮完成）、`failed`、`cancelled`、`usage`（本轮各结果的用量之和）与返回时的图 `rev`。

节点执行本身也会写图：启动节点时 `claim`（`pending`/`interrupted` → `running`，`rev` 加一），结束时 `submit`/`fail`/`cancel`（`rev` 再加一）。所以推进节点时 `rev` 会变化，客户端不要在 `run`/`step` 前后假设 `rev` 不变。

### `graph` 工具：写操作

外部 MCP 的写操作都要求 `args` 里带非负整数 `rev`（缺省会得到 `bad_args`）；成功返回 `{"rev": 新版本}`，其中 `add_context` 额外返回 `"id"`（条目 id，同文去重时是已有条目 id）。参数里的节点引用字段写 `node`，`id` 是兼容别名。节点 `graph` 工具的写操作可以省略 `rev`，见「节点智能体」。

外部 MCP 客户端等同 `system` 角色，可以执行下列全部写操作。节点侧的权限见「节点智能体」。

| op | args | 作用与限制 |
| --- | --- | --- |
| `add_agent` | `id`、`role` 必填；`model`（默认 `""`）、`tools`（字符串数组，默认 `[]`）可选 | 仅 `system`（节点 `graph` 工具不开放）。`role` 取 `planner`、`scout`、`worker`、`deliverer`；`system` 不能建进图里（返回 `invalid`），外部 MCP 客户端本身就是 `system` 角色。`id` 重复返回 `duplicate_agent`。 |
| `add_node` | `id`、`agent` 必填；`title`（默认 `""`）、`payload`（默认 `""`）、`needs`、`context`（字符串数组）可选 | planner 或 system。新节点必须是干净初始状态（`pending`、无结果/备注/用量）；`agent`、`needs`、`context` 引用必须存在；节点 id 合法且不重复。`needs` 会同时添加 `needs` 边。 |
| `link` | `from`、`to` 必填；`kind` 可选，默认 `needs`，可取 `needs` 或 `joins` | planner 或 system。两种边都检查无环；同一对 `from`/`to` 已有边返回 `duplicate_edge`；`needs` 边会把 `from` 加进 `to.needs`。 |
| `add_context` | `id`、`owner`、`text` 必填；`kind`（默认 `""`）可选 | planner，或绑定到 `owner` 节点的智能体（system 均可）。`owner` 必须是已有节点；条目文本不可变，`sha` 为文本 SHA-256。已有同 `sha` 条目时复用已有 id 并把它挂到 `owner` 节点（不新建条目）；否则用给定 `id` 新建（id 重复返回 `duplicate_entry`）。返回 `{"rev", "id"}`。 |
| `claim` | `node` | 节点绑定的智能体或 system。`pending`/`interrupted` → `running`，清空备注；非 system 要求 `needs` 全部 `done`，否则 `not_ready`；system 可以越级领取。 |
| `submit` | `node`、`result` 必填；`usage`（`Usage` JSON，可省略）可选 | 节点绑定的智能体或 system。`running` → `done`，写入结果与用量。 |
| `fail` | `node` 必填；`note`（默认 `""`）、`usage` 可选 | 节点绑定的智能体或 system。`running` → `failed`，写入备注与用量。 |
| `cancel` | `node` 必填；`note`（默认 `""`）、`usage` 可选 | 节点绑定的智能体或 system。`pending`/`running`/`interrupted` → `cancelled`。外部 `cancel` 只改图状态；在飞节点任务结束后写回会被跳过并记一条 `skip` 日志（见「重试与失败恢复」）。 |
| `supersede` | `node` 必填；`note`（默认 `""`）可选 | planner 或 system。节点不能是 `running` 或 `superseded`；如果节点有下游 `needs` 边，返回 `invalid` 并提示改用 `revise`。标记 `superseded` 并保留节点与备注。 |
| `revise` | `node` 必填；`replacement` 对象必填（字段：`id`、`agent` 必填，`title`、`payload`、`needs`、`context` 可选） | planner 或 system。旧节点不能是 `running` 或 `superseded`；替代节点必须是干净的新 `pending` 节点、id 唯一、`agent`/引用存在、不能依赖旧节点、不能引入环。旧节点标 `superseded`，备注「被 <新 id> 取代」；下游指向旧节点的 `needs` 边与下游节点的 `needs` 字段改指替代节点；`joins` 边不重连。替代节点自己的 `needs` 决定它等谁，旧节点的上游与上下文不会自动继承。 |
| `retry` | `node` | planner 或 system。只接受 `interrupted` → `pending`，清空备注；用于启动恢复后重跑。已 `failed` 的节点不能 `retry`（返回 `invalid_transition`），用 `revise` 换替代节点。 |
| `lesson` | `text`（非空） | planner 或 system。追加一条经验；当前结束门槛不要求经验。 |
| `accept` | 无额外字段 | planner、deliverer 或 system。把 `criteria.passed` 置真，`criteria.by` 记录发起者（外部 MCP 是 `system`，节点智能体是智能体 id）。验收已通过且图未结束时再次调用返回 `already_accepted`。 |
| `finish` | 无额外字段 | planner、deliverer 或 system。要求图没有 `running` 节点，否则 `not_quiescent`（`pending`/`interrupted`/`failed`/`cancelled`/`superseded` 不阻止结束）；验收未通过时非 system 返回 `not_accepted`，system 可以越过并在日志记「system 越过验收」。成功把图状态置 `finished` 并停止自动推进；之后再写返回 `already_finished`，读操作仍可用。注意：节点在自身执行期间调用 `finish` 时，它自己就是 `running` 节点，会得到 `not_quiescent`；当前结束图主要由外部 system 在节点执行完后调用。 |

`usage` 参数是 rig `Usage` 的 JSON，字段如 `input_tokens`、`output_tokens`、`total_tokens`（未提供的字段可省略）。不传或传 `null` 视为空用量；格式不合法返回 `bad_args`。

### 版本冲突 rev 与日志

- 图有乐观并发版本 `rev` 与日志序号 `seq`，每次成功写入都让两者各加一，并追加一条日志（`op` 是操作名，`role` 是发起者角色，`detail` 是细节）。
- 写操作先比较 `rev`：不一致直接返回 `rev_conflict`，错误 JSON 带当前 `rev`。拿到最新版本后重试即可。
- 注意顺序：`rev` 检查在「图已结束」检查之前；陈旧 `rev` 对已结束图的写入会先得到 `rev_conflict`，用最新 `rev` 重试才得到 `already_finished`。
- 除客户端写操作外，节点运行（`claim` 与结果写回）、启动恢复（`interrupt`）、跳过写回（`skip`）也会推进 `rev`。客户端在做连续写操作时，应在每次写前重新读图或使用写操作返回的最新 `rev`。

### 错误码

| 错误码 | 含义 |
| --- | --- |
| `rev_conflict` | 写操作的 `rev` 与当前图版本不符；错误 JSON 另带当前 `rev`。 |
| `already_finished` | 图已 `finished`，不再接受写入。 |
| `unknown_node` | 节点 id 不存在。 |
| `unknown_entry` | 上下文条目不存在。 |
| `unknown_agent` | 智能体不存在。 |
| `duplicate_node` | 节点 id 已存在。 |
| `duplicate_agent` | 智能体 id 已存在。 |
| `duplicate_entry` | 上下文条目 id 已存在（同文按 `sha` 去重时不算）。 |
| `duplicate_edge` | 同一对 `from`/`to` 已有边（不区分边类型）。 |
| `cycle` | 加边或修订重连会成环。 |
| `invalid_transition` | 节点当前状态不允许该操作（如对非 `running` 节点 `submit`、对非 `interrupted` 节点 `retry`）。 |
| `denied` | 角色或领取人不允许该操作。 |
| `not_quiescent` | `finish` 时仍有 `running` 节点。 |
| `not_accepted` | 非 `system` 角色在验收未通过时 `finish`。 |
| `not_ready` | 非 `system` 领取节点时，`needs` 上游尚未全部 `done`。 |
| `invalid_id` | 标识不合法（图核心校验节点 id 等；创建图时的图 id 校验返回 `bad_graph_id`）。 |
| `already_accepted` | `accept` 时验收已经通过。 |
| `bad_hash` | 条目 `sha` 与文本不符（通常来自损坏的图文件或直接核心调用）。 |
| `invalid` | 其他内容不合法（新节点不干净、重复 needs/context、经验为空、`supersede` 有下游 needs、替代节点依赖旧节点等）。 |
| `io` | 读写图文件失败。 |
| `toml` | 图 TOML 解析或生成失败。 |
| `limit_exceeded` | 图数量超过 `max_graphs`，或单图节点数达到 256、上下文条目数达到 512（新建图表时也计入）。日志是滚动窗口，不会因日志长度拒绝写。 |
| `graph_not_found` | 图 id 不存在，或已 `close`/`delete`。 |
| `graph_exists` | 图 id 已存在（注册表里有或磁盘目录已存在）。 |
| `bad_graph_id` | `graphs create` 的图 id 不合法（长度、字符、`.`/`..`）。 |
| `unknown_op` | 工具不支持该 op（例如节点 `graph` 工具不支持 `add_agent`、`run`、`pause`、`step`）。 |
| `unknown_tool` | 工具名不是 `graphs` 或 `graph`。 |
| `bad_args` | 缺少必需字段、字段类型不对、未知角色/边类型、非法 `usage`/`since` 等。 |
| `busy` | 图正忙：`run` 时已有 `step` 在进行；`step` 时图正在 `run` 或已有 `step` 在进行。 |
| `paused` | 图已暂停时调用 `step`。 |
| `graph_closed` | 图会话通道已关闭（关闭/退出过程中的竞态等）。 |

## 6. 节点智能体

### 角色与权限

节点绑定 `Agent`，`Agent` 有 `id`、`role`、`model`、`tools`。角色如下：

| 角色 | 职责 | 允许的写操作 |
| --- | --- | --- |
| `planner` | 把目标拆成节点并连边，修订/取代节点，验收并结束图。 | `add_node`、`link`、`supersede`、`revise`、`lesson`、`retry`、`accept`、`finish`、`add_context`（任意 owner）；以及绑定到自己 `Agent.id` 的节点的 `claim`/`submit`/`fail`/`cancel`。 |
| `scout` | 查清事实与资料，把结论写进回答，必要时加图上下文。 | 绑定到自己 `Agent.id` 的节点的 `claim`/`submit`/`fail`/`cancel`，以及 `owner` 绑定到自己的 `add_context`；其他写操作被拒绝。 |
| `worker` | 完成分配的具体任务。 | 同 scout：只能改绑定到自己 `Agent.id` 的节点与自己的上下文。 |
| `deliverer` | 整理交付物，通过验收并结束图。 | `accept`、`finish`；以及绑定到自己 `Agent.id` 的节点的 `claim`/`submit`/`fail`/`cancel` 与自己的 `add_context`。 |
| `system` | 图外的系统角色（外部 MCP 客户端、守护进程）。 | 全部允许；外部 MCP 的所有调用都是 `system`。图内 `system` 角色的智能体在权限检查里也等同 system。 |

- 读操作对所有角色开放。
- `finish` 的静止门槛包含调用者自己：节点在执行时自身状态是 `running`，因此节点在自己的 `graph` 工具里调用 `finish` 通常会得到 `not_quiescent`。节点可以调用 `accept`（不要求静止）；实际结束图多由外部 system 在所有节点执行完后调用。
- 节点智能体只能操作绑定到自己 `Agent.id` 的节点：`claim`、`submit`、`fail`、`cancel` 都检查节点 `agent` 是否等于发起者 `agent`（外部 system 例外）。
- 带 `agent` 的发起者，其角色以图里该智能体的 `role` 为准，调用方传入的角色会被覆盖；节点 `graph` 工具的 `actor` 由图里智能体的 `id` 与 `role` 构造，模型无法通过参数伪造角色。
- `add_agent` 只有外部 MCP（system）能做，节点 `graph` 工具不开放。`graphs create` 只预置 `planner` 智能体；worker 等智能体由外部客户端 `add_agent` 添加。
- 智能体的 `tools` 白名单在建智能体时确定（`add_agent` 的 `tools`，`graphs create` 的 planner 为 `[]`）；图里没有修改已有智能体的操作。需要换工具时，外部客户端可新增一个智能体，并用 `revise` 给节点换绑替代节点。

### 节点 `graph` 工具

每个节点智能体始终拥有一个进程内的角色 `graph` 工具，工具名就是 `graph`，排在可用工具列表最前。它与外部 MCP 的 `graph` 工具参数形状相同（`{"op": ..., "args": {...}}`），但：

- 已经绑定当前图，不需要也不读取 `graph` 字段；
- 读操作支持 `get`、`tree`、`node`、`context`、`ready`、`log`、`stats`；
- 写操作支持 `add_node`、`link`、`add_context`、`claim`、`submit`、`fail`、`cancel`、`supersede`、`revise`、`retry`、`lesson`、`accept`、`finish`；
- 不开放 `add_agent`、`run`、`pause`、`step`，调用这些 op 返回 `unknown_op`；
- 写操作省略 `rev`（或传 `null`）时，工具先读一次当前图快照，把当前 `rev` 填进去再走正常版本检查；显式传 `rev` 则原样检查。省略 `rev` 方便模型连续写图，但并发写仍可能在取快照与写入之间冲突，届时返回 `rev_conflict` 与当前 `rev`，拿最新 `rev` 重试；
- 角色与领取人限制由 `Graph::apply` 按智能体角色与绑定关系检查（见上表）；
- 工具成功返回紧凑 JSON 文本；失败返回带错误码 `code` 的工具执行错误，文本同样是 `{"error", "message", "rev"?}` 的 JSON，模型能读到错误码与说明。

### `Agent.tools` 白名单与外部 MCP 工具

节点实际拿到的工具按以下顺序组装（`crates/khala/src/daemon/tools.rs`）：

1. 进程内角色 `graph` 工具（始终可用，排第一）；
2. `Agent.tools` 里列出的外部 MCP 工具，按外部工具列表顺序；
3. 系统外壳 `shell`（仅当白名单列出 `shell`）。

规则：

- 外部工具按**名字精确匹配**才给节点。若外部服务器配置了 `prefix_tools = true`，工具名已经带 `<服务器名>__` 前缀，白名单里必须写全名（例如 `fs__read`，只写 `fs` 或 `read` 都不会匹配）。
- 白名单里不认识的工具名被忽略，不报错。
- `graph` 与 `shell` 是进程内保留名：外部 MCP 里同名的工具会被跳过，不能顶掉进程内的角色 `graph` 工具或系统外壳；重名时先加入的胜出。
- 系统外壳默认关闭：默认 `Agent.tools` 为空，节点只有 `graph` 工具。把字符串 `shell` 加进某个智能体的 `tools`，该智能体的节点才会得到 `shell`；外壳工具就是 `core::tool::ShellTool`（与 irish 的 `--allow-shell` 同一个）。`khala` 的真实入口以 `graph_tools(external, true)` 构造，`allow_shell` 为 true，实际是否给出由 `Agent.tools` 白名单决定。
- `khala serve` 启动时连接配置里的每个外部 MCP 服务器一次；连不上或列工具失败只向 stderr 打警告并继续，节点只拿不到对应工具，`graph` 工具不受影响。

### 节点上下文

节点执行时，执行器按以下顺序把材料拼成用户输入文本，并在 `max_context_tokens` 上限内裁剪（`crates/khala/src/graph/input.rs`）：

1. 目标、验收标准、节点 id 与 `title`、`payload`（最高优先级）；
2. 自身条目：节点 `context` 列出的上下文条目文本；
3. 直接上游结果：指向本节点的 `needs` 边的上游节点结果（只取状态为 `done` 且结果非空的上游）；
4. 显式引用结果：指向本节点的 `joins` 边的上游节点结果（同样只取 `done` 且结果非空的上游）。

要点：

- 继承只取直接上游（`needs`），不做全祖先闭包；要引用更远的节点，用 `joins` 边显式引用。`joins` 只并入输入、不阻塞调度。因为只取已完成的上游，`joins` 的上游如果在节点开始执行时还没 `done`，这次输入里就不会出现它。
- `add_context` 会自动把条目挂到 `owner` 节点的 `context`；`add_node` 的 `context` 可以引用已有条目 id；同文 `add_context` 复用已有条目时也会把已有条目挂到新的 `owner` 节点。
- token 估算：`UTF-8 字节数 / 4` 向上取整。`ExecutorConfig` 的默认 `max_context_tokens` 是 `32000`（当前 daemon 没有配置项覆盖它）。超限时按上面优先级保留前面段落，在段落边界处截断当前段落（按字符边界），丢弃后续低优先级段落。
- 每个节点的对话上下文写在 `<graphs_dir>/<图 id>/nodes/<节点 id>.jsonl`。每次尝试开始前会删掉并重建该文件：先写按角色与可用工具生成的系统提示（角色职责、工具清单、规则），再写上面的用户输入，然后才是模型与工具消息。
- 节点系统提示由执行器按角色与工具自动生成，不使用 `[agent].system_prompt`；`[agent].temperature` 也不作用于节点。

### 重试与失败恢复

- 自动重试：`[agent].retries` 控制节点失败后的重试次数（默认 3，总尝试次数 `retries + 1`）。一次尝试失败包括模型构造失败（例如缺密钥、模型名缺失）、推理报错、推理未正常结束（非 `Answer`）等；重试会重建节点上下文文件并累计用量，不等待间隔（`backoff_secs` 在 khala 中不生效）。仍失败时节点状态落为 `failed`，`note` 记录最后一次失败原因；其他独立节点继续执行，依赖该节点的下游不会解锁。
- `retry`：只接受 `interrupted` → `pending`，由 planner 或外部 system 发起，清掉备注，随后 `run`/`step` 会再次调度它。典型场景是启动恢复把上次崩溃时的 `running` 节点标成 `interrupted` 后选择重跑。
- `revise`：给节点追加一个替代节点，由 planner 或外部 system 发起。旧节点改为 `superseded` 并记备注；下游 `needs` 边与下游节点的 `needs` 字段改指替代节点；替代节点必须是 `pending` 的干净新节点。旧节点可以是 `pending`、`done`、`failed`、`cancelled`、`interrupted`（不能是 `running` 或 `superseded`）。失败节点的恢复用 `revise`；替代节点完成后，下游会继续。`joins` 边不重连，旧节点的上游依赖与上下文也不会自动继承，需要时在 `replacement` 里显式写 `needs` 与 `context`。
- `supersede`：只把节点标为 `superseded` 并记备注，不创建替代节点；不能用于 `running` 或已 `superseded` 的节点，且节点不能有下游 `needs` 边（否则返回 `invalid`，提示改用 `revise`）。适合丢弃不再需要的叶子节点（例如跳过 `goal` 节点）。
- `cancel`：把 `pending`、`running` 或 `interrupted` 节点标为 `cancelled`，节点绑定的智能体或 system 可做。外部 `cancel` 在飞节点时，节点的模型推理不会被立刻中止；任务结束后写回遇到状态已是 `cancelled`，执行器跳过写回并追加一条 `op = "skip"` 的日志（`rev` 仍会推进）。要立刻停止整张图的在飞推理，用 `graphs close`/`graphs delete`（会话关闭时会取消在飞节点并把运行中节点标 `cancelled`）。

## 7. 存储与启动恢复

### 存储布局

```text
<graphs_dir>/<图 id>/graph.toml             图文档，TOML，图的唯一状态
<graphs_dir>/<图 id>/nodes/<节点 id>.jsonl  节点对话上下文，JSONL，每行一条消息
<graphs_dir>/<图 id>/log.jsonl              写日志派生镜像，JSONL，每行一条与 graph.toml 的 log 对应
```

缺省 `graphs_dir` 是 `~/.agents/graphs`。图文档用 TOML，节点上下文与日志用 JSONL；都可以直接阅读与 diff。`graph.toml` 是唯一真源；`log.jsonl` 是由 `graph.log` 派生的镜像，启动/加载时若缺失、内容不一致或损坏会按 `graph.toml` 重写。

图 id 与节点 id 用作路径：只允许 ASCII 字母、数字、`.`、`_`、`-`，且不能是 `.` 或 `..`；图 id 与节点 id 都最长 64 个字符。节点 id 会拼成 `nodes/<节点 id>.jsonl`，非法 id 会被拒绝。

### 单图上限与其他上限

| 常量 | 值 | 说明 |
| --- | --- | --- |
| `MAX_NODES` | `256` | 单图节点数上限（含已取代的历史节点）；`add_node` 与 `revise` 在写前由图核心统一检查（外部写与执行器内部写都受限）。 |
| `MAX_CONTEXTS` | `512` | 单图上下文条目数上限；新建条目超限拒绝，同文去重复用条目不新增、不触发上限。 |
| `MAX_LOG` | `2048` | 单图日志滚动窗口大小（`graph.log` 与 `log.jsonl` 的保留条数）；超过时丢弃最旧条目（保留其余条目的 `seq`/`rev` 原值，`seq`/`rev` 继续递增），不会因日志长度拒绝写。 |
| `MAX_ID_LEN` | `64` | 图 id 与节点 id 最大字符数。 |
| `daemon.max_graphs` | 默认 `16` | 注册表内图数量上限；只限制新建，启动时磁盘上已有的图全部读回。 |

这些单图上限目前是代码常量，不能通过配置修改。

### 落盘

- 每次状态变更后落盘：先原子写派生的 `log.jsonl`，再原子写 `graph.toml`；两者都用带 pid 与序号的唯一临时文件加改名替换（`Graph::save` 与 `storage::save_graph`）。
- `graph.toml` 是唯一真源；`log.jsonl` 只在保存时派生写入，加载/启动扫描发现缺失、不一致或损坏时按 `graph.log` 重写。
- 保存失败会回滚内存图并返回错误（`io`/`toml`），避免内存领先磁盘；`log.jsonl` 写失败不会改 `graph.toml`，`graph.toml` 写失败时镜像可能暂时领先，下次加载/启动会修正。临时文件失败时会清理。
- 节点上下文文件由 `Context<FileStore>` 写入，文件名来自节点 id；每次节点尝试前重建。

### 启动恢复与重启后的处理

`khala serve` 启动时扫描 `graphs_dir`：

- 只扫描直接子目录；目录名先按图 id 规则校验，非法目录名打印警告后跳过。
- 没有 `graph.toml` 的目录跳过；`graph.toml` 读不出来或校验失败的图打印 `跳过损坏的图 <名字>：...` 后跳过；文件里的 `id` 与目录名不一致的图也跳过并警告。校验包括 `rev == seq`、日志条目 `seq`/`rev` 严格递增且最后一条与图版本一致等。
- `log.jsonl` 缺失、内容与 `graph.toml` 不一致或损坏时，按 `graph.log` 重写镜像。
- 正常读回的图，把上次退出时仍为 `running` 的节点标为 `interrupted`，备注 `上次退出时运行被打断`；每个被改写的节点让 `rev` 与 `seq` 各加一，并追加一条 `op = "interrupt"`、角色 `system` 的日志，然后保存恢复后的图。
- 所有读回的图都会注册会话任务并出现在 `graphs list` 中；初始不自动运行，`paused` 与 `auto` 都是 false。

重启后处理 `interrupted` 节点的方式：

1. **重跑**：外部 system 或 planner 调 `graph retry`（把节点放回 `pending`），再 `run` 或 `step`。节点原来的 `needs` 与下游依赖都保持，调度会重新检查依赖。
2. **取代**：调 `graph revise` 用新节点替换它（旧节点标 `superseded`，下游 `needs` 改指替代节点），再 `run` 或 `step`。
3. **放弃**：调 `graph supersede`（不能有下游 `needs`）或 `graph cancel`（`interrupted` 允许取消），节点不再参与调度。

如果节点是正常结束后留在磁盘上的 `done`，重启后保持 `done`；`graphs close` 只移出注册表，磁盘图会在下次启动重新加载；`graphs delete` 会删除目录，重启不再出现。

## 8. 完整示例流程

下面的序列可以直接用任何会调用 MCP 工具的客户端照做（工具名 `graphs` / `graph`，参数是工具参数的 JSON）。示例假设你已经配置好模型与密钥并启动了 `khala serve`；如果只验证接口、不想调用真实模型，可以只做到读操作与 `accept`/`finish`，不要对需要执行的节点调用 `run`/`step`。

### 准备

```sh
# 1) 配置：复制示例并填好 provider.model、api_key_env 与对应环境变量
cp docs/examples/khala.toml ~/.config/iris/khala.toml
# 编辑 ~/.config/iris/khala.toml，例如设置 provider.model 与 api_key_env
# export DEEPSEEK_API_KEY=...

# 2) 启动守护进程（示例用独立配置文件，避免与 irish 的 khala 条目互相影响）
khala --config ~/.config/iris/khala.toml serve
```

### 调用序列

**1. 创建图**

工具 `graphs`，参数：

```json
{"op": "create", "args": {"id": "plan-demo", "goal": "为 the-iris 写出 khala 用户指南", "criteria": "文档覆盖配置、MCP 接口与示例流程"}}
```

预期返回：

```json
{"id": "plan-demo", "rev": 2}
```

此时图里已经有 `planner` 智能体与 `goal` 节点（`goal` 绑定 `planner`，状态 `pending`）。

**2. 查看图与前沿**

工具 `graph`，参数：

```json
{"op": "get", "args": {"graph": "plan-demo"}}
```

返回完整图 JSON（`rev` 为 2，节点数组里能看到 `goal`）。再查前沿：

```json
{"op": "ready", "args": {"graph": "plan-demo"}}
```

预期返回：

```json
{"graph": "plan-demo", "ready": ["goal"], "running": [], "in_flight": 0, "paused": false, "auto": false}
```

**3. 加 worker 智能体与节点**

外部 MCP 调用等价 `system`，可以加智能体。工具 `graph`：

```json
{"op": "add_agent", "args": {"graph": "plan-demo", "rev": 2, "id": "worker", "role": "worker", "model": "", "tools": []}}
```

预期返回 `{"rev": 3}`。继续加两个 worker 节点（`needs` 先不写，下一步用 `link` 连边）：

```json
{"op": "add_node", "args": {"graph": "plan-demo", "rev": 3, "id": "research", "title": "收集 khala 行为", "agent": "worker", "payload": "阅读 crates/core/src/config.rs 与 crates/khala/src/daemon/，列出配置项、MCP 操作与错误码"}}
```

返回 `{"rev": 4}`。

```json
{"op": "add_node", "args": {"graph": "plan-demo", "rev": 4, "id": "draft", "title": "起草用户指南", "agent": "worker", "payload": "根据 research 的结果写 docs/guide/khala.md"}}
```

返回 `{"rev": 5}`。

**4. 连边**

```json
{"op": "link", "args": {"graph": "plan-demo", "rev": 5, "from": "goal", "to": "research", "kind": "needs"}}
```

返回 `{"rev": 6}`。

```json
{"op": "link", "args": {"graph": "plan-demo", "rev": 6, "from": "research", "to": "draft", "kind": "needs"}}
```

返回 `{"rev": 7}`。

```json
{"op": "link", "args": {"graph": "plan-demo", "rev": 7, "from": "goal", "to": "draft", "kind": "joins"}}
```

返回 `{"rev": 8}`。`goal` 到 `draft` 的 `joins` 不阻塞 `draft`，但 `draft` 的输入会显式引用 `goal` 的结果。

**5. 加节点上下文**

```json
{"op": "add_context", "args": {"graph": "plan-demo", "rev": 8, "id": "spec", "owner": "draft", "kind": "spec", "text": "交付物是 docs/guide/khala.md；所有操作名、错误码与默认值必须与当前代码一致。"}}
```

预期返回 `{"rev": 9, "id": "spec"}`，并且 `spec` 自动加入 `draft` 的 `context`。

**6. 推进节点**

用 `step` 逐轮推进（每轮最多启动 `max_parallel_nodes` 个节点，不连锁）：

```json
{"op": "step", "args": {"graph": "plan-demo"}}
```

第一轮启动并完成 `goal`（planner 节点），预期返回类似：

```json
{"graph": "plan-demo", "started": ["goal"], "done": ["goal"], "failed": [], "cancelled": [], "usage": {"input_tokens": 120, "output_tokens": 80, "total_tokens": 200}, "rev": 11}
```

`usage` 的字段取决于模型是否上报（未上报的字段不出现，全部未上报时为 `{}`）；`rev` 从 9 变成 11，是因为启动时 `claim`（+1）和结束 `submit`（+1）。

上面的预期返回按 `goal` 只返回文本结果的情况写；如果 planner 模型用 `graph` 工具自己加了节点，图里的节点数、后续 `ready` 与 `rev` 会按实际写入变化，按每次返回的最新 `rev` 继续即可。

查 `ready` 看到 `research` 就绪，再 `step` 完成 `research`（`rev` 到 13）；再 `ready` 看到 `draft` 就绪，再 `step` 完成 `draft`（`rev` 到 15）。三轮之后：

```json
{"op": "stats", "args": {"graph": "plan-demo"}}
```

预期 `status` 为 `open`、`nodes.done` 为 3、`agents` 为 2、`contexts` 为 1、`in_flight` 为 0、`paused` 和 `auto` 为 false，`limits` 显示已用与上限。`ready` 返回 `ready: []`、`running: []`。

也可以第 6 步改用一次 `run`：

```json
{"op": "run", "args": {"graph": "plan-demo"}}
```

立即返回 `{"graph": "plan-demo", "running": true}`，然后轮询 `stats` 或 `ready`，直到 `auto: false` 且 `in_flight: 0`；`goal`、`research`、`draft` 会按依赖自动依次执行（没有新前沿且无在飞时自动停下，之后再加节点需要再次 `run` 或 `step`）。

**7. 通过验收并结束**

记一条经验（可选，v1 不把经验作为结束门槛）：

```json
{"op": "lesson", "args": {"graph": "plan-demo", "rev": 15, "text": "先按代码核对接口，再写示例流程。"}}
```

返回 `{"rev": 16}`。通过验收：

```json
{"op": "accept", "args": {"graph": "plan-demo", "rev": 16}}
```

返回 `{"rev": 17}`；`criteria.passed` 变为 true，`criteria.by` 记录 `"system"`（外部 MCP 发起）。结束图：

```json
{"op": "finish", "args": {"graph": "plan-demo", "rev": 17}}
```

返回 `{"rev": 18}`，`status` 变为 `finished`，日志最后一条 `finish` 的 `detail` 是「验收通过后结束」。之后再写返回 `already_finished`，读操作仍可用。

**system 越过验收**：如果验收尚未通过（没调 `accept`），外部 MCP（system）直接调 `finish` 也能成功，日志最后一条 `finish` 的 `detail` 是「system 越过验收」，`criteria.passed` 保持 false。planner 或 deliverer 节点调用 `finish` 且验收未通过会得到 `not_accepted`。无论谁调 `finish`，图里还有 `running` 节点都会得到 `not_quiescent`（`pending` 等状态不阻止结束）。验收已通过且图未结束时再次 `accept` 返回 `already_accepted`；图结束后写操作先返回 `already_finished`。

**8. 关闭与删除**

工具 `graphs`：

```json
{"op": "close", "args": {"id": "plan-demo"}}
```

返回 `{"id": "plan-demo", "closed": true}`。图从注册表移除，`graph` 操作得到 `graph_not_found`，磁盘文件保留，重启后会重新加载。要永久删除：

```json
{"op": "delete", "args": {"id": "plan-demo"}}
```

返回 `{"id": "plan-demo", "deleted": true}`，图目录被删除。

### 用真实模型跑一张计划图

以下步骤描述真实模型跑图的方式；本文档与自动化测试不发起真实模型请求。

1. 配置好 `[provider]`（或给智能体写 `provider/model`）和对应密钥环境变量；启动 `khala serve`。
2. 外部客户端创建图并添加 worker 智能体：

```json
{"op": "create", "args": {"id": "plan-real", "goal": "调研并修复某个问题", "criteria": "方案与改动通过检查"}}
```

```json
{"op": "add_agent", "args": {"graph": "plan-real", "rev": 2, "id": "worker", "role": "worker"}}
```

（`worker` 的 `model` 留空就用默认 `[provider].model`；也可以写 `fast/...` 选命名提供方，或在 `tools` 里列出允许的外部工具。）

3. 启动推进：`graph run`，或 `graph step` 先只跑 `goal` 节点。`graphs create` 预置的 `goal` 节点绑定 `planner`，它的输入就是目标文本；planner 节点始终带有进程内的角色 `graph` 工具，不需要额外白名单。
4. planner 模型在运行中可以调用 `graph` 工具把计划写成节点，例如用 `add_node` 添加绑定 `worker` 的节点、用 `link` 连接 `needs`/`joins`、用 `lesson` 记经验；节点工具的写操作可以省略 `rev`，它会自己取当前版本。planner 还可以用 `add_context` 给计划节点留条目，并调用 `accept` 把验收置为通过（不要求静止）；但节点执行期间自身是 `running`，此时调用 `finish` 会得到 `not_quiescent`，所以结束图通常由外部 system 在所有节点完成后调用。
5. 若用 `step`，planner 节点结束后再调 `step` 或 `run` 执行新加的计划节点；若用 `run`，自动推进会在有在飞节点时继续发现新前沿，直到没有前沿且无在飞节点才停下。用 `ready`、`stats`、`tree` 观察进度与节点关系。
6. 所有节点完成后，由外部 system 走 `accept` → `finish`（节点自身执行期间调 `finish` 会因自身 `running` 返回 `not_quiescent`）；外部 system 也可以在验收未通过时直接 `finish`（日志记「system 越过验收」）。

## 9. 故障排查

### 启动与套接字

- **`已有 khala 正在监听 <路径>，请先停掉它或换一个套接字路径`**：同一路径已有活着的 `khala serve`。停掉旧进程，或改 `[daemon].socket_path`（并用同一配置启动 `mcp`）。
- **`<路径> 已存在且不是套接字文件，拒绝覆盖`**：路径上是一个普通文件或目录，`serve` 不会删除它。换路径或手动处理该文件。
- **上次崩溃留下的套接字文件**：`khala serve` 会发现它是套接字且连接被拒绝（或已消失），自动删掉后重新绑定，不需要手工清理。
- **套接字权限**：绑定后权限设为 `0600`，只有当前用户能连接。可用 `ls -l <socket>` 确认是 `srw-------`。其他用户连接失败属于预期；若父目录权限不足，`serve` 会报绑定失败。
- **`khala mcp` 非零退出并提示 `连不上 khala（...）: ...。请先运行 khala serve。`**：先启动 `khala serve`；再确认 `serve` 与 `mcp` 使用的 `socket_path` 一致（检查两边的 `--config`、`XDG_CONFIG_HOME`、`~/.config/iris/config.toml` 与 `IRIS_DAEMON__SOCKET_PATH`）。
- **`serve` 卡在启动、不打印「正在监听」**：先看 stderr 的 MCP 警告。指向 `khala` 自身的 `[[mcp.servers]]` 条目会被自动跳过（打印「跳过 khala 自身条目」警告），不会再因此卡住。若其它外部 MCP 服务器的 `command` 挂起不握手，启动仍会被阻塞；修正或移除对应条目后重启。
- **退出与套接字清理**：`khala serve` 收到 Ctrl-C 或 SIGTERM 会停止接受新连接、关闭所有图会话（在飞节点取消并落盘）、删除套接字文件后退出。强杀（SIGKILL）时套接字文件由下次 `bind_unix` 自动清理，在飞节点下次启动标 `interrupted`。

### 配置与模型

- **`配置不合法: ...` 或 `读配置失败: ...`**：配置文件 TOML 语法错、字段类型不符或文件不可读；修复文件后重启。若文件只是首次生成后未编辑，可以先备份再删掉让程序重新生成默认配置。
- **首次生成的配置里没有模型名**：编辑 `[provider].model`（或给智能体写模型引用）。`irish` 会在启动时直接报「配置里没有模型名」；`khala serve` 仍能启动，但节点执行时构造模型失败，节点会重试后标 `failed`，`note` 里包含失败原因。
- **缺少密钥**：设置所选提供方 `api_key_env` 指定的环境变量（默认 `OPENAI_API_KEY`）。节点执行时缺少密钥会变成节点失败原因；`irish` 启动时就报缺少密钥。
- **`provider/model` 解析失败**：确认提供方表名写在 `[providers.<name>]`，引用写成 `<name>/<模型>`；未知提供方的错误会列出可用名字。
- **环境变量覆盖不生效**：确认前缀是 `IRIS_`、层级用双下划线 `__`、名称为大写；环境变量优先于文件，但不会写回首次生成的文件。启动 `mcp` 的进程也要有相同的套接字相关环境变量。

### MCP 与工具

- **irish 警告 `MCP khala 连不上` 或 `取工具失败`**：irish 只警告不退出。检查 `khala serve` 是否已启动、`command` 是否在 `PATH`（否则写绝对路径）、`args` 里的 `--config` 是否指向 `serve` 用的配置文件、套接字路径是否一致。启动成功时 irish 会打印 `MCP khala：接入 2 个工具`。
- **`khala serve` 警告 `MCP <name> 连不上` / `取工具失败`**：外部 MCP 服务器配置有误（命令不存在、HTTP URL 缺失、请求头不合法等）。守护进程继续启动，只是对应外部工具不提供给节点；修正配置后重启 `serve`。
- **工具名对不上**：外部服务器设了 `prefix_tools = true` 时，工具名带 `<服务器名>__` 前缀，`Agent.tools` 必须写全名；进程内保留名 `graph`、`shell` 不会被外部同名工具顶掉。
- **irish 没有把 `graphs`/`graph` 交给模型**：确认 irish 配置里 `[[mcp.servers]]` 的 `name = "khala"`、`command`、`args` 正确，且 `khala serve` 先启动；看 irish stderr 的接入行或警告。若 `prefix_tools = true`，模型看到的是 `khala__graphs` 与 `khala__graph`。
- **工具调用返回 `error` JSON 而不是协议异常**：这是预期设计。读 `error` 错误码与 `message`；`rev_conflict` 带当前 `rev`，据此重试。

### 图与节点

- **`rev_conflict`**：写操作带的 `rev` 过期。重新 `get`/`stats` 取当前 `rev` 再写；节点执行或恢复日志都会推进 `rev`。节点 `graph` 工具的写操作可以省略 `rev` 自动取当前版本。
- **`busy` / `paused`**：`run` 与 `step` 不能重叠；`step` 遇到图在 `run` 先 `pause`（或等自动推进停下），`step` 遇到暂停先 `run` 恢复。
- **`graph_not_found`**：图 id 写错，或图已 `close`/`delete`，或启动时因目录名非法/图文件损坏/文件内 id 与目录名不一致被跳过（看 `serve` 的 stderr 警告）。
- **`graph_exists` 但 `graphs list` 里没有**：可能是之前 `close` 留下的磁盘目录；用 `graphs delete` 删掉或换 id。
- **节点没有执行 / `step` 返回空数组**：看 `ready` 是否为空。`pending` 且 `needs` 全部 `done` 才进入前沿；`failed`、`cancelled`、`superseded`、`interrupted` 都不在前沿。失败节点用 `revise`，中断节点用 `retry` 或 `revise`。`run` 在没有前沿且无在飞时会自动停下，之后新增节点需要再次 `run` 或 `step`。
- **`failed` 节点用 `retry` 报 `invalid_transition`**：`retry` 只接受 `interrupted`；失败节点请用 `revise` 追加替代节点。
- **`limit_exceeded`**：图数量达到 `max_graphs`（`close`/`delete` 释放名额或调大配置）；或单图节点达到 256、上下文条目达到 512。单图上限当前是代码常量，满了需要清理/新建图。日志是滚动窗口，不会因日志长度返回该错误。
- **节点上下文被截断**：每个节点输入固定上限 32000 token（按字节/4 估算），目标与指令、自身条目、直接上游、显式引用按优先级保留，后面的段落可能被丢弃。缩短 `payload`、上游结果或只引用必要条目。
- **启动时跳过损坏的图**：`serve` 的 stderr 会打印 `khala：跳过损坏的图 <名字>：...` 或 `跳过图目录 ...` / `跳过非法图目录 ...`。修复或移走对应目录后重启。

## 10. 已知边界与待办

- 订阅/推送未实现：进度靠 `get`、`stats`、`ready`、`log` 轮询。
- khala 自身只支持 Unix 域套接字与 stdio 代理，没有 HTTP 传输。
- 结束门槛只检查没有 `running` 节点与验收状态（或 system 越过）；`pending` 节点不阻止 `finish`，也不要求交付物与经验。
- 节点在自身执行期间调用 `finish` 会因自身处于 `running` 而得到 `not_quiescent`；节点侧实际可用的是 `accept`，结束图目前主要由外部 system 在节点执行完后调用。
- `Graph::is_quiescent` 只判断 `running`；`finish` 后仍可能留有 `pending` 节点（例如 `goal` 未 supersede），对已结束图调用 `run`/`step` 不会启动节点（执行器只在图状态为 `open` 时取前沿），但不要依赖这种状态做推进。
- 单图上限 `MAX_NODES = 256`、`MAX_CONTEXTS = 512`、`MAX_LOG = 2048`（滚动窗口）与节点上下文 token 上限 `32000` 当前都是代码常量，没有配置字段。
- `provider.timeout_secs`、`provider.context_window`（除 irish 窗口显示外）、`[agent].system_prompt`、`[agent].temperature`、`[agent].backoff_secs` 在 khala 节点路径上未完全接入，详见「配置」的说明。
- 智能体创建后不能修改 `role`/`model`/`tools`，也没有删除智能体的操作；需要调整时新增智能体，并用 `revise` 给节点换绑替代节点。
- `graphs list` 的 summary 里 `running` 表示自动推进是否开启；`graph ready` 里同一含义叫 `auto`，`running` 是运行中节点 id 数组，两者命名不一致，按字段说明读取。
- 共用配置中的 `khala` 自条目靠启发式识别并跳过（`command` 文件名为 `khala`/`khala.exe`，或 `args` 同时含 `khala` 与 `mcp`）；如果用包装脚本以其它命令名启动 `khala mcp`，`serve` 无法识别仍可能卡启动，此时请拆分配置文件。`khala serve` 启动时同步连接所有其它 `[[mcp.servers]]`，尚无连接超时与重连。
