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
- **密钥不是配置**：只有 provider API key 是密钥，走 `api_key_file` /
  `IRIS_API_KEY_FILE` / `$CREDENTIALS_DIRECTORY/iris-infer-api-key` /
  `api_key_env`；环境变量里只放名字，不放密钥值。infer 只监听本机 UDS、
  不做鉴权，其它本机客户端不需要 token。
- **套接字权限不配置**：套接字固定 `0660`，属组继承父目录的 setgid 组；
  irish 本机 MCP 的共享专用目录是 `2710+setgid`、回退目录 `0700`、回退套接字
  `0600`。不存在 `socket_mode` / `socket_group` 之类配置。

## 各进程的环境变量

### infer（`crates/infer`）

infer 只提供本机 Unix 域套接字入口（`http://localhost` 卡片路由），不监听 TCP、
不做鉴权。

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

服务本身：

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_INFER__SOCKET` | 唯一的 A2A 入口（Unix 域套接字） | `/run/iris/sockets/infer.sock` |
| `IRIS_INFER__DB` | 会话库（SQLite） | `~/.local/share/iris/infer.db` |
| `IRIS_INFER__AGENTS` | 智能体，JSON 数组（字段见下） | `[]` |
| `IRIS_INFER__DEFAULT_MCP` | 所有智能体默认加载的 MCP 服务器（`McpConfig` JSON 数组） | `[]` |

`agents` 里每个元素：`id`、`name`、`description`、`version`、`model`、`system_prompt`、
`temperature`、`allow_self`、`default`。至少要有一个智能体才能启动。

按请求 MCP（请求 metadata 的 `iris.mcp`，值是 `McpConfig` JSON 数组）：

- **不设白名单、不做入口形状限制**：调用者可以提供任意 stdio 或 HTTP MCP
  服务（`command`/`args`/`env`/`cwd`/`url`/`headers`/`authorization`/`timeout_secs`
  都按 `McpConfig` 传给 `core::McpServer`）。infer 是对本机开放的推理进程。
  唯一的例外是凭据边界：`McpConfig.env` 仍拒绝 `LD_*`、`IRIS_API_KEY_FILE`、
  `CREDENTIALS_DIRECTORY`、`IRIS_INFER__*` 这类键，避免子进程直接继承 infer 的密钥环境。
- **信任模型**：infer 的 UDS 免鉴权，能连上它的本机用户（irisOS 里是 `iris-services`
  组成员）可以让 infer 以 `iris-infer` 身份启动任意 stdio MCP 命令；这些子进程与
  infer 同 uid，能看到 `$CREDENTIALS_DIRECTORY` 里的 provider key。因此「provider key
  只给 infer 独占」指不给其它服务和客户端配置，不等于对能连 infer 的本机用户保密。
- 有效工具 = 智能体默认 MCP 工具 + 自调用工具（`allow_self` 时）+ 本次请求提供的
  `iris.mcp` 工具，直接合并。
- 自调用子任务使用新的 `contextId`；父任务 id 必须存在，否则报 `invalid_params`。
- 凭据与按请求 MCP 配置不进 `Task.history`、`Task.metadata` 与日志：任务存储与
  流式 Task 快照会清除 `iris.mcp`、`authorization`、`headers`、`secret`、`token`
  等 metadata。
- 终态任务记录在内存里保留 256 条用于回收（只是内存保留，不是推理上限）。

### khala（`crates/khala`）

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_KHALA__SOCKET` | 控制端点（读）套接字；写端点是它加 `.write` | `~/.agents/khala.sock` |
| `IRIS_KHALA__DB_DIR` | SQLite 三库目录 | `~/.agents/khala` |
| `IRIS_KHALA__SOCKET_DIR` | 非空时只替换套接字所在目录、保留原文件名 | 空 |
| `IRIS_KHALA__NODE_SOCKET_DIR` | 节点作用域套接字目录，空则 `<db_dir>/node-sockets` | 空 |
| `IRIS_KHALA__A2A__SOCKET` | infer 的 Unix 套接字路径（只走 UDS） | `/run/iris/sockets/infer.sock` |
| `IRIS_KHALA__RETRIES` | 节点失败重试次数（总尝试 `retries + 1`） | `0` |

### irish（`crates/irish`）

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_IRISH__A2A__SOCKET` | infer 的 Unix 套接字路径（`:` 与 `::` 都走这一张根卡片） | `/run/iris/sockets/infer.sock` |
| `IRIS_IRISH__BOXES__COMMAND` | `boxes` 程序路径（单冒号给 infer 的 MCP 命令） | `/usr/bin/boxes` |
| `IRIS_IRISH__BOXES__SOCKET` | boxes 守护套接字，传给 `boxes mcp` 的 `IRIS_BOXES__SOCKET_PATH` | `/run/iris/sockets/boxes.sock` |
| `IRIS_IRISH__BOXES__TENANT` | `boxes mcp --tenant` 绑定的租户 | `iris` |
| `IRIS_IRISH__HOST__SOCKET_DIR` | 本机 shell MCP 套接字的父目录 | `/run/iris/sockets` |

- 行首 `:` 走沙盒：本轮 A2A 请求带 `iris.mcp`，内容为 `boxes mcp --tenant <tenant>` 的
  stdio MCP 配置，环境里带 `IRIS_BOXES__SOCKET_PATH`。
- 行首 `::` 走本机：懒启动把当前交互 shell 包装成 MCP 的本地服务，请求带
  `irish mcp --socket <socket>` 的 stdio MCP 配置；命令输出与模型文字按时间顺序
  印在同一个终端。
- 本机 MCP 每次启动在 `HOST__SOCKET_DIR` 下建随机专用子目录与随机套接字名
  （`<dir>/irish-<随机>/<随机>.sock`）：专用目录 `2710+setgid`、套接字 `0660`；
  回退目录 `$XDG_RUNTIME_DIR/iris` 或临时目录收紧为 `0700` / `0600`。drop 时删除
  套接字与本次专用目录。

### skill（`crates/skill`）

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_SKILL__SOCKET` | 读端点套接字；写端点是 `.write`，危险端点是 `.dangerous` | `~/.agents/skill.sock` |
| `IRIS_SKILL__SOCKET_DIR` | 非空时只替换套接字所在目录、保留原文件名 | 空 |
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
| `IRIS_BOXES__SOCKET_DIR` | 非空时只替换套接字所在目录、保留原文件名 |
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
  覆盖。`IRIS_BOXES__TENANTS` 的 `uids` 与 `boxes.podman_socket` 的 `${primary_uid}`
  按本机实际 uid 渲染；`uids` 可写数字或符号 `"root"` / `"primary"` / `"breakglass"` / `"infer"`。
- `provider.api_key` 不进入任何生成的 drop-in、无密钥副本或镜像；它只在本地测试
  VM 脚本和 `provision.sh --api-key-file` 中用于写入 systemd 加密凭证。
- 改配置：改 `irisos.toml` 后重跑 `provision.sh --config-file <path>`（或重烘镜像）；
  手动 `systemctl edit` 可写更高序号的 drop-in（如 `30-*.conf`）做单机覆盖。
