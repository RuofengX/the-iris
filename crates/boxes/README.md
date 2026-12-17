# boxes

`boxes` 是 the-iris 的 rootless Podman 沙盒服务（原 toolbox，改名以避免与
`core::Toolbox` 混淆）。它按租户管理容器，以 MCP 服务器形式向智能体暴露
`shell` 与 `fs_*` 工具；infer 的会话环境交给 boxes。

## 架构

```text
MCP 客户端 --Streamable HTTP over Unix 套接字--> boxes serve
        URL 路径 /tenants/{tenant}/mcp（套接字默认 0660，可配）
                          |
        每个请求按 SO_PEERCRED 校验对端 uid 能不能用路径里的租户
                          |  bollard（Docker 兼容 API）
                          v
              用户 rootless podman.socket
                          |
        每租户一个容器 boxes-<tenant>
        宿主目录 ~/.agents/boxes/workspaces/<tenant> --> /workspace
```

- `boxes serve`：守护进程，监听 Unix 域套接字（默认权限 `0660`，可用
  `IRIS_BOXES__SOCKET_DIR` 配置（权限固定 0660）），在
  `/tenants/{tenant}/mcp` 上提供 Streamable HTTP MCP，按租户懒创建容器，定时
  回收空闲容器，启动时按标签对账清理孤儿容器。
- 客户端用 `http://localhost/tenants/<tenant>/mcp` 作 URL、通过该 Unix 域套接字
  连接（例如 `core::tool::mcp::McpConfig` 的 `url` + `socket`）。每个请求先校
  验路径里的租户 id，再按连接方的 Unix peer credentials（`SO_PEERCRED`）校验它
  有权访问该租户；拒绝时分别返回 400 与 403。uid 从监听套接字读取，不能通过
  URL 或请求头伪造，也不是只在 `initialize` 时校验。工具参数里没有租户选项，模
  型无法选择或越权访问其他租户容器。
- 每个租户一套 `rmcp` 的 `StreamableHttpService` 与 `LocalSessionManager`：会话
  id 只在所属租户内有效；请求体上限沿用 `StreamableHttpServerConfig` 默认的
  4 MiB（超限返回 413），不会无限缓冲。

## 租户是命名空间，也是授权边界

租户 id 决定容器名、工作目录与会话表，但**能访问套接字不等于能访问任意
租户**：守护进程对每条 Unix 连接取对端进程 uid，再按配置判定允许不允许。

- **默认规则**：未在配置里列出的租户只允许守护进程自身的 uid（即运行
  `boxes serve` 的用户）访问。所以每个用户默认只能访问自己的租户；别的用户
  即使能连上套接字（例如同组 `0660`）也会被拒绝。
- **允许列表**：要跨 UID 接入（例如系统服务 infer 连某个用户的 boxes），把
  对端 uid 写进对应租户的 `IRIS_BOXES__TENANTS` 的 `uids`。列表非空时**完全按列表
  校验**，不隐含守护进程自身 uid；要把自己也写上。

```sh
# 只允许 iris 用户与系统服务 iris-infer 访问租户 iris；其他租户仍然只允许
# 守护进程自身的 uid。
IRIS_BOXES__TENANTS='{"iris":{"uids":[1000,999]}}' boxes serve
```

校验发生在 MCP 握手与任何业务操作之前：无权访问连接直接关闭，不会创建容器、
不会碰宿主目录。租户 id 自己仍然只当标识用，不参与授权判定。

## 用法

```sh
# 启用 rootless Podman 用户套接字（长期运行还需要 loginctl enable-linger <user>）
systemctl --user enable --now podman.socket

# 预先准备镜像（默认不自动拉取）
podman pull docker.io/library/debian:12-slim

# 启动守护进程
boxes serve

# 另一个进程/客户端：通过 UDS 连 http://localhost/tenants/alice/mcp
# （例如 core 的 McpConfig：url = "http://localhost/tenants/alice/mcp"，
#   socket = "~/.agents/boxes.sock"）
```

