# boxes 组件契约 PRD

> 适用范围：`crates/boxes`（沙箱容器执行、`shell`/`fs_*` MCP、HTTP 沙箱管理路由）。
> **归属澄清**：`sandbox_list`/`sandbox_create`/`sandbox_info`/`sandbox_delete` 是宿主（`app`）聚合层工具，**不是** boxes MCP 工具；「`default` 沙箱始终存在、不可删除」也是宿主策略，不是 boxes crate 内不变量。

## 1. 定位与不变量

1. **一租户一容器**：租户名 `tenant` 对应容器 `boxes-<tenant>` 与宿主机持久目录 `<workspace_root>/<tenant>`（挂载到容器 `/workspace`）。
2. **工作目录即沙箱边界**：沙箱内 `fs_*` 相对路径根为 `/workspace`（也接受 `/workspace/...` 前缀），拒绝越界与 symlink 逃逸。
3. **容器默认加固**：非特权、drop 全部 capabilities、`no-new-privileges`、默认禁网、只读根文件系统、受限 tmpfs。
4. **后端能力白名单**：`ContainerBackend` trait 只暴露容器/ exec 白名单操作，不开放任意镜像挂载或特权参数。
5. **租户之间会话与文件隔离**：每租户独立的 `StreamableHttpService` + `LocalSessionManager`；后台 shell 会话表按租户隔离。

## 2. 配置与引擎接线契约

`boxes::config::Config` 关键项：
- `engine_endpoint`（`unix://...` 绝对路径、`npipe://`（仅 Windows）、`ssh://[user@]host[:port]`（`ssh-engine` 特性））与 `engine_cli` **互斥**（同时设置报错）；都空时回落默认 Podman socket（`unix://$XDG_RUNTIME_DIR/podman/podman.sock`，或 `unix:///run/user/<uid>/podman/podman.sock`）。明文 `tcp://` 拒绝。
- `engine`：`auto` / `podman` / `docker`。socket 模式下 `auto` 探测 `/version` components；**显式指定与探测不一致直接启动报错**。CLI 模式 `connect` 先执行 `<cmd> --version` 探活。
- `engine_timeout_secs`：bollard 请求超时，默认 0 = 不限。
- `image`：默认镜像（桌面 `app` 默认 `docker.io/library/debian:12-slim`，`IRIS_APP__SANDBOX_IMAGE` 可覆盖）。
- `workspace_root`：必须绝对路径、不含 `:` 或 NUL；默认 `~/.agents/boxes/workspaces`（桌面 `app` 为 `<data>/boxes/workspaces`）。租户目录创建权限 `0700`。
- `reaper_interval_secs`（默认 60）与 `idle_ttl_secs`（默认 1800 秒 = 30 分钟，`idle_ttl_secs` 必须 > 0）。
- `shell.default_timeout_secs`：默认 **0（不限）**。调用方 `timeout_secs` 为 0 或省略也代表不限。

## 3. 接入方式、路由与鉴权契约

### 3.1 入口函数

| 入口 | 签名要点 | 说明 |
| --- | --- | --- |
| `daemon::http_router` | `(backend: Arc<DaemonBackend>, tenants: HttpTenants, token: impl Into<HttpToken>) -> Router` | 宿主直接 `.nest("/boxes", router)` 的标准方式（桌面 `app` 即用此方式） |
| `embed::serve_tcp_embedded` | `(config, listener: TcpListener, options: EmbeddedOptions { token, tenants }, shutdown) -> Result<(), EmbeddedError>` | 自带 `prepare` → 连引擎 → `Service::new` → `reconcile` → `spawn_reaper` → axum serve 全流程 |
| `embed::serve_with_backend` | 同上传入 `Arc<dyn ContainerBackend>` | 注入自定义后端（测试/mock） |
| `daemon::router` / `serve_unix` | UDS 路由（仅 `/tenants/{tenant}/mcp`） | 独立 UDS 守护进程入口 |

嵌入校验（`prepare`）：拒绝上游转发模式 `upstream.url`；`token` 非空且无空白/控制字符；`tenants` 非空或 `allow_all=true`；清除 `config.http` 里文件态配置后重新 `config.validate()`。

### 3.2 TCP `http_router` 路由与错误码

所有路由统一经过 `guard_http_token`：必须带 `Authorization: Bearer <token>`（`HttpToken::Memory` 或 `File(EndpointToken)`），失败 `401` + `WWW-Authenticate: Bearer`。Host 头白名单为 `localhost` / `127.0.0.1` / `::1`。

