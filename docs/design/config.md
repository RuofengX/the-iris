# 配置：crate 只读环境变量，irisOS 由 irisos.toml 渲染

每个 crate 是一个独立进程，各自读配置；irisOS 用 systemd 把这些进程编排在一起。

## 规则

- **crate 只读环境变量**。不读配置文件（没有 `/etc/iris/*.toml`、`~/.config/iris/*.toml`，
  没有 `--config`，也不自动生成默认配置）；不读内核命令行。
- **irisOS 部署的唯一配置来源是仓库根的 `irisos.toml`**（字段全集见
  `irisos.example.toml`，gitignore）。首次启动 `irisos/provision.sh` 用
  `irisos/render-config.py` 把它渲染成各服务的 systemd drop-in 与 irish 的
  profile 脚本；`/usr/lib/systemd/**` 里单元的 `Environment=` 只是模块默认值。
- **各自读自己的**。每个 crate 自己定义配置结构、自己解析自己的环境变量；
  `core` 不再有共享的「大而全」配置结构。
- **命名**：`IRIS_<CRATE>__<KEY>`。`<KEY>` 是配置键路径的大写，层级用 `__` 连接。
  - 布尔写 `true` / `false`，数字写十进制文本。
  - 列表、映射这类结构化值用一个环境变量装 **JSON 文本**（例如
    `IRIS_INFER__AGENTS='[{"id":"iris",...}]'`）。
  - 没设的变量用代码里的默认值；不认识的变量忽略。
- **密钥不是配置**：provider API key 走 `api_key_file` /
  `IRIS_API_KEY_FILE` / `$CREDENTIALS_DIRECTORY/iris-infer-api-key` /
  `api_key_env`；环境变量里只放名字，不放密钥值。infer 的本机 UDS 入口不做鉴权，
  其它本机客户端不需要 token；可选的对外 HTTP 入口默认关闭，开启时它的 Bearer token
  也只放在 `token_file` 指向的文件里（文件路径进配置，token 本身不进）。khala 的写端点
  凭据同样只给文件路径 `IRIS_KHALA__WRITE_TOKEN_FILE`（文件应为仅属主可读的 0600/0400
  普通文件；token 不进环境变量值、日志或镜像）。
- **套接字权限不配置**：套接字固定 `0660`，属组继承父目录的 setgid 组；
  irish 本机 MCP 的共享专用目录是 `2710`（属主 rwx、属组只能穿过、带 setgid，
  套接字 `0660`），回退专用目录 `0700`、回退套接字 `0600`。不存在 `socket_mode` /
  `socket_group` 之类配置。

## 各进程的环境变量

### infer（`crates/infer`）

infer 默认只提供本机 Unix 域套接字入口（`http://localhost` 卡片路由），不做鉴权；
`IRIS_INFER__HTTP__LISTEN` 非空时额外开一个对外 HTTP 入口（默认关闭），
除 `/healthz` 外所有路由都要求 Bearer token。

模型提供方：

| 变量 | 含义 |
| --- | --- |
| `IRIS_INFER__PROVIDER__MODEL` | 默认 provider 的模型名 |
| `IRIS_INFER__PROVIDER__BASE_URL` | 接口地址（OpenAI 兼容网关填到 `/v1`） |
| `IRIS_INFER__PROVIDER__API_KEY_ENV` | 从哪个环境变量读密钥 |
| `IRIS_INFER__PROVIDER__API_KEY_FILE` | 密钥文件路径或 systemd 凭证名 |
| `IRIS_INFER__PROVIDER__TIMEOUT_SECS` | 单次请求的连接与无响应等待上限，0 表示不限 |

命名 provider：`IRIS_INFER__PROVIDERS__<NAME>__MODEL`（`__BASE_URL`、`__API_KEY_ENV`、
`__API_KEY_FILE`、`__TIMEOUT_SECS` 同理）；模型引用写 `fast/模型名` 时用它。
`<NAME>` 在 `irisos.toml` 的 `[providers.<name>]` 里只允许小写 ASCII 字母、数字、
`_` 和 `-`（且不能含 `__`）。运行期 figment 会把名字转小写，所以模型引用里必须
写小写：`Fast/模型名` 不会命中，要写 `fast/模型名`。命名 provider 不支持 `api_key`
字段（多 provider 多密钥未实现，`irisos/render-config.py` 会直接报错），密钥用
`api_key_file` / `api_key_env`。

