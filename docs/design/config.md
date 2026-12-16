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
- **irisOS 里渲染结果是 systemd drop-in**。`render-config.py` 按本机实际 uid 把
  `IRIS_INFER__*`、`IRIS_BOXES__*`、`IRIS_SKILL__*`、`IRIS_KHALA__*` 与
  `IRIS_IRISH__*` 写入 `/etc/systemd/.../10-config.conf` 和
  `/etc/profile.d/60-iris-irish.sh`；改配置 = 改 `irisos.toml` 后重跑
  `provision.sh --config-file <path>`（或重烘镜像）。
- **命名**：`IRIS_<CRATE>__<KEY>`。`<KEY>` 是配置键路径的大写，层级用 `__` 连接。
  - 布尔写 `true` / `false`，数字写十进制文本。
  - 列表、映射这类结构化值用一个环境变量装 **JSON 文本**（例如
    `IRIS_INFER__AGENTS='[{"id":"iris",...}]'`）。
  - 没设的变量用代码里的默认值；不认识的变量忽略。
- **密钥不是配置**：模型密钥、A2A token 这些仍按名字去环境变量或文件里取
  （`api_key_env` / `api_key_file` / `token_env` / `token_file`，`token_file` 的裸名字
  在 `$CREDENTIALS_DIRECTORY` 下找）。环境变量里只放这些名字，不放密钥值。

## 各进程的环境变量

### infer（`crates/infer`）

模型提供方：

| 变量 | 含义 |
| --- | --- |
| `IRIS_INFER__PROVIDER__MODEL` | 默认 provider 的模型名 |
| `IRIS_INFER__PROVIDER__BASE_URL` | 接口地址（OpenAI 兼容网关填到 `/v1`） |
| `IRIS_INFER__PROVIDER__API_KEY_ENV` | 从哪个环境变量读密钥 |
| `IRIS_INFER__PROVIDER__API_KEY_FILE` | 密钥文件路径或 systemd 凭证名 |
| `IRIS_INFER__PROVIDER__TIMEOUT_SECS` | 单次请求的连接与无响应等待上限，0 表示不限 |

