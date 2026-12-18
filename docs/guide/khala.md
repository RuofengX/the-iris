# khala 用户指南

khala 是 the-iris 项目里的可查询推理图库：一张图包含目标、验收标准、智能体、节点、边、上下文条目与写日志；一个 `khala serve` 进程里同时跑多张图，图之间不共享可变状态。

节点的推理不在这里做：每次节点尝试是 khala 作为 A2A 客户端向 `infer` 发起的一次任务，模型、工具与上下文都由 `infer` 侧的智能体配置决定。khala 不调用模型、不持有模型密钥。khala 对外的三套 MCP 端点是：

| 端点 | 作用 | 谁能用 |
| --- | --- | --- |
| 读端点 | 查询图、节点、经验与方法、回放记录 | 给只读客户端 |
| 写端点 | 图编辑、运行控制、经验与方法写入、回放导出 | 秘密图 id + 写凭据（配置 `IRIS_KHALA__WRITE_TOKEN_FILE` 时） |
| 节点作用域端点 | 每次节点尝试一个，只注册 `submit`/`fail`/`cancel` | 本次尝试的凭据（token） |

写端点的边界：配置了 `IRIS_KHALA__WRITE_TOKEN_FILE` 时，写端点要求 `Authorization: Bearer <写凭据>`，读端点没有写工具也没有写凭据，所以只读端点不能写、改或完成图；读端点列出的图 id 也不再是写凭据。**没配置写凭据时**（向前兼容的旧行为）写端点不鉴权并在启动时打印警告，此时能访问端点就等于能写图，生产部署应配置写凭据。细则见「写凭据、图 id 与读即写边界」。

工作区是一个 Cargo 工作区，分六个 crate：`core`（公用抽象与模型构造）、`infer`（A2A 推理服务）、`irish`（brush 交互 shell）、`khala`（本指南）、`skill`（技能库 MCP 服务）、`boxes`（rootless Podman 沙盒 MCP 服务）。六个 crate 都依赖 `core`（公用抽象、配置加载与安全文件操作）；`irish` 与 `khala` 互不依赖。

本文按当前代码整理，覆盖构建运行、配置、MCP 工具、节点 A2A、存储恢复与示例。配置写环境变量，见 [`docs/design/config.md`](../design/config.md)。

## 1. 一个二进制，一个子命令

| 子命令 | 作用 |
| --- | --- |
| `khala serve` | 守护进程。绑定读端点与写端点两个 Unix 域套接字，持有图注册表与三套 SQLite 存储。 |

只有一个 `serve` 子命令（旧的 `mcp` / `node-mcp` 桥接子命令已移除）；三套 MCP 端点都在同一个进程里：

| 端点 | 位置 |
| --- | --- |
| 读/写控制端点 | 各 UDS 上提供 Streamable HTTP MCP（路径 `/mcp`）；写端点是读端点文件名加 `.write`。 |
| 节点作用域端点 | 每次尝试的随机 UDS 上提供 Streamable HTTP MCP（路径 `/mcp`）；套接字路径就是本次尝试的凭据，由 khala 放进 A2A metadata 交给 infer。 |

- `khala` 只读一组环境变量（`IRIS_KHALA__*`）；`--config` 已取消。
- 读端点默认用 `IRIS_KHALA__SOCKET`（默认 `~/.agents/khala.sock`），写端点是它的文件名加 `.write` 后缀。
- 套接字权限固定 `0660`（组继承共享目录 setgid），只可用 `SOCKET_DIR` 换目录；`serve` 会创建父目录并清理上次崩溃留下的旧套接字。
- 日志、警告与错误都写到标准错误。

### 结构

```text
读端点客户端 --Streamable HTTP over UDS--> khala serve（读端点，/mcp）
写端点客户端 --Streamable HTTP over UDS--> khala serve（写端点，/mcp）
infer        --Streamable HTTP over UDS--> 每尝试节点端点（/mcp，路径即凭据）

khala serve
  |- App：khala 自己的配置（环境变量）、三套 SQLite 存储、图注册表、A2A 派发器、尝试注册表
  |- 每张图一个会话任务：消息通道串行处理读写与节点结果，独立调度与落盘
     |- 执行器：算前沿、给每次尝试登记节点作用域、调 A2A、把结果写回图
     \-- 节点输入材料：目标/验收/节点指令、自身条目、直接上游结果、显式引用结果（不截断）
```

## 2. 构建与运行

项目要求进入 nix devShell 构建（容器里没有 `cc`）：

```sh
nix develop
cargo build
```

```sh
# 启动守护进程（前台运行；日志写到 stderr）
cargo run --bin khala -- serve

# 用环境变量给配置
IRIS_KHALA__SOCKET=/run/iris/sockets/khala.sock cargo run --bin khala -- serve
```

`khala serve` 启动成功后会在 stderr 打印 `khala 正在监听 <读路径>（读）与 <写路径>（写）`。

`khala serve` 收到 Ctrl-C 或 SIGTERM 时，会停止接受新连接、先把在飞节点写回 `cancelled`（备注「图已关闭，在飞节点取消」）、再 best-effort 发 `CancelTask` 并结束节点任务（不等远端回应）、删除两个套接字文件后退出。因此远端不回应 `CancelTask` 时进程也能及时退出。被强杀（SIGKILL）时来不及清理，下次启动会自动清掉自己的遗留套接字；残留的 `running` 节点在启动扫描时标为 `interrupted`。

### 配置

khala 只从环境变量读配置（前缀 `IRIS_KHALA__`，层级用 `__` 连接；列表/映射用
JSON 文本）。没有配置文件，没有 `--config`，也不读内核命令行。完整契约见
[`docs/design/config.md`](../design/config.md)。

写端点是 `IRIS_KHALA__SOCKET` 加 `.write`；节点作用域套接字的目录见下表，权限与属组固定（不在配置里）。改配置后重启进程即可（irisOS 里就是改 systemd 单元再重启）。

`IRIS_KHALA__` 下的键（默认值见代码）：

| 环境变量 | 说明 |
| --- | --- |
| `IRIS_KHALA__SOCKET` | 控制端点（读）套接字路径，`~` 展开成家目录；写端点是它加 `.write`。 |
| `IRIS_KHALA__DB_DIR` | 三个独立 SQLite 库所在目录：`graphs.db`、`experiences.db`、`methods.db`。 |
| `IRIS_KHALA__WRITE_TOKEN_FILE` | 可选：写凭据文件路径（普通文件，仅属主可读 0600 或 0400，`~` 展开）。配置后写端点要求 `Authorization: Bearer <写凭据>`；token 不进环境变量、日志或镜像，配置了但读不到/为空/权限过宽会让 `khala serve` 启动失败；留空保持旧行为并在 stderr 打印警告。 |
| `IRIS_KHALA__HTTP__LISTEN` | 可选：对外 HTTP（回环 TCP）读端点监听地址（如 `127.0.0.1:4721`）；空不开。供 `iris-app` 经 WSL2 本机端口转发直连。 |
| `IRIS_KHALA__HTTP__WRITE_LISTEN` | 可选：对外 HTTP（回环 TCP）写端点监听地址（如 `127.0.0.1:4722`）；空不开。 |
| `IRIS_KHALA__HTTP__READ_TOKEN_FILE` | 可选：读端点 Bearer 凭据文件（0600/0400 普通文件）；开了 `HTTP__LISTEN` 时必须配置。 |
| `IRIS_KHALA__SOCKET_DIR` | 可选；非空时替换控制端点套接字目录，文件名仍取 `SOCKET` 的文件名。 |
| `IRIS_KHALA__NODE_SOCKET_DIR` | 节点作用域套接字目录；留空用 `<db_dir>/node-sockets`。 |
| `IRIS_KHALA__RETRIES` | 节点失败后的重试次数，默认 `0`（不自动重试），总尝试次数为 `retries + 1`。每次尝试是新的 A2A 任务。 |
| `IRIS_KHALA__A2A__SOCKET` | infer 的 Unix 套接字路径（只走 UDS，默认 `/run/iris/sockets/infer.sock`）；卡片 base 固定 `http://localhost`。 |

