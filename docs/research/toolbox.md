# the-iris toolbox 调研报告（只读）

**核实说明**：本次只读检查，未修改任何文件，未创建容器。当前 Delta 环境是 Fedora 44 Toolbx 容器（不是 irisOS bootc 主机），本机有 nix 安装的 podman 6.2.1，`podman info` 实测为 `rootless=true cgroups=v2 mgr=systemd net=netavark`，`/etc/subuid` 含 `ruofeng:100000:65536`；但未实际启动容器，也未在 bootc 上验证 systemd 用户单元。文中标记：`[核实]` 来自源码、文档或元数据；`[建议]` 设计判断；`[待确认]` 需拍板。

---

## 结论先行

1. **推荐路线**：用 Rust 写一个独立的 toolbox MCP 服务（暂名 `toolboxd`），通过 **rootless Podman** 管理容器：
   - MCP 协议用现有依赖 **`rmcp`**（3.12/3.13，Apache-2.0）；
   - Podman API 用 **`bollard`** 0.22（Apache-2.0，Podman 一等支持），不用已偏旧的 `podman-api`；
   - 一个租户一个固定配置容器 + 持久工作目录卷；shell 走 `podman exec`，fs 先限制在租户工作目录；
   - 部署为 bootc 上的 systemd 用户服务（专用普通用户 + linger + 用户 `podman.socket`）。
2. **可直接复用的最大块**：the-iris 已有 `rmcp` 客户端封装（`crates/iris-core/src/tool/mcp.rs`）和 `khala` 的 `rmcp` Unix 套接字服务端模式；接入 toolbox 不需要新写客户端适配。
3. **不建议直接用**：`container-use`（已归档）、`podman-mcp-server`（容器管理工具，不是租户 shell/fs）、Docker MCP Gateway（MCP 服务器容器网关，不是租户沙箱）、`podman-api`（版本旧）、`the-machine` 的自写 MCP。
4. **最大风险**：rootless Podman 是共享内核隔离，不是强安全边界；MCP 服务持有 Podman socket 等价持有该用户的完全控制权，绝不能把任意 Podman 参数或 socket 暴露给租户/模型。

---

## 1. 现成 MCP 沙盒/工具服务器调研

### 1.1 外部项目

`[核实]` 版本、许可证、状态来自以下来源：

