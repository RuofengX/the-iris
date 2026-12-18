# iris-app 终态目标与直接构建它需要的东西

> 与 `docs/plan/final-state.md` 平行：描述 Windows 侧完整终态，不拆成简化版 v1。
> 每节对照当前代码给出「已有 / 还差什么 / 验收方式」，不估工期。

## 一、终态一句话

Windows 10 及以上的一台桌面智能体：一个基于 GPUI Kit 1.0 的本地桌面应用，把
infer（A2A 推理）、boxes（沙盒）与 khala（图推理框架）集成在同一个界面里。infer /
boxes / khala 与桌面端同样走**本机原生编译**（不在 WSL 里运行）：应用启动时把它们当
本机子进程拉起并连接，入口全部是回环 TCP + Bearer；沙盒用哪种容器引擎只由 boxes 的
引擎接线决定——**套接字**（`unix://` / `npipe://` / `ssh://`）或**命令行**（`podman`、
`docker`、`wsl -d <发行版> -u iris podman`）。模型密钥与 token 都只落在数据目录下
0600 的文件里，`settings.json` 不含任何密钥；没有人为的步数、回合或 token 上限，
只有取消。

## 二、不变量（与主终态一致）

1. **不造轮子**：界面用 GPUI Kit（`gpui-kit` 1.0，`use gpui_kit::*`），A2A 用
   `a2a-client-lf` + `core::a2a`，MCP 用 `rmcp` + `core::McpServer`，传输与
   HTTP 用 `reqwest`；容器引擎要么走 bollard 的官方客户端，要么调官方 CLI。自研只限
   项目独有的编排（桌面状态管理、本机后端拉起、WSL2 工具、会话文件格式）。`core`
   通过 `cfg(unix)` 与 `store` feature 在 Windows 客户端复用，没有另写一套 A2A/MCP
   客户端。
2. **不设上限**：聊天不引入步数/回合/上下文窗口/token 预算/单任务超时；只做
   显式取消（`CancelTask`）。
3. **上下文是唯一状态**：会话上下文由 infer 持有（`contextId`），桌面端只存
   界面展示用的消息与 `contextId`/`taskId`。
4. **密钥不是配置**：`settings.json` 只有 boxes 引擎接线、默认租户、模型名、接口
   地址、WSL2 工具选项与界面偏好；API key 写成数据目录 `backend/provider.key`（0600），
   四个 token 由应用生成（0600），`Debug` 脱敏。
5. **配置只从环境变量读**：infer/boxes/khala 仍然只接受 `IRIS_<CRATE>__*` 环境变量
   （由 `backend.rs` 组装后传进子进程）；Windows 设置单独存 `settings.json`，不写进
   服务配置。

## 三、各子系统终态与当前状态

### 1. 桌面应用 `iris-app`（`iris-app/`，独立 Cargo 工作区）

终态：

- 包名 `iris-app`，库 crate `iris_app` + 二进制 `iris-app`；`rust-version = 1.100`
  （GPUI Kit 1.0 的 `gpui-macros` 需要 Rust 1.100 稳定的 `str::trim_prefix`）。
- 根视图：Kit `TitleBar`（自绘、窗口拖动与控制）+ Kit `Sidebar`（五个视图）+ Kit
  `StatusBar`（连接、infer/khala/boxes 健康点与最近提示）；主题亮/暗/跟随系统。
- 本机后端（`src/backend.rs`）：按「exe 同目录 → `PATH` → `IRIS_APP_BIN_DIR`」找
  infer / boxes / khala，申请四个空闲回环端口，写 0600 的 token 与 `provider.key`，
  按 `IRIS_*` 环境变量起 `<bin> serve`，等端口就绪；`state.json` 记端口与配置指纹，
  指纹没变且端口都在就复用、不重启；`stop` 按 pid 文件停进程并等端口释放；启动失败
  带日志尾巴。拉起之后连接方式与 irisOS 侧一致（回环 TCP + Bearer）。