配置只从 `IRIS_BOXES__*` 环境变量读，标量按 `__` 分层；没有配置文件、没有
`--config`，也不生成默认配置。没设的变量用默认值，不认识的变量忽略。变量表如下
（详见 `docs/design/config.md`）；跨 UID 接入（例如系统服务 infer 连 iris 用户的
boxes）还要在 `IRIS_BOXES__TENANTS` 里写出对端 uid，否则连接会被拒：

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_BOXES__SOCKET_PATH` | 套接字路径（`~` 展开） | `~/.agents/boxes.sock` |
| `IRIS_BOXES__SOCKET_DIR` | 非空时只替换套接字目录、保留原文件名 | 空 |
| `IRIS_BOXES__PODMAN_SOCKET` | Podman 的 Docker 兼容 API 地址（`unix://...` 或绝对路径） | 由 `XDG_RUNTIME_DIR` / uid 推导 |
| `IRIS_BOXES__PODMAN_TIMEOUT_SECS` | bollard 请求（含连接）超时，秒；`0` 表示不限 | `0` |
| `IRIS_BOXES__IMAGE` | 租户容器镜像 | `docker.io/library/debian:12-slim` |
| `IRIS_BOXES__ALLOW_IMAGE_PULL` | 本地缺镜像时是否自动拉取 | `false` |
| `IRIS_BOXES__WORKSPACE_ROOT` | 租户工作目录根（挂到 `/workspace`） | `~/.agents/boxes/workspaces` |
| `IRIS_BOXES__IDLE_TTL_SECS` | 空闲多久后回收容器（秒） | `1800` |
| `IRIS_BOXES__REAPER_INTERVAL_SECS` | 清理任务运行间隔（秒） | `60` |
| `IRIS_BOXES__READ_ONLY_ROOT` | 容器根文件系统只读 | `true` |
| `IRIS_BOXES__NETWORK_MODE` | 容器网络模式（禁止 `host`） | `none` |
| `IRIS_BOXES__SELINUX_RELABEL` | 挂载工作目录时加 SELinux `:Z` | `true` |
| `IRIS_BOXES__SHELL__DEFAULT_TIMEOUT_SECS` | 前台默认超时（秒，`0` 表示不限），调用方可用 `timeout_secs` 覆盖 | `0` |
| `IRIS_BOXES__TENANTS` | 租户授权，JSON 映射（见下） | `{}` |

租户授权默认不需要配置（只有守护进程自身的 uid 能用任何租户）；跨 UID 接入时用
`IRIS_BOXES__TENANTS`：

```sh
# 允许列出的 uid 访问该租户；没列出的租户仍然只允许守护进程自身的 uid。
IRIS_BOXES__TENANTS='{"iris":{"uids":[1000,999]}}'
```

其它变量举例：

```sh
IRIS_BOXES__PODMAN_SOCKET=unix:///run/user/1000/podman/podman.sock \
IRIS_BOXES__IMAGE=docker.io/library/almalinux:10-minimal \
IRIS_BOXES__NETWORK_MODE=none \
IRIS_BOXES__SHELL__DEFAULT_TIMEOUT_SECS=300 \
boxes serve
```

### 镜像要求

- 镜像需有 `/bin/sh`（`shell` 与 wrapper 依赖）。
- 推荐带 `setsid`（util-linux 或 busybox）用于建立独立进程组，超时/取消/kill
  时按进程组清理；缺失时退化为只杀记录的 pid。
- 容器保活命令是 `sleep infinity`；镜像缺少 `sleep` 或 `sleep` 不支持 `infinity`
  时需换成带 coreutils 的镜像。
- 默认镜像 `docker.io/library/debian:12-slim` 满足以上要求；`almalinux:10-minimal`
  等也可配置，但需自行确认镜像内命令。
