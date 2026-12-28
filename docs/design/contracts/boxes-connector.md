# boxes 沙箱连接器：技术与接口契约参考

> 性质：技术与接口契约参考（非 PRD）。产品需求、行为规则与验收标准以 `docs/prd/boxes-connector.md` 为准；本文件承接原 PRD 中的接口、配置、协议与实现约束细节，供设计与实现参考。与代码现状冲突处以代码及最新审计为准。
>
> 本文件由原 `docs/prd/boxes-connector.md` 全文迁移而来，保留其中的代码结构调研、缺口分析、配置模型与字段表、命令拼接与二次解析自检模板、probe 与方言判定细节、MCP 工具表与参数 JSON schema、统一二进制复制抽象与引擎前缀解析、保存空间寻址映射表、环境变量与文件权限、测试与验收命令、外部方案 crate 评估、受影响文件清单，以及历史实现基线与调研记录。
>
> 配套文档：`docs/prd/boxes-connector.md`（连接器产品需求）、`docs/prd/boxes.md`（沙箱环境服务产品需求）、`docs/design/contracts/boxes.md`（沙箱环境服务技术契约）。

---

## 原文保留（调研与目标 PRD v4）

# boxes 沙箱连接器重构：调研与目标 PRD（v4）

> 状态：**调研与二次调研完成，评审意见已全部合入本 PRD；boxes 代码尚未改**。irisOS 已按主人要求先行改为**只保留 PRD 文档**（见下）。
> 基线：合并后 `origin/master`（`f337dafb75a234d6d90717db9c8555e92faf360c`）。首轮调研基线为 `5909832`。
> 修订记录：
> - v2：砍掉自研 `boxes-guest` 注入二进制方案，改为纯 `<command>` 管道模型。
> - v3：大版本合入后二次调研，补入会话作用域（`ScopeRegistry`）、`SaveSpace`、主机浏览器与 irisOS 接线。
> - v4（当前）：按主人评审逐条定稿——二进制复制抽象（`docker cp`/`podman cp`/SFTP/WSL + 高级自定义）、沙箱工作根直接用沙箱默认目录不探测 `/workspace`、沙箱默认放行、对端 fail-closed 模板确认、irisOS 只留 PRD（实现代码已清理）、本次做全平台兼容、MCP 工具描述明确标注 shell 方言、`SaveSpace` 只是寻址规则而非实际空间。


> **状态更新（已实施）**：v4 方案已完成编码并测试。正式契约已落到 [`docs/prd/boxes.md`](boxes.md)。实施时最终命名定为 `core::dir_ops`（错误类型 `DirError`、句柄 `DirHandle`），不再沿用本调研文档中期的 `rooted_fs` 名称；WSL 默认走通用流式复制兜底或自定义 `copy` 模板。

---

## 0. 已确认决策速览（不再悬而未决）

| 主题 | 定稿结论 |
| --- | --- |
| 定位 | Boxes 从容器管理工具变成**薄沙箱连接器**：只按 `command` 连接目标环境并映射成 MCP 工具，不创建/启停/删除容器或远端文件，不管容器生命周期 |
| 单沙箱配置 | 唯一必填项是 `command`（本地 `bash`/`powershell`/`fish`、远端 `ssh ...`、容器 `podman exec`/`docker exec`、WSL `wsl -d ...`、Cua `cua sb exec ...` 等）。另有**非必填高级项**：`cwd`（默认用目标 shell 自己的默认目录）、`copy`（自定义二进制复制命令模板） |
| 加速与连接复用 | **不往目标传任何二进制或守护进程**。`shell` 命令与二进制传输走独立 `<command>` 子进程管道；短小元数据 `fs_*` 复用常驻 `<command>` shell 管道（随机标记分帧 + 超时自愈），省掉每次 SSH/exec 握手 |
| 二进制复制 | Boxes 提供统一的**宿主文件系统 ↔ 目标文件系统二进制复制抽象**：默认按 `command` 自动选原生复制方式（本地直写、`docker cp`、`podman cp`、SSH 走 SFTP、WSL 走 UNC/`wslpath`），通用兜底为 raw stdin/stdout 流；高级选项 `copy` 允许用户自定义上传/下载命令模板 |
| 沙箱工作根 | **直接用沙箱默认工作目录**（目标 shell 启动后的默认目录；配了高级 `cwd` 则用 `cwd`），**不探测 `/workspace` 文件夹**。`fs_*` 相对路径与 `SaveSpace` `sandbox/<沙箱名>/` 共用此根 |
| Shell 方言提示 | 区分 Bash / POSIX sh / Fish / PowerShell 等。MCP 工具描述、`command` 参数描述、`sandbox` 参数说明里**明确写出目标 shell 类型与语法要求**，不让模型对着 PowerShell 写 bash |
| `SaveSpace` | **只是寻址规则（`local/` 与 `sandbox/<名>/`）加权限开关，不是一块实际存在的空间**。沙箱侧不对应任何宿主目录、不建宿主目录；`sandbox/<名>/` 解析后交给 Boxes 写入目标沙箱默认目录 |
| 沙箱默认审批 | **沙箱默认放行（`allow`）**，保持现有预设行为，不改 `policy.rs` 为默认 `ask` |
| 多沙箱管理 | 管理多个命名沙箱 profile；`default` 永远存在不可删；`sandbox_delete` 只断开 Boxes 自己的连接并移除配置，不动目标文件和容器；未注册沙箱名直接报错不隐式创建 |
| 对端（局域网协作）沙箱 | 默认 **fail-closed**：对端专属沙箱 `peer-...` 只有显式配了 `command` 或全局 `peer_command_template`（支持 `{name}` 占位符）才能连，否则报错，绝不落到主人本机 shell。补齐大版本 `ScopeRegistry` 白名单未接完的代码缺口 |
| irisOS | **暂缓实现，只保留 PRD 文档（`docs/prd/irisos.md`）**。本轮已把 irisOS 实现代码、systemd 单元、渲染脚本、测试、样例 TOML 与构建 skill 从工作树移除，并更新 `flake.nix`/`scripts/verify.sh`/文档引用（离线 `nix` 检查已通过）。因此 boxes **不再保留 UDS `boxes serve` 多 uid 守护进程**，收敛为宿主内嵌库 |
| 全平台兼容 | **本次就做宿主侧 Linux / macOS / Windows 全平台兼容**：用 `cap-std` 替换 Linux 专属 `openat2` 文件安全封装，修掉大版本刚引入的 `SaveSpace` 非 Unix 编译破坏，`local_shell`/Landlock/`rustix`/UDS 等 Unix-only 代码做平台门控 |

---

# 第一部分：现状与外部方案调研

## 1.1 当前 `crates/boxes` 的核心结构（`crates/boxes` 在大版本中未被改动）

| 位置 | 现状事实 |
| --- | --- |
| `config.rs:60` | `Config` 围绕容器引擎与生命周期：`engine`/`engine_endpoint`/`engine_cli`、`image`/`image_archive`/`allow_image_pull`、加固参数、`idle_ttl_secs`/`reaper_interval_secs`、`tenants`（uid 授权）、`http`、`upstream`。从 `IRIS_BOXES__*` 读。 |
| `backend/mod.rs:403` | `ContainerBackend` trait 9 个方法，围绕容器建/查/列/停/删与 exec。`EngineBackend`（bollard 套接字/`ssh://` 引擎 API）与 `CliBackend`（`podman`/`docker` CLI 拼参解析）。`CliBackend::start_exec`（`cli.rs:610`）的前缀子进程管道模式是连接器可复用的思路。 |
| `service.rs` | 一租户一容器 `boxes-<tenant>` + 宿主目录 `<workspace_root>/<tenant>`（bind 到 `/workspace`）。`SandboxInfo` 为 `{tenant, container, running}`。`list_sandboxes`（`:242`）扫宿主目录和带标签容器；`create_sandbox`（`:296`）建容器；`delete_sandbox`（`:314`）停删容器并 `remove_dir_all` 宿主目录；另有 `reconcile`、TTL `reaper`。 |
| `shell.rs` | 写死 `/bin/sh` + `setsid` + `/tmp` pid 文件（`:287-315`），`exec_request`（`:317`）硬编码 `working_dir="/workspace"`、`HOME=/workspace`。`BoundedOutput` 1 MiB 环形缓冲、`ShellSessions` 会话表、`ShellArgs` 参数契约可保留。 |
| `fs.rs` | 注释（`:3-4`）写明文件操作直接在宿主工作目录做（`core::rooted_fs` 的 `openat2`），不在容器里执行。`normalize_relative`（`:166`）限制 `/workspace` 内路径；`fs_read` 单次 1 MiB 上限，`fs_write` 支持 utf8/base64。 |
| `mcp.rs` / `daemon.rs` | `BoxesHandler` 构造时绑定 `tenant`，暴露 8 个工具；`http_router` 提供 `/tenants/{tenant}/mcp`、`GET/POST /sandboxes`、`DELETE /sandboxes/{tenant}`（Bearer 校验）。另有独立 `main.rs` 跑 `boxes serve` UDS 守护进程（`SO_PEERCRED` 多 uid 授权）。 |

