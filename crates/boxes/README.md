# boxes

`boxes` 是 the-iris 的 rootless Podman 沙盒服务（原 toolbox，改名以避免与
`core::Toolbox` 混淆）。它按租户管理容器，以 MCP 服务器形式向智能体暴露
`shell` 与 `fs_*` 工具；infer 的会话环境交给 boxes。

## 架构

```text
MCP 客户端 --Streamable HTTP over Unix 套接字--> boxes serve
        URL 路径 /tenants/{tenant}/mcp（套接字权限固定 0660，不可配置）
                          |
        每个请求按 SO_PEERCRED 校验对端 uid 能不能用路径里的租户
                          |  bollard（Docker 兼容 API）
                          v
              用户 rootless podman.socket
                          |
        每租户一个容器 boxes-<tenant>
        宿主目录 ~/.agents/boxes/workspaces/<tenant> --> /workspace
```

- `boxes serve`：守护进程，监听 Unix 域套接字（权限固定 `0660`，不可配置；要换目录
  用 `IRIS_BOXES__SOCKET_DIR`），在 `/tenants/{tenant}/mcp` 上提供 Streamable HTTP
  MCP，按租户懒创建容器，定时回收空闲容器（回收成功后同时移除该租户的 MCP
  路由与旧会话表，下次请求重建）。启动时先绑定套接字（单实例锁，活着的监听会报
  “已在监听” 并退出）再按标签对账清理孤儿容器，对账中单个容器删除失败只记录并
  继续启动，不会把已经运行的实例的容器删掉。
- 客户端用 `http://localhost/tenants/<tenant>/mcp` 作 URL、通过该 Unix 域套接字
  连接（例如 `core::tool::mcp::McpConfig` 的 `url` + `socket`）。每个请求先校
  验路径里的租户 id，再按连接方的 Unix peer credentials（`SO_PEERCRED`）校验它
  有权访问该租户；拒绝时分别返回 400 与 403。uid 从每条已接受的连接套接字
  读取（不是从监听套接字，也不是从 URL/请求头），不能用 URL 或请求头伪造，
  也不是只在 `initialize` 时校验。工具参数里没有租户选项，模型无法选择或越权
  访问其他租户容器。
- 每个租户一套 `rmcp` 的 `StreamableHttpService` 与 `LocalSessionManager`：会话
  id 只在所属租户内有效；请求体上限由 boxes 显式设成 4 MiB
  （`StreamableHttpServerConfig::with_max_request_body_bytes`），不依赖上游默认
  常量漂移，超限返回 413，不会无限缓冲。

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

校验发生在 MCP 握手与任何业务操作之前：无权访问的请求返回 403（不是关闭连接），
不会创建容器、不会碰宿主目录。租户 id 自己仍然只当标识用，不参与授权判定，
但长度上限 64 个字符（输入校验，防止宿主目录/容器名/路由表无限增长，不是推理限制）。

## 用法