- 默认 `allow_image_pull = false`：本地缺少镜像时报错并提示先 `podman pull`，
  避免守护进程静默访问网络。设为 `true` 才允许按需拉取。

## 容器规格与安全默认

容器规格全部由服务端按配置构造，模型不能传入镜像、挂载、特权参数或任意 Podman
选项。默认值：

- rootless Podman；`userns=keep-id`，以宿主 `uid:gid` 运行；
- 根文件系统只读（`IRIS_BOXES__READ_ONLY_ROOT=true`，可配置覆盖）；`/workspace` 是唯一
  可写 bind 挂载（默认 `:rw,Z`，SELinux 重标记可用 `IRIS_BOXES__SELINUX_RELABEL=false` 关闭）；
- `cap_drop = ["ALL"]`，`no-new-privileges`，不覆盖 seccomp（使用 Podman 默认
  seccomp profile）；
- 默认 `IRIS_BOXES__NETWORK_MODE=none`。可配置为受控网络名（字母、数字、下划线、连字符、
  点，长度由 Podman 校验），但拒绝 `host` 与 `container:` 等共享用法；模型无法指定网络；
- `/tmp` 与 `/run` 是 tmpfs：`/tmp` 使用 `noexec,nosuid,nodev`，不设大小上限；
- 不给容器设资源配额：沙盒容器共享系统内存与 CPU，不写 `memory`、`nano_cpus`、
  `pids_limit` 或 `ulimits`；
- 容器带标签 `iris.boxes.managed=true`、`iris.boxes.tenant=<id>`、
  `iris.boxes.spec=<规格指纹>`；
- 绝不把 `podman.socket`、宿主根目录或家目录挂进租户容器，也不提供 `--privileged`
  或 `cap_add` 入口。

> rootless Podman 是共享内核隔离，不是强安全边界；rootless 的资源配置还依赖
> cgroups v2 与 systemd 控制器委托。需要抵御真正恶意的多租户代码时，应换用
> microVM 等更强隔离方案。

## 租户、容器与会话

- **租户校验**：租户 id 必须以 ASCII 字母或数字开头，只允许 ASCII 字母、数字、
  下划线和连字符；拒绝 `.`、`/`、空白与 `..`。租户 id 用于容器名
  `boxes-<tenant>`、标签、宿主工作目录名，避免路径穿越与标签注入。
- **租户授权**：租户既是命名空间也是授权边界。URL 路径里的租户 id 只是请求，
  能不能用看连接方的 `SO_PEERCRED` uid：默认只允许守护进程自身的 uid；
  `IRIS_BOXES__TENANTS` 里的 `uids` 非空时完全按列表校验。详见上面「租户是命名空间，
  也是授权边界」。
- **一租户一容器**：每租户宿主持久工作目录
  `<workspace_root>/<tenant>`（权限 `0700`）挂到容器 `/workspace`；容器是易失
  资源，工作目录是持久数据。配置变化（镜像、网络、挂载等）会改变规格指纹，
  下次使用时重建容器，工作目录保留。
- **懒创建**：第一次工具调用时才确保容器存在；同一租户并发请求由生命周期锁
  串行化，不会重复创建。每次工具调用都会向后端对账缓存的容器状态，容器被外部
  停止或删除后，下一次调用会自动重新启动或重建。
- **空闲回收**：守护进程按 `reaper_interval_secs` 周期检查，超过 `idle_ttl_secs`
  没有活跃 exec 且无工具调用的租户会被 stop + remove 容器，工作目录保留。前台
  命令与运行中的后台会话都计入活跃。
- **启动对账**：`serve` 启动时查询带管理标签的全部容器（含已停止）：租户标签
  合法、容器名匹配且规格指纹与当前配置一致的容器被接管；其余带管理标签的孤儿
  容器被删除。只处理带 `iris.boxes.managed=true` 的容器，绝不碰宿主上其他
  容器；同名但非 boxes 管理的容器会报错拒绝接管/删除。