| 方法 | 路径 | 行为 |
| --- | --- | --- |
| ANY（MCP Streamable HTTP） | `/tenants/{tenant}/mcp` | 校验 tenant 格式与 `tenants.allows` 后交给该租户独立 MCP 服务 |
| GET | `/sandboxes` | 按 `tenants.allows` 过滤返回 `SandboxInfo[]` |
| POST | `/sandboxes` | body `{tenant}`，创建沙箱，返回 `SandboxInfo` |
| DELETE | `/sandboxes/{tenant}` | 删除容器与工作目录（不可恢复），返回 `{tenant, deleted: true}` |

错误码：tenant 非法 `400`；不在 `HttpTenants` 允许范围 `403`；请求体超过 4 MiB 返回 `413`；上游模式访问非上游租户或访问 `/sandboxes` 管理路由返回 `403`/`501`（访问非上游租户 403、上游模式调本地管理 501）；内部锁错误 `500`；`DELETE /sandboxes/{tenant}` 有活跃 exec 时当前返回 **`400`**（`service` 返回错误字符串，HTTP 层映射为 400，未改码前测试按 400 断言）；删除合法但当前不存在的租户幂等返回 `200`（`deleted: true`）。

### 3.3 TCP 嵌入 vs UDS 独立模式的授权差异（契约必须分清）

| 维度 | TCP HTTP 模式（`http_router` / 桌面嵌入） | UDS 模式（`router` / `serve_unix`） |
| --- | --- | --- |
| 凭据 | 每个请求校验 Bearer `HttpToken` | **不校验 Bearer** |
| 租户授权依据 | `HttpTenants { tenants, allow_all }`（`allow_all=true` 允许任意合法租户名） | `TenantAccess`：默认只允许守护进程自身 uid；配置了 `uids` 则严格按 uid 列表 |
| uid 校验 | **不做 `SO_PEERCRED` uid 校验**（TCP 对端无 peer uid 语义） | 每个请求校验 `PeerUid`（`SO_PEERCRED`），不只是 initialize 时校验 |
| 桌面 `app` 实际参数 | `HttpTenants::new([], allow_all=true)` + 宿主随机内存 `boxes_token`；安全完全依赖 Bearer token | 不使用 |

## 4. 沙箱 MCP 工具契约（恰好 8 个）

boxes MCP 只暴露 `shell` 与 7 个 `fs_*`，共 **8** 个工具（测试断言见 `mcp.rs:252-266`）。除 `shell` 外参数均 `#[serde(deny_unknown_fields)]`。

### 4.1 `shell`

参数：`action*`（`run`/`output`/`send`/`kill`/`list`）、`command?`、`mode?`（`background` **默认** / `foreground`）、`session?`（默认 `default`）、`timeout_secs?`、`input?`、`raw?`（默认 false）、`lines?`。

| 规则 | 契约 |
| --- | --- |
| 前后台模式 | `background` 立刻返回会话名；`foreground` 等待进程结束返回退出码与输出（桌面界面沙箱工具卡里的前台输出形如 `退出码: N\n标准输出:\n...\n标准错误:\n...`） |
| 会话命名 | 空值回落 `default`；只允许 ASCII 字母、数字、`_`、`-`、`.`。同名会话仍 running 时报错（须先 `kill` 或换名）；已结束则清理后可重用 |
| `output` | 读会话输出尾部；`lines` 省略返回缓冲内全部；附带 running / `exited(code)` 状态与丢弃字节提示 |
| `send` | 必须给 `input`；会话已结束报错；`raw=false` 且末尾无换行时自动补 `\n` |
| `kill` | 先 TERM 整个进程组再 KILL（按 pid 文件定位），随后从会话表移除；已结束也返回明确文案 |
| `list` | 无会话返回提示；有会话每行 `name\tbackground\tstatus` |
| 超时 | `timeout_secs` 0 或省略 = 不限；超时杀掉容器内进程组并返回超时说明；执行中可被 `Cancel` 取消（`biased` select 优先取消） |
| 输出缓冲 | **每会话/每次前台调用上限 1 MiB** 环形缓冲（只保留尾部，超出部分标注丢弃字节数） |
| 进程组 | wrapper `setsid` 起独立进程组；`kill_process_group` 整组清理 |
| 活跃保护 | 前台与后台会话都持 `ActiveExecGuard`；有活跃 exec 时 TTL reaper 不回收、HTTP `DELETE` 拒绝删除 |

### 4.2 `fs_*`（7 个）