```sh
# 启用 rootless Podman 用户套接字（长期运行还需要 loginctl enable-linger <user>）
systemctl --user enable --now podman.socket

# 预先准备镜像（默认不自动拉取）
podman pull docker.io/library/debian:12-slim

# 或者：把镜像存成归档烘进镜像/本地文件，运行时无需访问网络
podman save -o ~/.agents/boxes-image.tar docker.io/library/debian:12-slim
IRIS_BOXES__IMAGE_ARCHIVE=~/.agents/boxes-image.tar boxes serve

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
| `IRIS_BOXES__ENGINE` | 容器引擎种类：`auto`（套接字模式按 `/version` 探测，命令行模式按命令名推断）、`podman`、`docker` | `auto` |
| `IRIS_BOXES__ENGINE_ENDPOINT` | 引擎套接字端点：`unix://...` 或绝对路径、`npipe://...`、`ssh://[user@]host[:port]`。与 `ENGINE_CLI` 二选一（都配报错；都不配回落到默认本地 podman 套接字） | 空（回落 `unix://$XDG_RUNTIME_DIR/podman/podman.sock`，否则 `unix:///run/user/<uid>/podman/podman.sock`） |
| `IRIS_BOXES__ENGINE_CLI` | 引擎命令行（按 ASCII 空白切分），例如 `podman`、`docker`、`wsl -d iris-app -u iris podman`；由 boxes 自己调 CLI 并解析输出。与 `ENGINE_ENDPOINT` 二选一；不能为空或含控制字符 | 空 |
| `IRIS_BOXES__ENGINE_TIMEOUT_SECS` | 引擎请求/子命令超时，秒；`0` 表示不限 | `0` |
| `IRIS_BOXES__IMAGE` | 租户容器镜像 | `docker.io/library/debian:12-slim` |
| `IRIS_BOXES__ALLOW_IMAGE_PULL` | 本地缺镜像时是否自动拉取 | `false` |
| `IRIS_BOXES__IMAGE_ARCHIVE` | 自带镜像归档（docker-archive tar，如 `podman save` 产出）路径，`~` 展开；空表示不用归档 | 空 |
| `IRIS_BOXES__WORKSPACE_ROOT` | 租户工作目录根（挂到 `/workspace`） | `~/.agents/boxes/workspaces` |
| `IRIS_BOXES__IDLE_TTL_SECS` | 空闲多久后回收容器（秒） | `1800` |
| `IRIS_BOXES__REAPER_INTERVAL_SECS` | 清理任务运行间隔（秒） | `60` |
| `IRIS_BOXES__READ_ONLY_ROOT` | 容器根文件系统只读 | `true` |
| `IRIS_BOXES__NETWORK_MODE` | 容器网络模式（禁止 `host`） | `none` |
| `IRIS_BOXES__SELINUX_RELABEL` | 挂载工作目录时加 SELinux `:Z` | `true` |
| `IRIS_BOXES__SHELL__DEFAULT_TIMEOUT_SECS` | 前台默认超时（秒，`0` 表示不限），调用方可用 `timeout_secs` 覆盖 | `0` |
| `IRIS_BOXES__TENANTS` | 租户授权，JSON 映射（见下） | `{}` |
| `IRIS_BOXES__HTTP__LISTEN` | 可选的对外 HTTP（回环 TCP）监听地址（如 `127.0.0.1:4723`）；空不开 | 空 |
| `IRIS_BOXES__HTTP__TENANT` | 对外 HTTP 端点的固定/主租户 id（与 `HTTP__TENANTS` 取并集） | 空 |
| `IRIS_BOXES__HTTP__TENANTS` | 额外允许访问的租户 id 列表（JSON 数组） | `[]` |
| `IRIS_BOXES__HTTP__ALLOW_ALL_TENANTS` | 允许访问任意合法租户（多沙箱管理用；上游转发模式不能开） | `false` |
| `IRIS_BOXES__HTTP__TOKEN_FILE` | 对外 HTTP 端点 Bearer 凭据文件（0600/0400 普通文件）；开了 `HTTP__LISTEN` 时必须配置 | 空 |
| `IRIS_BOXES__UPSTREAM__URL` | 上游 boxes MCP 端点；配置后进入转发模式（不连引擎、只服务上游那个租户） | 空 |
| `IRIS_BOXES__UPSTREAM__TOKEN_FILE` | 上游端点 Bearer 凭据文件（0600/0400 普通文件） | 空 |
| `IRIS_BOXES__UPSTREAM__TENANT` | 上游端点上的租户 id；与 `HTTP__TENANT` 同设时必须一致 | 空 |

对外 HTTP 端点（给 `iris-app` 的沙盒面板经回环端口访问）每个请求都要求
`Authorization: Bearer <凭据>`，不按 `SO_PEERCRED` 校验；租户边界由允许列表
（`HTTP__TENANT` + `HTTP__TENANTS`）或 `HTTP__ALLOW_ALL_TENANTS` 决定；UDS 端点仍按
`TENANTS` 的 uid 规则工作。

同一对外 HTTP 端点还提供多沙箱管理接口（同一份 Bearer 凭据）：

- `GET /sandboxes` → `[{tenant, container, running}]`（工作目录里已有的合法租户 +
  带管理标签容器的租户，按租户名排序；列表按允许范围过滤）
- `POST /sandboxes` body `{"tenant":"name"}` → 建工作目录并立即创建（或接管）容器，
  返回 `SandboxInfo`
- `DELETE /sandboxes/{tenant}` → 还有活跃命令时拒绝；否则停删容器、移除路由与会话、
  删除工作目录（不可恢复）

上游转发模式（`UPSTREAM__URL`）不提供这三个管理接口（返回 501）：转发只服务上游那个
租户，管理应在真正的 boxes 服务上做。

租户授权默认不需要配置（只有守护进程自身的 uid 能用任何租户）；跨 UID 接入时用
`IRIS_BOXES__TENANTS`：

```sh
# 允许列出的 uid 访问该租户；没列出的租户仍然只允许守护进程自身的 uid。
IRIS_BOXES__TENANTS='{"iris":{"uids":[1000,999]}}'
```

其它变量举例：

