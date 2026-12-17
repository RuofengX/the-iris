# 当前版本审计（core / infer / irish / khala / skill / boxes / irisos）

- 审计对象：the-iris 工作区全部 crate 与 `irisos/`、配置契约文档，基线 `35dd6ec`（2026-12-17）。
- 审计方式：5 个只读子代理分区逐文件读完代码（core；infer+irish；boxes；khala+skill；
  irisos+配置契约），对照 `Cargo.lock` 里的上游源码（rig-core 0.47.2、rig-rmcp 0.47.2、
  rig-a2a 0.47.14、rmcp 3.13.0、a2a-lf 0.4.3、a2a-server-lf 0.6.0、a2a-client-lf 0.3.0、
  bollard 0.22.0、rustix、axum 0.8.9），并跑了 `cargo test --workspace`、
  `cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --check`、
  `python3 -m unittest discover -s irisos/tests -v`、`bash -n irisos/provision.sh`。
  基线全部绿：workspace 测试全通过，clippy 与 fmt 无告警，渲染器 10 项测试通过。
- 只读审计；本轮只附带修了一项 P0（见「本轮已修」）与 infer 新功能相关的旧描述。
- 第二批修完后的复核（当前工作树，含 `925271e`）：下面两张表里已完成项已改成「已修」，
  S-7 是按设计保留、S-13 与 C-15 改为文档化，其余未修项保留并改成现状；新增文末
  「本机纯 qemu VM 冒烟结果」。
- 文档对齐（当前工作树 `38bf6b3`）：代码新增了每张卡片的官方 HTTP+JSON/REST 绑定
  （`/agents/<id>/rest`，卡片 `supportedInterfaces` 两位）、卡片自带 `mcp`（建卡时连接，
  失败使 `/cards` 返回 400）、`crates/e2e` 端到端场景、`scripts/verify.sh`、`irisos/vm-verify`
  与 flake `checks.verify`。本文件与 `docs/guide/infer.md`、`README.md`、
  `docs/plan/final-state.md`、`docs/design/architecture.md`、`docs/design/threat-model.md` 同步；
  `docs/guide/khala.md`、`docs/design/config.md`、`docs/guide/irisos.md`、`irisos/**` 与
  `crates/**` 不在本次改动范围。

## 结论摘要

没有发现无前置条件就能利用的 P0 级漏洞；上游复用（rig/rmcp/a2a-lf/axum/bollard/rustix）
整体合规，没有重造协议或类型；「不设步数/回合/深度/上下文窗口/token 预算/单任务超时」的
不变量成立，残留的「数字」都是规范值（技能名 64 字符、分页 page_size、内存回收 256 条
终态任务等）。问题集中在：

1. 安全边界被削弱的三处：`irisos` 共享套接字目录可被同组任意进程删除别人的套接字
   （后核对：原 `3775` 已同时带 setgid 与 sticky，这一点是审计误报，见 S-2）、
   模板里 infer 的 `default_mcp` 可以把字面凭据烤进镜像、skill 的根级 symlink 可指向根外。
2. 取消 / 关闭 / 并发生命的几个真 bug（core 的失败轮次被当成已完成、infer 的取消可能
   丢失、khala 的取消未确认被报成 `cancelled`、infer 的流式续接丢 `Task.history`、boxes 的
   对账在绑套接字前执行等）。
3. 内存/资源无界：boxes 的 shell 输出与 `fs_read` 无上限、core 的 `send` 在全局锁里写管道。
4. 文档与实现漂移（infer 默认 MCP 注释还提 stdio、khala 指南还写三个子命令、
   skill README 端点描述与实际相反等）。

上述发现除 S-7（按设计保留，文档硬约束）与 S-13、C-15（改为文档化）外，均已在第二批修完，
见后文两张表与修复记录。

## 本轮已修

- **P0-1 irisos 凭据泄露**：`irisos/render-config.py` 原来只剥离 `provider.api_key`，
  `[[infer.default_mcp]]` 的 `authorization` / `headers`（`McpConfig` 的合法字段）会把字面
  凭据写进镜像里的 `irisos.toml`、`/etc/irisos/irisos.toml`（原 0644）与 systemd drop-in。
  已在渲染校验处直接拒绝这两个字段（带回归测试），`irisos/provision.sh` 落盘的无密钥
  副本改为 0600。
- infer 新功能相关的旧描述（`config.rs`/`executor.rs` 还写「任意 stdio MCP」、
  `infer.agents` 为空即报错等）随对外 HTTP / 卡片 CRUD 一起更新。

## 本轮已修（第二批：irisos / 配置契约 / 仓库级）

不变量保持：配置只从环境变量读、`irisos.toml` 是唯一来源、密钥不是配置。