服务本身：

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_INFER__SOCKET` | 本机 A2A 入口（Unix 域套接字）；空串回退默认路径（本机入口不可关） | `/run/iris/sockets/infer.sock` |
| `IRIS_INFER__DB` | 会话库（SQLite） | `~/.local/share/iris/infer.db` |
| `IRIS_INFER__CARDS_DB` | 卡片库（SQLite） | `~/.local/share/iris/cards.db` |
| `IRIS_INFER__TASKS_DB` | 任务记录库（SQLite；整条 `Task` 存 JSON，带主体与卡片实例视图列） | 空：取 `cards_db` 同目录的 `tasks.db`（默认即 `~/.local/share/iris/tasks.db`） |
| `IRIS_INFER__AGENTS` | 智能体，JSON 数组（字段见下）；只在卡片库缺该 `id` 时作为种子写入 | `[]` |
| `IRIS_INFER__DEFAULT_MCP` | 所有智能体默认加载的 MCP 服务器（`McpConfig` JSON 数组） | `[]` |
| `IRIS_INFER__HTTP__LISTEN` | 对外 HTTP 监听地址（如 `127.0.0.1:8080`）；空 = 不开对外 HTTP 服务 | 空 |
| `IRIS_INFER__HTTP__TOKEN_FILE` | Bearer token 文件路径（`~` 展开）；`LISTEN` 非空时必须可读且非空，否则启动报错 | 空 |
| `IRIS_INFER__HTTP__PUBLIC_URL` | 写进卡片 `supportedInterfaces` 的外部地址；空则用 `http://<LISTEN>`，两者都空（只有本机 UDS）时用 `http://localhost` | 空 |
| `IRIS_INFER__HTTP__BOXES__SOCKET` | boxes MCP 的 Unix 套接字路径；空时不注入 boxes 工具 | `/run/iris/sockets/boxes.sock` |
| `IRIS_INFER__HTTP__BOXES__TENANT` | boxes 租户 id；空时不注入 boxes 工具 | `iris` |

`agents` 里每个元素（就是 `InferAgent`，与 `/cards` 的载荷同一套字段）：`id`、
`name`、`description`、`version`、`model`、`system_prompt`、`temperature`、
`allow_self`、`default`、`mcp`（这张卡片自带的 `McpConfig` 数组，默认 `[]`；建卡时
连接并列出工具，追加在 `IRIS_INFER__DEFAULT_MCP` 的工具之后；连接或列工具失败使建卡
失败、对外 HTTP `/cards` 返回 400）。`id` 只能是小写字母、数字与连字符，且不能以连字符开头或
结尾；配置里的智能体在启动时校验 id 合法、不重复，`/cards` 按同一规则校验。根卡片
`/.well-known/agent-card.json` 指向标了 `default` 的那张，没有 `default` 时取 id 最小
的一张，一张卡片都没有时返回 404。启动时允许一张卡片都没有（可以后续经对外 HTTP
的 `/cards` 创建，本机 UDS 入口没有增删改查）。卡片持久化在
`cards_db` 里：`IRIS_INFER__AGENTS` 只在库里缺该 `id` 时作为初始种子写入，之后以库里
的卡片为准。`IRIS_INFER__TASKS_DB` 默认由 `cards_db` 同目录推导；渲染器也接受 `[infer].tasks_db` 并渲染成该变量，需要单独指定路径时直接写它即可，现有部署不用改。

对外 HTTP 服务（`IRIS_INFER__HTTP__LISTEN` 非空时开启）：