```sh
# 套接字接线（bollard）
IRIS_BOXES__ENGINE=auto \
IRIS_BOXES__ENGINE_ENDPOINT=unix:///run/user/1000/podman/podman.sock \
IRIS_BOXES__IMAGE=docker.io/library/almalinux:10-minimal \
IRIS_BOXES__NETWORK_MODE=none \
IRIS_BOXES__SHELL__DEFAULT_TIMEOUT_SECS=300 \
boxes serve

# 命令行接线（调 CLI；这里是在 WSL 发行版里跑 rootless podman）
IRIS_BOXES__ENGINE_CLI='wsl -d iris-app -u iris podman' \
IRIS_BOXES__ALLOW_IMAGE_PULL=true \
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
- 默认 `allow_image_pull = false`：本地缺少镜像时报错并提示先 `podman load` /
  预载镜像、配置 `IRIS_BOXES__IMAGE_ARCHIVE` 或允许拉取，避免守护进程静默
  访问网络。设为 `true` 才允许按需拉取。

### 自带镜像归档（不访问网络）

`IRIS_BOXES__IMAGE_ARCHIVE` 指向一个 docker-archive tar（例如 `podman save`
产出），适合把沙箱镜像烘进镜像或本地文件。运行时镜像获取顺序固定为：

1. 本地已有镜像（`inspect_image`）→ 直接用，不导入也不拉取；
2. 本地没有、归档非空且文件存在 → 套接字后端用 bollard 的 `import_image` 把归档
   以流的形式上传到 `/images/load`（不把整份归档读进内存），命令行后端跑
   `<cli> load -i <归档>`；完成后都再查一次镜像，确认目标镜像真的在本地，全程
   不访问网络；
3. 归档未配置或文件不存在 → 才回退到现有的 `allow_image_pull` 拉取逻辑；
4. 都不行 → 报错，文案同时提示 `podman load`/预载镜像、配置
   `IRIS_BOXES__IMAGE_ARCHIVE` 与 `allow_image_pull = true`。

归档存在但导入失败（文件损坏、不是 tar、归档里没有目标镜像）直接报错，
**不静默回退拉取**（即使 `allow_image_pull = true`）：配了归档就是明确要求
不访问网络，导入失败应暴露出来。默认 `image_archive` 为空时行为与之前完全
一致。导入请求的超时与取消沿用 `engine_timeout_secs` 的 client 超时与任务
取消（与其它 Podman 请求一致）。

## 嵌入模式（宿主进程内跑）

`iris-app` 是单进程的桌面端，不把 `boxes` 当子进程拉起来，而是直接调用
`boxes::embed` 在自己的 tokio 运行时里跑同一套服务：

```rust
use boxes::embed::{EmbeddedOptions, HttpTenants, serve_tcp_embedded};

let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
serve_tcp_embedded(
    config,                       // 与 `boxes serve` 同一份 Config
    listener,                     // 宿主自己申请的回环端口
    EmbeddedOptions {
        token,                    // 内存 Bearer 凭据，不落盘
        tenants: HttpTenants::new(Vec::<String>::new(), true), // 或列出具体租户
    },
    shutdown_future,              // 宿主的退出信号
)
.await?;
```

与 `boxes serve` 的差别只在装配，路由、鉴权、租户隔离、MCP 会话与沙箱管理全部复用
同一份 `crate::daemon`：

- **只开回环 TCP**：端口由宿主 `TcpListener::bind` 后传入；不绑 Unix 域套接字
  （配置里的 `socket_path` 不参与，也不会删它）。
- **内存 token**：Bearer 凭据由宿主用 `EmbeddedOptions.token` 直接给（`HttpToken::memory`，
  校验规则与凭据文件一致：非空、无空白与控制字符；比较用 `core::config::bearer_matches`
  的常量时间比较），不读 `IRIS_BOXES__HTTP__TOKEN_FILE`。
- **不装信号处理**：也不读 `IRIS_BOXES__HTTP__*` 的监听地址与凭据文件（这两项是
  `boxes serve` 自己的 TCP 端点配置；嵌入模式会先抹掉它们再跑统一的 `Config::validate()`）。
  上游转发（`IRIS_BOXES__UPSTREAM__URL`）在嵌入模式里直接报错：嵌入就是进程内的真
  boxes，应直连容器引擎。
- **生命周期归宿主**：传进来的 `shutdown` future 到时先 `service.shutdown()` 停掉
  租户容器（保留工作目录，下次启动可接管），再返回 `Ok(())`；后台空闲回收 task 在
  退出时 abort。启动对账（`reconcile`）与 `boxes serve` 一致。
- `Config::validate()` 仍要求 `socket_path` 非空；嵌入模式不读它，默认值即可，无需另设。

`serve_tcp_embedded` 按 `config.engine_target()` 自己连引擎；宿主已经连好引擎（或要
注入 mock 后端）时用 `serve_with_backend(config, backend, listener, options, shutdown)`。
`boxes serve` 的 `main.rs` 行为不受影响：irisOS 单元与 CLI 用法照旧走 UDS（加可选
`IRIS_BOXES__HTTP__*` 的 TCP）。

## 引擎接线：套接字或命令行

容器的访问方式与引擎种类解耦成两件事：

1. `IRIS_BOXES__ENGINE`：`auto` / `podman` / `docker`，决定容器规格差异（Podman 用
   `userns=keep-id` 与 SELinux `:Z`，Docker 省掉这两项）与启动日志。`auto` 在套接字
   模式按 `/version` 的组件名探测、在命令行模式按命令名推断；显式值在套接字模式
   与探测结果不一致时启动报错，而不是带错语义跑。
2. 接线方式二选一：

| 方式 | 配置 | 说明 |
| --- | --- | --- |
| 套接字（bollard） | `ENGINE_ENDPOINT` | `unix://...` 或绝对路径（rootless podman / Linux Docker）、`npipe:////./pipe/docker_engine`（Windows 上的 Docker Desktop）、`ssh://user@host[:port]`（远端 Docker 引擎，经本机 `ssh` 连，需 Unix 上的 `ssh-engine` 特性） |
| 命令行（CLI） | `ENGINE_CLI` | `podman`、`docker`，或带前缀的 `wsl -d iris-app -u iris podman`；由 boxes 调 CLI 并解析输出（`inspect` 的 JSON、`ps --format {{.ID}}`、`run -d` 的 argv、`exec` 的管道与退出码），不需要本进程能直接打开套接字 |

