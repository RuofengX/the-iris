# boxes 沙箱环境服务：技术与接口契约参考

> 性质：技术与接口契约参考（非 PRD）。产品需求、行为规则与验收标准以 `docs/prd/boxes.md` 为准；本文件承接原 `docs/prd/boxes.md` 中的接口、字段、命令模板、寻址规则与 crate 依赖等全部技术内容，供设计与实现参考。与代码现状冲突处以代码及最新审计为准。
>
> 配套文档：`docs/prd/boxes.md`（沙箱环境服务产品需求）、`docs/prd/boxes-connector.md`（沙箱连接器产品需求）、`docs/design/contracts/boxes-connector.md`（连接器技术契约与调研记录）。

---

## 原文保留（boxes 契约 v4 实施版）

# boxes 契约（薄沙箱连接器，v4 实施版）

> 调研与决策过程记录见 [`boxes-connector.md`](boxes-connector.md)（v4 已实施）；本文是 boxes 当前正式契约。

## 1. 定位与边界

boxes 是**薄沙箱连接器库**（crate `boxes`，纯库，由桌面宿主内嵌挂载回环 HTTP `/boxes`）。它不创建、启动、停止、删除或回收任何容器，也不检查本机是否有容器引擎。

一个沙箱就是一个连接配置，唯一必填项是 `command`（进入目标环境执行命令的命令行）：

| 场景 | `command` 示例 |
| --- | --- |
| 本地 shell | `bash`、`sh`、`powershell -NoProfile`（Windows 默认 `powershell -NoProfile`，Unix 默认 `bash` 或 `sh`） |
| 远端主机 | `ssh user@host`（自动补 `-o BatchMode=yes`） |
| 容器（已有容器） | `podman exec -i mybox`（自动补 `-i`；显式带 `-t`/`--tty` 或组合含 `t` 的短参会被拒绝并提示去掉） |
| WSL | `wsl -d Ubuntu -e sh` |
| Cua 沙箱等 | `cua sb exec dev` |

可选高级字段（默认都不填）：
- `cwd`：覆盖目标内工作目录；不填时使用目标 shell 启动后的**默认工作目录**（本地启动目录、ssh 远端 HOME、exec 容器默认目录），**不探测 `/workspace`**；
- `copy`：自定义二进制复制模板 `upload` / `download`（命令字符串或 argv 数组，支持 `{local}` 与 `{remote}` 占位符）。

沙箱名字规则：非空、最长 64 字符，首字符 ASCII 字母或数字，其余字母数字、`_`、`-`。

## 2. 沙箱管理与注册表

`boxes::service::Service` 维护多沙箱注册表：
- **内置 `default`**：始终存在、不可删，默认连本地 shell（仅惰性连接，不在启动时探测或建进程）。
- **静态沙箱**：来自配置（`IRIS_BOXES__SANDBOXES` JSON 表或代码传入 `Config.sandboxes`），`source = "config"`，不可通过 `sandbox_delete` 删除。
- **runtime 沙箱**：通过 `sandbox_create(name, command)` 或 HTTP `POST /sandboxes` 动态新增，`source = "runtime"`，持久化到 `state_dir/sandboxes.json`（重启后自动恢复）；有活跃命令或同名冲突时拒绝创建/删除。`sandbox_delete` **只移除连接配置并关闭其会话/通道**，绝不删目标文件或容器；`default` 与静态沙箱删除返回错误。
- **宿主聚合层沙箱工具**（由宿主 `tools.rs` 暴露给模型，参数保持不变）：`sandbox_list`、`sandbox_create`（参数 `name`、`command`，`command` 支持字符串或字符串数组）、`sandbox_info`、`sandbox_delete`，全部只对本机会话开放。

宿主回环路由 `/boxes`（全部要求 `Authorization: Bearer <token>`）：
- `ALL /boxes/tenants/{name}/mcp`：沙箱 `name` 的 MCP 端点（rmcp Streamable HTTP，每沙箱独立会话表）；
- `GET /boxes/sandboxes`：列出 profile（`name`/`tenant`、`command`、`source`、`dialect`、`os`、`connected`、`active_sessions`）；
- `POST /boxes/sandboxes`：body `{"name","command"}`；旧格式缺 `command` 返回 400（`tenant` 仅作 `name` 的输入别名）；
- `DELETE /boxes/sandboxes/{name}`：删除 runtime profile。

## 3. MCP 工具（10 个）

每个沙箱端点的 `BoxesHandler` 绑定一个沙箱名，模型在 `BoxesHandler` 本层看不到也不需要传沙箱参数；宿主聚合 `/api/mcp` 层统一注入可选 `sandbox` 路由参数（转发给 boxes 前剥掉，并由 `ScopeSnapshot` 校验白名单）。

工具名与参数契约保持向后兼容（并新增二进制传输两个工具）：