- 与 UDS 入口共用同一套 A2A 路由：`/agents/<id>/.well-known/agent-card.json`、
  `/agents/<id>/jsonrpc`、`/agents/<id>/rest`（官方 HTTP+JSON/REST 绑定：
  `POST .../rest/message:send`、`POST .../rest/message:stream`、`GET .../rest/tasks/{id}` 等）、
  根 `/.well-known/agent-card.json`、`/healthz`。卡片的 `supportedInterfaces` 第 0 位是
  JSONRPC，第 1 位是 HTTP+JSON（`<base>/agents/<id>/rest`）。
- 除 `/healthz` 外所有路由都要求 `Authorization: Bearer <token>`（token 来自
  `IRIS_INFER__HTTP__TOKEN_FILE`）；缺失或不匹配返回 401。
- 卡片增删改查（JSON，字段与 `IRIS_INFER__AGENTS` 的元素一致）：
  `GET /cards`、`POST /cards`、`GET /cards/{id}`、`PUT /cards/{id}`、
  `DELETE /cards/{id}`；状态码 200/201/204/400/404/409（卡片库读写或卡片部件
  构造失败 500；开了 boxes 注入时请求体超过官方 JSON-RPC 上限 413）。`POST` 的 id
  已存在、或 `default: true` 与已有默认卡片冲突时返回 409。改/删卡片立即生效；
  覆盖或删除卡片会生成新的卡片实例 id（任务库按卡片实例隔离），旧实例的任务记录留在
  任务库里但新卡片看不到（`GetTask`/`ListTasks`/`SubscribeToTask`/`CancelTask` 按
  `TASK_NOT_FOUND`）；重启装载时清理不属于当前卡片实例的孤立记录。会话上下文仍在
  `infer.db`。
- 对外 HTTP 入口收到的 JSON-RPC `SendMessage` / `SendStreamingMessage` 请求，
  若顶层 `params.metadata` 里没有 `iris.mcp`，自动注入 boxes 的 `McpConfig`
  （`{"name":"boxes","url":"http://localhost/tenants/<tenant>/mcp","socket":"<socket>"}`）；
  `IRIS_INFER__HTTP__BOXES__SOCKET` 或 `IRIS_INFER__HTTP__BOXES__TENANT` 为空时不注入；
  调用方自带 `iris.mcp` 时以调用方为准。本机 UDS 入口不做这个注入。

按请求 MCP（请求 metadata 的 `iris.mcp`，值是 `McpConfig` JSON 数组；也接受
`{"servers":[...]}` 包装或单个对象）以及 `IRIS_INFER__DEFAULT_MCP`：

- **只接受 HTTP MCP 服务**：`McpConfig` 字段为 `name`、`transport`（只接受 `http`，
  也是默认）、`url`（必填）、`socket`、`headers`、`authorization`、`prefix_tools`、
  `timeout_secs`（不填或 `0` 都不设超时）；`socket` 给定时 HTTP 客户端经该 Unix 域
  套接字连接并忽略 URL 的 host（本机服务用 `http://localhost/...`），且不跟随 HTTP
  重定向；`McpConfig` 的 `Debug` 对 `authorization`/`headers` 脱敏。旧的
  `command`/`args`/`env`/`cwd` 与 `transport:"stdio"` 会被反序列化直接拒绝，infer
  不会启动任何子进程。
- **`IRIS_INFER__DEFAULT_MCP` 与卡片 `mcp` 里不能带字面凭据**：`authorization` 与 `headers`
  会被 `irisos/render-config.py` 在校验处直接拒绝（两者共用一份 `_clean_mcp_list`，
  同样拒绝 `command`/`args`/`env`/`cwd`、要求 `url` 或 `socket`），因为它们会写进镜像里的
  `irisos.toml` 与 systemd drop-in；需要凭据的 MCP 由调用方在请求 metadata 的
  `iris.mcp` 里按请求提供，或运行时经对外 HTTP 的 `/cards` 写进 `cards.db`。
  同一处校验也按 `McpConfig`（`deny_unknown_fields`）对齐字段与类型：未知字段、
  `transport` 不是 `http`、`prefix_tools` 不是布尔、`timeout_secs` 不是非负整数或 `null`、
  `name`/`url`/`socket` 不是字符串都直接报错，不把运行期才会暴露的解析失败推到启动时。