`[provider]` 与 `[providers.<name>]` 属于 `infer`（`IRIS_INFER__PROVIDER__*` /
`IRIS_INFER__PROVIDERS__<NAME>__*`），khala 不读模型密钥，也不读这两组变量。

跨 UID 接入（例如系统服务 `iris-infer` 要连节点端点）时，把套接字放到共享目录即可，例如

```sh
IRIS_KHALA__SOCKET_DIR=/run/iris/sockets
IRIS_KHALA__NODE_SOCKET_DIR=/run/iris/sockets/khala-nodes
```

控制端点套接字固定 `0660`，节点套接字固定 `0660`、目录固定 `2710`（组内可穿过但不可列目录），属组继承共享目录的 setgid 组；没有 mode/group 配置项。节点套接字目录只在本次新建时建目录并设权限（在目录 FD 上做 `fchmod`/`fchown`）；目录已存在时只校验权限与属组，不符直接报错，不会去改已有共享目录。

注意 Unix 套接字路径总长要小于约 108 字节（节点套接字的文件名是 32 个十六进制字符的
随机 token 加 `.sock`），目录不要太深。

### A2A 配置（`IRIS_KHALA__A2A__*`）

khala 作为 A2A 客户端只通过本机 UDS 连 infer：

| 字段 | 默认值 | 说明 |
| --- | --- | --- |
| `socket` | `/run/iris/sockets/infer.sock` | infer 的 Unix 套接字路径。 |

不再有 `card_url` / `bearer_token_*` 配置：infer 只监听本机 UDS、不做鉴权。

### 环境变量覆盖

前缀 `IRIS_`，层级用 `__`，环境变量优先级最高，未知变量被忽略。示例：

```sh
IRIS_KHALA__SOCKET=khala.sock
IRIS_KHALA__RETRIES=1
IRIS_KHALA__DB_DIR=/var/lib/iris-khala
IRIS_KHALA__SOCKET_DIR=/run/iris/sockets
IRIS_KHALA__NODE_SOCKET_DIR=/run/iris/sockets/khala-nodes
IRIS_KHALA__WRITE_TOKEN_FILE=/run/iris/secrets/khala-write-token
IRIS_KHALA__A2A__SOCKET=/run/iris/sockets/infer.sock
```

- 嵌套键用 `__` 连接：`IRIS_KHALA__A2A__SOCKET` 就是 `a2a.socket`。
- 前缀固定是 `IRIS_<CRATE>__`：`IRIS_INFER__*` 属于 `infer`，`IRIS_KHALA__*` 属于 `khala`，`IRIS_IRISH__*` 属于 `irish`。
- 本机 A2A 只走 `IRIS_KHALA__A2A__SOCKET` 的 UDS；infer 不做鉴权。
- 数组/映射类配置写成一个环境变量里的 JSON 文本。
- 客户端与 `khala serve` 要看到一致的套接字路径：改了 `IRIS_KHALA__SOCKET` 或 `SOCKET_DIR`，连接方也要有同一个配置。

### 当前实现范围

写配置时不要按未实现的能力理解：

- khala 只读自己的 `IRIS_KHALA__*`（含 `A2A__*`）；`IRIS_INFER__*` 属于 `infer`，`IRIS_IRISH__*` 属于 `irish`。
- MCP 不写在 `IRIS_INFER__AGENTS` 里（智能体配置没有 `mcp` 字段）：infer 是纯推理
  服务，工具由调用者在 A2A 请求 metadata 的 `iris.mcp` 里按请求提供。

## 4. 把 khala 的端点交给 infer

khala 不是 irish 的默认工具，也不由 irish 启动。infer 是纯推理服务：智能体配置
没有 `mcp` 字段，也不在启动时连任何 MCP；工具由调用者在 A2A 请求 metadata 的
`iris.mcp`（`McpConfig` JSON 数组）里按请求提供。要让模型能看到图，在请求
metadata 里带上类似：

```json
"iris.mcp": [
  {"name": "khala", "url": "http://localhost/mcp", "socket": "/run/iris/sockets/khala.sock", "prefix_tools": true},
  {"name": "khala-write", "url": "http://localhost/mcp", "socket": "/run/iris/sockets/khala.sock.write", "prefix_tools": true, "authorization": "Bearer <写凭据>"}
]
```

要点：

- infer 不设 MCP 白名单或入口形状限制，但只接受 HTTP MCP：调用者按请求提供
  `{"name":"khala","url":"http://localhost/mcp","socket":"<khala.sock>"}` 即可；
  也可用 `IRIS_INFER__DEFAULT_MCP` 让所有智能体默认加载它。
- `khala serve` 要先启动；连不上 khala 套接字时该请求的推理会报错。
- `prefix_tools = true` 时模型看到的工具名带 `<服务器名>__` 前缀（例如 `khala__list_graphs`、`khala-write__create_graph`）；写端点工具和读端点工具同名不同端点，用两个名字区分较清楚。
- `khala-write` 配置了写凭据时，请求 metadata 的 `iris.mcp` 要带 `authorization`（就是 `McpConfig` 的 `Authorization` 头值，例如 `Bearer <写凭据>`）；`IRIS_INFER__DEFAULT_MCP` 与卡片 `mcp` 会烤进镜像与 drop-in，渲染器拒绝字面凭据，所以写凭据只能按请求提供或由调用方另管。
- 没配置写凭据时写端点不鉴权；此时读端点会列出图 id，**不要把读端点给不该改图的模型或人**（见「写凭据、图 id 与读即写边界」）。
- 节点作用域端点由 khala 按每次节点尝试生成，通过 A2A 请求 metadata 的 `iris.mcp` 以 HTTP MCP 形状（`url: http://localhost/mcp` + `socket: <随机路径>`）交给 infer；infer 不检查路径目录或额外限制。

## 5. MCP 接口参考

### 通用约定

- 工具参数是 JSON 对象；参数结构用 `additionalProperties: false`，未知字段直接报参数错误。
- 成功时工具结果是一段格式化 JSON 文本；失败时是工具结果里的错误（`CallToolResult::error`），文本是 JSON：

```json
{"error": "错误码", "message": "给人读的说明"}
```

版本冲突时额外带当前版本：