两个都配会被拒绝（`IRIS_BOXES__ENGINE_ENDPOINT 与 IRIS_BOXES__ENGINE_CLI 只能配置一个`），
都不配回落到默认本地 rootless podman 套接字。exec 的输出分块与退出码两种后端都用
bollard 的 `LogOutput` 与 `ExecInspectResponse` 类型；命令行后端自己起子进程并读
`podman exec` / `docker exec` 的输出。

- **另一个 boxes 的 MCP HTTP 服务**（irisOS 侧可选转发层；`iris-app` 设置界面不暴露它）：
  `IRIS_BOXES__UPSTREAM__URL` + `TOKEN_FILE` + `TENANT`。这是转发模式：本进程不连引擎、
  不做启动对账与空闲回收，只服务上游那个租户，把 `tools/list` 与 `tools/call` 原样
  转发给上游 boxes（复用 `core::McpServer`），工具错误与取消都透传。适合把多台机器
  串成一层代理，或让 irisOS 里的 infer 只看到本机 boxes 入口。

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
  下划线和连字符，长度最多 64 个字符（输入校验，不是推理限制，避免宿主目录、
  容器名与路由表被超长名字无限撑大）；拒绝 `.`、`/`、空白与 `..`。租户 id 用于
  容器名 `boxes-<tenant>`、标签、宿主工作目录名，避免路径穿越与标签注入。
- **租户授权**：租户既是命名空间也是授权边界。URL 路径里的租户 id 只是请求，
  能不能用看连接方的 `SO_PEERCRED` uid：默认只允许守护进程自身的 uid；
  `IRIS_BOXES__TENANTS` 里的 `uids` 非空时完全按列表校验。详见上面「租户是命名空间，
  也是授权边界」。
- **一租户一容器**：每租户宿主持久工作目录
  `<workspace_root>/<tenant>`（权限 `0700`）挂到容器 `/workspace`；容器是易失
  资源，工作目录是持久数据。配置变化（镜像、网络、挂载等）会改变规格指纹，
  下次使用时重建容器，工作目录保留。
- **懒创建**：第一次工具调用时才确保容器存在；同一租户并发请求由生命周期锁
  串行化，不会重复创建。每次工具调用都会向后端对账缓存的容器状态，并校验
  managed / tenant / spec 标签：容器被外部停止或删除、或者同名容器不是 boxes
  管理或标签不符时，会清掉缓存并走 `ensure_container`（非 boxes 同名容器拒绝
  接管/删除，旧规格重建，外部停止/删除则启动或重建）。ensure_ready 重建或外部
  重启/重启容器后会清空旧会话表；慢路径结束后重新取映射里的当前状态并返回它
  （空闲回收可能已把旧状态移出映射，别的请求又建了新状态），保证调用方后续的
  后台会话记在当前状态上；exec 遇到 `ContainerNotFound` 会重试一次
  `ensure_ready`，兜住与空闲回收/外部操作的竞态。
- **空闲回收**：守护进程按 `reaper_interval_secs` 周期检查，超过 `idle_ttl_secs`
  没有活跃 exec 且无工具调用的租户会被 stop + remove 容器，工作目录保留。前台
  命令与运行中的后台会话都计入活跃。回收成功后清空该租户会话表，并通知 daemon
  移除对应 MCP 路由（已在处理中的请求继续归属旧服务实例直到结束，新请求重新建立
  路由与空会话表）。stop/remove 失败时保留租户状态、会话与路由，下个周期重试，
  只有真正写回回收才计入回收列表并触发移除。回收器拿到租户生命周期锁后会
  再确认映射里仍是快照里的那个状态（同一份 `Arc`）：快照之后状态被回收或被
  别的请求换掉时跳过，不会按旧状态停掉新状态正在用的容器，也不会把新状态
  移出映射。
- **启动对账**：先绑定套接字拿到单实例锁，再对账：`serve` 启动时查询带管理标签
  的全部容器（含已停止）：租户标签合法、容器名匹配且规格指纹与当前配置一致的
  容器被接管；其余带管理标签的孤儿容器被删除，单个删除失败只记录并继续启动，
  留给下次对账。只处理带 `iris.boxes.managed=true` 的容器，绝不碰宿主上其他
  容器；同名但非 boxes 管理的容器会报错拒绝接管/删除。