- **不设白名单、不做入口形状限制**：任何可达的 HTTP MCP 服务都可以作为工具来源；
  本机服务（boxes/skill/khala/irish）各自在自己的 UDS 上提供 Streamable HTTP MCP。
  安全边界：能连上 infer 任一入口的调用方就等同于 `iris-infer` 进程本身，可以以它的
  身份向任意可达 HTTP 服务出网并带任意请求头；入口的套接字权限与（对外 HTTP 的）
  Bearer token 是唯一的边界。
- 有效工具 = `IRIS_INFER__DEFAULT_MCP` 工具 + 卡片自带 `mcp` 工具 + 自调用工具
  （`allow_self` 时）+ 本次请求提供的 `iris.mcp` 工具；重名不静默取舍，本轮以
  `FAILED` 结束（`core::InferError::DuplicateTool`）。
- 会话按「主体 + 智能体 + 上下文」隔离：本机 UDS 的主体是连接方 `SO_PEERCRED` 的 uid，
  对外 HTTP 的主体是 Bearer token 摘要；不同主体拿不到对方的会话/任务，也取消不了
  对方的任务。会话键对三段做可逆转义（太长用摘要）；会话持久化按主体分开。
- 答案与终态事件先发给调用方，会话落库随后完成；落库失败只在 stderr 告警，不把已经
  算出来的答案抹掉。流被调用方端掉等价于取消（包括取消句柄还没登记的窗口）。
- 自调用子任务使用新的 `contextId`；父任务 id 必须存在且属于同一主体，否则报 `invalid_params`。
- 凭据与按请求 MCP 配置不进 `Task.history`、`Task.metadata` 与日志：任务存储与
  流式 Task 快照会清除 `iris.mcp`、`authorization`、`headers`、`secret`、`token`
  等 metadata。
- 任务记录落在 `IRIS_INFER__TASKS_DB`（默认与 `cards_db` 同目录的 `tasks.db`；新建
  目录 0700、新库文件 0600），重启后同主体仍能查到自己的记录，跨主体继续被拒。
  每卡片视图保留最近 256 条终态记录用于回收（只是记录回收，不是推理上限）。

### khala（`crates/khala`）

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_KHALA__SOCKET` | 控制端点（读）套接字；写端点是它加 `.write` | `~/.agents/khala.sock` |
| `IRIS_KHALA__DB_DIR` | SQLite 三库目录 | `~/.agents/khala` |
| `IRIS_KHALA__SOCKET_DIR` | 非空时只替换套接字所在目录、保留原文件名 | 空 |
| `IRIS_KHALA__NODE_SOCKET_DIR` | 节点作用域套接字目录，空则 `<db_dir>/node-sockets` | 空 |
| `IRIS_KHALA__A2A__SOCKET` | infer 的 Unix 套接字路径（只走 UDS） | `/run/iris/sockets/infer.sock` |
| `IRIS_KHALA__RETRIES` | 节点失败重试次数（总尝试 `retries + 1`） | `0` |
| `IRIS_KHALA__WRITE_TOKEN_FILE` | 写端点凭据文件路径（0600/0400 普通文件，`~` 展开）；配置后写端点要求 `Authorization: Bearer <token>`，配置了但读不到/为空/权限过宽使 `khala serve` 启动失败；留空保持不鉴权旧行为并在 stderr 打印警告 | 空 |
| `IRIS_KHALA__HTTP__LISTEN` | 对外 HTTP（回环 TCP）读端点监听地址（如 `127.0.0.1:4721`）；空不开。供 `iris-app` 经 WSL2 本机端口转发直连 | 空 |
| `IRIS_KHALA__HTTP__WRITE_LISTEN` | 对外 HTTP（回环 TCP）写端点监听地址（如 `127.0.0.1:4722`）；空不开 | 空 |
| `IRIS_KHALA__HTTP__READ_TOKEN_FILE` | 读端点 Bearer 凭据文件（0600/0400 普通文件）；开了 `HTTP__LISTEN` 时必须配置，否则 `khala serve` 启动失败 | 空 |

注：当前 `irisos/render-config.py` 的 `[khala]` 字段表还没有 `write_token_file`（写入 `irisos.toml` 会被当作未知字段拒绝）；在同步渲染器之前，irisOS 部署用 systemd drop-in 直接设置 `IRIS_KHALA__WRITE_TOKEN_FILE`。

### irish（`crates/irish`）

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_IRISH__A2A__SOCKET` | infer 的 Unix 套接字路径（`:` 与 `::` 都走这一张根卡片） | `/run/iris/sockets/infer.sock` |
| `IRIS_IRISH__BOXES__SOCKET` | boxes 的 Unix 套接字（HTTP MCP 经它连接） | `/run/iris/sockets/boxes.sock` |
| `IRIS_IRISH__BOXES__TENANT` | URL 路径 `/tenants/<tenant>/mcp` 选中的租户 | `iris` |
| `IRIS_IRISH__HOST__SOCKET_DIR` | 本机 shell MCP 套接字的父目录 | `/run/iris/sockets` |