```json
{"error": "rev_conflict", "message": "版本冲突：期望 rev 0，实际 rev 2", "rev": 2}
```

失败不会抛 JSON-RPC 协议错误。

### 写凭据、图 id 与读即写边界

- 写端点套接字（`<读路径>.write`）与读端点套接字权限相同（`0660`），但配置 `IRIS_KHALA__WRITE_TOKEN_FILE` 后，写端点的每个 HTTP 请求都要带 `Authorization: Bearer <写凭据>`（缺失或不对返回 401，进不了 MCP 会话），校验用常量时间比较。
- 写凭据从文件读取：必须是普通文件（拒绝符号链接）、仅属主可读（0600 或 0400）、非空且不含空白/控制字符。配置了但读不到/为空/权限过宽时 `khala serve` 启动失败，不会「看起来配了但没生效」。token 不写进环境变量值、日志或镜像。
- **没配置写凭据时**（留空）：为了与现有单用户 appliance 向前兼容，写端点仍正常启动、不鉴权，但启动时在 stderr 打印警告。此时退出「读即写」：拿到读端点列出的图 id 就能在写端点编辑图，生产部署必须配置写凭据。
- 配置写凭据后，读端点与读端点列出的图 id 都不足以写图：读端点只注册查询工具，写端点要求 Bearer 写凭据；只读端点永远不能写、改或完成图。
- 图 id 仍由 `create_graph` 用操作系统随机数生成（16 字节、32 位十六进制），不可枚举；不能由调用方指定。
- 节点尝试的 A2A 请求不携带图 id：A2A `contextId` 是每次尝试随机生成并持久化在节点状态里的会话 id（`attempt_session`），消息与请求 metadata 只带节点、尝试、智能体与角色。
- 读端点的 `get_method` 对 `source_runs` 里的图 id 做了遮蔽（保留前 4 位前缀 + SHA-256 前 8 位），可以对照但不能当写凭据使用；库里的原值不变。
- 写工具（`write_experience`、`verify_experience`、`create_method`）的描述里写明：**不要把图 id 写进经验文本、证据、验证说明或方法的可读字段**；读端点会原样返回这些文本。`create_method` 的 `source_runs` 只记来源运行（读时遮蔽）。
- 回放记录里的图 id 也按同一规则遮蔽（`mask_graph_id`），并且不包含 `attempt_session`、节点作用域 token、MCP 端点或 A2A metadata。
- `list_graphs` / `get_graph` 的工具描述说明图 id 与写凭据的边界，接入模型的提示里能直接看到。

### 读端点工具

| 工具 | 参数 | 返回 |
| --- | --- | --- |
| `list_graphs` | 无 | `{"graphs": [summary, ...]}`，按图 id 字典序。summary 字段：`id`、`goal`、`status`、`rev`、`seq`、`criteria_passed`、`nodes`（各状态计数）、`contexts`、`paused`、`running`（自动推进是否开启）、`in_flight`、`last_error`。 |
| `get_graph` | `graph` | 完整图 JSON：`id`、`goal`、`status`、`rev`、`seq`、`attempt_seq`、`criteria`、`agents`、`nodes`、`edges`、`contexts`、`method_id`、`method_version`、`log`。 |
| `graph_tree` | `graph` | `{"graph", "nodes": [{id, title, agent, status, needs, joins, context}], "edges": [{from, to, kind}], "order": [...]}`；`order` 是稳定的拓扑序。 |
| `get_node` | `graph`、`node` | 单个节点 JSON。 |
| `graph_context` | `graph`，可选 `node`、`entry` | `{"graph", "node", "entry", "entries": [...]}`；两者都不给返回全部条目。 |
| `graph_ready` | `graph` | `{"graph", "rev", "ready", "running", "in_flight", "paused", "auto", "last_error"}`。`ready` 是 `pending` 且 `needs` 全部 `done` 的节点 id（图已结束时为空）；`running` 是状态为 `running` 的节点 id；`auto` 才是自动推进（`run` 处于开启时 `list_graphs` summary 里叫 `running`）。 |
| `graph_log` | `graph`，可选 `since` | `{"graph", "seq", "rev", "log"}`；只返回 `seq` 大于 `since` 的条目。 |
| `graph_stats` | `graph` | `{"graph", "status", "rev", "seq", "nodes": {total,pending,running,done,failed,cancelled,superseded,interrupted}, "agents", "contexts", "criteria", "usage", "in_flight", "paused", "auto", "last_error"}`。 |
| `get_replay` | `graph` | 最近一次导出的回放记录 JSON（见「回放记录」）；尚未导出返回 `not_found`，图不存在返回 `graph_not_found`。 |
| `search_experiences` | 可选 `question`、`tags`（数组，必须全部包含）、`scope`（`os`/`runtime`/`tool`/`version`/`note`）、`limit`（不传不截断，`0` 返回空） | `{"experiences": [...]}`；`question` 做全文检索（中文按 bigram 展开）。顺序是先按 `scope`/`tags` 过滤，再按相关性、置信度、时效与反驳数评分排序，最后 `limit` 截断；返回的经验各累加一次 `retrieval_count`。 |
| `get_experience` | `id` | 一条经验的全部字段、证据、范围、验证计数与关联。 |
| `related_experiences` | `id` | `{"id", "related": [{relation, experience}, ...]}`；包括出边与入边。 |
| `list_methods` | 可选 `status`、`tag` | `{"methods": [summary, ...]}`；summary 含 `id`、`name`、`intent`、`version`、`status`、`tags`、`signature`、`nodes`、`edges`、`uses`、`success_rate`（不含 `source_runs`）。 |
| `get_method` | `id` | 方法图：元属性、统计、签名、节点契约与边；`source_runs` 里的图 id 已遮蔽（保留 4 位前缀 + SHA-256 前 8 位），不能当写凭据。 |
| `search_methods` | 可选 `query`、`tag`、`op`、`status` | `{"methods": [summary, ...]}`；`query` 不分大小写匹配名称/意图/标签/节点契约的 `does`，`op` 匹配节点的 `op`。摘要同样不含 `source_runs`，所以读端点输出里不会出现原始图 id。 |

### 写端点工具

写操作都要求 `rev`（非负整数，取上一次写操作返回的 rev 或用 `get_graph` 查询）；成功返回 `{"graph": "<图 id>", "rev": 新版本}`，`write_entry` 额外返回 `"id"`（条目 id，同文去重时是已有条目 id）。外部 MCP 客户端等同 `system` 角色，可以执行下列全部写操作。