## 1.2 大版本（`f337daf`）新增接线与缺口（二次调研实测）

1. **会话作用域 `ScopeRegistry`（`crates/desktop/src/scope.rs`）与对端 ACL**：
   - PRD（`docs/prd/boxes.md` §6、`docs/prd/peer.md:93`）规定：对端 `sandbox_*` 管理工具永不挂载（`scope.rs` 已强制 `Off`）；对端只允许 `peers.db` 的 `sandbox` 列（默认 `peer-<peer_id 前12位>`，不为 `default`），省略 `sandbox` 用 `default_sandbox`，显式传别的名字报错；本地会话默认 `sandbox_allow=None`、`default_sandbox="default"`。`/boxes` 只挂回环不挂对端 HTTPS（现状满足）。
   - **代码缺口（本次落地必须修）**：
     - `ScopeSnapshot`（`:58-79`）漏了 `sandbox_allow` 字段，`snapshot()`（`:449-461`）未拷贝；
     - `update_peer_policy`（`:301`）写的是 `let _ = sandbox_allow;`，主人改对端沙箱权限后旧 scope 未更新；
     - `agent_mcp.rs` 的 `run_scoped_call`（`:495-518`）不把 `scope` 传给 `call_local`/`call_upstream`，`sandbox_for_boxes`（`:122`）仍写死默认 `"default"`，不查 `default_sandbox`/`sandbox_allow`——白名单目前未生效；
     - `peer_a2a.rs:102-106` 在 `acl.sandbox` 为空时把 `sandbox_allow` 设成 `None`、`default_sandbox` 设成 `"default"`，存在退化为不限制沙箱的风险；
     - `local_fs_write` 的 `sandbox/` 分支（`tools.rs:340-349`）只查 `local_fs_write` 策略、不查 `sandbox_allow`，并临时 `SaveSpace::new` 直写宿主 `boxes/workspaces`。
   - 工具测试 `host_multisession.rs:26-39` 用 `/bin/true` 冒充引擎 CLI 建 `Service`（连接器改造后不再需要这种 mock）。

2. **`SaveSpace`（`crates/core/src/save_space.rs`）**：
   - 逻辑命名：`local/<路径>`（宿主工作目录 `local_root`）与 `sandbox/<沙箱名>/<路径>`（当前实现写死为容器 `/workspace`，落盘到宿主 `sandbox_workspaces_root/<沙箱名>` 目录，`create_dir_all` 后直接写）。带 `allow_local`/`allow_sandbox` 开关，用同步 `rooted_fs`（`openat2`）写入，返回 `SavedFile { logical_path, target, tenant, host_path, size }`。
   - 使用点：`host.rs:111-113` 建实例传给 `build_infer`（A2A `save_reply_files`（`core/src/tool/a2a.rs:533-568`）与 `delegate` 产物保存）与 `browser_manager.set_save_space`（`browser/mcp.rs:945-983` 的 `browser_save`/`browser_screenshot.save_as`）；`tools.rs:342-348` 的 `local_fs_write` 自己临时 new 一份。
   - 问题：薄连接器下目标沙箱不一定有宿主 bind 目录；且 `SaveSpace` 是寻址规则，不应在宿主造沙箱目录。
   - **新引入的非 Unix 编译破坏**：`core/src/lib.rs:27-28` 把 `rooted_fs` 标为 `#[cfg(unix)]`（只在 Unix 导出），而 `save_space.rs:327` 无条件调用 `crate::rooted_fs`——`f337daf` 在 Windows/macOS 上连 `core` 都编译不过（Linux CI 通过所以没暴露）。桌面 `local_tools.rs`、`landlock.rs` 与 `desktop/Cargo.toml` 的 `landlock`/`rustix` 也无条件依赖 Unix。

3. **主机内嵌浏览器**：跑在主机 OS 原生 Chromium + CDP，不进沙箱（`boxes.md` §6.1、`browser.md`）。其 MCP 走独立 `/api/browser/mcp` + scope token 鉴权 + `McpConfig` 直接下发 infer，所以截图能返回原生 `ContentBlock::image` 图片块。而宿主 `HostHandler::call_upstream`（`agent_mcp.rs:629-634`）只拼 text 块（会丢图片），且 `upstream_mcp_config_for`（`:641-658`）写死四个 server 名。

4. **irisOS 与独立 UDS**：irisOS 的 `iris-infer`（独立系统 uid）曾通过 UDS `/run/iris/sockets/boxes.sock` 访问 `boxes serve`。现已按主人决定把 irisOS 改为纯 PRD 文档并删除实现代码，因此 boxes 不再需要这套跨 uid UDS 守护进程与 `SO_PEERCRED` 授权（`infer` 嵌入桌面时 `into_embedded` 本就把 `boxes` 套接字置空不用）。

## 1.3 外部方案核实结论（不造轮子依据）

- **自研 guest 二进制注入**：已否决。底层仍是 `<command>` stdin/stdout 管道，却带来 musl 交叉编译、上传/版本缓存/noexec 路径/断线重传等负担，与薄连接器不符。
- **Cua（`trycua/cua`）**：
  - `cua` CLI/SDK 是沙箱/VM 管理器，适合做外部沙箱来源（`command = "cua sb exec dev"` 可直接接入我们的连接器），不适合嵌进 boxes。
  - `cua-spacesd` 是目标侧 TCP 3211 gRPC 守护进程（musl 压缩包 12–13 MB、解压约 30 MB，`/mcp` 只暴露 GUI driver 工具，本体许可证为 FSL-1.1-MIT 而非纯 MIT），不适合当 boxes 二进制传输/命令通道。
  - **电脑使用（GUI 键鼠/截图/窗口/无障碍树）后续扩展**：推荐用 Cua 官方发布在 crates.io 的纯客户端 Rust 库 **`cua-spacesd-client`**（MIT，`SpacesdClient` 直接有 `run`、`screenshot`、`click`、`type_text` 等方法，无 UniFFI/daemon/telemetry 依赖；`tonic 0.14`/`prost 0.14` 与我们 `Cargo.lock` 中现有版本一致；自带 `testing` mock feature）做独立工作包，走浏览器同款独立 HTTP MCP 下发。不依赖 `cua-sdk`（重型 UniFFI 门面）和未发布 crates.io 的 driver 内部 crate。
- **跨平台能力安全文件访问 `cap-std`**：Bytecode Alliance 维护（crates.io 累计 4800 万+ 下载，MIT/Apache-2.0），官方明确支持 **Linux、macOS、FreeBSD、Windows**。`cap_std::fs::Dir` 以已打开目录为能力根，提供 `open_with`/`OpenOptions`（`FollowSymlinks::No`）、`open_dir`、`create_dir_all`、`rename`、`remove_file`/`remove_dir` 等 FD/句柄相对操作，在各平台都防 `..` 与符号链接逃逸。直接用它替换自研的 Linux-only `openat2` `rooted_fs`，同时满足「不造轮子」和「全平台兼容」。
- 命令行切分与转义复用现成 crate：`shlex`（命令字符串转 argv）与 `shell-escape`（POSIX 单引号参数转义），均已在依赖树中；`shellexpand`（`~` 展开，workspace 已有）。

---

# 第二部分：目标 PRD

## 2.1 定位与核心不变量

1. **薄沙箱连接器**：Boxes 只负责把「进入某个目标环境的一条命令行 `command`」映射为统一的沙箱 MCP 工具，并管理多个这样的命名配置。
2. **不管外部生命周期**：不建/启/停/删容器或虚拟机，不连容器引擎 socket，无 `reconcile`、标签、TTL 回收；`shutdown()` 和 `sandbox_delete` 只清理 Boxes 自己拉起的子进程与管道连接，绝不删除目标文件或停删目标容器。
3. **单沙箱必填配置只有 `command`**；`cwd` 与 `copy` 均为可选高级项（默认自动）。
4. **沙箱默认放行**：沿用现有策略预设对沙箱工具 `allow` 的行为（工具描述如实说明目标环境，让用户知情，审批由用户自己在策略弹窗里调）。
5. **`default` 沙箱永远存在且不可删**（默认连本机 shell）；**沙箱名必须已注册**——访问未注册沙箱名返回「沙箱不存在，请先 `sandbox_create(name, command)`」，不隐式拉起本机 shell、不在宿主建目录。
6. **宿主全平台兼容**：Linux、macOS、Windows 上宿主侧文件寻址/复制与沙箱工具均可编译运行（目标侧 shell 按各自方言处理）。

## 2.2 配置模型

### 2.2.1 `Config` 与沙箱条目