- **会话表**：后台 shell 会话按租户放在守护进程状态里，同一租户的多个 MCP 连接
  共享；不同租户互不可见。容器被回收、重建或外部停止/删除后旧会话表会被清空。

## MCP 工具

工具执行失败返回 `CallToolResult::error` 文本（以「错误:」开头）；参数结构使用
`deny_unknown_fields`，传入 `tenant` 等未知字段会报字段校验错误。工具定义、schema
与 `call_tool` 分派全部由 rmcp 的 `#[tool]` / `#[tool_router]` /
`#[tool_handler]` 宏生成（不手写分派）：工具执行错误是带「错误:」前缀的错误文本；
参数反序列化失败沿用 rmcp 的 `CallToolResult::error` 文本；未知工具沿用上游
JSON-RPC `invalid_params` 错误。

### `shell`

在租户容器内通过 `podman exec`（bollard exec API）执行命令，工作目录 `/workspace`。

- `action=run` 且默认 `mode=background`：立即返回会话名与提示。
- `mode=foreground`（`timeout_secs`，默认不限，`0` 也不限）：等待结束，返回退出码、
  `标准输出:`、`标准错误:`。stdout/stderr 各自保留尾部，单次调用内存上界固定为
  1 MiB（保护共享守护进程，不是推理类限制；超过时输出里标注丢弃字节数，可改用
  重定向到文件或后台会话分次读）。超时会在容器内按进程组杀掉命令并返回超时提示。
- `action=output`：读会话输出尾部（`lines` 可调；不给就返回当前保留的全部）；
  后台会话输出存在有界环形缓冲里，只保留尾部 1 MiB，丢弃开头的字节会在输出前
  标注（同样不是推理类限制，是共享守护进程的固定内存上界）；会话结束后附带状态行
  （`[会话已结束，退出码 N]`，退出码未知时是 `[会话已结束]`）。
- `action=send`：写标准输入；默认自动补换行，`raw=true` 按原样写入。
- `action=kill`：按 pid 文件杀掉容器内进程组；成功后才把会话从会话表移除（结束已
  结束的会话也会移除）；后端杀进程失败时保留会话并报错，可稍后重试。
- `action=list`：列出会话、类型与状态：`running`、`exited(code)`（已知退出码）、
  `exited`（已结束但退出码未知）。

实现细节：每条命令由 wrapper 启动，wrapper 在容器 `/tmp/boxes-<pid>-<n>/pid`
记录 pid/pgid，并优先用 `setsid -w` 建立独立进程组（进程退出码由 setsid 透传）。
前台超时与调用取消（`KillGuard` 析构时异步触发）都会尽力在容器内终止该进程组，
避免后台进程泄漏；`start_exec` 本身也放进取消 `select!`，取消落在启动期间也会
去杀进程组。`KILL_SCRIPT` 对 pid 文件做有限重试（最多约 1 秒，短间隔），
避免 wrapper 还没写 pid 文件时静默退出导致“已取消但命令继续跑”。后台会话结束时
通过 `inspect_exec` 取退出码，轮询响应取消。

### `fs_*`

所有 fs 工具只能访问工作目录 `/workspace`（即宿主上的租户工作目录），不是任意
容器系统文件访问工具。路径参数只允许相对路径，也接受 `/workspace/...` 前缀；
绝对路径出界、`..`、NUL 会被拒绝。

- `fs_read`：`path`、可选 `offset`/`limit`、`encoding=auto|text|base64`。文本按行
  分页（`offset` 行偏移，默认 0；`limit` 行数，不给读到文件末尾）；二进制自动或显式按
  base64 返回（`offset`/`limit` 为字节，不给 `limit` 读到文件末尾）。读取是在已
  打开的 FD 上按区间定位、文本逐块扫描边读边数行，不会把整份大文件 `read_to_end`
  进内存；单次响应内容内存上界 1 MiB（保护共享守护进程，不是推理类限制），
  超过时只返回这一页并置 `truncated=true`，用 `offset` 继续翻页。文本 `content`
  原样保留选中行的换行符（`\n` 与 `\r\n` 不归一、末尾换行不丢）：空文件
  `total_lines=0`，末尾换行不额外算空行，最后一行没有换行时也原样返回；按
  `offset` 翻页拼接后的内容与文件逐字节一致，`total_lines` 是真实行数。`size`
  是原文件字节数。单行超过上界时会报错并提示用 `encoding=base64` 按字节分页。
- `fs_write`：`path`、`content`、可选 `encoding=utf8|base64`。自动创建父目录；
  默认编码 UTF-8；拒绝写入符号链接、目录与 FIFO/设备等特殊文件；使用同目录临时
  文件 + `renameat` 原子替换，失败不留半写文件（替换后文件权限按 umask 默认，
  与 `core::safe_fs::write_atomic_at` 一致）。
- `fs_edit`：`path`、`old_string`、`new_string`、可选 `replace_all`。默认要求
  `old_string` 唯一匹配，否则报错；只编辑 UTF-8 文本；流式扫描并写临时文件，
  成功后原子替换，失败不改原文件也不留临时文件。