- 本机 shell MCP（`src/local_shell.rs`）：设置里默认关闭；开启后在回环随机端口上暴露
  `/mcp/<随机路径>` + Bearer 令牌的 Streamable HTTP MCP（工具 `shell`），并把它和
  boxes 一起写进聊天请求的 `iris.mcp`；取消结束子进程。
- 五个视图：**对话**（本地会话持久、智能体选择、A2A 流式 Markdown、思考/进度、
  取消）、**智能体**（卡片 CRUD、默认卡片、`allow_self`、自带 MCP JSON）、
  **图谱**（图列表与详情、运行控制、节点操作、图编辑表单、经验、方法）、
  **沙盒**（多沙箱列表/新建/切换/删除、工作目录浏览、文件读写、目录/删除、前台 shell）、
  **设置**（多层菜单：沙盒引擎（套接字或命令行 + 默认租户）、模型、WSL2 工具、主题、
  本机工具、关于与状态、保存并连接/停止本机后端）。
- 后台 worker 在线程内 tokio 运行时里处理连接、聊天流与全部请求；界面用 30ms
  轮询收取事件，只在有事件时重绘；聊天任务与其它请求互不阻塞。
- 界面与 irish 共用 `core::a2a::{Update, Emitter}` 做事件折叠；khala 操作表驱动
  （`KhalaOp` 工具名 + 参数表，不再为每个操作写枚举与 match）。
- 沙盒面板管理**多个沙箱**（左侧列表显示运行状态，新建/切换/删除确认框）；每个
  沙箱是一个租户工作目录 + 一个容器，切换后文件区与 `iris.mcp` 的 boxes 端点跟着切。
- boxes 引擎接线二选一：套接字端点或命令行（`podman` / `docker` / `wsl -d <发行版>
  -u iris podman`），分别下发 `IRIS_BOXES__ENGINE_ENDPOINT` / `IRIS_BOXES__ENGINE_CLI`；
  「另一个 boxes MCP 服务」（上游转发）只在 boxes 二进制里保留，供 irisOS 侧做代理层。
- WSL2 工具（`src/wsl.rs` + `src/wsl_deploy.rs`）：与 boxes 无关的独立小工具，在新
  系统联网部署 WSL2 + AlmaLinux 10 官方 WSL 镜像（校验 SHA-256）+ podman，并建
  `iris` 用户（subuid/subgid）使 rootless podman 可用；完成后给出
  `wsl -d <发行版> -u iris podman` 供用户填进 boxes 引擎命令行。它不改任何设置。
- 可注入 `CommandRunner` 的命令执行层（`src/command.rs`），使 `wsl.exe` 交互可在
  非 Windows 上单测。

已有：上述全部已实现并通过编译；33 项库测试覆盖设置往返与坏文件回退、引擎接线校验
与 env 下发、连接信息与 token 脱敏、凭据文件 0600、配置指纹变化、二进制查找报错、
WSL2 工具（缓存镜像 + 假 runner 走完七步）、多沙箱客户端与管理接口、会话存储、卡片
id 与 khala 工具参数映射、图模型解析、状态标签与流式增量规则、本机 shell MCP；
`tests/ui.rs` 的 1 项 GPUI Kit 无头界面测试打开应用壳并点导航依次切完五个视图。GPUI Kit
官方技能存在 `.agents/skills/gpui-kit` 与 `gpui-kit-design-guides`。

还差：

- **Windows 原生后端构建**：`crates/infer`、`crates/khala`、`crates/boxes` 还需要移植
  到 Windows（见下节）。桌面端已按同机原生进程的形态拉起并连接，Linux 上可跑通。
- Windows 真机上的 GUI 端到端、WSL2 工具联网部署、Docker Desktop 套接字与
  `wsl podman` 命令行；当前 Linux 环境只能编译与逻辑单测。
- 更多 `#[gpui_kit::test]` 界面回归用例（输入提交、列表点击、表单同步等）。
- 后续需求（调研线程计划，未在本轮实现）：内置浏览器 + CDP 自动化 + 民警数字
  证书桥、A2A 卡片看板与分布式浏览器调用、跨平台无外部依赖嵌入式数据库（先继续
  用 `rig-memory` 的 `DirStore`）。