- `Config` 删除容器引擎/镜像/加固/TTL 相关字段（`engine*`、`image*`、`allow_image_pull`、`workspace_root`、`idle_ttl_secs`、`reaper_interval_secs`、`read_only_root`、`network_mode`、`selinux_relabel`、`tenants` uid 矩阵、`socket_path`/`socket_dir` 多 uid 守护配置）。
- 新增统一沙箱声明 `sandboxes: HashMap<String, SandboxProfileConfig>`（可用 `IRIS_BOXES__SANDBOXES` JSON 传入，桌面也可由 `config.json` 注入）：
  - `command: String | Vec<String>`（**必填**，唯一连接项）；
  - `cwd: Option<String>`（可选高级项，目标内工作目录覆盖）；
  - `copy: Option<CopyProfileConfig>`（可选高级项，见 2.6）。
- 静态 `sandboxes` 条目 `source = config`：可查看调用，不可被 `sandbox_delete` 删除、不可被 `sandbox_create` 重名覆盖。
- `command` 解析：
  - 字符串用 `shlex` 切分为 argv（**不**经 `/bin/sh -c` 执行配置串），数组直接作为 argv；`~` 开头的独立路径参数（及 `-i=~/...` 值）用 `shellexpand` 展开；拒绝空 argv 与控制字符/NUL。
  - **绝不拼成本地 shell 管道串执行**（防止配置里的 `|`、`>` 在本机意外执行）。
- `command` 透明规范化：
  - 已知容器 exec 前缀（`podman exec`/`docker exec`）：缺 `-i`/`--interactive` 自动补 `-i`；含 `-t`/`--tty`（含 `-it`）在保存 profile 时直接报错并给出去掉 `-t` 的建议命令（伪终端混 stderr、回显、改 `\r\n`，破坏输出与复制）。
  - `ssh` 前缀：用户未指定 `BatchMode` 时自动加 `-o BatchMode=yes`，防密码提示占用 stdin 卡死（文档要求先配好密钥或 ssh-agent）。

### 2.2.2 `default` 与运行期沙箱

- `default`：静态/运行期配置都没给 `default` 时自动补 `{ command: 非 Windows 为 "bash"（探测无 bash 用 sh），Windows 为 "powershell -NoProfile" }`，`source = config` 不可删。
- 运行期 `sandbox_create(name, command)` 创建的条目 `source = runtime`，原子持久化到 `<data_dir>/sandboxes.json`（只存 `{name, command, cwd?, copy?}`），重启加载。不做隐式跨重启的后台远端进程接管（`boxes` 退出即关掉它拉起的子进程与管道）。

## 2.3 命令拼接与二次解析自检

`command` 是「进入目标环境的前缀」，Boxes 在其后追加 shell 执行参数：

1. **前缀末尾已是 shell 可执行文件**（识别 `sh`/`bash`/`dash`/`ash`/`zsh`/`fish`/`powershell`/`powershell.exe`/`pwsh`/`cmd`/`cmd.exe`）→ 直接追加该解释器的执行参数：
   - `sh`/`bash`/`dash`/`ash`/`zsh`：`["-c", script]`（脚本用 POSIX 兼容语法）；
   - `fish`：`["-c", fish_script]`（脚本用 Fish 语法）；
   - `powershell`/`powershell.exe`/`pwsh`：`["-NoProfile", "-Command", ps_script]`；
   - `cmd`/`cmd.exe`：`["/C", cmd_script]`（或首版提示 cmd 请用 `powershell`/`bash`——建议支持 `cmd /C` 最薄一层包装，描述标清批处理语法）。
2. **前缀末尾不是 shell**（如 `ssh user@host`、`podman exec -i box`、`docker exec -i box`、`wsl -d ubuntu`、`cua sb exec dev`）→ 在 probe 确定目标方言后追加解释器路径加 `-c` 参数（POSIX 用 `/bin/sh` 或 `sh`，PowerShell 用 `powershell -NoProfile -Command`，Fish 仅在显式识别时用）。
3. **中间 shell 二次拼接自检（金丝雀）**：`ssh`、`cua sb exec` 会把后续参数 join 成一行交给远端 shell 再解析。Probe 阶段发一段含单双引号、`$`、换行的固定测试串比对原样返回字节：
   - 一致 → 直传 argv 追加 `-c <script>`；
   - 不一致 → 用 `shell_escape` 单引号转义参数，或 base64/`printf` 管道包装给内层 `<sh>` 执行（b64/引号安全字符串不含裸空格），结果缓存于该 profile。
   所有 `fs_*` 脚本路径参数一律用 `shell_escape` 单引号转义，文件正文绝不放进 argv 字符串（防 ARG_MAX 与引号问题）。

## 2.4 Probe 与 Shell 方言（不探测 `/workspace`）

首次工具调用时惰性 `ensure_connected`（结果缓存，失败不缓存死状态；整体超时固定 15s）：

1. 优先顺序：若 `command` 末尾可执行名明确是 PowerShell（`powershell`/`pwsh`）则先试 PowerShell；若是 `cmd` 则试 cmd；其余先试 POSIX sh 再退 PowerShell。
2. 采集 `TargetCaps`：
   - `dialect: Dialect`：`Bash` / `PosixSh` / `Fish` / `PowerShell` / `Cmd`（`bash`/`zsh` 等按具体 shell 名或 PosixSh 归类——用 `ShellKind { name: String, family: DialectFamily }` 表达更清晰：`family` 为 `Posix | Fish | PowerShell | Cmd`，`name` 记录 `bash`、`fish`、`powershell`、`sh` 等具体名字）；
   - `os` / `arch`（`uname -s/-m` 或 PowerShell `$IsWindows`/`RuntimeInformation`）；
   - **默认工作目录 `work_root`**：高级配置给了 `cwd` 则 wrapper 里先 `cd` 过去并用它；否则取 shell 启动后的初始目录（POSIX `$PWD`/`pwd`，PowerShell `(Get-Location).Path`）。**完全不检查、不特判 `/workspace`**；
   - `shell_bin`（内层执行脚本的解释器路径）、`temp_dir`（`${TMPDIR:-/tmp}` 或 `$env:TEMP`）、`home`、工具可用性（`cat`/`mv`/`tail`/`head`/`base64`）。
3. 内层执行脚本用的解释器与目标 shell 方言对应规则：
   - 本地/远端 `bash`/`sh`/`zsh` 等 POSIX 兼容 shell：脚本统一用 POSIX sh 兼容语法执行（稳妥），工具描述里把目标 shell 标注为用户配置的 shell 名（如 Bash）并注明「按 POSIX sh/bash 语法执行」。
   - `fish`：脚本与 wrapper 用 Fish 语法生成，工具描述明确标 **Fish**。
   - `powershell`/`pwsh`：脚本与 wrapper 用 PowerShell 语法生成（`-NoProfile -Command`），工具描述明确标 **PowerShell**（并区分 Windows PowerShell 5.x 与 PowerShell 7+，probe 记录版本号）。
   - `cmd`：`cmd /C`，工具描述明确标 **Windows cmd 批处理**。
4. 探测失败时返回带 `<command>` stderr 的明确错误（区分 `ENOENT` 本机没这个程序、SSH 认证/连接失败、容器不存在或未运行），让模型能自我修正。

## 2.5 MCP 工具表与 Shell 方言明确提示

### 2.5.1 工具清单（10 个）

保留现有 `shell` + 7 个 `fs_*`（`fs_read`/`fs_write`/`fs_list`/`fs_stat`/`fs_mkdir`/`fs_remove`/`fs_edit`）的工具名、参数与返回 JSON 形状；新增 `fs_push`、`fs_pull` 两个直接二进制复制工具（见 2.7）。`shell` 的 `ShellArgs` 参数契约完全不变（1 MiB `BoundedOutput` 环形缓冲、会话名规则、`timeout_secs=0` 不限、取消优先 `biased select` 全部保留）。

### 2.5.2 工具描述必须写清目标 shell（两层都做）