- **S-2** `/run/iris/sockets`：原值 `3775` 已经同时带 setgid 与 sticky（审计说「无 sticky」有误）。第二批一度改成 `5775`，但那丢了 setgid，新建套接字不再继承 `iris-services` 组，跨 UID 套接字全部连不上——本机 qemu VM 冒烟抓到并改回 `3775`；`irisos/tmpfiles/iris.conf`、`irisos/provision.sh`、`irisos/README.md`、根 `README.md` 与静态测试同步。
- **S-3** `provision.sh` 对已存在的 `/run/iris/sockets` 补 `chown root:iris-services`（与 `ensure_khala_node_socket_dir` 写法一致）。
- **S-4** 删除 `irisos/tmpfiles/iris.conf` 里属主为 `iris`（镜像中不存在）的 `khala-nodes` 行；改由 `provision.sh` 的 `ensure_khala_node_socket_dir` 创建（`<primary>:iris-services` 2710），同步 `irisos/README.md`。
- **渲染器校验**（`irisos/render-config.py`）：租户 id 按 boxes 规则校验；uid 拒负数/超 u32；命名 provider 名限定 `[a-z0-9_-]+` 且不含 `__`（文档写明运行期小写化、`Fast/x` 需写 `fast/x`）；`providers.*.api_key` 从静默删除改为明确报错；`_systemd_quote` 处理 `\r` 等 C0 控制字符；空 env 时 infer/boxes 的 drop-in 清理与 skill/khala 一致。
- **默认行为文档化**：保留省略 `[boxes.tenants]` 时注入 `{primary_user:{"uids":[primary,infer]}}` 的行为，并在 `docs/design/config.md`、`irisos.example.toml`、`irisos/README.md` 写明它与 boxes 原生默认 `{}` 不同、显式写空 `[boxes.tenants]` 表可关闭注入。
- **文档漂移**：`docs/design/config.md` 的 boxes 表补默认值与 `PODMAN_SOCKET`/`NETWORK_MODE` 校验说明、生成物表补 `10-user-manager.conf` 与 `10-tenants.conf`；`iris-khala.service` 补 `IRIS_KHALA__SOCKET` 默认值；`provision.sh` 过时的「按 SO_PEERCRED uid 认证」注释改正；`irisos/README.md` 旧描述与 `RuntimeDirectory=iris-infer` 同步删除；验收命令改用 `python3`（Containerfile 已装 python3，不再依赖 curl）；`irisos.example.toml` 补字段全集与约束说明；根 `README.md` 改正「skill 与 boxes 独立直接用 rmcp」（它们都依赖 `core`，只是另直接用 `rmcp` 提供 MCP 服务端）。
- **依赖与可复现性**：根 `Cargo.toml` 删除无人用的 `toml = "0.9"`（`cargo metadata --locked --offline` 通过）；`irisos/README.md` 与 `Containerfile` 的构建命令补 `--locked`；`iris-infer.service` 补 `UMask=0077`、`RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK`、`SystemCallFilter=@system-service`、`ProtectClock`/`ProtectHostname`/`RestrictRealtime`/`MemoryDenyWriteExecute=yes` 并去掉未用的 `RuntimeDirectory=iris-infer`；`iris-skill.service`/`iris-khala.service` 补用户级 `ProtectSystem=strict` 与 `ReadWritePaths=-%h/.agents` 等（`provision.sh` 创建 `~/.agents`）；`Containerfile` 的 `BASE_IMAGE` 默认固定为 2026-12-16 的 digest 且构建期拒绝非 `@sha256:` 形式，`patchelf` 改为同一 `RUN` 内临时安装并移除；`flake.nix` 删掉写死的 `http_proxy=127.0.0.1:7890`（改为只有设置 `NIX_ENV_PROXY` 或环境已有代理时才使用/沿用），devShell 补 `skopeo`/`jq`（`systemd-tmpfiles` 不在 devShell，已在 README 说明可用宿主机或 `nix shell nixpkgs#systemd`）。
- **首次启动缺凭证**：采用文档方案，在 `irisos/README.md` §4 开头与 `docs/guide/irisos.md` 显著提示（未给单元加 `ExecStartPre`，避免 provision 前单元进入失败循环）。
- **测试**：`irisos/tests/test_render_config.py` 从 10 项增加到 21 项，覆盖上述新增校验、`_systemd_quote` 的引号/换行/`\r`/C0 控制字符、`--check` 失败路径且不写根、`--strip-secrets` 往返与幂等、幂等渲染与残留清理、符号 uid（`root`/`breakglass`）和显式空 tenants；新增 `irisos/tests/test_deploy_files.py`（6 项）静态回归检查 S-2/S-3/S-4、单元加固、Containerfile digest/patchelf 与 flake 代理/工具，当时合计 27 项通过（现含 `test_vm_verify.py` 共 40 项）。
- **未在本轮范围**：`crates/*/Cargo.toml` 的 `base64` 版本分叉（workspace 0.23 / boxes、skill 0.22）与 khala 的 `rand = "0.8"`、`rmcp = "3.12"` 实际锁 3.13.0，均属于其他子代理/后续；本轮未改 `crates/**`。

## 本轮已修（第二批：core / boxes / khala+skill / infer+irish）

- **core**（114 个测试全绿）：C-1 失败轮次不再被当已完成可重试；C-2 `StopReason::Length`
  无工具调用落 `End::Failed`；C-3 `bind_unix_with` 用父目录 FD 上的排他 flock 互斥；
  S-10 `ShellTool::send` 只持表锁取 stdin 句柄；S-11 shell 日志目录按 uid 隔离 + `O_NOFOLLOW`；
  S-12 套接字权限改用文件系统条目 FD（O_PATH 校验，避免 TOCTOU）；S-18 `McpConfig`
  `Debug` 脱敏、自调用判定改 `url::Url` 规范化；S-19 safe_fs/store 权限语义写清并收紧；
  C-15 取消确认文档与无 runtime Drop 守卫；C-16 `output` 锁外读、进程组杀孙进程、
  前台超时返 `timeout`、回收已结束会话；MCP 列工具上限与 `0` 超时语义统一；
  `timed_http`/`Toolbox`/`safe_fs`/`shutdown_signal`/`McpError::Spawn`/文档小项。