- 代码签名、安装器与自动更新；Windows 图标资源。
- 列表较长时的虚拟化（当前用普通滚动列表）。

验收：`cargo test --manifest-path iris-app/Cargo.toml`（33 库 + 1 界面）+ `cargo check
--all-targets`；Windows 上 `scripts/build-windows.ps1` 产出 `iris-app.exe` 与三个
原生后端；真机验收首次连接、对话流与取消、卡片 CRUD、图操作、多沙箱管理/读写/shell。

### 2. 三个后端 crate 走本机原生（root 工作区）

终态：

- `infer`、`khala`、`boxes` 都能在本机原生编译并作为普通进程运行（Linux 已经是；
  Windows 还要做平台化）。
- 服务间链路在 Windows 上不走 Unix 域套接字：infer 的 A2A 入口、khala 到 infer 的
  A2A 客户端、infer 注入 boxes 的 MCP 端点都需要回环 TCP + 凭据的等价通路。
- 租户授权与文件安全层按平台语义实现：Unix 走 `SO_PEERCRED` 的 uid 与
  `openat2`/`RESOLVE_BENEATH`；Windows 没有这两者，需要用单用户/凭据 + Windows 目录
  句柄与路径规范化重做同等边界（不能直接降级成「随便写」）。
- 保持 irisOS 默认的 UDS 服务不变；回环 TCP 入口都要求 Bearer 凭据并只绑 `127.0.0.1`。
- 凭据加载统一到 `core::config::EndpointToken`（0600/0400 普通文件、非空、无空白/
  控制字符、常量时间比较、`Debug` 脱敏），khala 与 boxes 共用。
- `core` 跨平台：`daemon`/`safe_fs`/`shell` 在 Unix 下；`store` 是可关的 feature；
  `core::a2a::resolve_card`（HTTP + 可选 Bearer）与 `McpServer::call_tool` 供桌面
  客户端复用。

已有：khala/boxes 的回环 TCP 入口与凭据、core 的 `cfg(unix)` 与 client 助手；
khala 的 TCP 读写端点（Bearer 401/读/写分离/tool 调用）与 boxes 的 TCP 多租户/管理
接口（无凭据 401、租户 403、新建/列表/删除沙箱、同凭据多租户 MCP 隔离）有真实服务
测试并通过；core/khala/boxes 原有测试保持通过。

还差：

- 三个 crate 的 Windows 编译与运行：UDS → 回环 TCP、uid 授权 → 平台等价物、
  boxes 的自定义 `fs.rs`（现用 `rustix` 的 `openat2`）在 Windows 上的安全实现。
- `irisos/render-config.py` 与 `irisos.toml` 尚未把 khala/boxes 的回环 HTTP 入口
  字段入配置（远端场景目前靠 systemd drop-in 或环境变量手动设置）。
- boxes 对回环 HTTP 端点的并发与租户回收后会话表行为未加专门的测试。

验收：`cargo test -p boxes --lib`、`cargo test -p khala --test mcp` 全绿；Windows
目标上 `cargo build --release --target x86_64-pc-windows-msvc -p infer -p boxes -p khala`
产出三个 exe，`iris-app` 能把它们拉起并连上。

### 3. boxes 的容器引擎接线（socket / CLI）

终态：

- `IRIS_BOXES__ENGINE_ENDPOINT`（套接字：`unix://` / `npipe://` / `ssh://`，bollard
  驱动）与 `IRIS_BOXES__ENGINE_CLI`（命令行：如 `podman`、`docker`、`wsl -d iris-app -u
  iris podman`，由 boxes 自己调 CLI 并解析输出）二选一；两个都配或都不填要有明确语义
  （都配报错，都不配回落到默认本地 rootless podman 套接字）。