1. `shell`：`action`（`run`/`output`/`send`/`kill`/`list`）、`command`、`mode`（默认 `background`）、`session`、`timeout_secs`（0/不给不限）、`input`、`raw`、`lines`。
   - 前台返回 `退出码: N\n标准输出:\n...\n标准错误:\n...`（超时返回超时提示并尽量清理目标进程与本地进程组，用户可改 `mode=background`；取消返回 `命令已取消` 错误）。前台超时/取消清理 best-effort 走同一 `command` 前缀执行远端清理脚本（POSIX pid 文件或 PowerShell `taskkill`）。
   - 后台会话支持跨沙箱同名隔离、输入写入、尾部输出读取、结束与清理。
2. `fs_read`：`path`（相对 `work_root` 或目标内绝对路径）、`offset`、`limit`、`encoding`（`auto`/`text`/`base64`）。文本分页按行且保留原始换行（分页拼接逐字节一致），非 UTF-8 自动回落 base64；单次内存上限 1 MiB。
3. `fs_write`：`path`、`content`、`encoding`（`utf8`/`base64`）。自动建父目录，原子替换（同目录临时文件改名），拒绝通过符号链接逃逸。
4. `fs_list`：`path`（默认 `.`）、`recursive`、`max_depth`（0 只列一层，1 再进一层）。返回 `{path, entries: [{path, name, kind, size}]}`。
5. `fs_stat`：`path` → `{path, kind, size, symlink}`。
6. `fs_mkdir`：`path` → `{path, created}`（幂等）。
7. `fs_remove`：`path`、`recursive`（默认 false；非空目录不给 `recursive` 报错）。不能删默认工作目录本身或根目录。
8. `fs_edit`：`path`、`old_string`、`new_string`、`replace_all`（默认 false 要求恰好 1 处匹配）。返回 `{path, replaced, bytes_written}`。
9. `fs_push`：`local_path`（`local/<路径>` 或宿主工作目录内相对路径）、`path`（目标内路径）、`overwrite`（默认 true）→ `{path, bytes_written, sha256, method}`。
10. `fs_pull`：`path`（目标内源路径）、`local_path`（`local/<路径>` 或宿主工作目录内相对路径）、`overwrite`（默认 true）→ `{local_path, bytes_written, sha256, method}`。

所有相对路径基于 `work_root`（`cwd` 覆盖值或探测到的目标默认工作目录）。`fs_push`/`fs_pull` 的 `local_path` 限制在宿主工作目录内（防把 `~/.ssh` 等宿主私密文件传去远端），二进制字节全程不经过模型 token。

## 4. shell 方言说明（给模型的硬要求）

boxes 首次连接时惰性探测目标方言：`Bash`/`POSIX sh`、`Fish`、`PowerShell`（版本号）、`cmd`。

- 探测机制：按连接前缀执行带随机特征输出（`__CAP_canary` 等）的探针脚本（PowerShell 用 `-EncodedCommand` 传 UTF-16LE base64，免引号转义问题；对 `ssh` 等参数会被拼接的 prefix 自动测单引号转义 `join_escape`）。
- 工具描述：
  - boxes 本层 `list_tools` 按该沙箱方言定制 `shell` 工具描述与 `command` 参数说明：PowerShell 沙箱明确写出「这是 PowerShell，不是 Bash」，Fish 明确写出用 `set -x VAR value` 而非 `export`；
  - 宿主聚合层 `sandbox` 参数描述动态列出当前沙箱名及解释器标签（如 `win-box=PowerShell 5.1, dev=bash`），并在 `shell` 工具描述提醒按目标解释器语法写命令；
  - 服务端 `instructions` 同样写明沙箱 shell 方言。

## 5. 执行与传输通道（不向目标写自研二进制）

- **惰性连接**：调用前 `ensure_ready(name)` 才执行探测并缓存 `ProbeCache`；未注册沙箱名报错提示先用 `sandbox_create`（绝不隐式连接）。`peer-` 前缀沙箱未显式注册时：配了全局 `peer_command_template`（支持 `{name}` 占位）按模板实例化（仅内存，不写 `sandboxes.json`），否则 **fail-closed 报错**，绝不回落到本机 shell。
- **通道 A（常驻元数据命令通道）**：`fs_list`/`fs_stat`/`fs_mkdir`/`fs_remove` 复用一条常驻 `<command>` shell 子进程（随机 nonce 标记包住输出），闲置超过 300 秒自动换新的；超时、断管或输出过大自动关闭重建并回退通道 B 一次性子进程。`IRIS_BOXES__PERSISTENT_SHELL=off` 可全局关闭复用。
- **通道 B（独立原始流子进程）**：所有 `shell`、文件原始字节读写与流兜底传输每次起一个独立 `<command>` 子进程（不开 `-t` 伪终端、stdin 管道干净），直接读写原始字节；base64 编码只在 Boxes 本地做，目标侧不依赖 base64 命令。所有子进程 `kill_on_drop`，Unix 下建独立进程组便于超时/取消清理。