- **会话表**：后台 shell 会话按租户放在守护进程状态里，同一租户的多个 MCP 连接
  共享；不同租户互不可见。

## MCP 工具

工具失败统一返回 `CallToolResult::error` 文本（以「错误:」开头），参数非法会给出
具体字段校验错误；工具参数结构使用 `deny_unknown_fields`，传入 `tenant` 等未知
字段会直接报错。工具定义与参数 schema 由 rmcp 的 `#[tool]` 宏从参数结构体生成
（`ToolRouter`），不再手写 JSON schema 与按工具名分派。

### `shell`

在租户容器内通过 `podman exec`（bollard exec API）执行命令，工作目录 `/workspace`。

- `action=run` 且默认 `mode=background`：立即返回会话名与提示。
- `mode=foreground`（`timeout_secs`，默认不限，`0` 也不限）：等待结束，返回退出码、
  `标准输出:`、`标准错误:`（全量输出，不截断）。超时会在容器内按进程组杀掉命令并
  返回超时提示。
- `action=output`：读会话输出尾部（`lines` 可调；不给就返回全部输出）；输出缓冲不丢弃
  内容；会话结束后附带退出码状态行。
- `action=send`：写标准输入；默认自动补换行，`raw=true` 按原样写入。
- `action=kill`：按 pid 文件杀掉容器内进程组并移除会话。
- `action=list`：列出会话、类型与状态（`running` / `exited(code)`）。

实现细节：每条命令由 wrapper 启动，wrapper 在容器 `/tmp/boxes-<pid>-<n>/pid`
记录 pid/pgid，并优先用 `setsid -w` 建立独立进程组（进程退出码由 setsid 透传）。
前台超时与调用取消（`KillGuard` 析构时异步触发）都会尽力在容器内终止该进程组，
避免后台进程泄漏。后台会话结束时通过 `inspect_exec` 取退出码。

### `fs_*`

所有 fs 工具只能访问工作目录 `/workspace`（即宿主上的租户工作目录），不是任意
容器系统文件访问工具。路径参数只允许相对路径，也接受 `/workspace/...` 前缀；
绝对路径出界、`..`、NUL 会被拒绝。

- `fs_read`：`path`、可选 `offset`/`limit`、`encoding=auto|text|base64`。文本按行
  分页（`offset` 行偏移，默认 0；`limit` 行数，不给就读到文件末尾）；二进制自动或显式按
  base64 返回（`offset`/`limit` 为字节，不给 `limit` 读到文件末尾）。没有字节上限；
  `truncated` 表示还有更多内容可分页读取。
- `fs_write`：`path`、`content`、可选 `encoding=utf8|base64`。自动创建父目录；
  默认编码 UTF-8；拒绝写入符号链接、目录与 FIFO/设备等特殊文件；没有字节上限。
- `fs_edit`：`path`、`old_string`、`new_string`、可选 `replace_all`。默认要求
  `old_string` 唯一匹配，否则报错；只编辑 UTF-8 文本。
- `fs_list`：`path`（默认 `.`）、`recursive`（默认 false）、`max_depth`（`recursive=true`
  时不给就遍历全部层级）。不跟随符号链接；全量返回，不截断。
- `fs_stat`：返回 `kind`、`size`、`symlink`；符号链接会校验目标不逃逸工作目录。
- `fs_mkdir`：自动建父目录；已存在的目录返回 `created=false`。
- `fs_remove`：删除文件/目录；非空目录必须显式 `recursive=true`；不能删除工作
  目录本身；符号链接只删除链接本身。