- `fs_list`：`path`（默认 `.`）、`recursive`（默认 false）、`max_depth`（递归时
  最多进入的子目录层数）。`recursive=false` 等价于 `max_depth=0`，只列目标目录
  自身这一层（此时忽略传入的 `max_depth`）；`recursive=true` 时 `max_depth=0` 也
  只列目标目录自身一层，`max_depth=1` 再进入一层子目录（列出直接子项之外，再
  列出子目录的直接子项），`max_depth=n` 依此类推，不给 `max_depth` 就遍历全部
  层级。起点路径是工作目录内的符号链接目录时会跟随目标（逃逸仍拒绝）；递归
  遍历不跟随子项里的符号链接目录（按 `symlink` 列出）。全量返回，不分页。
- `fs_stat`：返回 `kind`、`size`、`symlink`；符号链接会校验目标不逃逸工作目录。
- `fs_mkdir`：自动建父目录；已存在的目录返回 `created=false`。
- `fs_remove`：删除文件/目录；非空目录必须显式 `recursive=true`（递归删除复用
  `core::safe_fs::remove`）；不能删除工作目录本身；符号链接只删除链接本身。

安全实现路径：宿主工作目录由每租户的 bind mount 与容器 `/workspace` 共享，
fs 工具直接操作该宿主目录，而不是走 Podman archive API（避免 tar 历史安全问题
与整目录传输开销，也与「宿主直接操作租户
工作目录」的 v1 主路径结论一致）。语法层先拒绝 `..`、出界绝对路径与 NUL；再从
可信工作目录 FD 出发，用 `openat2`（`RESOLVE_BENEATH` / `NO_SYMLINKS` / `O_NOFOLLOW`）
逐段打开，所有实际 I/O 都基于已打开的 FD，不在路径检查后再按路径重开。写入/创建
拒绝符号链接；删除符号链接只删除链接本身；删除目录树与原子写（`write_atomic_at`）
都复用 `core::safe_fs`，不在 boxes 里重复实现。

为什么路径解析不用 `tokio::fs`：`openat2` 是目录 FD 相对的，`tokio::fs` 只有按路径
的 API，做不到 `RESOLVE_BENEATH`/`O_NOFOLLOW` 的边界，也做不到「先按 FD 打开、再在
同一 FD 上读写」的防竞态做法。因此路径解析用 `rustix` 的 `openat2` 同步完成，文件
内容读写也基于已打开的 FD（在 `spawn_blocking` 里流式读写）；目录遍历与递归删除
同样是 FD 相对的系统调用，放进 `spawn_blocking` 跑。

## 测试

默认测试不依赖 Podman、容器或网络，使用内存 mock 后端、真实宿主临时目录（验证
文件与符号链接行为）以及真实 Unix 域套接字上的 Streamable HTTP MCP 客户端：

```sh
cargo test -p boxes
```

覆盖：租户校验（含 64 字符长度上限）、配置解析与环境变量覆盖（含
`IRIS_BOXES__IMAGE_ARCHIVE` 与 `~` 展开）、镜像获取决策顺序（本地已有不导入
不拉取、缺镜像时归档存在则只导入不拉取、归档不存在且允许拉取时回退拉取、
归档不存在且不允许拉取时报明确错误、归档导入失败不静默回退拉取）、
容器规格安全默认
（纯函数检查创建 body）、容器生命周期（懒创建、复用、同一租户并发 `ensure_ready`
只创建一次容器、TTL 回收、活跃 exec 保护、外部停止/删除后恢复、快路径标签校验、
回收失败重试与状态保留、孤儿对账与非管理容器保护、对账单个删除失败继续启动、
重建/外部删除后清会话表、空闲回收与新请求并发后 `ensure_ready` 返回映射里的
当前状态（会话不落在已脱表的旧状态上）、回收器遇到已换掉的状态时不停新状态
容器、空闲回收后 daemon 移除租户路由且可重建、退出停止）、
shell 参数校验与前后台会话管理（mock exec 输出/输入/kill、超时 kill、超时为 0 不限、
取消守卫、start_exec 取消竞态、inspect_exit 取消、ContainerNotFound 重试、输出内存
上界与丢弃标注、KILL_SCRIPT 对 pid 文件有限重试）、fs 拒绝穿越与符号链接逃逸、
写入 FIFO 立刻报错不挂起、原子写/编辑失败不留半写或临时文件、稀疏大文件按区间读取、
内存上界分页与单行超限提示、文本精确保留末尾换行/CRLF/空文件/无末尾换行且分页
拼接与原文一致、`fs_list` 对根内符号链接目录的行为与 `max_depth` 0/1/None 语义、
小文件全量读取与递归列举、base64 往返、MCP 工具调用与错误文本、租户隔离（处理器
绑定、文件与会话互不可见、拒绝 tenant 参数）、Unix 套接字权限、租户路径校验、每个
请求按 SO_PEERCRED 校验 uid（默认只允许守护进程自身 uid、允许列表校验、无权请求
返回 403）、超大请求体返回 413。