1. **Boxes 本层（按沙箱绑定的 `BoxesHandler`）**：
   - `get_info()` 的 `instructions` 写明：「当前沙箱 `<name>` 的目标命令解释器是 **PowerShell 5.1（Windows）**，`shell` 执行的是 PowerShell 命令而不是 bash。请使用 PowerShell 语法与 cmdlet（如 `Get-ChildItem`、`Get-Content`、`$env:VAR`），不要使用 bash 的 `export`、heredoc 或 GNU 专用参数。」
   - `shell` 工具 `description` 与 `command` 参数 `description` 按 `family`/`name` 动态生成：
     - PowerShell：「在 PowerShell（<版本>）中执行命令。使用 PowerShell 语法：环境变量用 `$env:NAME`，路径分隔可用 `\` 或 `/`，列出目录用 `Get-ChildItem`（或别名 `ls`），不要用 bash 的 `export A=1` 语法。」
     - Fish：「在 Fish shell 中执行命令。注意 Fish 不是 POSIX sh：设置环境变量用 `set -x NAME VALUE` 而不是 `export NAME=...` 或 `NAME=... cmd`，字符串与变量展开规则见 Fish 语法。」
     - Bash / POSIX sh：「在 <Bash/POSIX sh> 中执行命令，可使用标准 POSIX shell 命令与重定向。」
     - Cmd：「在 Windows cmd 批处理中执行命令，使用 cmd 语法（如 `dir`、`set VAR=value`），不要使用 bash 或 PowerShell 语法。」
   - `fs_*` 工具描述也去掉「工作目录 `/workspace`」的旧话术，改为「相对路径相对于该沙箱的默认工作目录解析；也接受目标内绝对路径」。
   - 未 probe 时先按 `command` 名字推断初值（含 `powershell`/`pwsh` 标 PowerShell、含 `fish` 标 Fish、其余暂标 POSIX/Bash），probe 完成后缓存真实方言，后续 `list_tools` 返回精确描述。
2. **宿主聚合层（`agent_mcp.rs`）**：
   - 现状 `available_tools_for` 只缓存启动时从默认沙箱拉的一份工具 schema（`upstream_defs`）。只改 boxes 本层会导致模型经宿主 `/mcp` 看到的还是同一份静态描述。
   - 因此在 `HostHandler::available_tools_for` 生成 `boxes` 工具时，从 `boxes_service` 读取当前已注册的沙箱列表及各自方言摘要，动态写进 `shell`/`fs_*` 的 `description` 和 `sandbox` 参数 `description`：
     - 例如 `sandbox` 参数说明：`目标沙箱名（省略时用当前会话默认沙箱）。可用沙箱及其命令解释器：default = bash (Linux, 用 Bash/POSIX 语法)；win = powershell.exe (Windows, 必须写 PowerShell 语法)；fishy = fish (必须写 Fish 语法，禁用 export)。`（描述按各沙箱已知 `name`/`family` 实时拼装；沙箱太多时完整列出或列前 30 个并注明可 `sandbox_list` 查询，避免 prompt 无限膨胀）。
     - `shell` 工具描述前加一句：「不同沙箱的命令解释器不同（可能是 Bash、Fish 或 PowerShell），先看 `sandbox` 参数说明里目标沙箱的解释器类型，按对应 shell 语法写 `command`。」
     - 转发逻辑继续剥离 `sandbox` 参数后调用对应 `/boxes/tenants/<sandbox>/mcp`（或直连 service），不影响 `BoxesHandler` 自身描述。

## 2.6 统一二进制复制抽象（BinaryCopy）与 `fs_push`/`fs_pull`

### 2.6.1 抽象职责

Boxes 提供统一的**宿主文件系统 ↔ 目标文件系统二进制复制能力**（字节绝不进入模型 token）：

- 对上支撑三个场景：
  1. MCP 工具 `fs_push`（宿主 → 目标文件）、`fs_pull`（目标文件 → 宿主）；
  2. `SaveSpace` 的 `sandbox/<name>/` 二进制写入（如 `browser_save` 的 PNG、A2A 下载的文件字节）；
  3. 内部可复用的本地/远端文件流式读写。
- 复制目标路径定位：`SaveSpace` 来的相对 `rel` 拼到目标沙箱默认工作目录 `work_root` 下得到目标绝对路径；`fs_push`/`fs_pull` 的目标 `path` 按 `fs_*` 同一规则解析（相对路径基于 `work_root`，绝对路径用原值）。

### 2.6.2 内置默认复制方式（按 `command` 自动识别，零额外配置）

| 识别到的目标类型 | 默认复制方法 | 上传（宿主 → 目标） | 下载（目标 → 宿主） |
| --- | --- | --- | --- |
| 本地 shell（`bash`/`sh`/`fish`/`powershell`/`pwsh`/`cmd`） | **LocalFs 直接文件读写** | Boxes 用 `cap-std` 安全目录句柄直接在目标路径写临时文件并原子替换（不起 shell 子进程；`work_root` 下的路径做防 `..`/symlink 边界校验） | 直接从目标路径读字节流写宿主目标临时文件再 rename |
| `docker exec` | **DockerCp** | `<docker 前缀> cp <宿主源文件> <容器>:<目标绝对路径>` | `<docker 前缀> cp <容器>:<目标绝对路径> <宿主临时文件>`，完成后 rename 到 `local_path` |
| `podman exec`（含 `wsl ... podman exec` 等带前缀形式） | **PodmanCp** | `<podman 前缀> cp <宿主源文件> <容器>:<目标绝对路径>` | `<podman 前缀> cp <容器>:<目标绝对路径> <宿主临时文件>` |
| `ssh` | **Sftp** | 由 ssh argv 转成 `sftp` 参数（程序换 `sftp`，`-p` 端口转 `-P`，保留 `-i`/`-F`/`-o`/`user@host`），以 `sftp -b -` 批处理执行 `put`（双引号安全包裹路径） | 同上，批处理执行 `get` |
| `wsl`（WSL 发行版） | **WslUnc**（Windows 宿主优先） | 提取 `-d <distro>`，用 `<command 的 shell 前缀> wslpath -w <目标绝对路径>` 转成 `\\wsl.localhost\...`（或 `\\wsl$\...`）UNC 路径，Boxes 直接当本地路径读写；`wslpath` 不可用时回退管道流 | 同左，UNC 路径直接读写 |
| 其他或自动解析不出原生参数 | **Stream 通用流式管道** | 独立 `<command>` 子进程，stdin raw 字节流写入目标临时文件再 `mv`（POSIX `cat` / PowerShell 标准输入流写 `FileStream`） | 独立 `<command>` 子进程，目标把原始字节写到 stdout（`cat` / 文件流 CopyTo），Boxes 从 stdout 流式落盘 |

细节与容错：
- **引擎 cp 前缀与容器名解析**：从 argv 找到引擎可执行名（`docker`/`podman`）与 `exec` 子命令位置，cp 前缀取 `argv[..exec_index]`（保留前面的 `sudo`/`wsl -d ...` 等前缀，去掉 `exec` 及其后面的容器参数）；在 `exec` 之后跳过选项及其参数（已知带值选项 `-u/--user`、`-w/--workdir`、`-e/--env` 等）取出第一个非选项 token 作为容器名。解析不出容器名时不使用 cp 内置方法，直接走 `Stream`。
- `docker cp`/`podman cp` 直接覆盖目标文件非原子，适合二进制传输；如需原子保证由目标路径先写临时再 `mv`（Stream 路径默认原子）。`fs_push` 失败或内置默认方法失败时，**自动回退 Stream 重试一次**，返回里如实写 `method: "stream"`；两者都失败才把 stderr 返回给模型。
- `BinaryCopy` 的读/写接口都做成异步流式（`tokio::io::AsyncRead`/`AsyncWrite` 或 64 KiB 分块 reader/writer），`fs_push`/`fs_pull` 传大文件不全量进内存；`SaveSpace` 来的内存字节（PNG/A2A 文件）写临时文件后走同一接口。

### 2.6.3 高级自定义复制配置（可选 `copy`）

- `CopyProfileConfig { upload: Option<CommandSpec>, download: Option<CommandSpec> }`（字符串或 argv 数组），默认 `None` = 用内置自动默认。
- 占位符：`{local}` 与 `{remote}`。
  - `upload`：`{local}` = 宿主侧源文件路径，`{remote}` = 目标侧目标绝对路径。例如自定义 `["custom-cp", "--to", "{local}", "{remote}"]` 或字符串 `"docker -H ssh://box cp {local} myc:{remote}"`。
  - `download`：`{local}` = 宿主侧目标文件路径（Boxes 传一个同目录临时文件路径，成功后由 Boxes 原子 rename 到最终 `local_path`），`{remote}` = 目标侧源文件绝对路径。
- 替换规则：argv 数组逐元素检查——元素恰好等于 `{local}`/`{remote}` 时整元素替换（路径含空格也绝对安全）；含占位符的长元素（如 `myc:{remote}`）做子串替换。字符串先用 `shlex` 切分再按同一规则替换；不经本地 shell 解释。
- 若用户配了自定义 `upload`/`download`：**优先执行自定义模板**，不擅自换内置方式；自定义命令失败时把 stderr 和实际 argv 摘要返回（附 `method: "custom"`），便于用户修正模板（内置默认才会自动回退 Stream）。
- 工具返回 JSON：`fs_push` 返回 `{path, bytes_written, sha256, method}`，`fs_pull` 返回 `{local_path, bytes_written, sha256, method}`，不返回文件内容。

### 2.6.4 `fs_push`/`fs_pull` 参数与宿主侧路径规则

- `fs_push`：`{ local_path, path, overwrite? = true }`；`fs_pull`：`{ path, local_path, overwrite? = true }`（均 `deny_unknown_fields`，`sandbox` 路由参数由宿主注入并剥离）。
- 宿主侧 `local_path` 边界（防提示词注入把 `~/.ssh` 等私密文件传去远端，或把远端文件写进 `~/.bashrc`）：
  - 支持传 `local/<相对路径>`（与 `SaveSpace` 寻址规则一致）或宿主工作目录内的相对路径；统一解析到 `SaveSpace.local_root`（宿主工作目录）下，用跨平台 `cap-std` 目录能力校验拒绝 `..` 逃逸与符号链接逃逸。
  - 如需允许宿主其他目录作为 `local_path` 根，通过 `SaveSpace`/`HostConfig` 的显式本地允许根列表配置（默认只有 `local_root`）。不创建任何额外「交换目录空间」实体。
- `fs_read`/`fs_write` 的 `encoding=base64` 保留兼容（小片段用），描述注明「跨宿主传输大文件或二进制请用 `fs_push`/`fs_pull`」。

## 2.7 `SaveSpace`：纯寻址规则 + Boxes 写入能力（不是实际空间）

1. **去掉「实体空间」语义**：`SaveSpace` 只是 `local/<rel>` 与 `sandbox/<name>/<rel>` 两条命名规则 + `allow_local`/`allow_sandbox` 两个权限开关，不拥有也不创建任何沙箱目录。
   - 删除 `SaveSpace.sandbox_workspaces_root` 字段（构造函数改为 `SaveSpace::new(local_root)` 加 `.with_sandbox_writer(...)` 等 builder，全部调用点同步改）。
   - 沙箱侧根由 boxes 自己按沙箱 `work_root` 决定，`SaveSpace` 不关心目标真实目录在哪。
2. **`SandboxWriter` 接口（放在 `core`，`core` 不依赖 `boxes`）**：
   ```rust
   #[async_trait::async_trait]
   pub trait SandboxWriter: Send + Sync {
       async fn write_sandbox_file(&self, name: &str, rel: &Path, bytes: &[u8]) -> Result<String, String>;
   }
   ```
   返回目标内实际写入路径字符串（`target_path`）。在 `boxes` 里为 `Service` 实现它：检查沙箱 `name` 已注册（未注册报错）→ `ensure_connected` 拿 `work_root` 与 `BinaryCopy` → 把 `rel` 写到目标 `<work_root>/<rel>`（先校验 `rel` 无 `..`/绝对路径越界，`SaveSpace` 已做一遍解析）→ 返回目标路径。
3. **方法改异步**：`SaveSpace::write_file`、`ResolvedFile::write`、`ResolvedDir::write_file` 改为 `pub async fn`。结构体字段保持 owned `Send`（`ResolvedDir` 可跨 `.await` 持有，`a2a.rs` 的 `save_reply_files` future 继续 `Send`）。
   - `local/` 分支：在 `local_root` 上用跨平台 `cap-std` 写入。
   - `sandbox/` 分支：`sandbox_writer` 必须已注入，否则报错「未配置沙箱写入器」（不再 fallback 写宿主目录——彻底贯彻「寻址规则而非实体空间」）。
4. **返回结构**：`SavedFile` 删除 `host_path` 字段，改为 `{ logical_path, target, tenant: Option<String>, target_path: Option<String>, size }`（`local/` 时 `target_path` 可填本地绝对路径字符串，沙箱时填目标内路径）。`browser/mcp.rs` 返回 JSON 改为 `{save_as, target, bytes, source, target_path}`（去掉 `host_path`）。`browser_e2e.rs` 相关断言同步更新。
5. **宿主单实例分发与权限**：`host.rs` 只建一个带 `sandbox_writer = boxes_service` 的 `SaveSpace`，同时交给 `build_infer`（A2A/`delegate`）、`browser_manager` 和 `HostState`（供 `local_fs_write` 用，删除 `tools.rs` 临时 new 的行为）。
   - `local_fs_write` 的 `sandbox/<t>/...` 分支在调用前先过 scope 的 `sandbox_allow` 检查（见 2.8）。

## 2.8 `shell` 与 `fs_*` 的命令通道执行（保留第 2 部分核心机制）

### 2.8.1 `shell`（独立 `<command>` 子进程管道）

- 对外契约不变；foreground/background `action=run` 都 spawn 独立 `<command>` 子进程（不占用 `fs_*` 常驻通道）。stdin：foreground `null`、background `piped`；stdout/stderr 并发读取。
- wrapper：不硬编码 `/workspace`、`HOME=/workspace` 或 `-w`；默认在目标 shell 默认目录（或高级 `cwd`）运行。POSIX wrapper 在探测到的 `temp_dir` 下建 pid 目录并 `setsid`（保留现有进程组与取消时杀组的思路）；PowerShell wrapper 在 `$env:TEMP` 下记录进程并用 `taskkill /PID <pid> /T /F`（或 CIM 子进程遍历）做超时/取消清理；Fish wrapper 用 Fish 语法；Cmd 用 `cmd` 包装并 `taskkill /T /F`。
- `tokio::process::Command` 的本机进程组设置加 `#[cfg(unix)]`（Windows 用 `child.kill()`/`kill_on_drop`）。远端清理如实为 best-effort。