- **boxes**（82 + 1 测试全绿）：S-8 有界输出（尾部 1 MiB）与 `fs_read`/`fs_edit` 按
  FD 区间读；S-9 `KILL_SCRIPT` 有限重试 + `start_exec` 进 `select!`；S-15 快路径校验
  managed/tenant/spec 标签；C-7 先绑套接字再对账、对账失败不中断；C-13 快路径竞态/
  会话表清空/`inspect_exit` 取消/reap 失败重试/`ensure_container` 先拉镜像再删旧容器并
  inspect 确认；C-14 原子写与 `write_atomic_at`；U1 改用 bollard 类型；U2 去掉手写
  `call_tool`；U3 请求体上限显式固定；U7 rustix features；README R1–R15 对齐。
- **khala + skill**：S-5 根级 symlink 限制在已配置根 canonical 集合内；S-6 节点套接字
  目录只在新建时在 FD 上 fchmod/fchown、只删属主是自己的死套接字；S-7 读即写写进
  guide 与工具描述；S-17 `get_method` 输出对 `source_runs` 打码（库里保原值）；S-16
  skill 读不串行化、ToolRouter 缓存；C-5 新增 `CancelUnconfirmed` 保留 note 落 failed；
  C-6 关闭先写回 cancelled 再 best-effort 收尾；C-11 `frontier()` 状态感知、结束图不卡
  auto；C-12 准备失败不重试；补齐 validate/revise/finish/accept/delete/清理/权限/级联
  测试；khala 去 `rand` 改 `getrandom`；skill 用 `rmcp::model::SKILL_MD`；两份 README/
  guide 同步。
- **infer + irish**：C-4 `send` 失败即置位取消（流被端掉等价于取消）；C-8 续接 history
  按 `message_id` 补消息；C-9 先发答案再落库、落库失败只告警；C-10 会话键三段 `%XX`
  可逆转义、超长摘要；**S-14 真加主体**：入口中间件注入可信主体（UDS `SO_PEERCRED` uid /
  HTTP token 摘要），会话键与父任务/取消都按主体校验，客户端伪造主体头无效；S-13 边界
  写进文档；C-17 `Emitter` 增量（`Update::Reasoning` 追加 + `ReplaceReasoning`）、
  `contextId` 不回写空、渲染失败后继续排空；C-18 私有目录回退提示给用户；infer 锁中毒
  统一、配置校验与取消/并发/历史/存储失败/按请求 MCP 成功路径测试补齐。
- **仍属后续**：跨 crate 重复小工具下沉；push notifications/gRPC；真实 TTY/PTY 交互细节。
  已经补上的：真实 Podman 路径（bootc 真机实测）、`base64`/`rmcp` 版本一致、
  持久化 TaskStore（`SqliteTaskStore`，任务库默认与 `cards_db` 同目录的 `tasks.db`）、
  真实 bootc 镜像启动（升级/回滚仍需镜像仓库）。

其余发现供后续排期（每条都能落到 文件:行号，此处只给关键证据与修复方向）。

## 一、安全边界