| 工具 | 参数 | 作用与限制 |
| --- | --- | --- |
| `create_graph` | `goal` 必填；`criteria`、`card_url`、`method_id`、`method_version` 可选 | 生成随机秘密图 id，并创建默认 `planner` 智能体与 `goal` 节点（`goal` 绑定 `planner`、`pending`、`payload` 是目标文本）。返回 `{"graph", "rev", "method_id", "method_version"}`；不指定模板时初始 `rev` 为 2。`card_url` 留空用默认卡片地址 `http://localhost`。指定 `method_id` 时同时按方法模板展开节点、智能体与边（见「方法模板展开」），方法必须存在、版本一致、状态不是 `retired`/`superseded`；版本不匹配、已退役或上下文条目缺失会返回错误且不创建图。 |
| `expand_method` | `graph`、`rev`、`method_id` 必填；`method_version` 可选 | 把方法模板幂等地展开到已有运行图：新增智能体、节点与 `joins` 边，`needs` 边由节点依赖生成；节点契约拼进 `payload`。已有且契约一致的节点跳过，同 id 不同内容返回 `duplicate_node`。成功返回 `{"graph", "rev", "method_id", "method_version", "added", "skipped"}`；重复展开不推进 `rev`。 |
| `delete_graph` | `graph` | 停掉该图会话并删除 SQLite 里的图数据。返回 `{"graph", "deleted": true}`。 |
| `add_agent` | `graph`、`rev`、`id`、`role` 必填；`card_url` 可选 | `role` 取 `planner`、`scout`、`worker`、`deliverer`；`system` 被拒。`id` 重复返回 `duplicate_agent`。`card_url` 是 A2A 卡片地址，空串用默认地址。 |
| `add_node` | `graph`、`rev`、`id`、`agent` 必填；`title`、`payload`、`needs`、`context` 可选 | 新节点必须是干净初始状态（`pending`、无 result/note/用量/尝试）；`agent`、`needs`、`context` 引用必须存在。`needs` 会同时添加 `needs` 边。 |
| `link_nodes` | `graph`、`rev`、`from`、`to` 必填；`kind` 可选（默认 `needs`） | 两种边都检查无环；同一对 `from`/`to` 已有边返回 `duplicate_edge`；`needs` 边会把 `from` 加进下游节点的 `needs`。 |
| `write_entry` | `graph`、`rev`、`id`、`owner`、`text` 必填；`kind` 可选 | 条目不可变，按文本 SHA-256 去重；已有同 `sha` 条目时复用已有 id 并把它加入 `owner` 节点的 `context`（不新建条目）；否则用给定 `id` 新建并挂到 `owner`。`owner` 必须是已有节点。 |
| `claim_node` | `graph`、`rev`、`node` | `pending`/`interrupted` → `running`，清空备注。非 system 要求 `needs` 全部 `done`（否则 `not_ready`）；system 可以越级领取。 |
| `submit_node` | `graph`、`rev`、`node`、`result` 必填；`usage` 可选 | `running` → `done`，写入结果与用量。 |
| `fail_node` | `graph`、`rev`、`node` 必填；`note`、`usage` 可选 | `running` → `failed`，写入备注与用量。 |
| `cancel_node` | `graph`、`rev`、`node` 必填；`note`、`usage` 可选 | `pending`/`running`/`interrupted` → `cancelled`；若节点正在跑 A2A 任务，同时请求取消远端任务。 |
| `retry_node` | `graph`、`rev`、`node` | 只接受 `interrupted` → `pending`（清空备注）；`failed` 节点不能 `retry`，用 `revise_node`。 |
| `supersede_node` | `graph`、`rev`、`node` 必填；`note` 可选 | 标记 `superseded` 并保留节点与备注；不能用于 `running` 或已 `superseded` 的节点，且节点不能有下游 `needs` 边（否则提示用 `revise_node`）。 |
| `revise_node` | `graph`、`rev`、`node`、`replacement` 必填 | `replacement` 是完整的新节点对象 `{id, agent, title?, payload?, needs?, context?}`；旧节点标 `superseded`（备注「被 <新 id> 取代」），下游指向旧节点的 `needs` 边与 `needs` 字段改指替代节点；`joins` 边不重连，旧节点的上游与上下文不自动继承。旧节点不能是 `running` 或 `superseded`。 |
| `accept_graph` | `graph`、`rev` | 标记验收通过，`criteria.by` 记录发起者。已通过时返回 `already_accepted`。 |
| `finish_graph` | `graph`、`rev` | 要求图静止（无 `running` 节点，否则 `not_quiescent`）；验收未通过时只有 system 能越过并在日志记「system 越过验收」。成功把图状态置 `finished` 并停止自动推进；之后写入返回 `already_finished`，读操作仍可用。 |
| `run_graph` | `graph` | 立刻返回 `{"graph", "running": true}`，开始自动推进：清掉暂停、打开自动调度，启动前沿上所有可启动节点。没有前沿且在飞为 0 时自动停下；之后新增节点需再次 `run_graph`/`step_graph`。`step` 正在进行时返回 `busy`；图已结束（`finished`）直接返回 `already_finished`，不会把 `auto` 卡在 true。 |
| `pause_graph` | `graph` | 立刻返回 `{"graph", "paused": true}`。只停调度，在飞节点自然结束。暂停后 `step_graph` 返回 `paused`；`run_graph` 恢复调度。 |
| `step_graph` | `graph` | 跑一轮前沿并等到在飞节点为 0，返回 `{"graph", "started", "done", "failed", "cancelled", "usage", "rev"}`。这一轮新解锁的节点不连锁执行，留给下一次 `step`/`run`。图正在 `run` 或已有 `step` 在进行返回 `busy`；图已暂停返回 `paused`。 |
| `write_experience` | `question`、`answer` 必填；`evidence`、`scope`、`tags`、`confidence`、`ttl_days`、`author`、`links` 可选 | 写入结构化经验。无 `evidence` 时自动降级为 `rumor`；同一 `question` 与 `scope` 已存在时更新它而不重复插入；返回完整经验。不要把秘密图 id 写进这些文本字段：经验会被读端点原样列出。 |
| `verify_experience` | `id`、`verdict` 必填（`corroborate` 或 `refute`）；`note` 可选 | 追加一条验证（只追加不删除）：`corroborate` 增加佐证并记录验证时间；`refute` 增加反驳并把状态置 `disputed`。`note` 里不要写秘密图 id（会被读端点原样列出）。 |
| `create_method` | `name` 必填；`id`、`intent`、`version`、`criteria`、`tags`、`scope`、`preconditions`、`resolve_when`、`tools`、`env`、`source_runs` 可选 | 创建可复用的方法图模板（状态 `draft`，生成内容签名）。`id` 可省略自动生成。不要把秘密图 id 写进 `name`/`intent`/`criteria` 等可读字段；`source_runs` 只记来源运行，读端点 `get_method` 会对它遮蔽。 |
| `export_replay` | `graph` | 把当前运行图导出为回放记录 JSON 并存进 `graphs.db` 的 `replays` 表（每图保留最近一次）；不推进图 `rev`。读端点用 `get_replay` 获取同一份记录（见「回放记录」）。 |
| `add_method_node` | `method`、`id` 必填；`title`、`role`、`agent`、`does`、`returns`、`check`、`op`、`resolve_when`、`needs`、`context` 可选 | 给方法图加一个带契约的节点；`needs` 必须是已有方法节点，不能重复或成环。`role` 默认 `worker`。 |
| `link_method_nodes` | `method`、`from`、`to` 必填；`kind` 可选（默认 `needs`） | 给方法图的两个节点连边；不能成环或重边。 |
| `update_method_status` | `method`、`status` 必填 | 方法状态取 `draft`、`active`、`retired`、`superseded`。 |