默认值：`MODEL` 空、`BASE_URL` 空、`API_KEY_ENV=OPENAI_API_KEY`、`API_KEY_FILE` 空、
`TIMEOUT_SECS=0`（不限，不设默认连接/读超时；要限就在 provider 里显式写 `TIMEOUT_SECS`）。
密钥查找顺序：`api_key_file` → `IRIS_API_KEY_FILE` →
`$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `api_key_env` 指名的环境变量。

命名 provider：`IRIS_INFER__PROVIDERS__<NAME>__MODEL`（`__BASE_URL`、`__API_KEY_ENV`、
`__API_KEY_FILE`、`__TIMEOUT_SECS` 同理）；模型引用写 `fast/模型名` 时用它。

服务本身：

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_INFER__LISTEN` | 监听地址 | `127.0.0.1:8787` |
| `IRIS_INFER__SOCKET` | 监听的 Unix 域套接字路径；留空不监听 | 空 |
| `IRIS_INFER__SOCKET_MODE` | Unix 套接字文件权限（八进制） | `0660` |
| `IRIS_INFER__SOCKET_GROUP` | Unix 套接字属组（组名或数字 gid）；留空不改组；非空时创建后 `chown`（`iris-infer` 进程须是该组成员，否则报错） | 空 |
| `IRIS_INFER__PUBLIC_URL` | 对外可见的 base URL，留空按 `listen` 推导 | 空 |
| `IRIS_INFER__DB` | 会话库（SQLite） | `~/.local/share/iris/infer.db` |
| `IRIS_INFER__CLIENTS` | 客户端凭据，JSON 数组：`[{"name":"iris","token_file":"iris-infer-client-iris","uids":[1000]}]`；`token_file`/`token_env` 与 `uids` 至少有一个，带 `uids` 的客户端可用 UDS 连接，peer uid（`SO_PEERCRED`）命中即视为该客户端主体 | `[]` |
| `IRIS_INFER__AGENTS` | 智能体，JSON 数组（见下） | `[]` |
| `IRIS_INFER__MCP_COMMANDS` | 允许调用者从 metadata 的 `iris.mcp` 按请求启动的 stdio MCP 程序（程序名或绝对路径），JSON 数组；只支持固定入口形状：`boxes` 只能是 `mcp --tenant <租户>`（env 只允许 `IRIS_BOXES__SOCKET_PATH` 指向 `HOST_SOCKET_DIR/boxes.sock`），`irish` 只能是 `mcp --socket` 指向 `HOST_SOCKET_DIR` 下 `irish-*` 子目录里的 `*.sock`（允许后代路径，不收 env）；不收 `cwd`、`timeout_secs` 与其它参数；空数组禁用 stdio 调用者 MCP | `["boxes","/usr/bin/boxes","irish","/usr/bin/irish"]` |
| `IRIS_INFER__MCP_URLS` | 允许调用者从 metadata 的 `iris.mcp` 连接的 HTTP MCP 地址白名单（JSON），按 `url::Url` 解析规范化后的 scheme/host/port 与路径段前缀匹配（如 `http://127.0.0.1:9000/mcp`）；拒绝 `..`、编码斜杠/点段、用户信息与非 http/https；客户端不跟随重定向；`headers`、`authorization`、`timeout_secs` 由调用者定；空数组禁用 HTTP 调用者 MCP | `[]` |
| `IRIS_INFER__HOST_SOCKET_DIR` | 允许一般调用者 stdio MCP 使用的本机套接字目录（boxes 的 `boxes.sock` 与 irish 在 `irish-*` 子目录里的本机 MCP `*.sock`，`~` 展开）；留空则不接受一般调用者 stdio MCP | `/run/iris/sockets` |
| `IRIS_INFER__TERMINAL_TASK_LIMIT` | 每个（主体, 智能体）任务存储保留的终态任务条数；`0` 表示不回收（只是任务记录保留策略，不是推理步数/上下文上限） | `256` |
| `IRIS_INFER__TASK_MCP_COMMANDS` | 允许以 khala 节点代理形状启动的程序（程序名或绝对路径），JSON 数组；只接受 `node-mcp --socket <节点套接字目录>/<名字>.sock`，不收额外参数、`env`、`cwd`、单次调用超时与 HTTP；子任务（带 `iris.parent_task_id`）不能使用 | `["khala","/usr/bin/khala"]` |
| `IRIS_INFER__NODE_SOCKET_DIR` | khala 节点代理允许连接的节点套接字目录（khala 的 `node_socket_dir`，`~` 展开）；留空则不接受节点作用域 MCP | 空 |

`agents` 里每个元素：`id`、`name`、`description`、`version`、`model`、`system_prompt`、
`temperature`、`allow_self`、`default`。智能体配置不挂固定 MCP（没有 `mcp` 字段）：
infer 是纯推理服务，工具由调用者按请求提供。`allow_self` 需要每个主体都有 bearer
token：只有 `uids` 的主体构造不出自调用工具，开启 `allow_self` 时启动会明确报错
（不再静默少工具）。

按任务 MCP（请求 metadata 的 `iris.mcp`，值是 `McpConfig` JSON 数组）的总体规则：

- 两路校验：一般调用者 MCP（stdio 命令在 `IRIS_INFER__MCP_COMMANDS` 里，只接受
  `boxes` 与 `irish` 的固定入口形状；HTTP 的 `url` 必须命中
  `IRIS_INFER__MCP_URLS` 的 scheme/host/port 与路径段前缀）与 khala 节点代理形状
  （命令在 `IRIS_INFER__TASK_MCP_COMMANDS` 里，且只能是
  `node-mcp --socket <节点套接字目录>/<名字>.sock`，`env` 为空，不收 `cwd`、超时与
  HTTP）。stdio 两路都拒绝 `cwd` 与单次调用超时。命令不在白名单或 URL 不在白名单
  时明确报错。凭据不进消息、`Task.history`、`Task.metadata` 与日志：infer 交付与
  存储任务时清除 `iris.mcp` 以及 `authorization`/`headers`/`secret`/`token` 这类
  敏感 metadata（顶层与 `history` 每条消息）。
- 请求带 `iris.mcp` 时，任务只拿这些 MCP 的工具，不继承智能体基础工具；节点作用域
  MCP 套接字绑定到首个认领它的活动任务，其它任务不能同时借用。