- 行首 `:` 走沙盒：本轮 A2A 请求带 `iris.mcp`，内容为
  `{"name":"boxes","url":"http://localhost/tenants/<tenant>/mcp","socket":"<boxes.sock>"}`
  的 HTTP MCP 配置。
- 行首 `::` 走本机：懒启动把当前交互 shell 包装成 Streamable HTTP MCP 的本地服务
  （随机 UDS 上监听 `/mcp`），请求带
  `{"name":"irish","url":"http://localhost/mcp","socket":"<随机 sock>"}`；交互模式下
  命令输出与模型文字按时间顺序印在同一个终端。`-p/--print`（含 `--local -p`）的标准输出
  只有最终回答，本机 shell 工具的命令回显与命令输出写 stderr。
- 本机 MCP 每次启动在 `HOST__SOCKET_DIR` 下建随机专用子目录与随机套接字名
  （`<dir>/irish-<随机>/<随机>.sock`）：专用目录 `2710`（带 setgid）、套接字 `0660`；
  回退目录 `$XDG_RUNTIME_DIR/iris` 或临时目录收紧为 `0700` / `0600`。drop 时删除
  套接字与本次专用目录。

### skill（`crates/skill`）

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_SKILL__SOCKET` | 读端点套接字；写端点是 `.write`，危险端点是 `.dangerous` | `~/.agents/skill.sock` |
| `IRIS_SKILL__SOCKET_DIR` | 非空时只替换套接字所在目录、保留原文件名 | 空 |
| `IRIS_SKILL__DB` | 索引库（SQLite） | `~/.agents/skill.db` |
| `IRIS_SKILL__ROOTS` | 技能根，JSON 数组：`[{"alias":"agents","path":"~/.agents/skills","writable":true}]`；每项 `alias`/`path` 加可选 `writable`/`include_hidden`（都默认 `false`） | 内置常见根（agents/claude/pi/codex，只有 agents 可写、codex 含隐藏目录） |
| `IRIS_SKILL__INCLUDE_NESTED` | 是否列嵌套技能 | `false` |
| `IRIS_SKILL__CACHE_TTL_MS` | 列表/读取类 MCP 结果里给客户端的缓存提示 TTL（毫秒）；索引是否刷新由根与文件的 mtime 判断 | `5000` |
| `IRIS_SKILL__PAGE_SIZE` | 每页条数 | `50` |
| `IRIS_SKILL__READ_ONLY` | 只绑读端点 | `false` |
| `IRIS_SKILL__DANGEROUS` | 开放 `skill_delete` 所在端点 | `false` |

校验：`PAGE_SIZE` 不能为 0；`READ_ONLY` 与 `DANGEROUS` 不能同时为 true；根 `alias`
只含 ASCII 字母数字与 `-_.`、不能以 `-` 开头且不能重复，`path` 不能为空。每个端点
都在 `/mcp` 上提供 Streamable HTTP MCP，套接字固定 `0660`。

### boxes（`crates/boxes`）

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_BOXES__SOCKET_PATH` | 套接字路径（`~` 展开） | `~/.agents/boxes.sock` |
| `IRIS_BOXES__SOCKET_DIR` | 非空时只替换套接字所在目录、保留原文件名 | 空 |
| `IRIS_BOXES__ENGINE` | 容器引擎种类：`auto`（按引擎 `/version` 组件名探测，Podman 报 `Podman Engine`）、`podman`、`docker`；套接字模式下显式值与探测结果不一致时启动报错；命令行模式下 `auto` 按命令名推断（含 `podman` 即 podman，否则 docker） | `auto` |
| `IRIS_BOXES__ENGINE_ENDPOINT` | 容器引擎套接字端点：`unix://...` 或绝对路径（Podman / Docker 套接字，irisOS 原生为 rootless podman）、`npipe://...`（Windows 命名管道）、`ssh://[user@]host[:port]`（远端 Docker 引擎，需 `ssh-engine` 特性）；不能含空白或控制字符，明文 `tcp://` 拒绝。与 `IRIS_BOXES__ENGINE_CLI` 二选一（都配报错；都不配回落到默认本地 podman 套接字） | 空（回落 `unix://$XDG_RUNTIME_DIR/podman/podman.sock`，否则 `unix:///run/user/<uid>/podman/podman.sock`） |
| `IRIS_BOXES__ENGINE_CLI` | 容器引擎命令行（按 ASCII 空白切成程序与固定参数），例如 `podman`、`docker`、`wsl -d iris-app -u iris podman`；由 boxes 调它驱动容器与 exec。与 `IRIS_BOXES__ENGINE_ENDPOINT` 二选一；不能为空或含控制字符 | 空 |
| `IRIS_BOXES__ENGINE_TIMEOUT_SECS` | bollard 请求（含连接）超时，秒；0 表示不限 | `0` |
| `IRIS_BOXES__IMAGE` | 租户容器镜像（非空且不能含空白/控制字符）；crate 默认 `docker.io/library/debian:12-slim`，`iris-boxes.service` 默认 `quay.io/fedora/fedora-minimal:42` | `docker.io/library/debian:12-slim` |
| `IRIS_BOXES__IMAGE_ARCHIVE` | 本地 docker-archive 镜像归档路径；镜像不在本地时先导入，不访问网络 | 空（`iris-boxes.service` 默认 `/usr/share/iris/boxes/sandbox-image.tar`） |
| `IRIS_BOXES__ALLOW_IMAGE_PULL` | 本地缺镜像时是否自动拉取 | `false` |
| `IRIS_BOXES__WORKSPACE_ROOT` | 租户工作目录根（必须是绝对路径，可用 `~` 开头；不能含冒号或 NUL） | `~/.agents/boxes/workspaces` |
| `IRIS_BOXES__IDLE_TTL_SECS` / `__REAPER_INTERVAL_SECS` | 空闲容器回收与清理间隔（都必须大于 0） | `1800` / `60` |
| `IRIS_BOXES__NETWORK_MODE` | 容器网络模式（不能为空、禁止 `host`，只允许字母/数字/`_`/`-`/`.`） | `none` |
| `IRIS_BOXES__READ_ONLY_ROOT` / `__SELINUX_RELABEL` | 容器根文件系统只读 / 挂载工作目录时加 SELinux `:Z`（容器不设内存/CPU/pids 配额） | `true` / `true` |
| `IRIS_BOXES__SHELL__DEFAULT_TIMEOUT_SECS` | 前台默认超时（秒，子表 `[shell]`，0 表示不限） | `0` |
| `IRIS_BOXES__TENANTS` | 租户授权，JSON：`{"iris":{"uids":[1000,999]}}`（租户 id 规则见下） | `{}` |
| `IRIS_BOXES__HTTP__LISTEN` | 对外 HTTP（回环 TCP）监听地址（如 `127.0.0.1:4723`）；空不开。供 `iris-app` 的沙盒面板直连 | 空 |
| `IRIS_BOXES__HTTP__TENANT` | 对外 HTTP 端点的固定/主租户 id（与 `HTTP__TENANTS` 取并集）；开了 `HTTP__LISTEN` 时至少要有一个租户（`HTTP__TENANT` / `HTTP__TENANTS`）或 `HTTP__ALLOW_ALL_TENANTS=true` | 空 |
| `IRIS_BOXES__HTTP__TENANTS` | 额外允许访问的租户 id 列表（JSON 数组，如 `["work","lab"]`） | `[]` |
| `IRIS_BOXES__HTTP__ALLOW_ALL_TENANTS` | 允许访问任意合法租户（多沙箱管理用；仍由 Bearer 凭据全权保护）；上游转发模式不能开 | `false` |
| `IRIS_BOXES__HTTP__TOKEN_FILE` | 对外 HTTP 端点 Bearer 凭据文件（0600/0400 普通文件）；开了 `HTTP__LISTEN` 时必须配置 | 空 |
| `IRIS_BOXES__UPSTREAM__URL` | 上游 boxes MCP 端点（`http://.../tenants/<tenant>/mcp`）。配置后进入转发模式：不连容器引擎、不做启动对账与空闲回收，把 `tools/list` 与 `tools/call` 转给上游 boxes | 空 |
| `IRIS_BOXES__UPSTREAM__TOKEN_FILE` | 上游端点 Bearer 凭据文件（0600/0400 普通文件）；配置 `UPSTREAM__URL` 时必须可读 | 空 |
| `IRIS_BOXES__UPSTREAM__TENANT` | 上游端点上的租户 id；转发模式只服务这个租户（其他租户请求返回 403），与 `HTTP__TENANT` 同设时必须一致 | 空 |