### 方法模板展开

`create_graph` 指定 `method_id`/`method_version` 与 `expand_method` 共用同一套展开规则：

- 节点：方法节点的 `id`、`title`、`needs`、`context` 落到运行图节点；`does`/`returns`/`check`/`op`/`resolve_when` 按标签拼进节点 `payload`（运行图节点没有独立契约字段）。
- 智能体：方法节点 `role` 决定运行图智能体角色；`agent` 为空时用角色名作智能体 id，像卡片路径/URL（`/` 开头或含 `://`）时作为 `card_url`、角色名仍作 id，其余作为智能体 id。已有智能体 id 的角色或卡片引用冲突返回 `invalid`。
- 依赖：方法图的 `needs` 边由 `AddNode` 的 `needs` 生成，`joins` 边用 `Link` 追加。展开前重新校验方法图：节点重名、边端点或 `needs` 缺失返回 `unknown_node`/`invalid`，成环返回 `cycle`。
- 上下文：方法节点 `context` 引用的条目必须已在运行图里存在（用 `write_entry` 先写），缺失返回 `unknown_entry`；模板不会替运行图伪造条目。
- 版本与状态：方法不存在返回 `not_found`；`method_version` 与当前版本不一致返回 `invalid`；`retired`/`superseded` 返回 `invalid`；`draft` 与 `active` 可以展开。
- 幂等/已存在：`expand_method` 对已有且契约一致的节点跳过；同 id 但内容不同返回 `duplicate_node`；已存在的边按同类型跳过，类型不同返回 `duplicate_edge`。整批展开是一次批量写，失败时图完全不变。

### 回放记录

`export_replay` 返回并保存的 JSON 形如：`format`（固定 `khala.replay.v1`）、`graph`（遮蔽后的图 id）、`goal`、`status`、`rev`、`seq`、`attempt_seq`、`criteria`、`method_id`、`method_version`、`agents`、`nodes`、`edges`、`contexts`、`attempts`、`usage`（累加用量摘要）、`log`、`paused`、`auto`、`in_flight`、`last_error`。节点显式列出业务字段与 `attempt` 序号，不包含 `attempt_session`；不包含节点作用域 token、MCP 端点或 A2A 请求 metadata。读端点 `get_replay` 只读回最近一次导出的记录；删除图同时删除回放记录。

节点执行本身也会写图：启动节点时 `claim_node`（`+1`）与 `begin_attempt`（`+1`），结束时写回结果（`+1`）。所以推进节点时 `rev` 会变化，客户端不要在 `run`/`step` 前后假设 `rev` 不变。

### 节点作用域端点

每次节点尝试会在节点作用域端点注册三个工具，凭据（token）绑定到本次 `(图, 节点, 尝试)`：

| 工具 | 参数 | 作用 |
| --- | --- | --- |
| `submit` | `result` 必填；`usage` 可选 | 提交本次尝试的结果，节点转 `done`。 |
| `fail` | `note`、`usage` 可选 | 把本次尝试标为 `failed`。 |
| `cancel` | `note`、`usage` 可选 | 取消本次尝试，并请求取消远端 A2A 任务。 |

- 参数里没有图、节点或尝试字段，也不会生效：服务端从连接上的 token 解析作用域（参数里硬塞 `graph`/`node`/`attempt` 会被忽略）。
- 返回 `{"node", "attempt", "status", "rev"}`；`usage` 会像 A2A 用量一样写回节点。
- 写入携带 `expected_attempt`，图会话串行提交时原子校验；尝试结束后 token 撤销、监听器关闭并删掉套接字文件，旧 token 再调用返回 `attempt_invalid`。
- 状态迁移由图本身决定：`submit`/`fail` 只接受 `running`，`cancel` 接受 `pending`/`running`/`interrupted`；状态不允许时返回 `invalid_transition`（但若本次尝试已经结束、token 已撤销，则先得到 `attempt_invalid`）。两种错误都不改变图（含 `rev`）。

### 版本冲突 rev 与日志

- 图有乐观并发版本 `rev` 与日志序号 `seq`，每次成功写入都让两者各加一，并追加一条日志（`op` 是操作名，`role` 是发起者角色，`detail` 是细节）。
- 写操作先比较 `rev`：不一致直接返回 `rev_conflict`，错误 JSON 带当前 `rev`；冲突时图完全不被修改（例如 `revise_node` 冲突不会留下替代节点，旧节点也不会被标 `superseded`）。
- 顺序：`rev` 检查在「图已结束」检查之前；陈旧 `rev` 对已结束图的写入先得到 `rev_conflict`。
- 除客户端写操作外，节点运行（`claim`、`begin_attempt`、结果写回）、启动恢复（`interrupt`）、跳过写回（`skip`）也会推进 `rev`。
- 日志只追加，不滚动丢弃：`log` 保留全部写入历史。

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
| `duplicate_edge` | 同一对 `from`/`to` 已有边。 |
| `cycle` | 加边或修订重连会成环。 |
| `invalid_transition` | 节点当前状态不允许该操作（如对非 `running` 节点 `submit_node`、对非 `interrupted` 节点 `retry_node`）。 |
| `attempt_invalid` | 节点作用域凭据失效，或尝试序号已过期。 |
| `denied` | 角色或绑定不允许该操作。 |
| `not_quiescent` | `finish_graph` 时仍有 `running` 节点。 |
| `not_accepted` | 非 system 角色在验收未通过时 `finish_graph`。 |
| `not_ready` | 非 system 领取节点时，`needs` 上游尚未全部 `done`。 |
| `already_accepted` | `accept_graph` 时验收已经通过。 |
| `bad_hash` | 条目 `sha` 与文本不符（通常来自损坏的图数据）。 |
| `invalid` | 其他内容不合法（新节点不干净、重复 needs/context、`supersede_node` 有下游 needs、替代节点依赖旧节点、智能体用 system 角色、方法版本不匹配、方法已退役/被取代、方法智能体角色冲突等）。 |
| `store` | SQLite 读写失败。 |
| `graph_not_found` | 图 id 不存在，或已被删除。 |
| `not_found` | 经验或方法 id 不存在。 |
| `unknown_tool` | 工具名不在该端点的工具表里。 |
| `bad_args` | 缺少必需字段、字段类型不对、未知角色/边类型、非法 `usage`/`since` 等。 |
| `busy` | 图正忙：`run_graph` 时已有 `step` 在进行；`step_graph` 时图正在 `run` 或已有 `step` 在进行。 |
| `paused` | 图已暂停时调用 `step_graph`。 |
| `graph_closed` | 图会话通道已关闭（关闭/退出过程中的竞态等）。 |

## 6. 节点智能体与 A2A

### 角色

图内智能体（`Agent`）只有 `id`、`role`、`card_url` 三个字段：模型与工具策略归 `infer` 的智能体配置，khala 只记录 A2A 卡片地址。角色保留老设计的四个：`planner`、`scout`、`worker`、`deliverer`；`system` 只用于外部写端点与守护进程，**图内智能体不能是 `system`**（`add_agent` 与图校验都拒绝）。

权限规则：