| 编号 | 级别 | 问题 | 证据 | 修复方向 |
| --- | --- | --- | --- | --- |
| S-1 | P0（已修）| 渲染器把 `default_mcp` 的字面凭据写进镜像与 0644 配置 | `irisos/render-config.py:358-370`（原）| 校验处拒绝 `authorization`/`headers`，`/etc/irisos/irisos.toml` 0600 |
| S-2 | 审计误报 | 原 `3775` 已经带 setgid + sticky（组可写但 sticky 阻止删改别人的套接字）；审计说「无 sticky」有误。第二批误改成 `5775` 丢了 setgid 导致跨 UID 不可用，已改回 `3775` 并由 VM 冒烟验证 | `irisos/tmpfiles/iris.conf`、`irisos/provision.sh` | 保持 `3775`（setgid + sticky），静态测试锁定 |
| S-3 | P1（已修）| `provision.sh` 对已存在的 `/run/iris/sockets` 只 `chmod` 不 `chown`，组不对时四个服务全绑不上而 provision 仍报成功 | `irisos/provision.sh:218-220`（对比 `:281-283`）| 已补 `chown root:iris-services` |
| S-4 | P1（已修）| `tmpfiles` 声明 `/run/iris/sockets/khala-nodes` 属主为 `iris`，但镜像里只有 `iris-infer`/`iris-services`，首次启动该条失效 | `irisos/tmpfiles/iris.conf:19`、`irisos/sysusers/iris.conf` | 已删除该行，改由 provision 的 `ensure_khala_node_socket_dir` 创建 |
| S-5 | P1（已修） | skill 根级 symlink 用 `open_child_dir_follow` 不加 `RESOLVE_BENEATH`，可指向根外并读取 frontmatter 与文件清单（正文读取仍被拦） | `crates/skill/src/scanner.rs:124-138,368`、`daemon/mcp.rs:83-101` | 根级 symlink 限制在已配置根的 canonical 集合内，根外标不可写 |
| S-6 | P1（已修） | khala 节点作用域套接字目录每次 attempt 都按路径 `chmod`，配置指向共享目录时会改坏别人的目录；启动清理会删目录里任意 `*.sock` | `crates/khala/src/daemon/attempts.rs:229-241`、`registry.rs:249-260` | 只对自建目录设权限并 `fchown`/`fchmod` on FD；只删确认无主的残留套接字 |
| S-7 | P1（已加可选写凭据） | khala 读端点 `list_graphs` 列出图 id，读写套接字权限相同；现已支持 `IRIS_KHALA__WRITE_TOKEN_FILE` 写端点 Bearer 凭据（irisOS 渲染与 provision 生成），未配置时向前兼容不鉴权并警告（此时仍「读即写」）；已写进 guide 与工具描述 | `crates/khala/src/main.rs:48-55`、`daemon/ops.rs:1315-1331` | 文档硬约束 + `source_runs` 遮蔽（S-17）；将来要真隔离需独立组或 per-graph 写凭据 |
| S-8 | P1（已修） | boxes 的 shell 输出与 `fs_read`/`fs_edit` 无内存上限（`yes` 或 1T 稀疏文件即可 OOM 共享守护进程） | `crates/boxes/src/shell.rs:102-110,386-408,518-533`、`fs.rs:270-283,386-392` | 有界环形缓冲/落盘 spool；按 offset 读区间而不是 `read_to_end` |
| S-9 | P1（已修） | boxes 取消/超时杀进程组的 pid 文件竞态：wrapper 尚未写 pid 文件时 `KILL_SCRIPT` 静默退出，命令在「已取消」后继续跑 | `crates/boxes/src/backend/podman.rs:44-55`、`shell.rs:500-515,563-574` | pid 文件有限重试，`start_exec` 也进 `select!` |
| S-10 | P1（已修） | core `ShellTool::send` 在全局会话锁内 `write_all().await`，子进程不读 stdin 时整个工具永久卡死 | `crates/core/src/tool/shell.rs:315-331` | 锁内只取 stdin 句柄，锁外写 |
| S-11 | P1（已修） | core shell 日志目录在共享临时目录且按路径 `chmod`/`File::create` 跟随符号链接 | `crates/core/src/tool/shell.rs:402-452` | 按 uid 隔离目录、`O_NOFOLLOW`/`openat2` 打开 |
| S-12 | P1（已修） | core 套接字 `chown`/`chmod` 在 bind 后按路径执行（TOCTOU） | `crates/core/src/daemon.rs:99-104,170-174` | 对监听 fd 做 `fchown`/`fchmod` |
| S-13 | P1（已修，按设计文档化） | infer 的按请求 MCP 不设边界：能连 `infer.sock` 就能让以 `iris-infer` 身份跑的进程发任意出站请求并带任意头 | `crates/infer/src/executor.rs:536-567`、`crates/core/src/tool/mcp.rs:366-418` | 按设计不设白名单；边界已写进 `crates/infer` 的配置/服务端/执行器模块文档、`docs/design/config.md` 与根 `README.md` |
| S-14 | P1（已修） | infer 会话键只有 `agent:context_id`，同 UDS 上任何客户端可以用 `tasks.list` 拿到别人的 contextId 继续对话 | `crates/infer/src/executor.rs:277-295,511-528` | 真加主体（UDS 的 `SO_PEERCRED` uid 或服务端签发 contextId），或把「不隔离」写清楚 |
| S-15 | P2（已修） | boxes `container_running` 不校验 managed/tenant/spec 标签，同名非 boxes 容器会被直接 exec | `crates/boxes/src/service.rs:297-319` | 快路径同样比对标签 |
| S-16 | P2（已修） | skill 并发写入、全局锁串行化读请求；skill/khala 每次工具调用重建 `ToolRouter` | `crates/skill/src/library.rs:197-333`、`skill/src/daemon/mcp.rs:238-247` | 读写分锁、路由缓存 |
| S-17 | P2（已修） | khala 图 id 可以通过 `source_runs` 与经验文本从读端点二次传播 | `crates/khala/src/store/method.rs:193-194`、`daemon/ops.rs:1094` | 读端点遮蔽或文档禁止写入可读库 |
| S-18 | P2（已修） | core `McpConfig` 的 `Debug` 会打印 `authorization`/`headers`；A2A 自调用判定用字符串前缀可绕过 | `crates/core/src/tool/mcp.rs:47-66`、`tool/a2a.rs:335-347` | 脱敏 `Debug`；`url::Url` 规范化后比 origin |
| S-19 | P2（已修） | core 路径创建权限过宽（0777/0666 依赖 umask）、会话库权限过宽 | `crates/core/src/safe_fs.rs:270-576`、`store.rs:50-63` | 显式 `fchmod` 或在文档声明 |

## 二、正确性与生命周期