对外 HTTP 端点不走 `SO_PEERCRED`：每个请求都要求 `Authorization: Bearer <凭据>`；租户边界由“允许的租户列表（`HTTP__TENANT` + `HTTP__TENANTS`）或 `HTTP__ALLOW_ALL_TENANTS`”决定。UDS 端点仍按 `TENANTS` 的 uid 规则校验租户。

对外 HTTP 端点还提供沙箱管理接口（同一 Bearer 凭据）：`GET /sandboxes` 列沙箱（`{tenant, container, running}`）、`POST /sandboxes`（body `{"tenant":"name"}`，建工作目录与容器）、`DELETE /sandboxes/{tenant}`（停删容器并删工作目录）。`iris-app` 的沙盒面板用它管理多个沙箱；上游转发模式（`UPSTREAM__URL`）不提供这三个接口（返回 501）。

Docker 引擎不支持的 Podman 专属参数（`userns_mode=keep-id`、挂载 SELinux `:Z`）在 `IRIS_BOXES__ENGINE=docker`（或探测到 Docker）时自动省掉；其余安全限制不变。

`IRIS_BOXES__TENANTS` 的租户 id 按 `crates/boxes` 的规则校验：非空、最长 64 个字符（与
`crates/boxes/src/tenant.rs` 的 `MAX_TENANT_LEN` 一致）、首字符是 ASCII 字母或数字、
其余只允许 ASCII 字母、数字、`_` 和 `-`（拒绝 `.`、`/`、空白）。
`uids` 非空时完全按列表校验；未列出或 `uids` 为空的租户只允许守护进程自身 uid。
注意：boxes 自身的默认值是 `{}`，但 **省略 `[boxes.tenants]` 时
`irisos/render-config.py` 会注入默认租户 `{<primary_user>:{"uids":[primary,infer]}}`**
（方便 irisOS 上系统级 infer 开箱访问主用户租户）；要显式不给默认授权，写一个空
的 `[boxes.tenants]` 表。