- 外部写端点一律按 `Actor::system()` 写入，能执行全部写操作（包括越级领取、越过验收结束图）。
- 节点作用域写操作以图内智能体的角色与绑定为准，只能 `submit`/`fail`/`cancel` 自己绑定的那个节点；写别的节点或改图结构返回 `denied`。带 `agent` 的发起者永远拿不到 system 权限。
- 读操作对所有角色开放。
- infer 侧的工具面：请求 metadata 带 `iris.mcp` 的任务只拿这些 MCP 的工具
  （节点任务就是 `submit`/`fail`/`cancel`），不继承智能体基础工具；把节点任务
  当父任务的子任务只能拿父任务有的工具。

### 节点执行流程

1. 会话按前沿调度：`pending` 且 `needs` 全部 `done` 的节点（按声明顺序），前沿上的节点同时启动。
2. 启动节点：先写 `claim`（`pending`/`interrupted` → `running`），再为本次尝试写 `begin_attempt`（递增的尝试序号 + 随机会话 id），并在节点作用域目录里起一个只属于本次尝试的 MCP 端点（`<node_socket_dir>/<token>.sock`）。
3. 组装节点输入材料（见下），以 A2A `SendMessage`（流式或非流式）发给 `Agent.card_url` 对应的卡片；卡片地址留空时用默认 `http://localhost`；A2A 只走 `IRIS_KHALA__A2A__SOCKET` 的 UDS，不做鉴权。
4. 请求 metadata 带 `khala.node_id`、`khala.attempt`、`khala.agent_id`、`khala.role`（非敏感谱系），以及 `khala.node_mcp`、`khala.graph_token` 与服务端据此生成的 `iris.mcp`（一个名为 `khala-node` 的 HTTP MCP 服务：`url` 为 `http://localhost/mcp`，`socket` 为本次尝试的随机 UDS 路径）。消息 metadata 只放非敏感谱系，凭据不进消息与 `Task.history`。A2A `contextId` 用本次尝试的随机 `attempt_session`，不含图 id。
5. 结果写回有三条路径：模型经任务 MCP 调用 `submit`/`fail`/`cancel`；或 A2A 任务终态映射为 `done`/`failed`/`cancelled` 由执行器写回（带 `expected_attempt`）。写回遇到 `invalid_transition` 或 `attempt_mismatch`（外部已取消/取代，或节点已进入下一次尝试）时按幂等跳过，并追加一条 `op = "skip"` 的日志。
6. 用量：`infer` 在终态 status update 与答案 artifact 的 metadata 里写 `iris.usage`（rig `Usage` 的 JSON），普通任务快照不带该键；khala 从这些事件、Task 快照与 artifact 的 metadata 读回填进节点 `usage`。缺键或解析失败当作未上报（空用量），不把成功调用变失败。
7. 取消：外部 `cancel_node`、节点作用域 `cancel` 或关闭图时，执行器向远端发 `CancelTask`，不设等待上限；远端确认 `canceled` 才把节点标 `cancelled`，取消没能确认（远端不回应、报错或返回别的状态）时节点标 `failed` 并在 `note` 里写明任务可能还在远端跑。期间远端已经交出结果的仍算 `done`（`Done` 优先于取消）。关闭图时先把在飞节点写回 `cancelled`（备注「图已关闭，在飞节点取消」），再 best-effort 发 `CancelTask` 并结束节点任务，不等远端回应，所以进程收到 SIGTERM 不会被卡住。

不设步数、深度、上下文窗口、token 预算、并发上限或单任务超时。

### 节点输入材料

执行器按以下顺序拼成一段文本，**不截断**（`crates/khala/src/graph/input.rs`）：

1. 目标、验收标准、节点 id 与标题、指令（`payload`）；
2. 自身条目：节点 `context` 列出的条目文本；
3. 直接上游结果：指向本节点的 `needs` 边的上游节点结果（只取状态为 `done` 且结果非空的上游）；
4. 显式引用结果：指向本节点的 `joins` 边的上游节点结果（同样只取 `done` 且结果非空）。

继承只取直接上游，不做全祖先闭包；要引用更远的节点用 `joins` 边。`joins` 只并入输入、不阻塞调度，且上游在节点开始执行时还没 `done` 的话这次输入里不会出现它。

### 重试与失败恢复

- 自动重试：`IRIS_KHALA__RETRIES` 控制节点**执行失败**后的重试次数（默认 `0`，即不自动重试；只有显式配置时才重试，总尝试次数 `retries + 1`）。一次执行失败包括 A2A 任务返回失败终态、连接/协议错误等；每次尝试重新登记作用域（新 token、新 socket、新尝试序号），不等待间隔。准备阶段失败（登记尝试、创建节点作用域类）**不重试**，也不被后续失败的说明掩盖。仍失败时节点状态落为 `failed`，`note` 记录最后一次失败原因；其他独立节点继续执行，依赖它的下游不会解锁。
- `retry_node`（`interrupted` → `pending`）用于启动恢复后重跑被打断的节点。
- `revise_node` 用于失败节点恢复：追加替代节点并把下游 `needs` 改指替代节点；旧节点可以是 `pending`、`done`、`failed`、`cancelled`、`interrupted`（不能是 `running` 或 `superseded`）。
- `supersede_node` 只标记、不建替代节点；不能用于 `running` 或已 `superseded` 的节点，且不能有下游 `needs` 边。

## 7. 存储与启动恢复

### 存储布局

```text
<db_dir>/graphs.db        运行图：graphs、agents、nodes、edges、entries、graph_log 表
<db_dir>/experiences.db   结构化经验：experiences、experience_verifications、experience_links、FTS5 索引
<db_dir>/methods.db       方法图模板：methods、method_nodes、method_edges 与统计等表
```

缺省 `db_dir` 是 `~/.agents/khala`。三个模块各用自己的 SQLite 库（`rusqlite` / `tokio_rusqlite`），不混库混表；数据库是唯一真源，不再有 TOML 图文档与节点 JSONL 文件。图文档整份保存时在一个事务里替换该图的全部行。

节点作用域套接字放在 `node_socket_dir`（默认 `<db_dir>/node-sockets`），每个活动尝试一个 `<token>.sock`，尝试结束即删除；启动时只清理「连不上且属主是当前进程」的遗留 `*.sock`，别的服务的套接字与普通文件不动。

### 没有人为上限

khala 不设规模或并发上限：图数量、节点数、上下文条目数、日志条数与在飞节点数都不截断、不拒绝写，也没有并发信号量与任务超时。跑飞时按范式（图的拆分、`infer` 侧的模型与工具策略）调整，不靠 khala 拦。

### 启动恢复与重启后的处理

`khala serve` 启动时从 `graphs.db` 读回所有图：

- 每张图先 `validate`；校验失败（如 `rev != seq`、日志序号不连续、引用缺失、成环）的图打印 `khala：跳过损坏的图 <id>：...` 后跳过。
- 上次退出时仍为 `running` 的节点标为 `interrupted`，备注「上次退出时运行被打断」，并追加一条 `op = "interrupt"` 的角色 `system` 日志。
- 恢复后的图注册会话任务并出现在 `list_graphs` 里；初始不自动运行，`paused` 与 `auto` 都是 false。
- 节点作用域目录里的遗留 `*.sock`（连不上且属主是自己）被清掉。
- 尝试序号（`attempt_seq`）持久化在 SQLite 里，重启后从已有最大值继续，不重计。