| 编号 | 级别 | 问题 | 证据 | 修复方向 |
| --- | --- | --- | --- | --- |
| C-1 | P1（已修） | core `Inference`：失败的一轮（`StopReason::Error/Aborted`）且无工具调用时，消息已入栈，下次 `run()` 误判为 `AlreadyAnswered`，重试永远拿不到结果 | `crates/core/src/infer.rs:529-551,706-712` | `already_answered` 不把失败停止当答案，并补测试 |
| C-2 | P1（已修） | core：`StopReason::Length`（截断）落到 `End::Answer`，而模块文档写「被截断算 `Failed`」 | `crates/core/src/infer.rs:123-126,537,553-558` | 统一语义（要么 `Length` 算失败，要么改文档） |
| C-3 | P1（已修） | core：`bind_unix_with` 的探测-删除-绑定不是原子操作，两个进程同时启动会删掉对方刚绑好的监听 | `crates/core/src/daemon.rs:137-175` | 加锁文件或临时路径 + `renameat` |
| C-4 | P1（已修） | infer：`CancelTask` 落在任务已入 store 但 `execute` 还没登记的窗口时取消丢失，模型与工具继续跑 | `crates/infer/src/executor.rs:132,165-178`（对照 a2a-server handler.rs:955-1113） | `send` 失败即置位取消（流被端掉等价于取消） |
| C-5 | P1（已修） | khala：取消未确认被报成 `cancelled`，`CancelUnconfirmed` 的 note 被丢弃（指南写的是 `failed`） | `crates/khala/src/graph/executor.rs:488-498`、`daemon/a2a.rs:93-100` | 先看 `DispatchOutcome` 再改写状态 |
| C-6 | P1（已修） | khala：关闭可能永久挂起（SIGTERM 不返回），因为 `shutdown` 无超时地等远端对 `CancelTask` 的回应 | `crates/khala/src/daemon/session.rs:397-405`、`graph/executor.rs:261-279` | 退出路径单独加关闭宽限（不是推理上限） |
| C-7 | P1（已修） | boxes：`reconcile` 在 `bind_unix_with`（单实例锁）之前执行，第二个实例会删掉正在运行实例的容器 | `crates/boxes/src/main.rs:53-68`、`service.rs:360-399` | 先绑套接字再做对账 |
| C-8 | P2（已修） | infer：流式续接轮次的用户消息不进 `Task.history`（`task_snapshot` 只看 `history` 是否为空） | `crates/infer/src/executor.rs:583-590` | 按 `message_id` 判断是否要补当前消息 |
| C-9 | P2（已修） | infer：会话存储失败会丢掉已算出的答案（先 `flush` 再发 artifact） | `crates/infer/src/executor.rs:414-419` | 先发答案再落库，落库失败降级 |
| C-10 | P2（已修） | infer：`session_key` 未转义 `context_id`，含 `/` 或过长会让该会话永久失败（rig-memory 拒日志名含 `/`） | `crates/infer/src/executor.rs:511-528` | 转义或摘要 |
| C-11 | P2（已修） | khala：`finish_graph` 后再 `run_graph`，`auto` 永久卡 `true`，`step_graph` 永远 `busy`（终止条件不看图状态） | `crates/khala/src/daemon/session.rs:224-235`、`graph/model.rs:801-815` | 终止条件改用状态感知的 frontier |
| C-12 | P2（已修） | khala：准备阶段失败（`record_attempt`）也被重试，并掩盖真实失败原因 | `crates/khala/src/graph/executor.rs:479-524,543-551` | 准备失败不重试 |
| C-13 | P2（已修） | boxes：reap 与快速路径竞态、重建容器后旧会话表未清、`inspect_exit` 无取消、reap 失败仍清状态、`ensure_container` 先删旧容器再拉镜像 | `crates/boxes/src/service.rs:268-273,405-455`、`shell.rs:577-588`、`backend/podman.rs:200-245` | 见审计原文逐条 |
| C-14 | P2（已修） | boxes：`fs_write`/`fs_edit` 非原子（`core::safe_fs::write_atomic_at` 已存在未用）；递归删除用递归实现 | `crates/boxes/src/fs.rs:350-366,407-418`、`core/src/safe_fs.rs:645-668` | 走 `write_atomic_at`；删除改显式栈 |
| C-15 | P2（已修，文档化） | core：经 `Inference` 调 A2A 工具时「取消确认」永远走不到（`select!` 抢先 drop future），只剩 Drop guard 的后台尽力而为 | `crates/core/src/infer.rs:635-649`、`a2a.rs:401-453` | 让工具完成取消确认或把 fire-and-forget 写进文档 |
| C-16 | P2（已修） | core：`output` 持锁整读日志；后台会话表无回收；只杀直接子进程、孙进程孤儿化；前台超时以成功文本返回 | `crates/core/src/tool/shell.rs:290-306,337-400` | 见审计原文逐条 |
| C-17 | P2（已修） | irish：`Emitter` 每事件全量克隆（O(n²)）；服务端不给 `context_id` 时本地上下文被清空；渲染失败后不 drain 事件 | `crates/irish/src/chat.rs:193-194,354-373`、`tui/mod.rs:365-368` | 增量形态；`Option` 才覆盖 |
| C-18 | P2（已修） | irish：`::` 回退到私有目录时跨 UID 的 infer 连不上，报错指向 infer 侧 | `crates/irish/src/host_mcp.rs:99-190` | 把不可用原因直接交给用户 |

## 三、隐式上限与配置契约

- 上游默认上限（已修）：列工具不再继承 `rig-rmcp` 的 30 秒 `DEFAULT_MCP_REFRESH_TIMEOUT`，
  改走 `McpConnection::list_tools` 并跟随 `McpConfig::timeout_secs`（不填或 `0` 不限）；
  JSON 响应/SSE 单事件 16 MiB 与控制请求 5 秒沿用 `rmcp` 默认，已在
  `crates/core/src/tool/mcp.rs` 模块文档写明是传输层单次响应缓冲保护，不是推理预算。