## irisOS 里怎么写

`irisos.toml` 是唯一来源。`provision.sh` 先把输入剥离 `api_key` 后保存到
`/etc/irisos/irisos.toml`（0600），再调用 `render-config.py` 生成：

渲染器接受的 `irisos.toml` 字段（未知字段直接报错）正是上表用到的这些：`[provider]`、
`[providers.*]`、`[infer]`（`socket`/`db`/`cards_db`/`tasks_db`/`agents`/`default_mcp`/`http`）、
`[infer.http]`（`listen`/`token_file`/`public_url`/`boxes`）、`[infer.http.boxes]`
（`socket`/`tenant`）、`[irish.a2a]`（`socket`）、`[irish.boxes]`（`socket`/`tenant`）、
`[irish.host]`（`socket_dir`）、`[boxes]`（含 `image`/`image_archive`/…、`[boxes.shell]` 与 `[boxes.tenants.*]`）、
`[skill]`（含 `[[skill.roots]]`）、`[khala]`（含 `[khala.a2a]`）。根级与 `[provider]` 的
`api_key` 在 `--strip-secrets` 时被剥离、渲染时忽略（其中 `[provider].api_key` 供
`provision.sh` 写 systemd 加密凭证）；`[providers.*].api_key` 直接报错。它渲染出的文件
如下：