| 项目 | 语言 / 许可证 | 维护状态 / 版本 | 能力与隔离边界 | 作为 toolbox 的结论 |
|---|---|---|---|---|
| 官方 MCP filesystem server | TypeScript；Apache-2.0 | npm `@modelcontextprotocol/server-filesystem` 2.4.3（2026-12-11）；官方参考实现，README 明确“非生产级” | stdio；允许目录白名单、读写/列目录/移动/搜索/元数据、`--read-only`；隔离只靠路径校验，无容器边界 | 可作为“每租户一个文件 MCP 子进程”复用（需 Node 运行时），或借鉴工具面；不提供 shell、多租户、容器隔离。来源：[仓库](https://github.com/modelcontextprotocol/servers)、[npm](https://www.npmjs.com/package/@modelcontextprotocol/server-filesystem) |
| 官方 MCP 参考服务器全集 | 多语言 | 持续维护 | 当前参考集：Everything、Fetch、Filesystem、Git、Memory、Sequential Thinking、Time；**没有官方 shell/exec 服务器** | shell 能力必须社区方案或自建。来源：[servers README](https://github.com/modelcontextprotocol/servers) |
| `g0t4/mcp-server-commands` | TypeScript，MIT | 0.8.2（2026-04），约 238 stars | 单工具 `run_process`，`command_line`（shell）或 `argv` 直调，支持 stdin；直接在宿主执行，无沙箱 | 工具 schema 可借鉴；可放进容器用 `podman exec -i` 跑，但依赖 Node，且只有一次性命令无持久会话。来源：[GitHub](https://github.com/g0t4/mcp-server-commands) |
| `wonderwhy-er/DesktopCommanderMCP` | TypeScript，MIT | 0.3.6（2026-12），约 10.6k stars | 终端控制、进程管理、文件搜索/编辑、长任务、Office/PDF 等；依赖多，宿主执行，无隔离 | 功能太重，不适合作为租户沙箱；最多借鉴“终端+进程管理”的工具语义。来源：[GitHub](https://github.com/wonderwhy-er/DesktopCommanderMCP) |
| `dagger/container-use` | Go，Apache-2.0 | **已归档，不再维护** | MCP stdio；每 agent 一个容器 + git 分支；工具包括 `environment_create`、`environment_run_cmd`、`environment_file_read/write/edit/list/delete`、`environment_checkpoint`、`environment_add_service` 等；基于 Dagger，依赖 Docker/git | 已归档，不能依赖；但“工具面 + 容器/分支生命周期”可直接借鉴。来源：[GitHub](https://github.com/dagger/container-use) |
| `superradcompany/microsandbox` | Rust，Apache-2.0 | 活跃但 README 标注 beta；约 9k stars | 可嵌入 Rust SDK + `msb` CLI + MCP server；OCI 镜像跑在 microVM（Linux 需 KVM），fork/快照、网络 allowlist、secrets 不进入 VM | **唯一成熟的 Rust 沙盒库选项**；若宿主有 KVM 且要更强隔离可替代 Podman；不满足“以 rootless Podman 为核心”的架构约束。来源：[GitHub](https://github.com/superradcompany/microsandbox) |
| `e2b-dev/runtime` | Go 为主，Apache-2.0 | 活跃；E2B Cloud 与 Embed 自托管 | Firecracker microVM，快照恢复、pause/resume、控制面+节点编排、模板构建；需要 KVM，Docker Compose/K8s 部署 | 部署形态重，和 rootless Podman 目标不符；只作隔离方案参考。来源：[GitHub](https://github.com/e2b-dev/runtime) |
| `docker/mcp-gateway` | Go，MIT | 活跃 | 把 MCP 服务器跑在隔离 Docker 容器里，网关聚合工具；stdio/SSE/streaming；secrets、OAuth、profiles、调用日志；需要 Docker Engine | 可借鉴“网关 + 容器化 MCP server”模式；不是租户 shell 沙箱，依赖 Docker 而非 Podman。来源：[GitHub](https://github.com/docker/mcp-gateway) |
| `manusa/podman-mcp-server` | Go，Apache-2.0 | 0.0.15（2026-02），约 89 stars | stdio / Streamable HTTP / SSE；工具：`container_inspect/list/logs/remove/run/stop`、`image_build/list/pull/push/remove`、`network_list`、`volume_list`；后端支持 libpod API 或 CLI；**没有 exec/fs 工具** | 不能当租户 toolbox；`container_run` 对模型暴露权限过大。可参考其 API/CLI 自动探测实现。来源：[GitHub](https://github.com/manusa/podman-mcp-server) |
| OpenAI Codex Linux sandbox | Rust，Apache-2.0 | 活跃；`codex-linux-sandbox` 是 codex 仓内 crate | bubblewrap 做文件系统/命名空间隔离 + seccomp + `PR_SET_NO_NEW_PRIVS`；旧 Landlock 路径保留；含 TCP 透明代理等 | 不是 MCP 也不是容器方案；可复用其思路或底层 crate：`bwrap`（LGPL-2.1-or-later）、`landlock`、`seccompiler`。来源：[README](https://github.com/openai/codex/blob/main/codex-rs/linux-sandbox/README.md) |
| Anthropic Sandbox Runtime（srt） | TypeScript，Apache-2.0 | 研究预览 beta | 用 `bwrap`（Linux）或 `sandbox-exec`（macOS）约束任意进程，代理做网络过滤；可用来包裹本地 MCP 服务器；无容器/多租户 | 可在宿主侧给工具箱 MCP 进程再加一层，但不是租户容器方案。来源：[GitHub](https://github.com/anthropic-experimental/sandbox-runtime) |
| `jonra/agentbox` | Rust，Apache-2.0 | 0 stars，2026-11 创建，实验性 | libkrun microVM 的轻量 Docker 替代，带 MCP server，主要面向 macOS（Linux 需 KVM + 自建 libkrun） | 不成熟，不建议作为依赖；仅作“Rust + MCP + 沙盒”参考。来源：[GitHub](https://github.com/jonra/agentbox) |

`[核实]` 另外搜到多个同名 `agentbox`（如 Docker+gVisor 的 Node 项目 `agentboxes`、TS 聊天沙盒 `thecodacus/agentbox`、`TwillAI/agentbox-sdk`），彼此无关，均不是成熟标准件。

### 1.2 本机 `~/Coding` 相关项目

- **`~/Coding/iRIS/智瞳`（最有价值的本地先例）** `[核实]`
  - `crates/iris-gateway/src/sandbox.rs`：按用户 get-or-spawn 沙箱；空闲回收 30 分钟、每分钟 reaper；容器名 `iris-sbx-{user}-{uuid}`；`podman/docker run -i --rm --network bridge --memory --cpus --pids-limit`，挂载 `-v home:/home/u:Z`；另有 `recycle` 只杀容器、保留用户卷。
  - 它用宿主 CLI 驱动 Podman，容器内长期跑 `localcode acp` 作为 in-container agent；说明“用户卷持久 + 容器可重建 + 空闲回收”这套模式在产品里已验证过。但旧实现开了 `--network bridge`、`/dev/fuse` 和 `CAP_SYS_ADMIN`（为 sshfs），新 toolbox 不应照搬。
  - `images/iris-sandbox/`：`Containerfile` 基于 `debian:12-slim`，预装大量 CLI/Python/办公/取证工具；`build.sh` 构建镜像并把镜像内 `/etc/iris-sandbox/manifest` 导出到宿主供审计。
  - `mcp_bridge.rs`、`fs_tunnel.rs`：桌面 daemon 的 MCP 桥与 FUSE 文件直通，可作为“宿主能力注入容器”的旧方案参考，但复杂度高。
- **`~/Coding/thinking-machine`（同主题设计，未实现）** `[核实]`
  - `docs/design.md` §5.6：容器即工具箱、一次一容器（`podman run --rm`）、只挂载任务工作目录、cgroup 配额、镜像内置软件清单可审计；§10 安全边界：最小权限、systemd 沙箱、写边界白名单、预算+cgroup 双熔断。
  - `.pi/tower/jobs/f8-toolbox/prompt.md`：任务书明确 rootless podman、`--read-only`、网络默认关闭、`std::process::Command` 不拼 shell、路径规范化、缺少 podman 必须报错不降级。
  - `crates/tm/src/cli/toolbox.rs`：只有 CLI 参数骨架，执行处仍报 `[待办]`，**尚未实现**。
  - 注意：这里设计是“一次一容器”，与本次需求描述“一个租户一个容器”语义不同，需要确认。
- **`~/Coding/pi-rs`（可借鉴的 Rust 工具实现）** `[核实]`
  - `crates/pi-tools/src/{bash,read,write,edit,grep,find,ls}.rs`：一次性 shell（进程组 kill、超时、输出尾部截断）与文件工具；`crates/pi-mcp` 是 `rmcp` 客户端封装。
  - 仓库根目录无 LICENSE 文件，Cargo.toml 也未写 license 字段，**不能直接复制代码**；可参考 schema 与截断策略。
- **`~/Coding/the-machine`** `[核实]` 自写了 2025-03-26 最小 JSON-RPC MCP 服务；不符合 the-iris “不造轮子”规则，不建议复制。

### 1.3 Rust 侧可直接用的库

`[核实]`
- **`rmcp`**（Apache-2.0）：workspace 已是依赖；`Cargo.toml` 写 `3.12`，实际 `Cargo.lock` 解析为 **3.13.0**。3.12 特性包含 `server`、`macros`、`transport-async-rw`、`transport-io`、`transport-streamable-http-server`（含 `StreamableHttpService`，可直接挂 axum/tower）、`auth`、`transport-streamable-http-client-unix-socket` 等。来源：[docs.rs 3.12 features](https://docs.rs/crate/rmcp/3.12.0/features)。
- **`bollard` 0.22.0**（Apache-2.0，2026-11-30）：异步 Docker/Podman 客户端；`Docker::connect_with_podman_defaults()` 自动探测 `$DOCKER_HOST` → rootless Podman socket → 系统 Podman socket → Docker socket；支持 `create_exec`/`exec_start` 流式、`download_from_container`/`upload_to_container` archive、镜像拉取/构建。来源：[crates.io](https://crates.io/crates/bollard)、[docs.rs](https://docs.rs/bollard/latest/bollard/struct.Docker.html)。
- **`podman-api` 0.11.0**（MIT，2026-02）：原生 libpod API 客户端；README 自述目标 libpod API v4.5.1，上一版 0.10.0 在 2023 年，明显落后于 Podman 6.x，不建议作主客户端。
- **`microsandbox` Rust SDK**（Apache-2.0）：可 `cargo add`，但依赖 KVM，不是 Podman。
- **`bwrap` / `landlock` / `seccompiler`**：给 MCP 服务或 sidecar 做额外宿主侧约束时可复用。

---

## 2. rootless Podman 工程细节

### 2.1 libpod / Docker 兼容 API

`[核实]` 来源：[podman-system-service(1)](https://docs.podman.io/en/stable/markdown/podman-system-service.1.html)、[socket activation 文档](https://github.com/containers/podman/blob/main/docs/tutorials/socket_activation.md)、[Podman API](https://docs.podman.io/en/latest/_static/api.html)。

- 入口：`podman system service`，可作 systemd socket 激活服务。
  - rootless 默认 socket：`unix://$XDG_RUNTIME_DIR/podman/podman.sock`。
  - rootful 默认：`unix:///run/podman/podman.sock`。
  - 用户单元 `podman.socket`：`ListenStream=%t/podman/podman.sock`、`SocketMode=0660`；`podman.service` 内 `Delegate=true`，`ExecStart=... podman system service`。`ExecStart` 未传 `--time`，默认 5 秒空闲超时；空闲后 API 服务退出，下次连接由 socket 重新拉起。
  - **只支持一个监听 socket**。
  - 文档明确警告：**API 赋予调用者 Podman 的全部能力，等同于以运行 API 的用户执行任意代码**；不要把 socket 暴露到网络，保持 Unix socket + 仅本人可访问。
- API 分层：Docker 兼容层（文档写支持 Docker v1.40 API）；Podman 原生 libpod API（当前为 v6.x）。两者都有版本前缀，但服务端不会拒绝不支持的版本号，客户端需协商/固定版本。
- 关键端点：
  - 容器：`POST /containers/create`、`POST /containers/{name}/start`、`stop`、`kill`、`DELETE`、`wait`、`GET json`、`logs`、`top`、`stats`、`changes`。
  - exec：`POST /containers/{name}/exec` 创建；`POST /exec/{id}/start` 启动并可选 attach 流（stdin/stdout/stderr，Tty=true 分配 PTY）；`POST /exec/{id}/resize`；`GET /exec/{id}/json` 查退出码。**exec 会话在退出 5 分钟后自动移除**。
  - 文件：`GET/PUT /containers/{name}/archive?path=...`，tar 流读写；libpod 也有 `/libpod/containers/{name}/archive`。
  - 镜像：`POST /images/create`（拉取）；`POST /build` 或 `POST /libpod/build`。
- systemd 用户启用：`systemctl --user enable --now podman.socket`；开机不登录也要运行用户服务需 `loginctl enable-linger <user>`。

### 2.2 容器生命周期、隔离与资源限制

`[核实]` rootless 前提与限制：

- 必须为用户配置 `/etc/subuid`、`/etc/subgid`；依赖非特权 user namespaces。
- 需要 cgroups v2 才能设置资源限制；默认用户会话只委托 `memory`、`pids` 控制器；要 `cpu/cpuset/io` 需在 `/etc/systemd/system/user@.service.d/` 加 `Delegate=cpu cpuset io memory pids`。上线前用 `podman info` 的 `Host.CgroupControllers` 验证。
- rootless 默认网络是 **pasta**（Podman 5.0+，需要 `passt` 包）；rootless 不能绑定 <1024 端口；rootless 存储默认在用户 home 下；每个用户独立镜像/容器存储。
- SELinux（bootc/Fedora 默认 enforcing）：bind mount 需 `:z`（共享）或 `:Z`（私有）重标记；`--userns=keep-id` 解决镜像内非 root 用户与宿主 uid 映射；不要对系统目录重标记，不推荐 `--security-opt label=disable`。
- 网络模式：`--network=none` 创建无接口网络命名空间，完全无网络；rootless 下跨租户网络隔离弱于 rootful；租户默认关网最稳。
- 镜像构建：rootless 用 Buildah 可构建；bootc host 可能无外网/无 registry 权限，推荐构建期预拉或把镜像 tar 打入 bootc 镜像，运行时只 `podman load`/本地标签。

`[建议]` 每租户容器默认参数：

```
--read-only
--tmpfs /tmp:rw,noexec,nosuid,nodev,size=256m
--tmpfs /run:rw,nosuid,nodev,size=64m
--mount type=bind,source=<租户工作目录>,target=/workspace,Z
--userns=keep-id --user 1000:1000
--cap-drop=ALL
--security-opt no-new-privileges
--security-opt seccomp=default（或自定义 profile）
--network=none（按策略显式开启受控网络）
--memory=<MB> --cpus=<N> --pids-limit=<P> --ulimit nofile=...
--label managed-by=the-iris-toolbox --label tenant=<tenant_id>
<image>@sha256:<digest>  sleep infinity（或 sidecar 入口）
```

禁止：`--privileged`、挂载宿主根/家目录、把 `podman.sock` 挂进租户容器、默认 `--cap-add SYS_ADMIN`。根只读后容器内安装包会失败；是否允许租户持久安装软件待确认。

**空闲回收** `[核实]` Podman 不提供容器空闲 TTL，必须自己写 reaper：记录每租户 `last_active`（工具调用时 touch），定时（如 60 秒）stop + remove 超过 TTL 的容器，保留卷；启动时用 label 过滤 `podman ps -a` 对账孤儿容器。iRIS 旧实现的 30 分钟 TTL + 60 秒 reaper 可直接沿用。执行中的 exec 必须计入活跃。

**文件读写与快照** `[核实]`：
- bind mount 最简单；注意 SELinux `:Z`、`--userns=keep-id`、路径规范化。
- archive API 适合访问容器内非挂载路径；但 tar 解包有安全史：**CVE-2026-17106**（Podman 已通过升级 go-archive v0.3.0 修复）与 Podman 5.8.7 的绝对符号链接回归（issue #29805）。必须校验路径、限制符号链接、及时升级 Podman。
- 快照/重建：若根只读，租户状态 = 工作目录卷；快照 = 复制/打包该目录。`podman commit` 不建议做常规租户备份。
- 镜像更新：固定 digest；重建容器不丢卷；`podman system df` 监控磁盘。

### 2.3 bootc 与 systemd 部署

`[核实]` 来源：[bootc Embedding Containers](https://fedora.gitlab.io/bootc/docs/bootc/embedding-containers/)、[podman-systemd.unit(5)](https://docs.podman.io/en/latest/markdown/podman-systemd.unit.5.html)。
- bootc 官方推荐用 **Quadlet** 声明容器化工作负载；rootless Quadlet 路径：`~/.config/containers/systemd/`、`/etc/containers/systemd/users/${UID}`、`/usr/share/containers/systemd/users/` 等；Quadlet 要求 cgroups v2。
- bootc 的 `/usr` 只读，Podman、工具链、systemd 单元、Quadlet 文件、预置镜像/软件都必须构建进 bootc 镜像；持久状态放 `/var`。
- 用户级 systemd 服务在无人登录时启动需 `loginctl enable-linger`。
- `[建议]` 在 bootc 镜像内创建专用普通用户（如 `toolbox`，配好 subuid/subgid），启用 linger；把 `podman.socket` 和 `toolboxd.service` 都做成该用户的 systemd 用户单元。

---

## 3. 多租户管理

`[核实]` 现有先例：
- **iRIS 旧实现**：租户 = 用户 UUID；`SandboxBroker` 按用户维护容器 map；每用户一个持久 home 卷；空闲 30 分钟回收；配置指纹变化自动重拉；`recycle` 杀容器保卷；每用户 `iris-skill` token 有 TTL。可直接借鉴（但它是 CLI 驱动，不是 API/MCP）。
- **thinking-machine**：一个子任务一个 `--rm` 容器，任务结束销毁；与“一个租户一个容器”不同。

`[建议]` 多租户模型：

1. **租户身份**：由鉴权结果派生稳定 `tenant_id`（用户/组织/工作区），**不能由工具参数传入**。MCP 会话/连接 ID 只是传输层。若同一用户下多个 agent 也需互不可见，tenant key 要包含 agent/workspace 维度，或额外提供按任务临时容器。
2. **映射**：持久化 `tenant_id → {container_name/id, volume_path, image_digest, last_active, created_at}`；容器打 label；daemon 重启后按 label 对账。容器是易失资源，卷是真实数据。
3. **并发**：容器可同时跑多个 `podman exec`；每租户生命周期互斥锁（防止并发 get-or-spawn 重复创建）；限制并发 exec 数与单次超时；同租户 fs 与 shell 并发写冲突需说明或串行关键操作。
4. **持久化与快照**：工作目录卷持久；租户可重建容器；快照 = 工作目录打包；删除租户 = 停容器 + 删卷（需显式操作与审计）。
5. **MCP 鉴权与路由**：
   - **stdio**：天然单租户；客户端启动时通过 env/配置传 tenant（MCP 2026-07-28 规定 stdio 不应走 OAuth）。适合本地各连一个租户进程；或做 `toolbox mcp` stdio 代理到常驻 daemon 的 Unix socket（复用 khala 的 `serve` + `mcp` 模式，socket 权限 0600）。
   - **Streamable HTTP**：多租户。MCP 2026-07-28 已移除协议级 session 和 GET 流；HTTP 端点应校验 `Origin`/`Host`（rmcp `StreamableHttpServerConfig` 的 `allowed_hosts` 默认只允许 loopback，`allowed_origins` 默认空表示不校验，生产要显式配置）；鉴权用 Bearer token（MCP 规范基于 OAuth 2.1，token→tenant 映射；内部只绑 localhost 时可先静态 token，但需明确这是偏离 OAuth 规范的简化）。
   - the-iris 现有 `iris-core/src/tool/mcp.rs` 已支持 stdio 与 HTTP、`authorization` 头和自定义 header、120 秒调用超时，可直接连 toolbox。

---

## 4. MCP 工具面

### 4.1 the-iris 已有代码（重要发现）

`[核实]`：
- `crates/iris-core/src/tool/mod.rs` 已定义一个 **`Toolbox`** 结构（本地工具集合：`DynamicTool` 列表 + `shell()` + `mcp(config)`），并注明“沙箱、系统调用限制不在这里做，交给 MCP 服务器所在的环境”。**这个命名与用户新架构的 toolbox 概念重叠，建议新服务换名或明确区分**。
- `crates/iris-core/src/tool/shell.rs`：`ShellTool`，工具名 `shell`，动作 `run/output/send/kill/list`，模式 `foreground/background/terminal`；默认前台超时 120 秒，单次输出截断 32 KiB；terminal 模式基于 PTY。
- `crates/iris-core/src/tool/terminal.rs`：`pty-process` + `vt100`，50x160、2000 行回滚；当前在宿主直接起 shell。
- `crates/iris-core/src/tool/mcp.rs`：`McpServer::connect` 按配置选 stdio 或 Streamable HTTP，把工具包成 rig 的 `DynamicTool`。
- `crates/khala/src/daemon/{mod.rs,mcp.rs}`：已用 `rmcp::ServerHandler` 实现服务端，`serve_unix`（Unix socket，每条连接一个 rmcp async-rw 会话）和 `khala mcp`（stdio 桥接到 socket）；工具错误用 `CallToolResult::error` 返回文本错误码而非 JSON-RPC 异常。**这是新建 toolbox 服务应直接照搬的内部骨架**。

### 4.2 shell 工具实现方式对比

| 方案 | 做法 | 优点 | 缺点 / 坑 | 结论 |
|---|---|---|---|---|
| 一次一命令 `podman exec` | bollard `create_exec` + `exec_start` 流式；无 TTY 时解复用 stdout/stderr；`GET exec json` 取退出码 | 简单、无状态、天然并发；不需要容器内额外进程 | 每次有启动开销；不保留 cwd/env/后台状态；API 没有直接 kill 单个 exec 的端点，需 `timeout -k` 包在命令前或容器内 kill；输出需截断 | `[建议]` 作为 v1 主路径，复用现有 `shell` 工具的 `run/output/send/kill/list` 语义，参数增加 `cwd/env/timeout` |
| `pty-process` + `vt100` 包 `podman exec -it` | 宿主用现有 `Terminal` 启动 `podman exec -it <container> /bin/bash`，PTY 读原始流交给 vt100 | **直接复用现有 Terminal/ShellTool terminal 模式**，少量改动；支持交互式程序 | 仍是屏幕抓取，退出码/结构化输出弱；PTY 尺寸与信号处理需调；连接断开后进程清理需注意 | `[建议]` 作为交互式会话路径；与现有实现一致 |
| 容器内 tmux + `exec` 发键/抓屏 | 镜像装 tmux；`podman exec tmux new-session/send-keys/capture-pane` | 利用现成会话管理，跨调用持久 | 引入 tmux 依赖；语义仍是屏幕文本；与现有代码注释“不依赖 tmux”冲突 | 备选，不优先 |
| 容器内 sidecar 执行器 | 镜像内跑同一 Rust 二进制或最小 agent，走 Unix socket / stdio；宿主 toolbox 做路由 | 持久 shell/快速复用/可统一 fs+shell；可复用官方 fs 服务 | 多一套 RPC/协议与镜像内进程，攻击面增加；镜像需带运行时 | `[建议]` 需要持久 shell 或性能不满足时再上；不作为 v1 必需 |

补充：API 的 exec 会话在退出 5 分钟后自动清理，做 session 管理时不能依赖永久 exec id。

### 4.3 fs 工具实现方式对比

| 方案 | 说明 | 优缺点 | 结论 |
|---|---|---|---|
| 宿主直接操作租户工作目录 | 同一目录 bind mount 到容器 `/workspace`；MCP 服务端在宿主用 `tokio::fs` 或已有工具实现 read/write/list/search，路径严格限制在租户目录内 | 最快、实现最简；与容器看到同一份文件；需防 symlink/hardlink 逃逸和路径穿越 | `[建议]` 作为 v1 主路径 |
| 官方 filesystem MCP server | 每租户以 stdio 启动 `@modelcontextprotocol/server-filesystem <tenant-dir>` | 现成、支持只读/白名单/搜索；但需 Node 运行时，测试文章指出 2.0.0 存在 hardlink 绕过（当前 2.4.3 是否修复未核实），工具集较重 | `[建议]` 若宿主/镜像可接受 Node，可评估直接使用；否则用最小 Rust 实现并说明不适用原因 |
| Podman archive API | GET/PUT tar 读写容器内文件 | 可访问非挂载路径；整文件 tar 效率低；有 tar 安全历史；需严格校验 | 仅用于容器内系统文件的特例工具，不做通用读写主路径 |
| `podman exec` 调容器内 `cat/rg/find` | 借助容器里的工具做搜索 | 搜索行为与容器环境一致；每次有 exec 开销；仍受输出截断 | 可作为 search 备选 |

### 4.4 与 `agentbox` 的关系

`[核实]`：
- 在 the-iris master `8efb8c3` 及当前 worktree 中 **没有 `agentbox` 代码或文档**（全仓 grep 无匹配）。
- 现有 `iris-core::tool::Toolbox` 是进程内工具集合，不是容器沙箱模块。
- 外部多个同名 `agentbox` 项目均不成熟且无关。
- `[待确认]` “infer 提到的内置 agentbox 模块”具体指：infer/irish 里的内置工具封装层？还是 toolbox 服务的客户端别名？还是希望采用某个现成 agentbox 作为沙箱实现？在明确前，不建议以 `agentbox` 命名新代码，避免和现有 `Toolbox` 及外部项目混淆。

---

## 5. 推荐架构、复用清单、风险与待确认

### 5.1 推荐架构

`[建议]`

```
bootc 主机
  systemd (user manager, linger)
    ├─ podman.socket (rootless, /run/user/<uid>/podman/podman.sock)
    ├─ toolbox.service (用户单元，运行 toolboxd)
    │    ├─ 连接 Podman API（bollard）
    │    ├─ 每租户容器：只读根 + 工作目录卷 + 配额 + 无网络/受控网络
    │    ├─ reaper：空闲 TTL、启动对账、卷保留
    │    ├─ MCP 工具：shell.*、fs.*（workspace 限定）
    │    └─ 对外：stdio 代理/Unix socket（本地）+ 可选 Streamable HTTP + Bearer/OAuth（多租户）
    └─ irish / khala / infer 通过 iris-core 现有 McpServer 连接 toolbox
  bootc 镜像内置：podman、toolbox 镜像（或 tar 预载）、Quadlet/unit、软件清单
```

- 单机单用户场景可先做 Unix socket（0600）+ `toolbox mcp` stdio 代理，完全照搬 khala；需要多用户/远程时再开 HTTP Streamable + 鉴权。
- toolbox 镜像可先参考 `~/Coding/iRIS/智瞳/images/iris-sandbox` 的构建与 manifest 导出方式，但裁剪掉不需要的取证/办公包；具体软件清单待确认。
- 工具名/参数建议与现有 `ShellTool` 动作保持一致或明确映射，降低 infer/irish 适配成本。

### 5.2 复用清单

| 层 | 复用项 | 版本/许可证 | 本机/来源 | 结论 |
|---|---|---|---|---|
| MCP 协议 | `rmcp`（服务端 + 客户端 + 可能的 OAuth） | 3.12/3.13，Apache-2.0 | 已在 the-iris 依赖 | 直接复用 |
| MCP 服务端骨架 | khala `ServerHandler` + Unix socket 多连接 + stdio 代理 | 项目内 | `crates/khala/src/daemon/` | 照搬模式 |
| MCP 客户端 | `iris-core::tool::mcp::McpServer`（stdio/HTTP） | 项目内 | `crates/iris-core/src/tool/mcp.rs` | 直接复用 |
| Podman 客户端 | `bollard` 0.22 | Apache-2.0 | 需新增依赖 | 首选；必要时保留 podman CLI 降级路径 |
| 容器运行时 | rootless Podman 6.x + podman.socket + 用户 systemd/linger | Apache-2.0 | bootc 镜像安装 | 复用，不在代码里实现运行时 |
| 容器配置/回收 | iRIS `sandbox.rs` 的 30 分钟 TTL、60 秒 reaper、卷保留、容器标签模式 | 项目内 | `~/Coding/iRIS/智瞳/crates/iris-gateway/src/sandbox.rs` | 借鉴并改造（关闭 bridge/SYS_ADMIN/FUSE） |
| shell 交互 | `iris-core::tool::terminal`（pty-process 0.5 + vt100 0.18） | 项目内 | `crates/iris-core/src/tool/terminal.rs` | 包 `podman exec -it` 复用 |
| shell 一次性 | 现有 `ShellTool` 的 action/mode 语义；pi-rs 截断策略参考 | 项目内；pi-rs 无许可证不可复制 | `crates/iris-core/src/tool/shell.rs` | 借鉴 |
| fs 工具 | 官方 filesystem MCP（Node，可评估）或最小 Rust 实现；archive 仅特例 | Apache-2.0/MIT 过渡 | 官方仓库 | 二选一，按 Node 运行时接受度拍板 |
| 镜像定义/清单 | iRIS `images/iris-sandbox` 的 Containerfile + manifest 导出流程 | 项目内 | `~/Coding/iRIS/智瞳/images/iris-sandbox/` | 借鉴裁剪 |
| 强隔离备选 | microsandbox（Rust/KVM）或 gVisor/VM | Apache-2.0 | GitHub | 仅威胁模型要求超出容器时考虑 |

### 5.3 关键风险与坑

1. **MCP 服务等价于 Podman 管理员**：Podman 文档明说 API socket = 以该用户执行任意代码。toolboxd 只能暴露白名单内的租户操作，不能让模型传任意 Podman 参数、镜像、挂载、特权参数；绝不能把 socket 放进租户容器。
2. **rootless 不是强安全边界**：容器共享内核；必须配合只读根、cap-drop ALL、no-new-privileges、seccomp、网络关闭；对真正恶意的多租户代码评估 VM（microsandbox/Firecracker/gVisor）。
3. **rootless 资源限制依赖 cgroups v2 + 控制器委托**：默认用户会话只有 memory/pids，cpu/io/cpuset 需 systemd drop-in；bootc 上线前必须在目标机实测 `--memory/--cpus/--pids-limit` 是否生效。
4. **bootc 部署**：`/usr` 只读；Podman 包、工具镜像、systemd/Quadlet、linger 都得进镜像或首启流程；用户服务要 linger 才会开机运行；运行时拉镜像可能被网络/registry 限制，建议镜像预载/固定 digest。
5. **exec 超时与清理**：API 没有直接 kill 单个 exec 的端点；超时需用容器内 `timeout -k` 包一层；exec 退出 5 分钟后自动移除；后台子进程可能泄漏，需记录并清理。
6. **文件接口安全**：archive API 的 tar 解包曾有 CVE-2026-17106 与 5.8.7 回归；路径校验、限制符号链接、保持 Podman 更新。工作目录挂载注意 SELinux `:Z` 与 `--userns=keep-id`。
7. **租户容器共享**：一租户一容器意味着同租户多个 agent 共享 fs/进程，彼此可读写/干扰；若需要 agent 间隔离必须拆租户或拆临时容器。
8. **可写根 vs 只读根**：只读根安全但无法持久安装软件；可写根需要磁盘配额与快照策略。
9. **MCP 2026-07-28 变化**：HTTP 传输移除协议级 session 和 GET 流；多租户鉴权要在每请求做；同时配置 `allowed_hosts`/`allowed_origins` 防 DNS rebinding。
10. **工具调用超时**：现有 iris-core MCP 客户端默认 120 秒；长 shell 命令会被客户端提前超时，需要工具侧异步任务/后台模式或调整 timeout。
11. **Podman API 版本与兼容层**：Docker 兼容层不保证实现所有 Docker 行为；bollard 的 Podman 支持需在目标 Podman 6.x 上实测 exec 流、archive、build、TTY resize；必要时 CLI 回退。
12. **命名冲突**：the-iris 已有 `iris-core::tool::Toolbox`，新服务/新 crate 不要复用同名。

### 5.4 待确认问题

1. **租户粒度与容器生命周期**：租户是用户、会话还是 agent？一个租户一个容器是长期常驻还是空闲回收后重建？thinking-machine 的设计是“一次一容器”，是否统一？同租户多 agent 是否需要互隔离？
2. **根文件系统策略**：租户是否需要持久安装软件/修改系统？只读根 + 卷是否满足？允许可写根时磁盘配额和快照怎么做？
3. **agentbox 与 infer 的预期**：infer 说的内置 agentbox 是客户端封装、工具箱别名，还是某个第三方沙箱？接口形态（MCP 工具调用还是进程内嵌入）？新服务叫什么名，如何与现有 `Toolbox` 区分？
4. **网络与密钥**：默认完全断网还是允许受控出网（allowlist/代理）？是否需要把模型/平台密钥注入租户容器？密钥不落容器 env 的约束是否保留？
5. **部署账号与宿主机**：toolboxd 用哪个普通用户跑 rootless Podman？bootc 是否允许 enable linger / 用户级 unit？镜像构建与预载路径、存储盘大小、SELinux 策略是否可接受？
6. **MCP 形态**：先做本地 Unix socket + stdio 代理，还是一步到位多租户 Streamable HTTP？外部客户端是否需要接入？是否需要完整 OAuth 2.1 还是内部 Bearer 即可？
7. **工具面最小集**：shell 是否需要持久交互终端和后台任务？fs 是否需要容器内系统路径访问（还是只限 `/workspace`）？需要哪些搜索/编辑语义？复用官方 filesystem MCP（需 Node）还是最小 Rust 实现？
8. **软件清单与镜像**：沿用 iRIS `iris-sandbox` 的哪些软件包？基础镜像选 `debian:12-slim` 还是 `almalinux:10-minimal`？镜像体积与离线可用性的取舍。

---

### 本次核实与未核实清单

- `[核实]` 已读：the-iris worktree 源码与 git 历史、`Cargo.toml`/`Cargo.lock`、本地 `~/.cargo/registry` 的 `rmcp-3.12.0` 源码、本机 `podman 6.2.1` 的 `podman info` 与 nix 仓中的 `podman.socket`/`podman.service`、`/etc/subuid`；本机 `~/Coding/iRIS/智瞳`、`thinking-machine`、`pi-rs`、`the-machine` 相关文件；外网项目 README/LICENSE/版本页和 Podman 官方文档。
- `[未核实]` 未在本机实际启动 rootless 容器，未验证 `--read-only`/seccomp/`--userns=keep-id`/资源限制在目标 bootc 上的行为；未用 `bollard` 实测连接 Podman 6.2.1 的 exec/archive/build；未在 bootc 目标机验证用户 systemd socket、linger 和 SELinux；未实测 microsandbox/e2b；未确认当前 2.4.3 版官方 filesystem server 是否修复了 hardlink 绕过；未确认 “agentbox” 的具体指代。