重启后处理 `interrupted` 节点的三种方式：

1. **重跑**：`retry_node` 放回 `pending`，再 `run_graph` 或 `step_graph`。
2. **取代**：`revise_node` 用新节点替换它。
3. **放弃**：`supersede_node`（不能有下游 `needs`）或 `cancel_node`。

`delete_graph` 会停掉会话并删除该图在 SQLite 里的数据，重启后不再出现。`finished` 的图仍保留数据与读操作，只是不接受写入。

## 8. 完整示例流程

下面的序列可以用任何会调用 MCP 工具的客户端照做。示例假设你已经配好 `IRIS_KHALA__A2A__*` 与 infer 的智能体、密钥，并启动了 `khala serve`；如果只验证接口、不想真的调模型，可以只做到读操作与 `accept_graph`/`finish_graph`，不要对需要执行的节点调用 `run_graph`/`step_graph`。本文档与自动化测试不发起真实模型请求。

### 准备

```sh
# 1) 配置：用环境变量给出 infer 的本机 UDS
export IRIS_KHALA__A2A__SOCKET=/run/iris/sockets/infer.sock

# 2) 启动守护进程
khala serve
```

### 调用序列

**1. 创建图**（写端点 `khala-write` 的工具 `create_graph`）：

```json
{"goal": "为 the-iris 写出 khala 用户指南", "criteria": "文档覆盖配置、MCP 端点和示例流程"}
```

预期返回（`graph` 是随机秘密 id，下文用 `<id>` 代指）：

```json
{"graph": "<id>", "rev": 2, "method_id": "", "method_version": ""}
```

此时图里已有 `planner` 智能体与 `goal` 节点（`goal` 绑定 `planner`，`pending`）。

**2. 查看图与前沿**：

```json
{"graph": "<id>"}
```

调用 `get_graph` 返回完整图 JSON（`rev` 为 2）。调 `graph_ready`：

```json
{"graph": "<id>", "rev": 2, "ready": ["goal"], "running": [], "in_flight": 0, "paused": false, "auto": false, "last_error": null}
```

**3. 加 worker 智能体与节点**：

```json
{"graph": "<id>", "rev": 2, "id": "worker", "role": "worker", "card_url": ""}
```

`add_agent` 返回 `{"graph": "<id>", "rev": 3}`。接着 `add_node`：

```json
{"graph": "<id>", "rev": 3, "id": "research", "title": "收集 khala 行为", "agent": "worker", "payload": "阅读 crates/khala/src/daemon/，列出配置项、MCP 工具与错误码"}
```

返回 `{"rev": 4}`；再加一个 `draft` 节点返回 `{"rev": 5}`。

**4. 连边**：

```json
{"graph": "<id>", "rev": 5, "from": "goal", "to": "research", "kind": "needs"}
```

`link_nodes` 依次返回 `rev` 6（`goal` → `research`，needs）、7（`research` → `draft`，needs）、8（`goal` → `draft`，joins）。`joins` 不阻塞 `draft`，但 `draft` 的输入会显式引用 `goal` 的结果。

**5. 加条目**：

```json
{"graph": "<id>", "rev": 8, "id": "spec", "owner": "draft", "kind": "spec", "text": "交付物是 docs/guide/khala.md；操作名、错误码与默认值必须与当前代码一致。"}
```

`write_entry` 返回 `{"graph": "<id>", "rev": 9, "id": "spec"}`，`spec` 自动加入 `draft` 的 `context`。

**6. 推进节点**：

```json
{"graph": "<id>"}
```

`step_graph` 跑一轮前沿并等到在飞为 0 再返回，例如：

```json
{"graph": "<id>", "started": ["goal"], "done": ["goal"], "failed": [], "cancelled": [], "usage": {"input_tokens": 120, "output_tokens": 80, "total_tokens": 200}, "rev": 12}
```

`rev` 从 9 变成 12，是因为启动节点时 `claim`（+1）、开始尝试 `begin_attempt`（+1）与结果写回（+1）。如果模型自己通过节点作用域工具调了 `submit`，那次写入也会推进 `rev`，随后执行器的写回会被当作重复而跳过并追加一条 `op = "skip"` 的日志，`rev` 会再多加 1。如果 planner 模型在自己这一轮里通过 khala 的写端点加了节点，图里的节点数、后续 `ready` 与 `rev` 会按实际写入变化，按每次返回的最新 `rev` 继续即可。`usage` 的字段取决于模型是否上报（全部未上报时为 `{}`）。

再查 `graph_ready` 看到 `research` 就绪，再 `step_graph` 完成 `research`（`rev` 到 15）；再 `ready` 看到 `draft` 就绪，再 `step_graph` 完成 `draft`（`rev` 到 18）。之后：

```json
{"graph": "<id>"}
```

`graph_stats` 预期 `status` 为 `open`、`nodes.done` 为 3、`agents` 为 2、`contexts` 为 1、`in_flight` 为 0、`paused` 与 `auto` 为 false。

也可以改用一次 `run_graph`：立即返回 `{"graph": "<id>", "running": true}`，然后轮询 `graph_stats` 或 `graph_ready`，直到 `auto: false` 且 `in_flight: 0`。

**7. 通过验收并结束**：

```json
{"graph": "<id>", "rev": 18}
```

`accept_graph` 返回 `{"graph": "<id>", "rev": 19}`，`criteria.passed` 变为 true。再 `finish_graph`：

```json
{"graph": "<id>", "rev": 19}
```

返回 `{"graph": "<id>", "rev": 20}`，`status` 变为 `finished`，日志最后一条 `finish` 的 `detail` 是「验收通过后结束」。之后写入返回 `already_finished`，`run_graph` 也返回 `already_finished`（`auto` 保持 false），读操作仍可用。图里还有 `running` 节点时 `finish_graph` 返回 `not_quiescent`；验收未通过时也可以直接 `finish_graph`（写端点就是 system），日志记「system 越过验收」，`criteria.passed` 保持 false。

**8. 删除图**：

```json
{"graph": "<id>"}
```

`delete_graph` 返回 `{"graph": "<id>", "deleted": true}`，SQLite 里该图的数据被删掉，重启也不再出现。

### 用真实模型跑一张计划图

以下步骤描述真实模型跑图的方式（本节不发起真实模型请求）：

1. 配置好 `IRIS_KHALA__A2A__SOCKET`（infer 的本机 UDS）与 infer 的 `IRIS_INFER__AGENTS`；启动 `infer serve` 与 `khala serve`。
2. 写端点 `create_graph` 建图；返回的 `<id>` 只交给需要编辑图的客户端。
3. 启动推进：`run_graph`，或 `step_graph` 先只跑 `goal` 节点。`goal` 绑定 `planner`，输入就是目标文本；planner 的模型与可用工具由 `infer` 侧该智能体的配置决定。
4. 节点尝试期间，infer 会按任务 metadata 连接本次尝试的随机 UDS HTTP MCP，把 `submit`/`fail`/`cancel` 三个工具给模型。模型提交后节点转 `done`，下游才会解锁。planner 也可以通过写端点的 MCP 工具（如果请求 metadata 的 `iris.mcp` 或 `IRIS_INFER__DEFAULT_MCP` 里配了 `khala-write`）加节点、连边、写条目。
5. 用 `graph_ready`、`graph_stats`、`graph_tree`、`graph_log` 观察进度与节点关系。
6. 所有节点完成后由外部写端点走 `accept_graph` → `finish_graph`。