安全实现路径：宿主工作目录由每租户的 bind mount 与容器 `/workspace` 共享，
fs 工具直接操作该宿主目录，而不是走 Podman archive API（避免 tar 历史安全问题
与整目录传输开销，也与 `docs/research/toolbox.md` 推荐的 v1 主路径一致）。语法层
先拒绝 `..`、出界绝对路径与 NUL；再从可信工作目录 FD 出发，用 `openat2`
（`RESOLVE_BENEATH` / `NO_SYMLINKS` / `O_NOFOLLOW`）逐段打开，所有实际 I/O 都基于
已打开的 FD，不在路径检查后再按路径重开。写入/创建拒绝符号链接；删除符号链接只
删除链接本身。

为什么路径解析不用 `tokio::fs`：`openat2` 是目录 FD 相对的，`tokio::fs` 只有按路径
的 API，做不到 `RESOLVE_BENEATH`/`O_NOFOLLOW` 的边界，也做不到「先按 FD 打开、再在
同一 FD 上读写」的防竞态做法。因此路径解析用 `rustix` 的 `openat2` 同步完成，文件
内容读写用 `tokio::fs::File::from_std`（它内部也是 `spawn_blocking`）；目录遍历与
递归删除同样是 FD 相对的系统调用，放进 `spawn_blocking` 跑。

## 测试

默认测试不依赖 Podman、容器或网络，使用内存 mock 后端、真实宿主临时目录（验证
文件与符号链接行为）以及真实 Unix 域套接字上的 Streamable HTTP MCP 客户端：

```sh
cargo test -p boxes
```

覆盖：租户校验、配置解析与环境变量覆盖、容器规格安全默认（纯函数检查创建
body）、容器生命周期（懒创建、复用、TTL 回收、活跃 exec 保护、外部停止/删除后恢复、孤儿对账、非管理
容器保护、退出停止）、shell 参数校验与前后台会话管理（mock exec 输出/输入/kill、
超时 kill、超时为 0 不限、取消守卫）、fs 拒绝穿越与符号链接逃逸、写入 FIFO 立刻报错不挂起、
默认不截断的读取与递归列举、分页读写、base64 往返、MCP 工具
调用与错误文本、租户隔离（处理器绑定、文件与会话互不可见、拒绝 tenant 参数）、
Unix 套接字权限、租户路径校验、每个请求按 SO_PEERCRED 校验 uid（默认只允许守
护进程自身 uid、允许列表校验、无权请求返回 403）、超大请求体返回 413。

真实 Podman 集成测试在 `crates/boxes/tests/podman.rs`，默认跳过（没有 Podman 环境时
`cargo test` 不会失败），由 `IRIS_BOXES_TEST_PODMAN=1` 门控。需要本机 rootless
Podman 套接字与本地镜像（默认不拉取）；先确保 `podman.socket` 可用并预载镜像，再
运行：

```sh
podman pull docker.io/library/debian:12-slim
IRIS_BOXES_TEST_PODMAN=1 cargo test -p boxes --test podman -- --nocapture

# 指定套接字/镜像，或允许按需拉取：
IRIS_BOXES_TEST_PODMAN=1 \
IRIS_BOXES__PODMAN_SOCKET=unix:///run/user/1000/podman/podman.sock \
IRIS_BOXES_TEST_IMAGE=docker.io/library/alpine:3 \
IRIS_BOXES_TEST_ALLOW_PULL=1 \
cargo test -p boxes --test podman -- --nocapture
```

该测试用真实容器验证 `podman exec` 的前台 shell（`cat`）与 `fs_write` / `fs_read`
各一次，并在结束时停止并删除 `boxes-podman-test-<pid>` 容器、清理临时工作目录；
如果中途 panic，可能残留容器，需要手工 `podman rm -f`。

## 复用与自研边界

- MCP 协议、服务端 `ServerHandler`、Streamable HTTP 服务与本地会话管理：复用官
  方 `rmcp` 的 `StreamableHttpService`、`StreamableHttpServerConfig` 与
  `LocalSessionManager`；HTTP 路由与 UDS 监听复用 `axum` 与 `core::daemon` 的
  套接字绑定，只补 `SO_PEERCRED` 提取与租户路径授权。