- 自调用子任务（`iris.parent_task_id` 非空）只能拿父任务有的工具，子任务自带
  `iris.mcp` 会直接报 `invalid_params`；父任务必须仍在服务端登记且属于当前主体
  （任务结束后登记即清理，不能再用作父任务），否则报 `invalid_params`。
- 其余普通任务拿智能体基础工具（配置里没有固定工具，通常为空）与它自己的自调用
  工具（`allow_self` 时按主体各一个，带那个主体自己的 token）。
- stdio MCP 子进程不继承 infer 的环境变量：`env_clear` 后只保留 `PATH`/`HOME` 与
  配置里显式允许的 MCP 环境变量，拒绝 `LD_*`、`IRIS_API_KEY_FILE`、
  `CREDENTIALS_DIRECTORY`、`IRIS_INFER__*`。HTTP MCP 客户端不跟随重定向。

### khala（`crates/khala`）

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_KHALA__SOCKET` | 控制端点（读）套接字；写端点是它加 `.write` | `~/.agents/khala.sock` |
| `IRIS_KHALA__DB_DIR` | SQLite 三库目录 | `~/.agents/khala` |
| `IRIS_KHALA__SOCKET_DIR` | 非空时只替换套接字所在目录、保留原文件名 | 空 |
| `IRIS_KHALA__SOCKET_MODE` | 套接字权限 | `0660` |
| `IRIS_KHALA__SOCKET_GROUP` | 套接字属组 | 空 |
| `IRIS_KHALA__NODE_SOCKET_DIR` | 节点作用域套接字目录，空则 `<db_dir>/node-sockets` | 空 |
| `IRIS_KHALA__NODE_SOCKET_MODE` | 节点套接字权限 | `0660` |
| `IRIS_KHALA__NODE_SOCKET_GROUP` | 节点套接字属组 | 空 |
| `IRIS_KHALA__NODE_SOCKET_DIR_MODE` | 节点套接字目录权限；跨 UID 用 `0710`：组内只能按已知具体路径穿过、不可列目录，避免枚举 attempt token | `0700` |
| `IRIS_KHALA__A2A__CARD_URL` | infer 的 AgentCard 地址（可写 `http://localhost/agents/<id>`） | 空 |
| `IRIS_KHALA__A2A__SOCKET` | infer 的 Unix 套接字路径；非空时 A2A 调用走 UDS、不需要 bearer token，`card_url` 仍用于取卡片（host 被忽略） | 空 |
| `IRIS_KHALA__A2A__BEARER_TOKEN_ENV` | 从哪个环境变量读凭据 | 空 |
| `IRIS_KHALA__A2A__BEARER_TOKEN_FILE` | 凭据文件路径或凭证名 | 空 |
| `IRIS_KHALA__RETRIES` | 节点失败重试次数（总尝试 `retries + 1`） | `0` |

### irish（`crates/irish`）

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_IRISH__A2A__SOCKET` | infer 的 Unix 套接字路径；文件存在就直接走 UDS（不需要 URL 与 token），此时对应的 URL 留空会用根卡片 `http://localhost`；不存在时退回 `*_URL`/`*_TOKEN_ENV`；都没有时报错 | `/run/iris/sockets/infer.sock` |
| `IRIS_IRISH__A2A__SANDBOX__URL` | 沙盒智能体的 A2A base URL；非空时优先于 UDS 默认卡地址 | 空 |
| `IRIS_IRISH__A2A__SANDBOX__TOKEN_ENV` | 从哪个环境变量读 token | 空 |
| `IRIS_IRISH__A2A__LOCAL__URL` | 本机智能体的 A2A base URL；非空时优先于 UDS 默认卡地址 | 空 |
| `IRIS_IRISH__A2A__LOCAL__TOKEN_ENV` | 从哪个环境变量读 token | 空 |
| `IRIS_IRISH__BOXES__COMMAND` | `boxes` 程序路径（单冒号给 infer 的 MCP 命令） | `/usr/bin/boxes` |
| `IRIS_IRISH__BOXES__SOCKET` | boxes 守护套接字，传给 `boxes mcp` 的 `IRIS_BOXES__SOCKET_PATH`；不存在时明确报错 | `/run/iris/sockets/boxes.sock` |
| `IRIS_IRISH__BOXES__TENANT` | `boxes mcp --tenant` 绑定的租户 | `iris` |
| `IRIS_IRISH__HOST__SOCKET_DIR` | 本机 shell MCP 套接字的父目录；每次启动在它下面建随机专用子目录与随机套接字名（`<dir>/irish-<随机>/<随机>.sock`） | `/run/iris/sockets` |
| `IRIS_IRISH__HOST__COMMAND` | `irish mcp --socket` 的子进程命令；留空用当前可执行文件 | 空 |
| `IRIS_IRISH__HOST__SOCKET_GROUP` | 本机 MCP 专用目录与套接字的属组（组名或数字 gid）；留空不改组（继承共享目录的 setgid 组） | 空 |