真实 Podman 测试共三处（`crates/boxes/tests/podman.rs`、`backend/engine.rs` 与
`mcp.rs` 内的端到端测试），默认跳过（没设环境变量时直接返回 ok，`cargo test` 不会
失败），统一由 `IRIS_BOXES_TEST_PODMAN=1` 门控，变量名统一为 `IRIS_BOXES_TEST_*`：
`IRIS_BOXES_TEST_PODMAN`、`IRIS_BOXES_TEST_PODMAN_SOCKET`（也兼容
`IRIS_BOXES__ENGINE_ENDPOINT`）、`IRIS_BOXES_TEST_IMAGE`、
`IRIS_BOXES_TEST_ALLOW_PULL`。需要本机 rootless Podman 套接字与本地镜像（默认不拉取）；
先确保 `podman.socket` 可用并预载镜像，再运行：

```sh
podman pull docker.io/library/debian:12-slim
IRIS_BOXES_TEST_PODMAN=1 cargo test -p boxes -- --nocapture

# 指定套接字/镜像，或允许按需拉取：
IRIS_BOXES_TEST_PODMAN=1 \
IRIS_BOXES_TEST_PODMAN_SOCKET=unix:///run/user/1000/podman/podman.sock \
IRIS_BOXES_TEST_IMAGE=docker.io/library/alpine:3 \
IRIS_BOXES_TEST_ALLOW_PULL=1 \
cargo test -p boxes -- --nocapture
```

这些测试用真实容器验证 `podman exec` 的前台/后台 shell 与 `fs_write` / `fs_read`，
并在结束时停止并删除 `boxes-podman-test-<pid>` 容器、清理临时工作目录；
如果中途 panic，可能残留容器，需要手工 `podman rm -f`。

SELinux enforcing 的宿主（例如 irisOS bootc 镜像）上，工作目录挂载靠产品默认的
`IRIS_BOXES__SELINUX_RELABEL=true`（`:Z`）才能让容器读写；真实 Podman 测试也用这个
默认。测试已在 bootc 真机里用烘进镜像的 `quay.io/fedora/fedora-minimal:42` 跑通（不拉网）：

```sh
IRIS_BOXES_TEST_PODMAN=1 \
IRIS_BOXES_TEST_IMAGE=quay.io/fedora/fedora-minimal:42 \
IRIS_BOXES_TEST_ALLOW_PULL=0 \
cargo test -p boxes -- --nocapture
```

## 复用与自研边界

- MCP 协议、服务端 `ServerHandler`、Streamable HTTP 服务与本地会话管理：复用官
  方 `rmcp` 的 `StreamableHttpService`、`StreamableHttpServerConfig`（显式设
  `max_request_body_bytes` 与 Host 白名单）与 `LocalSessionManager`；`call_tool` /
  `list_tools` 分派由 `#[tool_handler]` 宏生成，不手写分派或匹配上游错误文案。
  HTTP 路由与 UDS 监听复用 `axum` 与 `core::daemon` 的套接字绑定，只补
  `SO_PEERCRED` 提取与租户路径授权。
- 容器 API：复用 `bollard` 0.22（Docker 兼容层，连接时协商 API 版本）和
  `bollard` 的 `CreateExecOptions`、`LogOutput`、`StartExecResults`、
  `ExecInspectResponse` 等上游 exec/create/inspect/list/remove 类型；不为 mock 另造
  同名请求/输出/状态类型，只在 `StartExecResults` 外配一个 `ExecHandle` 带上 exec id
  （查退出码要用）。mock 后端也是同一套 bollard 类型的内存实现。
  镜像归档导入直接用 bollard 的 `import_image`（`POST /images/load`）与
  `body_try_stream`，归档文件用 `tokio_util::io::ReaderStream` 流式送入（复用
  workspace 已有的 `tokio-util` 依赖，不新引 crate）。
- 文件与路径安全：复用 `core::safe_fs` 的 `openat2` 路径校验、`open_file_*`、
  `stat`、`write_atomic_at` 与 `remove`；`rustix` 只用于 boxes 内的原子替换临时
  文件/`renameat` 与测试。
- 配置：复用 `figment` 解析环境变量（与 core 一致的方式）；
  base64 用 `base64`，指纹用 `sha2`。
- MCP 工具定义与参数 schema：复用 rmcp 的 `#[tool]` / `#[tool_router]` /
  `#[tool_handler]` / `Parameters<T>` 与 `schemars`，工具参数直接使用带
  `JsonSchema`/`Deserialize` 的结构体（`ShellArgs`、`fs::*Args`），不自造 schema
  生成或分派。
- 自研部分仅为项目独有编排：租户校验、容器规格与标签/指纹、生命周期与对账、
  空闲回收、shell wrapper 与会话表、fs 路径校验。未自造 JSON-RPC 服务器或终端
  屏幕模拟。