### 2.8.2 `fs_*`（7 个，在目标内执行）

- 路径规则：拒绝 NUL 与空串（`fs_list` 默认 `.`）；相对路径相对 `work_root`（沙箱默认目录）解析（允许 `.`/`..`）；绝对路径接受目标文件系统绝对路径（`/...` 或 Windows `C:\...`）；不再限制必须在 `/workspace` 下。返回 JSON 字段与现有 `fs.rs` 保持一致。
- **通道 A（常驻 shell 命令通道，给短元数据）**：
  - 每沙箱按需保留 1 条：POSIX 起 `<command...> sh`（不带 `-i`，stdin/stdout/stderr 管道）；PowerShell 起 `<command...> powershell -NoProfile`（裸 REPL，启动先发 `$function:prompt = { '' }` 清提示符，不用可能等 EOF 的 `-Command -`）；Fish 沙箱元数据脚本若用简单 POSIX 工具调用则仍用探测到的内层 sh（或按 Fish 写单行脚本，包装一致即可）。
  - 内部 `AsyncMutex` 串行使用；脚本带随机 128 位 nonce 的 `BEGIN`/`END_<code>` 标记，内层 stdin `< /dev/null`，参数单引号转义；忽略上一个 `END` 到本次 `BEGIN` 之间的残余噪音字节。
  - 内部超时固定 20s；超时/EOF/标记异常即杀掉该常驻子进程并丢弃，下次自动重开；幂等读（`fs_list`/`fs_stat`）自动重试一次；重开失败退化为一次性 `<command>` 子进程执行。空闲 5 分钟自动关闭释放连接。提供全局开关 `IRIS_BOXES__PERSISTENT_SHELL=off` 可关掉复用便于排障（默认开，不是单沙箱配置项）。
- **通道 B（独立 `<command>` 子进程 raw 字节流，给内容读写）**：
  - `fs_read`：子进程 stdout 直接吐 raw 文件字节，**文本行扫描/分页、`auto` 检测非 UTF-8/NUL、base64 编码全在 Boxes 本地做**（目标不需要 `base64`，单次返回原始字节上限 1 MiB 保留）。
  - `fs_write`：Boxes 本地把 content 按 utf8/base64 解码成原始字节，流式写进子进程 stdin 由目标写临时文件再原子 `mv`（POSIX `test -L` 拒写 symlink；PowerShell 标准输入流 CopyTo `FileStream` + `Move-Item`）。小文本写可用通道 A 优化（可选），首版统一走通道 B 保证代码路径只有一条、行为可预测。
  - `fs_edit`：经通道 B 读入 Boxes（上限 32 MiB），用与现有完全相同的 Rust 字符串匹配规则在本地校验并替换，再经通道 B 原子写回（对目标零 python/sed 依赖，语义 100% 保留）。
  - `fs_list`/`fs_stat`/`fs_mkdir`/`fs_remove`：优先通道 A（失败退一次性子进程），输出结构化记录（PowerShell `ConvertTo-Json -Compress`；POSIX 避免解析 `ls` 而用 shell glob/test 或 `find -print0` 记录）在 Boxes 组装现有 JSON 字段。`fs_remove` 拒绝删根、非空目录须 `recursive=true`、symlink 只删链接本身。

## 2.9 多配置管理、`boxes` 库化与宿主/作用域集成

### 2.9.1 `boxes` 收敛为纯库（去掉 UDS 多 uid 守护进程）

- 删除 `crates/boxes/src/main.rs`（`boxes serve` 二进制）及 UDS 多 uid 授权（`TenantAccess`、`TenantConfig.uids`、`SO_PEERCRED` 校验、`IRIS_BOXES__TENANTS`、`socket_dir` 共享组权限逻辑）。`tenant.rs` 只保留 `validate_tenant` 名字规则（以及沙箱名错误提示）。
- `Config` 保留：新的 `sandboxes`、`shell.default_timeout_secs`（可选 `peer_command_template` 也可放这里或由宿主管理），保留 `upstream`（`IRIS_BOXES__UPSTREAM__URL` 转发到上游 boxes MCP，若 `upstream` 仍被用到则留，否则可一并清理——默认保留代码改动小）与 `http`（如 `http_router` 不需要从环境读 token 则简化）。
- `daemon.rs` 保留 `http_router`（`/tenants/{tenant}/mcp`、`GET/POST /sandboxes`、`DELETE /sandboxes/{tenant}`，Bearer `HttpToken` 校验）供桌面 `.nest("/boxes", ...)` 使用；删掉 UDS `serve_unix`/`router` 和 `spawn_reaper`；`embed.rs` 里的 `serve_tcp_embedded`/`serve_with_backend` 若只测自己且宿主不用（`host.rs` 直接用 `http_router`）则精简或删除，避免维护死装配代码。`README.md` 中的 `cargo run -p boxes ... serve` 说明同步删除。
- `infer` 的 `BoxesConfig`（`crates/infer/src/config.rs:104` 默认 `/run/iris/sockets/boxes.sock`）：那是 irisOS 非嵌入旧默认。把 `BoxesConfig::default()` 的 `socket`/`tenant` 默认改为空字符串（默认不自动注入 boxes UDS；桌面嵌入已显式置空不受影响），并清理 `infer` 测试中对旧默认 `/run/iris/sockets/boxes.sock` 的断言（`irisos` 脚本已删除，`bootc-verify` 断言早已随之移除）。