- 行首 `:` 走沙盒智能体：本轮 A2A 请求顶层 metadata 带 `iris.mcp`，内容为 `boxes mcp --tenant <tenant>` 的 stdio MCP 配置，环境里带 `IRIS_BOXES__SOCKET_PATH`。boxes 套接字不存在时报错，不静默降级。
- 行首 `::` 走本机智能体：第一次 `::` 时懒启动把当前交互 shell 包装成 MCP 的本地服务，本轮 A2A 请求顶层 metadata 带 `iris.mcp`，内容固定为 `irish mcp --socket <路径>` 的 stdio MCP 配置；命令直接在当前 shell 里执行，命令输出与模型文字按时间顺序印在同一个终端（不使用 raw mode）。`iris.mcp` 只写请求顶层 metadata，不写 `Message.metadata`，避免随 `Task.history` 回传给调用方。
- 本机 MCP 每次启动随机生成专用子目录与套接字文件名，完整路径只经本轮请求 metadata 传给 infer：`IRIS_IRISH__HOST__SOCKET_DIR`（默认 `/run/iris/sockets`）下建 `irish-<随机>` 专用目录，权限 `0710` 且保留 setgid（属主 rwx；共享组只能穿过、不能列目录；其他用户无权限），套接字在目录内用随机名、权限 `0660`、属组取 `HOST__SOCKET_GROUP`（留空则继承共享目录的 setgid 组，即 irisOS 的 `iris-services`）。`iris-infer` 按传入的具体路径即可连接；同组其他进程即使能列出共享目录，也不能列专用目录，猜不到随机套接字名。主目录不可用时退回 `$XDG_RUNTIME_DIR/iris` 或临时目录 `iris-<uid>`：同样每次建随机专用子目录，但收紧为目录 `0700`、套接字 `0600`（只适合同 uid 本地调试，跨 uid 的 `iris-infer` 连不上）。`HostMcp` drop 时删除套接字与本次启动的专用目录。
- `irish mcp --socket <路径>` 是独立子命令：只把 stdio 桥接到本机 MCP 套接字，不读 irish 配置、不启动 shell，供 infer 作为 stdio MCP 子进程启动。infer 的调用者 MCP 白名单需要允许 `/run/iris/sockets` 下的后代路径（`/<socket_dir>/irish-<随机>/<随机>.sock`）。