## 9. 故障排查

### 启动与套接字

- **`已有服务正在监听 <路径>，请先停掉它或换一个套接字路径`**：同一路径已有活着的 `khala serve`。停掉旧进程，或改 `IRIS_KHALA__SOCKET`（并给 `mcp` 同样的环境变量）。
- **`<路径> 已存在且不是套接字文件，拒绝覆盖`**：路径上是一个普通文件或目录，`serve` 不会删除它。换路径或手动处理该文件。
- **上次崩溃留下的套接字文件**：`khala serve` 会发现它是套接字且连接被拒绝（或已消失），自动删掉后重新绑定。
- **套接字权限**：固定 `0660`，组由共享目录 setgid 继承；可用 `ls -l <socket>` 确认。跨 UID 使用见上面的变量表。
- **连不上 khala 套接字**：先启动 `khala serve`；再确认客户端与 `serve` 看到同一个 `IRIS_KHALA__SOCKET` / `IRIS_KHALA__SOCKET_DIR`。
- **节点套接字绑定失败**：`IRIS_KHALA__NODE_SOCKET_DIR` 路径太长（Unix 套接字上限约 108 字节）、目录不可写，或目录已存在但权限/属主不是 `2710`/预期组（报 `已存在且权限 ... 不符；拒绝修改已有目录`）。缩深目录、改这个变量，或把已有目录的权限/属主改成符合（khala 不会改共享目录）；`note` 会写明原因。

### 配置与 A2A

- **`配置不合法: ...`**：环境变量解析失败（布尔/数字格式错，或 JSON 字段不合法）；修复后重启。
- **`khala 配置不合法：...`**：配置解析失败（如 `IRIS_KHALA__RETRIES` 不是数字）。
- **A2A 连接失败**：确认 `IRIS_KHALA__A2A__SOCKET` 指向 infer 的 UDS 且文件存在。
- **获取 AgentCard 失败**：infer 没启动，或 `IRIS_KHALA__A2A__SOCKET` 指向的 UDS 不存在。`khala serve` 自身仍能启动，只是节点尝试会失败（节点标 `failed`，`note` 含原因；显式配了 `IRIS_KHALA__RETRIES` 时会重试）。
- **A2A 任务未完成**：infer 返回了非 `completed` 终态，`note` 里有 state 与说明；远端确认取消时节点标 `cancelled`，取消没能确认时标 `failed` 并在 `note` 写明任务可能还在远端跑。
- **环境变量覆盖不生效**：确认前缀是 `IRIS_KHALA__`、层级用双下划线 `__`、名称为大写。

### MCP 与工具

- **工具调用返回 `error` JSON 而不是协议异常**：这是预期设计。读 `error` 错误码与 `message`；`rev_conflict` 带当前 `rev`，据此重试。
- **`unknown_tool`**：读端点只注册查询工具，写端点只注册写工具；调用错端点会得到这个错误。
- **`attempt_invalid`**：节点尝试已结束或被撤销，旧 token 的调用被拒绝。
- **infer 没挂上 khala 节点工具**：infer 不再有节点白名单限制；检查 A2A 请求 metadata 里的 `iris.mcp` 是否带了 `url` + `socket` 指向本次节点套接字，以及节点套接字文件是否存在；模型没调用 `submit` 时，A2A 任务终态仍会由执行器写回。

### 图与节点

- **`rev_conflict`**：写操作带的 `rev` 过期。重新 `get_graph`/`graph_stats` 取当前 `rev` 再写；节点运行与恢复日志都会推进 `rev`。
- **`busy` / `paused`**：`run_graph` 与 `step_graph` 不能重叠；`step_graph` 遇到图在 `run` 先 `pause_graph`，遇到暂停先 `run_graph`。
- **`graph_not_found`**：图 id 写错，或图已 `delete_graph`，或启动时因校验失败被跳过（看 `serve` 的 stderr 警告）。
- **节点没有执行 / `step_graph` 返回空数组**：看 `graph_ready` 是否为空。`pending` 且 `needs` 全部 `done` 才进入前沿；`failed`、`cancelled`、`superseded`、`interrupted` 都不在前沿。失败节点用 `revise_node`，中断节点用 `retry_node` 或 `revise_node`。
- **`failed` 节点用 `retry_node` 报 `invalid_transition`**：`retry_node` 只接受 `interrupted`；失败节点请用 `revise_node`。
- **启动时跳过损坏的图**：`serve` 的 stderr 会打印 `khala：跳过损坏的图 <id>：...`；修复或清理对应数据后重启。

## 10. 已知边界与待办

- 订阅/推送未实现：进度靠 `get_graph`、`graph_stats`、`graph_ready`、`graph_log` 轮询。
- khala 只在 Unix 域套接字上提供 Streamable HTTP MCP，不监听 TCP。
- 结束门槛只检查没有 `running` 节点与验收状态（写端点是 system，可越过验收但记日志）；`pending` 节点不阻止 `finish_graph`。
- 节点作用域凭据只能写回本节点结果；节点不能改图结构，也不能调用 `claim_node`/`run_graph` 等写端点工具（那是系统侧的操作）。
- 节点输入不截断；上下文窗口由 `infer` 的模型与工具处理，khala 不设 token 预算或单任务超时。
- `IRIS_KHALA__*` 里没有消费者概念的键已删除（旧的 `graphs_dir`、`system_prompt`/`temperature`/`backoff_secs`、顶层 `mcp.servers` 都不在）。
- 智能体创建后不能修改 `role`/`card_url`，也没有删除智能体的工具；需要调整时新增智能体并用 `revise_node` 换绑节点。
- `list_graphs` summary 里的 `running` 表示自动推进是否开启，与 `graph_ready` 的 `auto` 同一含义；两者命名不一致，按字段说明读取。
- 写凭据只从文件读（`IRIS_KHALA__WRITE_TOKEN_FILE`），没有环境变量明文凭据配置；`irisos/render-config.py` 的 `[khala]` 字段表暂未包含 `write_token_file`，irisOS 部署当前需用 systemd drop-in 设置该环境变量或先同步渲染器。
- 回放记录只保留每图最近一次导出；没有历史回放列表或版本查询。
- 节点套接字只在启动时清理遗留文件，且只删连不上、属主是自己的 `*.sock`；崩溃时残留的套接字会在下次启动被删，别的服务的套接字不动。
- AgentCard 按 URL 缓存在内存里，不主动刷新；infer 重启或改卡片需要重启 khala。
- 非流式卡片用轮询 `GetTask`（间隔 100 毫秒）；流式卡片消费事件直到终态。
- 同一控制套接字路径只允许一个 `khala serve`。