### 2.9.2 `Service` 与 `SandboxInfo`

- `Service::new(config)`（测试可注入内部 command runner 工厂 `Service::with_runner(...)`），无 backend 参数。
- `SandboxInfo` 改为 `{ name, command, source, dialect: Option<String>, os: Option<String>, connected: bool, active_sessions: usize }`（序列化可同时带 `tenant` = `name` 兼容旧字段名读取；删掉 `container`、`running` 或把 `running` 含义注明改为 profile 可用/连接中——建议干净用 `connected` 并同步更新测试）。`dialect` 在 probe 后填真实方言名（如 `powershell`、`bash`、`fish`），未 probe 时给按 `command` 推断的初值。
- `list_sandboxes()`：只列 profile 注册表内容（不再扫宿主目录、不查容器标签、不阻塞逐个 probe 远端）。
- `create_sandbox(name, command)`：校验名字与 `command`（含 `-t` 拒绝），重名报错，写入 runtime 存储，返回 `SandboxInfo`（惰性连接）。
- `delete_sandbox(name)`：拒绝 `default` 与 `source = config`、拒绝有活跃 exec 的沙箱；其余断开 Boxes 子进程/常驻通道、清会话表、从注册表和 `sandboxes.json` 移除。绝不碰目标文件/容器。
- HTTP `/sandboxes`：`POST` body `{name, command, cwd?}`（旧 `{tenant}` 返回 `400` 提示需带 `command`），`DELETE` 语义改为只移除连接配置；`upstream` 模式下 `/sandboxes` 管理接口维持返回 `501` 的现有约定。

### 2.9.3 宿主接线与 `ScopeRegistry` 补齐

- `host.rs`：删 `EngineTarget`/`EngineBackend`/`CliBackend` 连接、`reconcile`、`create_sandbox("default")` 容器调用、`spawn_reaper` 与 `format_box_endpoint`，直接 `boxes::service::Service::new(boxes_cfg)`，`http_router` 继续 `.nest("/boxes", ...)`（仅回环）。宿主机无 Podman/Docker 也能启动 `iris-app` 与 `serve_headless`。
- `sandbox_*` 工具：`sandbox_create` schema 改为 `{name, command}`，`required: ["name", "command"]`，描述说明「只注册连接，不创建容器；之后用 `sandbox` 参数选择执行沙箱」；`call_sandbox` 传给 `create_sandbox(name, command)`；`sandbox_delete` 继续拒绝 `default`。`call_sandbox` 增加 scope 防御（非本机 `is_local_conversation` 拒绝）。
- `scope.rs` / `agent_mcp.rs` / `peer_a2a.rs` 修复（对齐大版本 PRD 规则）：
  1. `ScopeSnapshot` 加 `sandbox_allow: Option<Vec<String>>` 并在 `snapshot()` 拷贝；
  2. `update_peer_policy` 修复 `entry.sandbox_allow = sandbox_allow`（删掉 `let _ =`）；
  3. 新增 `resolve_sandbox_for_scope(input, scope)`：未传 `sandbox` 用 `scope.default_sandbox`（空则 `"default"`）；显式传则 `validate_tenant` 后查 `scope.sandbox_allow`（`Some(list)` 不在列表即报越权错误）；
  4. `run_scoped_call` 把 `scope` 传给 `call_upstream`、`call_local`、`call_sandbox`；`call_upstream` 对 `boxes` 用上述函数解析并剥离 `sandbox` 后转发 `/boxes/tenants/<name>/mcp`；`local_fs_write` 的 `sandbox/` 分支同样先过 `resolve_sandbox_for_scope`；
  5. `peer_a2a.rs` 在 `acl.sandbox` 为空时回退到 `peer-<peer_id 前12位>` 而非 `None`/`default`；
  6. 对端 `sandbox_*` 强制 `Off` 逻辑保持不动。

### 2.9.4 对端专属沙箱 `command` 来源（已确认的 fail-closed + 模板）

- 对端专属沙箱 `peer-...` 的 `command` 只能来自：
  a) 用户/管理员为该名字显式配置的静态 `sandboxes` profile 或已创建的同名 profile；
  b) 可选全局高级配置 `peer_command_template`（字符串或数组，`{name}` 占位符替换为对端沙箱名，规则同 `copy` 模板替换；例如 `["podman", "exec", "-i", "peer-{name}"]`）。
- 两者都没配时：**fail closed**，对端调用 `shell`/`fs_*` 返回「对端沙箱 `<name>` 未配置连接命令」明确错误，绝不默认本机 `bash`/`sh`。本地用户显式 `sandbox_create("peer-...", "...")` 配过也算已配置（用户知情授权）。

### 2.9.5 沙箱默认策略

- 按主人决定**保持沙箱默认放行**：`policy.rs` 现有预设不改默认 `allow`（`shell`/`fs_*`/`fs_push`/`fs_pull`/`sandbox_*` 继续默认放行），更新 `policy.rs` 注释说明「沙箱默认放行是明确产品决策；沙箱工具描述会写明目标解释器与环境」。`local_*` 本机层默认策略不动。
- 旧环境变量（`IRIS_BOXES__ENGINE_*`、`IRIS_BOXES__IMAGE*`、`IRIS_APP__SANDBOX_IMAGE`、`IRIS_APP__SANDBOX_ENGINE`、`IRIS_BOXES__TENANTS` 等）若仍被设置：启动打印一次明确迁移警告（提示已被 `command` 连接器模式取代，不再使用容器引擎），不静默忽略造成「以为在隔离容器里」的误解。

## 2.10 全平台兼容（本次就做：Linux / macOS / Windows 宿主）

1. **`core::rooted_fs` 改用 `cap-std` 并解除 `#[cfg(unix)]` 限制**：
   - `core/Cargo.toml` 增加 `cap-std`（workspace 统一管理版本）；`lib.rs` 中去掉 `rooted_fs` 的 `#[cfg(unix)]`（`daemon` 保持 `#[cfg(unix)]` UDS 脚手架）。
   - `rooted_fs` 对外函数签名中的 `std::os::fd::OwnedFd` 全部改为 `cap_std::fs::Dir`（跨平台目录能力句柄）：`open_root(path)` 用 `cap_std::fs::Dir::open(cap_std::ambient_authority(), path)` 打开根，后续 `open_file_read`/`open_file_write`/`open_file_edit`/`stat`/`mkdir_all`/`write_atomic_at` 等基于 `Dir` 的相对 `open_with`/`open_dir`（`OpenOptions::follow(FollowSymlinks::No)`）与 `rename`/`remove_file`/`remove_dir` 实现；`write_atomic_at` 在同目录创建临时文件写完后 `Dir::rename` 替换（Windows 上 `rename` 覆盖已存在文件用 `cap-std` 的替换语义或先移除目标——用 `cap_std::fs::Dir` 支持的替换接口处理 Windows 已有目标文件替换，实施时按 `cap-std` 实际 API 核实）。
   - `core::rooted_fs` 单测（含 symlink 逃逸、FIFO 测试——FIFO `mkfifo` 测试改为 `#[cfg(unix)]` 或普通特殊文件测试）改为跨平台运行；Windows 符号链接需要开发者模式/权限，测试中创建不了 symlink 时跳过该项或用 junction 替代说明。
2. **`SaveSpace` 与 `local_tools` 去 Unix 类型**：
   - `SaveSpace` 使用改后的跨平台 `rooted_fs`/`cap-std` 写 `local/`，`sandbox/` 交给 `SandboxWriter`（本机沙箱 `LocalFs` 也用同一套 `cap-std`），彻底修掉 `f337daf` 的非 Unix 编译破坏。
   - `local_tools.rs`：`root_fd()` 改返回 `cap_std::fs::Dir`（函数名可改 `root_dir()`），删除 `std::os::fd::OwnedFd`；`local_shell` 按平台分支：
     - Linux：保留 `/bin/bash` + Landlock（`landlock` crate 移到 `[target.'cfg(target_os = "linux")'.dependencies]`，`landlock.rs` 和 `lib.rs` 的 `pub mod landlock` 加 `#[cfg(target_os = "linux")]`），进程组用 `process_group(0)` 与 `signal` 杀组；
     - macOS：`/bin/sh`（或 `/bin/bash`）`-c` 执行，`process_group(0)` 管理，无 Landlock（工具描述注明「macOS 下无 Landlock 内核目录隔离，由策略审批保护」）；
     - Windows：`powershell -NoProfile -Command <command>`（找不到 `powershell` 时用 `pwsh`），`kill_on_drop(true)` 与 `child.kill()` 结束进程（`taskkill /T /F` 尽力清理子树）。
   - `desktop/Cargo.toml`：`rustix`（`process` feature）移到 Unix target 依赖，仅保留给 Unix 进程组/信号逻辑使用（或改用纯标准/tokio API 直接移除桌面 `rustix`）。