- 容器 API：复用 `bollard` 0.22（Docker 兼容层，连接时协商 API 版本）和
  `bollard` 的 exec/create/inspect/list/remove 类型；不自造模型或 Podman 客户端。
- 配置：复用 `figment` 解析环境变量（与 core 一致的方式）；
  base64 用 `base64`，指纹用 `sha2`。
- MCP 工具定义与参数 schema：复用 rmcp 的 `#[tool]` / `#[tool_router]` /
  `Parameters<T>` 与 `schemars`，工具参数直接使用带 `JsonSchema`/`Deserialize` 的
  结构体（`ShellArgs`、`fs::*Args`），不自造 schema 生成或分派。
- 自研部分仅为项目独有编排：租户校验、容器规格与标签/指纹、生命周期与对账、
  空闲回收、shell wrapper 与会话表、fs 路径校验。未自造 JSON-RPC 服务器或终端
  屏幕模拟。

## 已知限制与待确认点

1. **隔离强度**：rootless Podman 共享内核，适合作为单用户沙盒；恶意多租户需要
   microVM 等更强边界。
2. **租户粒度**：当前租户 = 一个容器 + 一个工作目录；同租户多个 agent/会话共享
   fs 与进程，彼此不隔离。租户默认归属运行 `boxes serve` 的用户（按 uid 授权），
   租户应代表用户、会话还是 agent 仍待确认。
3. **镜像与软件清单**：默认 `debian:12-slim`；`almalinux:10-minimal` 等需确认
   `/bin/sh`、`sleep infinity` 与 `setsid` 是否可用。镜像更新时需预载或允许拉取。
4. **网络策略**：默认完全断网；可配置单个受控网络名，但没有 per-tenant 网络
  allowlist/代理，也没有密钥注入机制。默认断网与受控出网策略待确认。
5. **cgroups 委托**：容器不设资源配额（不写 `memory`/`nano_cpus`/`pids_limit`/
   `ulimits`），沙盒容器共享系统内存与 CPU。
6. **SELinux `:Z`**：默认开启以适配 Fedora bootc；非 SELinux 主机或宿主目录不
   希望被重标记时设 `IRIS_BOXES__SELINUX_RELABEL=false`。
7. **fs 并发与 TOCTOU**：已改用 `openat2` + 目录 FD 逐段打开，I/O 基于已打开
   的 FD（不再检查路径后再按路径打开），显著缩小了同一用户下的符号链接竞态窗口。
   残留风险主要是服务端配置的宿主根路径本身；容器进程若能重命名/替换整个工作
   目录仍需宿主层权限保护。
8. **大文件读取**：`fs_read` 用 `offset`/`limit` 分页（文本按行、二进制按字节），
   一次读整份文件内容再切片；没有人为字节上限，`truncated` 表示还能继续分页。
9. **守护进程重启**：优雅退出会停止已知租户容器（保留容器与工作目录，下次启动
   对账接管）；异常崩溃时容器和其中后台进程可能继续运行，下次启动对账会接管或
   清理容器，内存中的会话表丢失。
10. **Podman API 兼容性**：默认单测只用 mock；真实 Podman 的 exec 流、`userns=keep-id`
    与网络模式需在目标 Podman/bootc 上跑 `#[ignore]` 集成测试确认。
11. **传输与鉴权**：只提供本地 Unix 套接字（固定 0660，可配
    `IRIS_BOXES__SOCKET_DIR` 用于跨 UID 接入）上的 Streamable HTTP MCP，没有
    TCP 监听、多用户鉴权或 OAuth；租户绑定走 URL 路径，不是外部公开协议。跨
    UID 接入还要在 `IRIS_BOXES__TENANTS` 里显式授权对方的 uid，套接字权限本身
    不放宽租户访问。
12. **持久化**：未使用 SQLite；状态由 Podman 标签 + 宿主工作目录派生。快照/
    备份工作目录、删除租户、磁盘配额尚未实现。