- 三个 `timeout_secs` 对 `0` 的语义（已修）：`Provider`、`McpConfig` 与 `ShellTool` 统一为
  「不填或 `0` 都表示不限」（`core/src/config.rs:127-129`、`tool/mcp.rs:104-106`、
  `tool/shell.rs:513`）。
- 渲染器校验不严（第二批已修）：租户 id 与 uid 范围不校验（`render-config.py:245-256`）；命名 provider
  大写后运行期被 figment 转小写，`Fast/x` 永不命中且同名不同大小写会覆盖
  （`render-config.py:171-175`、`core/src/config.rs:64-69`）；省略 `[boxes.tenants]` 时
  渲染器静默授予 infer 跨 UID 访问，与 boxes 自身默认 `{}` 不一致（已保留行为并在文档写明）；`providers.*.api_key`
  被静默删掉（已改为报错）。
- 第二批已修的历史漂移（留记录）：`tmpfiles` 的 `khala-nodes` 行、`provision.sh` 的「按
  SO_PEERCRED 认证」注释、`irisos/README.md` 旧描述、`docs/design/config.md` 的生成物表与
  boxes 默认值、`iris-khala.service` 缺 `IRIS_KHALA__SOCKET`、`irisos.example.toml` 字段说明、
  根 `README.md` 的依赖描述。
- 三处文档漂移已对齐（当前工作树核对）：`docs/guide/khala.md` 已写
  「只有一个 `serve` 子命令」、`crates/skill/README.md` 端点默认与代码一致（默认绑定读+写、
  dangerous 默认不绑）、`crates/boxes/README.md` 套接字权限统一为固定 `0660`。
  （不属于本次文档审计、未改）`crates/skill/README.md` 末尾的「接入 infer 智能体」示例
  在 `IRIS_INFER__AGENTS` 里带 `mcp` 字段；卡片 `mcp` 现在是 `InferAgent` 的合法字段
  （`McpConfig` 数组，建卡时连接，失败使 `/cards` 返回 400），示例与实现一致，无需修改。
  卡片 `mcp` 也已在 `irisos/render-config.py` 里同步：`AGENT_KEYS` 包含 `mcp`，与
  `default_mcp` 共用同一份校验（只允许 HTTP MCP、拒绝 `command`/`args`/`env`/`cwd`、
  拒绝 `authorization`/`headers` 字面凭据，需要 `url` 或 `socket`）。
- 依赖/可复现性：`Cargo.toml` 的 `toml = "0.9"` 无人使用（第二批已删）；`irisos/README.md` 构建命令缺 `--locked`、devShell 缺 `skopeo`/`jq` 且默认写死 `http_proxy`（第二批已修，`systemd-tmpfiles` 仍未进 devShell，已写明替代命令）；khala 已去 `rand` 改 `getrandom`。已修：`base64` 统一到 workspace `0.23`（boxes/skill 改 `base64.workspace = true`）；根 `Cargo.toml` 的 `rmcp` 声明改 `3.13`，与 Cargo.lock 一致。

## 四、上游复用核对（结论：合规）

- 正确复用：官方 `DefaultRequestHandler`/`AgentExecutor`/`TaskStore`（生产实现
  `SqliteTaskStore` 用 SQLite 落库，测试与语义对齐基准仍用官方 `InMemoryTaskStore`）、
  `jsonrpc_router`/`agent_card_router`、`a2a-client-lf` 传输工厂、`rmcp` 的
  `StreamableHttpService`/`LocalSessionManager`/`#[tool_router]`、`bollard` 的容器与 exec API、
  `rustix::fs::openat2`、`figment`/`shellexpand`。
- 已说明取舍的不复用：`core/src/tool/mcp.rs` 绕开 `rig-rmcp::McpTool` 的调用路径以补
  drop-cancel（成立）；`core/src/tool/a2a.rs` 不复用 `rig_a2a::RemoteAgent`（`Reply` 无
  `task_id`、无公开取消，成立）。
- 需要补说明或收敛的（第二批均已收敛）：`boxes/src/backend/mod.rs` 改用 bollard 的 exec/
  inspect 类型，只额外留一个带 exec id 的 `ExecHandle`；`boxes/src/mcp.rs` 的工具定义、
  schema 与分派全部由 `rmcp` 的 `#[tool]` / `#[tool_router]` / `#[tool_handler]` 宏生成，
  不再手写分派或匹配上游错误文案；`core/src/safe_fs.rs` 文首写了「为什么自研而不是
  cap-std」；`McpError::Spawn` 已随 stdio 路径删掉；`core/src/config.rs` 的 `timed_http`
  建不出带超时的客户端时往 stderr 写一行，不再静默吞掉。

## 五、测试覆盖缺口（摘要与现状）