3. **其余 Unix-only 编译点平台门控**：`desktop` 中 `browser/cdp.rs`、`manager.rs`、`secrets.rs`（文件 `0o600` 权限设置用 `#[cfg(unix)]`，Windows 依赖用户 profile 目录 ACL）、`conversations.rs`、`memory.rs`、`peer/store.rs`、`peer/tls.rs`、`host.rs` 及 `infer`（`cards.rs`/`executor.rs`/`server.rs`/`tasks.rs`）、`skill`/`khala` 的 `serve_unix` UDS 入口与 `signal::unix`、`process_group` 引用：逐一用 `#[cfg(unix)]` 门控（非 Unix 不提供 UDS 监听或返回明确「该平台请用回环 HTTP」错误；`khala`/`skill` 的 TCP/HTTP MCP 路由本身不依赖 UDS 的部分保持全平台可用）。`core::McpConfig` 的 `socket` 字段已有非 Unix 报错逻辑（`mcp.rs:508-510`），保留。
4. **验证方式（如实说明，不虚报）**：
   - Linux nix devShell 内：跑 `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿。
   - 跨平台编译与测试验证：nix devShell 默认缺 Windows/macOS 交叉链接器与 C 依赖工具链（`rusqlite bundled` 等 build script 需要目标 C 编译器），因此：
     - 在 Linux 上额外做 **Windows GNU target 交叉 `cargo check`**（nixpkgs 提供 `pkgsCross.mingwW64` 交叉工具链或 `cargo check --target x86_64-pc-windows-gnu`，`check` 不链接最终二进制但会跑 build script，需要对应 mingw cc——把交叉工具链按需用 `nix shell` 临时引入，**不改动默认 devShell 的常规构建要求**）；
     - 或新增 GitHub Actions 矩阵（`ubuntu-latest`、`macos-latest`、`windows-latest`）跑 `cargo check -p iris-app` 与 `cargo test -p core` 作持续保障。实施时以能在本环境实际跑通的交叉 `cargo check` 结果为准，跑不了的目标平台如实标注未实跑。

## 2.11 电脑使用工具（后续独立工作包，不进本次 boxes 改造）

- 不阻塞本次 boxes 薄沙箱连接器落地；仅在 PRD 留定接口边界，避免后续返工：
  - 用 `cua-spacesd-client` Rust 库（MIT）封装自己的 `pc_*` rmcp 工具（截图返回 `ContentBlock::image`，兼顾无障碍树文本 + 元素点击与坐标点击）；
  - 挂载方式照抄 `browser_*`：独立 `/api/computer/mcp` Streamable HTTP + scope token 鉴权（检查 `scope.sandbox_allow`）+ 作为 `McpConfig` 直接下发 infer（不走会丢图片的 `HostHandler::call_upstream`）；
  - 沙箱 profile 允许可选 spacesd 关联信息（不违反 `command` 唯一必填），与 `shell`/`fs_*` 共用 `sandbox` 名字；观察类工具与动作类工具的策略可单独配置。

---

# 第三部分：测试、验收与文件清单

## 3.1 测试与验收契约

1. **配置与命令解析单测**：
   - `command` 字符串（引号、`~`）与数组解析；空串、控制字符拒绝。
   - shell 末尾识别与方言初判：`bash`、`podman exec -i box bash`、`fish`、`powershell.exe`、`ssh user@host`、`wsl -d ubuntu`、`cua sb exec dev` 各自追加正确参数。
   - `podman exec`/`docker exec` 自动补 `-i`、拒绝 `-t`/`-it` 并给修正建议；`ssh` 自动补 `BatchMode=yes`。
   - 静态配置同名冲突报错；`default` 自动补齐且不可删；未注册沙箱名返回「沙箱不存在」错误。
2. **工具表与方言描述测试**：
   - boxes 本层工具表恰好 10 个（`shell` + 7 `fs_*` + `fs_push` + `fs_pull`），`deny_unknown_fields` 生效。
   - 本地 PowerShell 沙箱（用假 `command` 或 mock runner 指定 `family=PowerShell`）：`shell` 工具描述、`command` 参数描述、`instructions` 明确含 `PowerShell` 与 PowerShell 示例，且不含「执行 bash」误导文案；Fish 沙箱描述明确含 `Fish` 与 `set -x` 提示；Bash 沙箱标 Bash/POSIX。
   - 宿主聚合层 `HostHandler::available_tools_for` 对 `boxes` 工具生成的 `sandbox` 参数描述包含各已注册沙箱名与各自解释器类型（如 `default = ... bash`、`win = ... PowerShell`），模型调用前可见；转发前 `sandbox` 被剥离。
3. **本地 POSIX shell 全工具测试（无 Podman 环境）**：
   - `shell` foreground 退出码与 stdout/stderr、background `output`/`send`/`kill`/`list`、同名冲突、超时/取消进程清理、1 MiB 截断提示。
   - 7 个 `fs_*`：默认工作目录用临时目录（验证默认不探测 `/workspace`，把 `work_root` 设为某个普通目录而非 `/workspace` 时一切正常），覆盖文本行分页逐字节一致（含 `\r\n`）、目标 PATH 无 `base64` 时 `fs_read` 自动 base64 仍正确、`fs_write` 原始字节含 NUL、`fs_edit` 唯一性/`replace_all`、symlink 拒写、`fs_list` 深度、`fs_stat`、`fs_mkdir`、`fs_remove` 非空保护。
4. **多沙箱隔离与生命周期**：
   - 两个沙箱 A/B 会话表与默认目录文件互不可见；`sandbox="B"` 路由正确。
   - `create_sandbox` 不动容器；`delete_sandbox` 后目标目录内文件仍存在；`default` 与 `config` 沙箱不可删。
   - runtime `sandboxes.json` 持久化重载；`shutdown()` 清理本地子进程。
5. **统一二进制复制（BinaryCopy）测试**：
   - 本地沙箱 `LocalFs`：直接读写目标路径且 `method = "local"`，16 MiB 随机二进制 sha256 一致、不进入模型 token。
   - 自定义 `copy.upload`/`download` 模板：用测试辅助命令（如 `cp` 或自定义复制脚本）配置 `{local}`/`{remote}` 占位符（含路径带空格场景验证整元素替换），断言自定义模板被调用且 `method = "custom"`；模板退出非零时返回 stderr 而非静默成功。
   - `Stream` 兜底：内置 copy 方法注入失败时自动回退 Stream 且字节一致，`method` 如实标 `"stream"`。
   - 宿主 `local_path` 用 `../` 或 symlink 逃逸、根外绝对路径拒绝。
   - 引擎前缀解析单测：`podman exec -i mybox`、`wsl -d u docker exec -u root -w /app -i box2` 正确解析出 cp 前缀与容器名（`podman` + `mybox`；`wsl -d u docker` + `box2`），无法解析时回退 Stream。（`podman cp`/`sftp` 真实环境测试用 `#[ignore]` 或环境具备时运行。）
6. **`SaveSpace` 寻址规则测试**：
   - `SaveSpace` 不含也不创建任何沙箱宿主目录：写 `sandbox/alice/out/a.png` 时调用注入的 `SandboxWriter` 收到 `name="alice"`、`rel="out/a.png"`、原字节，宿主不存在 `boxes/workspaces/alice` 目录被创建；`allow_sandbox=false` 或 `allow_local=false` 拒绝对应前缀；未注入 writer 时报错不静默写宿主。
   - 集成：沙箱注册为本地 shell（`cwd` 或默认目录指向临时目录），`browser_save`/`browser_screenshot.save_as` 保存 PNG 到 `sandbox/<t>/pics/...` 后，模型用 `fs_read` 或目标目录能读到一致字节，返回 JSON 含 `target_path` 且不含 `host_path`；A2A `save_reply_files` 传 `save_dir="sandbox/<t>/out"` 编译通过并正确落盘（跨 `.await` 仍 `Send`）。
   - 同步改写 `core/src/save_space.rs` 单测（`#[tokio::test]`）与 `crates/desktop/tests/browser_e2e.rs` 中沙箱保存断言。