- 嵌入模式（`boxes::embed`）：不复用新的 HTTP 栈，`http_router` / `serve_tcp` /
  `spawn_reaper` / `DaemonBackend::local` 全部用 `crate::daemon` 同款；只补一层
  `HttpToken`（凭据文件或内存凭据）——因为 `core::config::EndpointToken` 只能从
  0600/0400 文件加载、字节不公开，而嵌入模式要在内存里给凭据；内存路径直接用
  `core::config::bearer_matches` 的常量时间比较，不自写比较逻辑。

## 已知限制与待确认点

1. **隔离强度**：rootless Podman 共享内核，适合作为单用户沙盒；恶意多租户需要
   microVM 等更强边界。
2. **租户粒度**：当前租户 = 一个容器 + 一个工作目录；同租户多个 agent/会话共享
   fs 与进程，彼此不隔离。租户默认归属运行 `boxes serve` 的用户（按 uid 授权），
   租户应代表用户、会话还是 agent 仍待确认。
3. **镜像与软件清单**：默认 `debian:12-slim`；`almalinux:10-minimal` 等需确认
   `/bin/sh`、`sleep infinity` 与 `setsid` 是否可用。镜像更新时需预载、换归档
   （`IRIS_BOXES__IMAGE_ARCHIVE`）或允许拉取。归档导入后只在本地缺镜像时触发，
   已有同规格容器可能仍用旧镜像，换镜像需配合镜像名变更或重建容器。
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
8. **大文件读取与输出内存上界**：`fs_read` 用 `offset`/`limit` 分页（文本按行、
   二进制按字节），在已打开的 FD 上按区间流式读取，不把整份文件读进内存；文本
   `content` 保留原始 `\n`/`\r\n` 与末尾换行，各页按 `offset` 拼接后与文件逐字节
   一致；单次响应内容上界 1 MiB，超出时 `truncated=true`，继续用 `offset` 翻页。
   后台 shell 输出环形缓冲与前台 stdout/stderr 也各自保留尾部 1 MiB 并标注丢弃
   字节数。`fs_list` 全量返回不分页，`max_depth` 按进入的子目录层数计：0 只列
   目标目录自身一层（等价 `recursive=false`），1 再进入一层子目录，不给就全部层级。
   这些固定内存上界是保护共享的 boxes 守护进程不被单租户 OOM，不是推理类限制
   （不限制命令、时长、步数或上下文窗口）。
9. **守护进程重启**：优雅退出会停止已知租户容器（保留容器与工作目录，下次启动
   对账接管）；异常崩溃时容器和其中后台进程可能继续运行，下次启动对账会接管或
   清理容器，内存中的会话表丢失。
10. **Podman API 兼容性**：默认单测只用内存 mock 与真实临时目录/UDS，不依赖 Podman。
    真实 Podman 集成测试共三处（`crates/boxes/tests/podman.rs`、`backend/podman.rs`
   与 `mcp.rs`）统一由 `IRIS_BOXES_TEST_PODMAN=1` 门控，没设时直接跳过；exec 流、
   `userns=keep-id`、网络模式、启动后 inspect 确认 running、先 `ensure_image` 再删
   旧容器等路径只有真实环境能端到端验证，需在目标 Podman/bootc 上运行
   （`IRIS_BOXES_TEST_PODMAN_SOCKET`、`IRIS_BOXES_TEST_IMAGE`、
   `IRIS_BOXES_TEST_ALLOW_PULL` 可覆盖套接字、镜像与拉取）。
   镜像归档导入的真实 `/images/load` 流式上传细节（tar 格式、Podman 对
   `import_image` 的响应流）同样只有真实 Podman 能验证；默认单测用 mock 只覆盖
   决策顺序、错误文案、导入调用记录与失败不回退拉取。
11. **传输与鉴权**：只提供本地 Unix 套接字（权限固定 0660，不可配置；可用
    `IRIS_BOXES__SOCKET_DIR` 换目录以便跨 UID 接入）上的 Streamable HTTP MCP，
    没有 TCP 监听、多用户鉴权或 OAuth；租户绑定走 URL 路径，不是外部公开协议。跨
    UID 接入还要在 `IRIS_BOXES__TENANTS` 里显式授权对方的 uid，套接字权限本身
    不放宽租户访问。启动顺序固定为先绑定套接字（单实例锁，活着的监听报已经监听
    并退出）再按标签对账清理孤儿容器；租户空闲回收后 daemon 移除对应路由与旧
    会话表，在新请求时重建。
12. **持久化**：未使用 SQLite；状态由 Podman 标签 + 宿主工作目录派生。快照/
    备份工作目录、删除租户、磁盘配额尚未实现。
13. **已固定的输入与实现约束**：租户 id 上限 64 个字符（输入校验，不是推理
    限制）；`fs_list` 的 `max_depth` 0/1/None 语义与 `fs_read` 文本保留原始换行
    见上文；这些约束与真实 Podman 测试门控（`IRIS_BOXES_TEST_PODMAN=1`，默认
    跳过）都已落实现并补了单测。