- infer（已补）：取消窗口（含取消句柄未登记）、同 `contextId` 并发被拒、父任务归属校验、
  `sanitize` 的 `get`/`list`/`begin_cancel`、续接 `Task.history`、会话存储失败降级、
  按请求 MCP 成功路径、主体隔离（本机 UID / 对外 token 摘要）与 `/cards` 增删改查；
  本轮又补了卡片自带 `mcp`（建卡时连上并可被任务调用、连不上 `POST /cards` 返回 400
  与 REST `POST /agents/<id>/rest/message:send`（`crates/infer/tests/server.rs`）。
  任务记录层主体过滤（`GetTask`/`ListTasks`/`SubscribeToTask` 与跨主体 `CancelTask` 的
  TaskStore 置态）也已补齐：`RequestAuthorizer` 拒跨主体访问、`PrincipalScopedHandler`
  过滤 `ListTasks`，以及 `allow_self` 自调用继承父任务主体，均有集成测试；持久化
  TaskStore（`crates/infer/src/tasks.rs::SqliteTaskStore`）也已有单测与重启集成测试
  （重启后 `GetTask`/`ListTasks` 分页与跨主体拒访、卡片实例隔离与孤立记录清理）。
- core（已补）：失败轮次重试、`StopReason::Length`、流中断 `Incomplete`、`Assembly` 取舍
  规则、`timeout_secs` 行为、并发 `bind_unix_with`、`remove_dir_tree_under` 遇中间符号
  链接；当前 114 个单元测试全绿。
- khala（已补）：`finish_graph`/`accept_graph`/`delete_graph`/`revise_node`、取消未确认、
  SIGTERM 退出、重试语义、`cleanup_stale_node_sockets`、validate 与级联清理。
- skill（已补）：根级 symlink 越界、写工具遇到 symlink 技能目录、`skill_delete` 级联，
  以及 CLI 冒烟（真实启动 `skill serve`）。
- boxes（模拟路径已补，真实路径仍缺）：bounded 输出、原子写、对账/回收、标签快路径、
  `SO_PEERCRED` 校验（默认只允许守护进程自身 uid、列表授权、403）与 4 MiB 请求体 413；
  **真实 Podman 路径仍默认跳过**（未设 `IRIS_BOXES_TEST_PODMAN=1` 时直接返回 ok，环境变量
  名已统一为 `IRIS_BOXES_TEST_*`），需宿主 rootless Podman 与预载镜像，本轮 VM 里未跑。
- irish（部分已补）：`-c`/`-p`/脚本/非 TTY/登录壳/退出码有 CLI 自动化测试；
  `-p --local` 与 `::` 全链路已由 `crates/e2e/tests/irish_shell.rs` 覆盖（infer 经 UDS
  MCP 调真实 irish 本机 shell 工具）；交互循环已有自动化测试（普通命令/退出码/空行多行/EOF/Ctrl-C/SIGINT 取消、`:` 与 `::` 路由、`::` 改目录后提示符刷新、非 TTY 行首冒号）；真实 TTY/PTY 下的行编辑/补全/TUI 渲染仍未覆盖。
- irisos：`default_mcp` 凭据（已补）；第二批已补 `providers` 大小写/重名、`boxes.tenants` 非法值、uid 范围、`_systemd_quote` 的引号/换行/`\r`/C0 控制字符、`--check` 失败路径、`--strip-secrets` 往返、幂等与残留文件，并新增部署文件静态回归检查；卡片 `mcp` 与 `default_mcp` 共用一份校验（拒绝字面凭据、只允许 HTTP、需要 `url` 或 `socket`）；现共 48 项（`test_render_config.py` 26 + `test_bootc_verify.py` 4 + `test_deploy_files.py` 8 + `test_vm_verify.py` 10，含 `irisos/vm-verify` 的静态检查）。
- 仓库级：`cargo test -p e2e` 四个跨服务场景（`skill_mcp`/`khala_mcp`/`http_cards`/
  `irish_shell`，真实 UDS/TCP 服务 + rig 脚本化 mock 模型）；`scripts/verify.sh` 一键
  门禁；`nix flake check` 的离线检查；`irisos/vm-verify` 纯 qemu 验证机。

## 建议排期

1. 安全边界：S-2/S-3/S-4、S-5、S-6（已修；S-7 按设计保留，S-13 改为文档化）→
   S-8/S-9、S-10/S-11/S-12（已修）。
2. 正确性：C-1/C-2、C-4/C-8/C-9/C-10、C-5/C-6/C-11/C-12、C-7/C-13/C-14、
   C-15/C-16/C-17（已修；C-15 为文档化）。
3. 隐式上限与配置契约：MCP 超时/响应上限显式化或写明、统一 `0` 语义、渲染器校验（已修）。
4. infer 能力补齐：卡片 `mcp`、REST 绑定、任务记录层主体过滤、`allow_self` 自调用主体
   继承与持久化 TaskStore 均已落地；仍待：push notifications 与 gRPC。
5. 仍属后续：bootc 升级/回滚验证（启动与 provision 已在真机验过）、真实 Podman
   集成测试 CI 化（已在本机 bootc 真机跑通）、真实模型 key、irish 交互循环自动化。
   本轮又修：`cards.db` 新建即 0700/0600、`Registry::delete` 先落库再移内存、
   `base64` 统一到 workspace `0.23`、`rmcp` 声明改 `3.13`与锁定一致；
   `a2a-server-lf` 的 `subscribe` 快照已对照源码核实无敏感 metadata 泄露。
6. 文档同步：本轮已对齐 `docs/guide/infer.md`、根 `README.md`、`docs/plan/final-state.md`、
   `docs/design/architecture.md`、`docs/design/threat-model.md` 与本文件；`docs/guide/khala.md`、
   `docs/design/config.md`、`docs/guide/irisos.md`、`irisos/**` 与 `crates/**` 由其他
   worker 负责，本次未改。