7. **会话作用域与对端规则测试**：
   - `ScopeSnapshot.sandbox_allow` 被正确拷贝；`update_peer_policy` 更新后旧 scope 立即生效。
   - 对端省略 `sandbox` 路由到 `default_sandbox`；显式传 `default` 或其他名字被拒；`sandbox_*` 在工具列表和调用中均被禁（保留 `host_multisession.rs` 断言并把 `/bin/true` mock 换成无引擎 `Service::new`）。
   - `local_fs_write` 传 `sandbox/<越权沙箱>/x` 被 scope 拦截。
   - 对端 `acl.sandbox` 为空回退 `peer-<id12>`；未配 `command` 也无 `peer_command_template` 时对端调用 fail-closed 报错（断言不在本机目录执行任何命令）；配了 `peer_command_template`（含 `{name}` 替换）后路由到预期命令。
8. **全平台兼容测试与编译检查**：
   - `core::rooted_fs`（基于 `cap-std`）与 `SaveSpace` 单测跨平台编写：路径越界拒绝、逃逸 symlink 拒绝、原子写、覆盖已有文件、`fs_edit` 替换在目标目录上通过。
   - Linux devShell 内 `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿。
   - Windows 交叉 `cargo check`（或 CI 三平台 `cargo check -p iris-app`）通过；未能在本机跑到的平台在交付说明里如实列出验证方式。
9. **容器与 SSH 实连测试（`#[ignore]` 或环境检测）**：无 `/workspace` 容器用 `podman exec -i` 正常跑（证明不再硬编码 `/workspace`）；带 `-t` 被拒；本机有 `pwsh` 时 PowerShell 沙箱 `shell`/`fs_*`/`fs_push`/`fs_pull` 全通。
10. **残留清理检查**：仓库中无 `irisos/` 代码残留引用（`scripts/verify.sh` 与 `nix flake check` 离线目标已通过验证），无 `boxes serve` UDS 多 uid 文档残留。

## 3.2 受影响文件清单

**本轮已完成的 irisOS → 仅 PRD 清理（已执行，非待办）**：
- 已删除：`irisos/` 整个目录（28 个实现/测试/配置文件）、`irisos.example.toml`、`.agents/skills/irisos-build/`（构建 skill）、`docs/guide/irisos.md`、`docs/plan/irisos-todo.md`。
- 已新增：`docs/prd/irisos.md`（合并原部署/设计/TODO 要点的唯一 irisOS PRD，标注暂缓实现）。
- 已更新：`scripts/verify.sh`（门禁改为 cargo test/clippy/fmt + 离线脚本语法检查）、`flake.nix`（devShell 去 `skopeo` 及 irisOS 注释、离线 `checks.verify` 去 python3/irisOS 步骤）、`README.md`（链接与配置/测试说明）、`docs/design/architecture.md`、`docs/plan/final-state.md`、`docs/research/overview.md` 中对已删文件的链接（历史审计记录 `docs/audit/current-version.md` 作为时点记录保留原文）。
- 已验证：`nix build .#checks.x86_64-linux.verify --offline` 通过。

**后续 boxes 连接器实施待改清单**：
- `crates/boxes/`：
  - 删除：`src/main.rs`、`backend/` 下容器引擎 backend（`engine.rs`、`cli.rs`、`mock.rs`、`mod.rs` 的 `ContainerBackend`/`ContainerSpec`；如用 backend 目录放 connector mock 可重组）、`tests/cli_podman.rs`、`tests/podman.rs`、`tests/podman.rs` 相关容器测试、`tenant.rs` 中标签/`TenantAccess`/容器名逻辑、`embed.rs` 中不再使用的守护进程入口。
  - 改造：`Cargo.toml`（去 `bollard`/`ssh-engine`/`rustix`，加 `shlex`、`shell-escape`；保留 `core` 依赖用于 `SandboxWriter`）、`config.rs`（精简到 `sandboxes`/`shell`/`http`/`upstream`/`peer_command_template`）、`service.rs`（Profile Registry + `SandboxWriter` impl + `BinaryCopy` 调用）、`shell.rs`（去 `/bin/sh` `/tmp` `/workspace` 硬编码，按方言 wrapper + 独立子进程）、`fs.rs` 改名为 `fs_tools.rs`（只放模型工具层逻辑，与底层目录边界模块 `core::rooted_fs` 名字分开，内部目标侧执行走通道 A/B）、`mcp.rs`（方言感知描述 + 10 工具）、`daemon.rs`（只留回环 `http_router` 与管理接口，去 UDS/reaper）、`lib.rs`、`README.md`。
  - 新增模块（内聚优先）：`profile.rs`/`registry`（沙箱条目与持久化）、`probe.rs`（探测与方言识别）、`channel.rs`（常驻命令通道与独立子进程流）、`copy.rs`（`BinaryCopy` 与自定义模板替换）、`tenant.rs` 只留 `validate_tenant`。
- `crates/core/`：`Cargo.toml` 加 `cap-std`；`src/lib.rs`（`rooted_fs` 去掉 `#[cfg(unix)]`）；`src/rooted_fs.rs`（基于 `cap_std::fs::Dir` 重写并保持薄封装函数名）；`src/save_space.rs`（纯寻址规则 + 权限 + async writer，去 `sandbox_workspaces_root` 与 `host_path`）；`src/tool/a2a.rs`（`save_reply_files` 的 `dir.write_file` 加 `.await`）。
- `crates/infer/`：`src/config.rs` 的 `BoxesConfig` 默认 `socket`/`tenant` 置空（去 `/run/iris/sockets/boxes.sock` 默认）及相关默认断言测试；`src/server.rs`/`executor.rs`/`tasks.rs`/`cards.rs` 的 Unix-only 代码 `cfg` 门控。
- `crates/desktop/`：`Cargo.toml`（`landlock`/`rustix` 移到 Unix target 依赖）；`src/lib.rs`（`landlock` 模块 `cfg`）；`src/host.rs`、`src/state.rs`（持有共享 `SaveSpace`）、`src/tools.rs`（`sandbox_create` schema、`local_fs_write` 走 scope + 共享 writer `.await`）、`src/agent_mcp.rs`（`resolve_sandbox_for_scope`、传 `scope`、动态沙箱方言 schema/描述、`sandbox_create` `command`）、`src/scope.rs`（补 `ScopeSnapshot.sandbox_allow` 与 `update_peer_policy` 修复）、`src/peer_a2a.rs`（空 sandbox 回退 `peer-<id12>`）、`src/browser/mcp.rs`（`write_file(...).await` 与返回字段去 `host_path`）、`src/local_tools.rs`（`cap-std` `Dir` 与跨平台 `local_shell`）、`src/landlock.rs` 及 Unix-only 文件权限/进程组代码 cfg 门控；`src/policy.rs` 仅更新注释与说明（默认放行保持不变）。
- `crates/desktop/tests/`：`browser_e2e.rs`（沙箱保存断言改目标侧 + 无 `host_path`）、`host_multisession.rs`（去 `/bin/true` backend mock、补 `sandbox_allow` 测试）、`host_live_boot.rs`（无 Podman 启动验证）。
- `crates/skill/`、`crates/khala/`、`crates/irish/`：仅做非 Unix 目标编译所需的 `cfg(unix)` 门控与对应 cargo test 修复（如交叉 `cargo check` 暴露）。
- `iris-app/` 前端：`src/lib/tool-terminal.ts`（`sandbox_create` 带长 `command` 时 echo 省略 `command` 只显示名字，补单测）；`policy.ts` 分组名称不变（沙箱默认放行策略弹窗里仍可手动切 `ask`/`off`）。
- `infer`/`docs`：`docs/prd/boxes.md` 重写为连接器契约；`docs/prd/iris-app.md`（沙箱段落改为连接器与 scope 规则、去掉 `default` 建容器与 `/workspace` 硬编码说法，保留默认放行与对端白名单规则）、`docs/prd/browser.md`（5.0 `sandbox/` 说明改为寻址规则 + 经 Boxes 二进制复制写入目标默认目录，去掉 bind 直写与 `/workspace` 硬编码、`host_path` 字段说明）、`docs/prd/peer.md`（对端沙箱 `command` fail-closed 与 `peer_command_template` 说明）、`docs/prd/components.md` 中 boxes 描述、`docs/design/config.md`（`IRIS_BOXES__*` 变量表重写为连接器变量，删除 `irisos.toml` 渲染段落或标注归档）、`README.md` 中 `boxes serve` 命令行示例与 boxes 套接字示例同步更新。

## 3.3 非阻塞的小决策（实施时按推荐默认直接做，除非主人另有指示）

1. 工具数量从 8 增到 10（新增独立 `fs_push`/`fs_pull`），schema 与策略分组最清晰（备选是把 `local_path` 塞进 `fs_read`/`fs_write` 保持 8 个，但不推荐）。
2. HTTP 路径继续沿用 `/tenants/{name}/mcp` 与 `/sandboxes` 路径不变，`SandboxInfo` 主字段用 `name`（序列化附带 `tenant` 别名兼容），`sandbox` 工具路由参数名保持 `sandbox`。
3. `upstream` 转发保留（不连上游 URL 时不启用），`peer_command_template` 放在全局 `boxes::Config` / 宿主配置中（不作为单个沙箱必填项）。