### skill（`crates/skill`）

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_SKILL__SOCKET` | 读端点套接字；写端点是 `.write`，危险端点是 `.dangerous` | `~/.agents/skill.sock` |
| `IRIS_SKILL__SOCKET_DIR` | 非空时只替换套接字所在目录、保留原文件名 | 空 |
| `IRIS_SKILL__SOCKET_MODE` | 套接字权限 | `0660` |
| `IRIS_SKILL__SOCKET_GROUP` | 套接字属组 | 空 |
| `IRIS_SKILL__DB` | 索引库（SQLite） | `~/.agents/skill.db` |
| `IRIS_SKILL__ROOTS` | 技能根，JSON 数组：`[{"alias":"agents","path":"~/.agents/skills","writable":true}]` | 内置常见根 |
| `IRIS_SKILL__INCLUDE_NESTED` | 是否列嵌套技能 | `false` |
| `IRIS_SKILL__CACHE_TTL_MS` | 索引缓存时长 | `5000` |
| `IRIS_SKILL__PAGE_SIZE` | 每页条数 | `50` |
| `IRIS_SKILL__READ_ONLY` | 只绑读端点 | `false` |
| `IRIS_SKILL__DANGEROUS` | 开放 `skill_delete` 所在端点 | `false` |

### boxes（`crates/boxes`）

| 变量 | 含义 |
| --- | --- |
| `IRIS_BOXES__SOCKET_PATH` | 套接字路径（`~` 展开） |
| `IRIS_BOXES__SOCKET_DIR` / `__SOCKET_MODE` / `__SOCKET_GROUP` | 套接字目录、权限、属组 |
| `IRIS_BOXES__PODMAN_SOCKET` | Podman 的 Docker 兼容 API 地址 |
| `IRIS_BOXES__PODMAN_TIMEOUT_SECS` | bollard 请求（含连接）超时，秒；0 表示不限 |
| `IRIS_BOXES__IMAGE` | 租户容器镜像 |
| `IRIS_BOXES__ALLOW_IMAGE_PULL` | 本地缺镜像时是否自动拉取 |
| `IRIS_BOXES__WORKSPACE_ROOT` | 租户工作目录根 |
| `IRIS_BOXES__IDLE_TTL_SECS` / `__REAPER_INTERVAL_SECS` | 空闲容器回收与清理间隔 |
| `IRIS_BOXES__NETWORK_MODE` / `__READ_ONLY_ROOT` / `__SELINUX_RELABEL` | 容器参数（容器不设内存/CPU/pids 配额） |
| `IRIS_BOXES__SHELL__DEFAULT_TIMEOUT_SECS` | 前台默认超时（秒，子表 `[shell]`，0 表示不限） |
| `IRIS_BOXES__TENANTS` | 租户授权，JSON：`{"iris":{"uids":[1000,999]}}` |

## irisOS 里怎么写

`irisos.toml` 是唯一来源。`provision.sh` 先把输入剥离 `api_key` 后保存到
`/etc/irisos/irisos.toml`，再调用 `render-config.py` 生成：

| 生成物 | 来源 | 谁读 |
| --- | --- | --- |
| `/etc/systemd/system/iris-infer.service.d/10-config.conf` | `[provider]`、`[providers.*]`、`[infer]` | `iris-infer.service` |
| `/etc/systemd/user/iris-boxes.service.d/10-config.conf` | `[boxes]`（含 tenants） | `iris-boxes.service` |
| `/etc/systemd/user/iris-skill.service.d/10-config.conf` | `[skill]` | `iris-skill.service` |
| `/etc/systemd/user/iris-khala.service.d/10-config.conf` | `[khala]` | `iris-khala.service` |
| `/etc/profile.d/60-iris-irish.sh` | `[irish]` | 登录 shell / `irish` |

- 单元的 `Environment=` 保留模块默认值；有 `irisos.toml` 时由 `10-config.conf`
  覆盖。`IRIS_INFER__CLIENTS` / `IRIS_BOXES__TENANTS` 的 `uids` 可写数字或符号
  `"root"` / `"primary"` / `"breakglass"` / `"infer"`，渲染时解析成本机实际 uid。
- 没有 `irisos.toml` 时 `provision.sh` 退回旧行为，直接写 `20-local-client.conf`
  与 `/etc/systemd/user/iris-boxes.service.d/10-tenants.conf`。
- `provider.api_key` 不进入任何生成的 drop-in、无密钥副本或镜像；它只在本地测试
  VM 脚本和 `provision.sh --api-key-file` 中用于写入 systemd 加密凭证。
- `/etc/iris/*.env` 不使用；旧版 `a2a-token`、`a2a.env`、`boxes.env` 与
  `/etc/profile.d/iris-a2a.sh` 会被 provision 删掉。当前唯一的 profile.d 文件
  是从 `[irish]` 生成的 `60-iris-irish.sh`。
- 手动 `systemctl edit` 仍可写更高序号的 drop-in（如 `30-*.conf`）做单机覆盖；
  这些不会写回 `irisos.toml`。
- 变量表见下文各节；`irisos.toml` 的字段名就是环境变量去掉 `IRIS_<CRATE>__`
  前缀后的小写形式，列表/映射在 TOML 里用数组/表，渲染时序列化为 JSON 文本。