## 六、本机纯 qemu VM 冒烟结果

环境：本机 libvirt session 侧的纯 qemu VM（不经 `bootc-image-builder`），跑 `provision.sh`
与四个服务。逐项结果：

- `provision.sh` 返回 0。
- `/etc/irisos/irisos.toml` 权限 `0600`，内容里没有 `api_key`。
- `/run/iris/sockets` 为 `3775`（setgid + sticky）；新建套接字属组继承 `iris-services`。
- 四个服务（`iris-infer` 系统服务，`iris-boxes`/`iris-skill`/`iris-khala` 用户单元）全部
  `active`。
- 本机 UDS 的 A2A 调用可用。
- 对外 HTTP 入口：无 token / 错 token 返回 401；带正确 Bearer token 后可访问 A2A 路由、
  `/cards` 增删改查；重启 infer 后卡片仍在（落 `cards_db` 持久）。
- 对外 HTTP 请求未自带 `iris.mcp` 时自动注入 boxes 生效：跨 UID（`iris-infer` 经
  `/run/iris/sockets/boxes.sock` 访问主用户租户）注入成功。
- `irish -c` 与 `irish -p` 都能走到 infer 的模型层。
- 模型调用本身因 VM 里用的是占位符测试 key 而在模型提供方鉴权处失败（**不是代码问题**）。
- 真实 Podman 集成测试当时未在云镜像 VM 里跑（无可用镜像源）；已在 bootc 真机验证里补跑（见下一节）。
- 上面这套冒烟已固化为可重跑入口：`irisos/vm-verify/`（纯 qemu 验证机，`stage.sh` →
  `serve.py` → `launch.sh` → 看 `irisos/dist/report.log`）与 `scripts/verify.sh`（仓库门禁）。

## 七、bootc 真机镜像验证结果（2026-12-17）

宿主 rootful podman（经 `flatpak-spawn --host sudo -n podman`）构建 `irisos:dev`，
用 `quay.io/centos-bootc/bootc-image-builder:latest` 转 qcow2（`--local --type qcow2
--rootfs xfs --config`），再用纯 qemu（不经 libvirt）起动真实 bootc 系统；入口与步骤入仓
在 `irisos/bootc-verify/`（`to-qcow2.sh` → `launch-qemu.sh` → `verify.sh` + `guest-check.sh`）。

报告：`PASS=62 FAIL=0 INFO=5`（宿主侧 9 + 验证机内 53）。已验证：

- `provision.sh` 返回 0；`/etc/irisos/irisos.toml` 0600 且无 `api_key`；主用户登录 shell
  `/usr/bin/irish`、属于 wheel；
- `/run/iris/sockets` 3775 root:iris-services，四个套接字属组/0660；`iris-infer`、
  `podman.socket`、`iris-boxes`/`iris-skill`/`iris-khala` 全部 active；
- 烘进镜像的沙箱归档 `quay.io/fedora/fedora-minimal:42`（126 MiB）可 `podman load`；
  `IRIS_BOXES__IMAGE_ARCHIVE` 与 `IRIS_BOXES__TENANTS` 已在 `iris-boxes` 环境里；
- UDS 与对外 HTTP 的 401/鉴权、`/cards` 增删改查（200/201/204/400/409）、卡片更新
  同步 agent-card、重启 infer 后卡片持久、`irish -c`；宿主侧经 hostfwd 18082 复验
  对外 HTTP 也都通过；
- 真实 Podman 集成测试（`IRIS_BOXES_TEST_PODMAN=1`，镜像 `quay.io/fedora/fedora-minimal:42`）
  在 bootc 真机里跑通：`真实_podman_的_shell_与文件读写` 与 `真实_podman_mcp_端到端` 均 ok。
- 模型调用仍是占位符 key，在模型提供方鉴权处失败，标 `INFO`（非代码问题）。

这次真机验证抓到并修掉三个只在 bootc/SELinux enforcing 上暴露的问题：

1. `provision.sh`：主用户被加入 `iris-services` 前用户管理器（`user@UID`）可能已启动
   （管理员先以主用户登录跑 provision），其进程附加组停在旧值，用户服务绑
   `/run/iris/sockets` 报 `Permission denied` 并 start-limit-hit。现无条件重起
   `user@UID.service`（只影响该用户的 systemd --user 与其服务，不影响 ssh 会话）。
2. `crates/boxes/tests/podman.rs`：真实 Podman 测试把 `selinux_relabel` 硬设成 `false`，
   在 enforcing 宿主上容器读 bind 挂的工作目录 `Permission denied`；改为与产品默认一致的
   `true`。
3. `irisos/bootc-verify/`：按实测修 `--type qcow2`（该版本 BIB 无 `-t`）、`--rootfs xfs`
   （不传报 `missing required info: DefaultRootFs`）、`localhost/irisos:dev` 源镜像前缀、
   BIB 产物属主 `nobody` 导致的 `mv` 权限不够；另修 `guest-check.sh` 对 `IRIS_BOXES__TENANTS`
   的断言（`systemctl show` 输出的 JSON 引号是转义的）。

未做：bootc 升级/回滚（需镜像仓库）、真实模型调用（需真 key）、libvirt 相关。