- `IRIS_BOXES__ENGINE`（auto/podman/docker）决定引擎种类：套接字模式按 `/version`
  探测；命令行模式按命令名推断，Docker 引擎自动省掉 Podman 专属的 `keep-id` 与
  SELinux `:Z`。
- `IRIS_BOXES__UPSTREAM__URL/TOKEN_FILE/TENANT` 保留上游 boxes MCP 转发模式（只服务
  上游那个租户，工具错误与取消透传）。
- exec 的输出与退出码两个后端同一套语义（复用 bollard 的 `LogOutput` /
  `ExecInspectResponse` 类型），`shell.rs` 的取消、超时与进程组清理行为不变。

已有：套接字模式（bollard）已在 irisOS 与单测里跑通；命令行模式由本轮加入，见
`crates/boxes/README.md` 与本轮验证记录。

还差：

- 真实 Docker Desktop（`npipe://`）与真实 `wsl -d <发行版> -u iris podman` 端到端；
  目前命令行驱动在测试里用假 CLI 脚本覆盖，套接字模式用真实 podman 跑过。
- 镜像归档导入与 `allow_image_pull` 在命令行模式下的行为需要在真机再验一次。

验收：`cargo test -p boxes`（含 CLI 驱动的假脚本端到端与套接字模式真 podman 测试）。

### 4. WSL2 工具

终态：设置页「工具 → WSL2 工具」联网部署 WSL2 + AlmaLinux 10 官方 WSL 镜像（校验
SHA-256）+ podman + `iris` 用户（subuid/subgid），并验证 `podman --version`；它是与
boxes 无关的独立小工具，不改设置、不启动 boxes。

已有：`src/wsl_deploy.rs` 的 7 步流程、`src/wsl.rs` 的 WSL 原语、镜像校验与解压、
假 runner 的完整流程单测。

还差：Windows 真机上一次真实部署（管理员启用 WSL2 → 重启 → 再次部署），以及部署后
用 `wsl -d <发行版> -u iris podman` 作为 boxes 命令行跑通一个沙箱。

## 四、直接构建它需要什么

### 依赖与工具

- Windows 10 2004+；Rust 稳定版 1.100+（MSVC）与 VS 2022 Build Tools
  （Desktop development with C++）；CMake。
- 容器引擎：Docker Desktop（Windows 原生）或一条装好 podman 的 WSL 发行版（可用
  「WSL2 工具」部署，需要管理员权限与网络）。
- 真实模型 API key（写在文件里，不入库）用于真实推理验收。

### 顺序（按依赖，不稀释）

1. 后端 crate 的平台化（已落地 Linux 侧；Windows 侧待做）：UDS → 回环 TCP + 令牌、
   uid 授权与文件安全层的平台等价物 → `cargo test --workspace` 全绿。
2. boxes 引擎接线解耦（已落地）：套接字 / 命令行两种接线、CLI 驱动与测试。
3. `iris-app` 桌面端（已落地）：本机原生后端拉起、设置菜单、沙盒面板、WSL2 工具；
   Linux 编译 + 33 项库测试 + 1 项界面测试全绿；`scripts/verify.sh` 已接入 fmt 检查。
4. 构建 Windows 产物（Windows）：`iris-app/scripts/build-windows.ps1` → `iris-app.exe`
   + `infer.exe` / `boxes.exe` / `khala.exe`。
5. 真机验收：连接本机后端 → 配模型 → 对话/卡片/图谱/沙盒各走一遍；接 Docker
   Desktop 套接字与 `wsl podman` 命令行各验一次沙盒。
6. 分发化：签名、图标、安装包与 CI（在 Windows 机或虚拟机里跑构建与冒烟）。

### 已知边界

- GPUI 在 Windows 上需要 MSVC 工具链与 Windows SDK；Linux 交叉编译不可靠（与
  final-type 的结论一致：Windows 产物在 Windows 上构建）。
- boxes 是共享内核隔离（容器），不是虚拟机边界；与 irisOS 一致。
- 本文所述“已有”以当前工作树为准；未声明推送/合并状态。