| 工具 | 参数 | 行为契约 |
| --- | --- | --- |
| `fs_read` | `path*`、`offset?`（文本行号 / base64 字节偏移，默认 0）、`limit?`、`encoding?`（`auto` 默认 / `text` / `base64`） | 文本按行分页可拼回；含 NUL 或非 UTF-8 自动 base64；拒越界与 symlink 逃逸 |
| `fs_write` | `path*`、`content*`、`encoding?`（`utf8` 默认 / `base64`） | 自动建父目录；拒写 symlink 与 `/workspace` 外路径 |
| `fs_list` | `path?`（默认 `.`）、`recursive?`（默认 false）、`max_depth?` | `recursive=false` 等价 `max_depth=0`；`max_depth=1` 深入一层；不给 `max_depth` 遍历全部；不跟随 symlink |
| `fs_stat` | `path*` | 返回类型、大小、是否 symlink |
| `fs_mkdir` | `path*` | 自动建父目录；已存在返回 `created=false` |
| `fs_remove` | `path*`、`recursive?`（默认 false） | 非空目录须 `recursive=true`；不能删除 `/workspace` 本身；删 symlink 只删链接本身 |
| `fs_edit` | `path*`、`old_string*`、`new_string*`、`replace_all?`（默认 false） | UTF-8 文本替换；`replace_all=false` 时要求 `old_string` 恰好出现一次 |

## 5. `Service` 生命周期契约

- **容器名、标签与规格指纹**：容器名 `boxes-<tenant>`；标签 `iris.boxes.managed=true`、`iris.boxes.tenant=<t>`、`iris.boxes.spec=<fp>`。`spec_fingerprint` 对固定前缀 + tenant + workspace + image + read_only_root + network_mode + selinux_relabel + user + keepalive 做 SHA-256 取前 16 hex；规格变化则重建容器。
- **容器加固默认值**：`read_only_root=true`、`network_mode="none"`（禁止设为 `host`）、`cap_drop=["ALL"]`、`security_opt=["no-new-privileges"]`、`privileged=false`；Podman 附加 `userns=keep-id`、`--user <uid:gid>`；tmpfs `/tmp`（`noexec,nosuid,nodev`）与 `/run`（`nosuid,nodev`）；工作目录 `/workspace`，保活命令 `["sleep","infinity"]`。SELinux 重标签 `selinux_relabel=true` 默认开启（Podman 挂载 `rw,Z`，其他 `rw`）。
- **租户名规则**：非空、≤64 字符，首字符 ASCII 字母或数字，其余允许字母数字与 `_ -`（禁止 `.`、`/`、空白、`..`）。
- **懒就绪 `ensure_ready`**：调用沙箱工具时若容器未就绪自动 `ensure_container`：先快路径 `inspect` 复核 running + 容器名 + 三个标签；否则在 `lifecycle` 锁内慢路径建工作目录/重建/启动容器。容器被外部停掉后下次调用自动拉起；**不接管非 boxes 标签的同名容器**（报冲突）。
- **启动 `reconcile`**：只处理带 `iris.boxes.managed=true` 标签的容器——标签合法、tenant 合法、容器名与规格名一致且 spec 指纹一致则接管（`adopted`），其余删除（`removed` / 失败计 `failed` 留待下次）。**绝不触碰无管理标签的用户容器**。独立进程先绑 UDS 单实例锁再 `reconcile`，避免多实例互相误删。
- **TTL reaper**：`spawn_reaper(service, interval)`，`MissedTickBehavior::Skip` 且**跳过第一次 tick**（防启动瞬间扫描）；每拍对每个租户在锁内二次确认「无活跃 exec 且 `now - last_active >= idle_ttl`」后停并删容器（保留宿主机工作目录！），清会话表并在锁外触发 `on_tenant_reaped` 回调。
- **关闭与删除的区别（关键）**：
  - `Service::shutdown`（含 `app` 退出）：**只停容器，不删容器、不删工作目录**，下次启动可接管。
  - TTL `reap_idle`：停并删容器（释放资源），**不删工作目录**，会话表清空。
  - `delete_sandbox` / HTTP `DELETE /sandboxes/{t}`：有活跃 exec 拒绝；停并删容器**同时 `remove_dir_all(workspace)` 删除宿主机工作目录**（不可恢复）。

## 6. 宿主层包装契约（`app` 对 boxes 的使用规则）