| 生成物 | 来源 | 谁读 |
| --- | --- | --- |
| `/etc/systemd/system/iris-infer.service.d/10-user-manager.conf` | `provision.sh` 写入：`After=`/`Wants=` `user@<主用户 uid>.service` | systemd PID 1 |
| `/etc/systemd/system/iris-infer.service.d/10-config.conf` | `[provider]`、`[providers.*]`、`[infer]`（含 `[infer.http]` 与 `[infer.http.boxes]`） | `iris-infer.service` |
| `/etc/systemd/user/iris-boxes.service.d/10-config.conf` | `[boxes]`（含 tenants） | `iris-boxes.service` |
| `/etc/systemd/user/iris-boxes.service.d/10-tenants.conf` | 仅无 `irisos.toml` 时 `provision.sh` 兜底写入 `IRIS_BOXES__TENANTS` | `iris-boxes.service` |
| `/etc/systemd/user/iris-skill.service.d/10-config.conf` | `[skill]` | `iris-skill.service` |
| `/etc/systemd/user/iris-khala.service.d/10-config.conf` | `[khala]` | `iris-khala.service` |
| `/etc/profile.d/60-iris-irish.sh` | `[irish]` | 登录 shell / `irish` |

- 单元的 `Environment=` 保留模块默认值；有 `irisos.toml` 时由 `10-config.conf`
  覆盖。`IRIS_BOXES__TENANTS` 的 `uids` 与 `boxes.engine_endpoint` 的 `${primary_uid}`
  按本机实际 uid 渲染；`uids` 可写数字（必须是 u32 范围内的非负整数）或符号
  `"root"` / `"primary"` / `"breakglass"` / `"infer"`。
- 渲染器在校验阶段拒绝：非法租户 id（规则同 boxes，含 64 字符上限）、负数/超 u32 的 uid、命名 provider
  名字不在 `[a-z0-9_-]+` 或含 `__`、`providers.*.api_key`、`infer.default_mcp` 与卡片 `mcp` 的
  `authorization` / `headers`、`command`/`args`/`env`/`cwd`（stdio）、缺 `url` 与 `socket`、
  `McpConfig` 之外的未知字段与类型不符的 `transport`/`prefix_tools`/`timeout_secs`/`name`、
  `infer.agents[*]` 里 `InferAgent` 之外的字段。`[boxes.tenants]` 省略时注入默认租户
  `{<primary_user>:{"uids":[primary,infer]}}`（与 boxes 自身默认 `{}` 不同）；
  空表 `[boxes.tenants]` 表示 `{}`。某个服务没有任何环境变量时，它对应的
  `10-config.conf`（或 `60-iris-irish.sh`）会被删除，清掉旧残留。
- `provider.api_key` 不进入任何生成的 drop-in、无密钥副本或镜像；它只在本地测试
  VM 脚本和 `provision.sh --api-key-file` 中用于写入 systemd 加密凭证。同理，
  `infer.default_mcp` 里的 `authorization` / `headers` 在校验处直接拒绝。
- 改配置：改 `irisos.toml` 后重跑 `provision.sh --config-file <path>`（或重烘镜像）；
  手动 `systemctl edit` 可写更高序号的 drop-in（如 `30-*.conf`）做单机覆盖。