## 6. 统一二进制复制抽象（`BinaryCopy`）

`fs_push`、`fs_pull` 与 `SaveSpace` 沙箱写入共用 `copy.rs`：
1. 若配置了 `copy.upload` / `copy.download`：渲染 `{local}`/`{remote}` 占位符执行自定义命令，非零退出直接报「自定义 upload/download 失败」，**不静默回退**；
2. 本地目标（`command` 为本地 shell）：本地临时文件 + 原子替换直写；
3. `podman exec` / `docker exec`：自动用同引擎 `podman cp` / `docker cp`（含 `wsl ... podman exec` 前缀透传）；
4. `ssh`：转成 `sftp -b -` 批量传输（自动把 ssh `-p` 转成 SFTP `-P`），失败回退流；
5. 通用回退 Stream：子进程 raw stdin/stdout 分块流式写入目标临时文件再改名（PowerShell 用原始标准输入流复制），最后计算 sha256 返回。

## 7. SaveSpace 寻址规则与跨平台

`core::save_space::SaveSpace` 是**寻址规则，不是实际存在的磁盘空间**：
- `local/<相对路径>` → 宿主 `local_root` 下相对路径；
- `sandbox/<沙箱名>/<相对路径>` → 目标沙箱默认工作目录 `work_root` 下的相对路径，通过异步 trait `core::save_space::SandboxWriter::write_sandbox_file` 交给 boxes 连接器用 `BinaryCopy` 写入（未注册沙箱名直接报错，不隐式建目录）。
- 权限开关 `allow_local` / `allow_sandbox` 保留；`SavedFile` 返回 `logical_path`、`target`、`tenant`、`target_path`（目标内真实路径或宿主路径）与 `size`，不再有 `host_path`/`sandbox_workspaces_root` 实体映射。
- 消费方一致走 `SaveSpace`：`browser_save`、 `browser_screenshot(save_as)`、A2A/`delegate` 产物保存（对端主体仍强制禁写 `local/`）、`local_fs_write` 的 `local/` 与 `sandbox/` 前缀路径。远端 `A2aCardBuilder` 的 `sandbox` 默认名由宿主聚合层 `default_sandbox` 解析。

跨平台宿主文件安全底层为 `core::dir_ops`（原 `safe_fs`/`rooted_fs`，基于现成 crate `cap-std` + `cap-fs-ext`）：
- 跨 Linux/macOS/Windows 的目录能力句柄（`DirHandle`）相对操作、防 `..` 越界、拒绝符号链接写入逃逸与原子替换写入（`write_atomic_at`）；
- `core::dir_ops` 与 `core::save_space` 无 `#[cfg(unix)]` 限制，`local_fs_*` 全部平台可用；
- `local_shell`：Linux 在 Landlock 沙箱下跑 bash；macOS 跑本地 bash/sh（无 Landlock）；Windows 跑 `powershell -NoProfile -Command`（环境保留 SystemRoot 等必要变量，超时/取消用 `taskkill /T /F` 清进程树）；
- UDS 专用守护进程（`irish`、`khala` 节点尝试 UDS、`skill` 独立 `serve`）仍是 Unix 专用模块；`core::dir_ops`、`boxes` 与 `SaveSpace` 已做 Windows 交叉 `cargo check` 验证。

## 8. 作用域与对端沙箱强制规则

- `ScopeSnapshot` 携带 `sandbox_allow`；`update_peer_policy` 修改对端策略后立即同步到已有 scope 快照（宿主 `apply_peer_policy` 同步转发）。
- 宿主转发 `shell`/`fs_*` 到 boxes 时：`sandbox` 省略用 `scope.default_sandbox`，显式传也必须在 `scope.sandbox_allow` 内（`scope::resolve_sandbox_name`）。
- `local_fs_write` 传 `sandbox/<沙箱名>/...` 时同样校验该沙箱名在 `sandbox_allow` 内。
- 对端禁用 `sandbox_list`/`sandbox_create`/`sandbox_info`/`sandbox_delete`（策略层 off 且执行层兜底拒绝非本机 scope）。
- 对端默认沙箱名不会退回主人的 `default`（`acl.sandbox` 为空或 `"default"` 时派生 `peer-<peer_id前12位>`），未配连接命令或模板时 fail-closed 报错，绝不落到主人本机 shell。

## 9. 默认审批策略

沙箱工具（`shell`、`fs_*`、`sandbox_*`）在策略预设里**默认放行（`allow`）**是产品明确决策。因连接器不自带容器隔离，用户如希望本机直连 shell 弹审批，可在策略集里自行改为 `ask`。`local_shell`/`local_fs_*` 的现有策略预设不变。