1. `app` 当前在 `host.rs` 直接使用 `Service::new` + `reconcile` + `create_sandbox("default")` + `spawn_reaper` + `http_router` nest `/boxes`（不调用 `serve_tcp_embedded`）。
2. `default` 保证由宿主实现：启动时尝试 `create_sandbox("default")`；宿主工具 `sandbox_delete` 对空名或 `"default"` 直接拒绝。
3. 宿主 `sandbox_*` 工具（`sandbox_list`/`sandbox_create`/`sandbox_info`/`sandbox_delete`）直接调进程内 `boxes_service`；沙箱内执行工具 `shell`/`fs_*` 通过宿主聚合 MCP 转发到 `/boxes/tenants/<tenant>/mcp`。
4. **沙箱按名路由契约（已有基础，本轮加作用域约束）**：宿主为 `boxes` 工具 schema 注入可选参数 `sandbox`（字符串，默认取当前作用域默认沙箱）。转发前用 `boxes::tenant::validate_tenant` 校验沙箱名，从参数对象中剥离 `sandbox` 后按当前作用域允许范围转发；前端工具条在非默认沙箱时显示 `沙箱:<名>` 标签。
5. **只挂本地回环，不挂对端端口**：桌面 `/boxes/*` 与宿主内置的 `sandbox_*` / 沙箱 `shell`/`fs_*` 转发逻辑只在本机回环路由与回环会话作用域 MCP 上可达。对端 HTTPS 监听器**绝不**直接挂载 `/boxes` 路由；对端模型想调用沙箱工具，只能通过对端会话专属 MCP 作用域按 `tool_policy` 间接获得。
6. **沙箱参数按会话作用域约束**（目标规则）：
   - 本机会话作用域：`sandbox` 参数先过 `validate_tenant` 格式校验，再过当前作用域 `sandbox_allow` 检查：`sandbox_allow=None`（本机默认）表示允许所有合法沙箱名，缺省 `sandbox` 用作用域 `default_sandbox`（初始 `"default"`）；若 `sandbox_allow=Some(list)` 则显式 `sandbox` 必须在 `list` 内（不在则返回参数越权错误），随后才路由到对应 `/boxes/tenants/<sandbox>/mcp`（或进程内等价服务）并剥掉该参数。
   - 对端会话作用域：仅当该对端 `tool_policy` 授予沙箱工具时才挂载 `shell`/`fs_*`；该对端唯一允许使用的沙箱名取自 `peers.db` 的 `sandbox` 列（默认 `peer-<peer_id 前12位>`，校验 `validate_tenant` 且不为 `"default"`）。模型省略 `sandbox` 时路由到该沙箱；显式传入的 `sandbox` 不等于该名字时**直接返回工具参数越权错误**（不静默改写到别的目录）。宿主在授予该对端沙箱权限时确保该专属沙箱已创建（或复用 `ensure_ready` 懒就绪）。
7. **管理工具隔离与子代理继承**：`sandbox_list`、`sandbox_create`、`sandbox_info`、`sandbox_delete` 只对本地会话作用域开放；对端会话**永不**挂载这四个管理工具（即使对端 `tool_policy` 误配也不挂）。本地 `delegate` 子代理复用父会话作用域的沙箱工具与 `sandbox_allow` 限制，不单独扩大沙箱范围。不同对端专属沙箱之间共享容器引擎与镜像，但 `/workspace` 宿主机目录与容器互相隔离（复用第 1 节一租户一容器不变量）。

## 6.1 范围外说明：浏览器自动化不在 boxes 沙箱内

本项目的「浏览器自动化 + U盾/证书 + 刷脸登录」**不经过 `boxes` 沙箱容器**，也不在容器里做 USB/摄像头设备透传；它由宿主在主机操作系统上直接运行原生 Chromium/Chrome 进程并用 CDP 控制（契约见 `docs/prd/browser.md`）。因此 `boxes` 的 `ContainerSpec` 与配置**不引入** USB 设备透传、浏览器 profile 镜像或 VNC 端口发布字段，保持沙箱容器模型简单。

## 7. 验收方式

1. 工具表测试断言恰好 8 个工具（`shell` + 7 `fs_*`）；参数 schema 校验非法字段被拒。
2. 授权测试：TCP 无 token 401、错租户 `allow_all=false` 时 403；UDS 非授权 uid 被拒。
3. 隔离测试：不同租户的会话表与 `/workspace` 文件互不可见。
4. 生命周期测试：`reconcile` 不动无标签容器；有活跃 exec 时不被 TTL 回收也不可 `delete_sandbox`；`shutdown` 保留目录、HTTP `DELETE` 连目录删除。
5. 输出上限测试：超过 1 MiB 的 stdout 保留尾部并给出丢弃提示；前台默认 `timeout_secs=0` 不做隐式超时截断。
6. 多会话与对端沙箱隔离验收（目标）：对端 A 与对端 B 各自被授予默认沙箱工具时分别落在 `peer-...` 两个不同租户，文件互不可见；对端 A 显式传 `sandbox="default"` 返回越权错误；对端作用域工具列表不含 `sandbox_create`/`sandbox_delete`，对端 HTTPS 端口直连 `/boxes/...` 返回 404。
