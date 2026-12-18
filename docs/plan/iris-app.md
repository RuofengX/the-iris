# iris-app 终态目标与直接构建它需要的东西

> 与 `docs/plan/final-state.md` 平行：描述 Windows 侧完整终态，不拆成简化版 v1。
> 每节对照当前代码给出「已有 / 还差什么 / 验收方式」，不估工期。

## 一、终态一句话

Windows 10 及以上的一台桌面智能体：一个基于 GPUI Kit 1.0 的本地桌面应用，
把 infer（A2A 推理）、boxes（rootless Podman 沙盒）与 khala（图推理框架）集成在
同一个界面里；默认自包含在自管理的 WSL2 发行版里（最新 AlmaLinux 10 minimal + podman、
同一套 Linux 二进制、内置沙箱镜像），也能连远端 irisOS 的对外 HTTP 入口；模型密钥只写进发行版
内的 0600 文件，token 只在内存与 0600 文件里，入口全部是回环 TCP + Bearer；没有
人为的步数、回合或 token 上限，只有取消。

## 二、不变量（与主终态一致）

1. **不造轮子**：界面用 GPUI Kit（`gpui-kit` 1.0，`use gpui_kit::*`），A2A 用
   `a2a-client-lf` + `core::a2a`，MCP 用 `rmcp` + `core::McpServer`，传输与
   HTTP 用 `reqwest`；自研只限项目独有的编排（桌面状态管理、WSL2 控制、会话
   文件格式）。`core` 通过 `cfg(unix)` 与 `store` feature 在 Windows 客户端复用，
   没有另写一套 A2A/MCP 客户端。
2. **不设上限**：聊天不引入步数/回合/上下文窗口/token 预算/单任务超时；只做
   显式取消（`CancelTask`）。
3. **上下文是唯一状态**：会话上下文由 infer 持有（`contextId`），桌面端只存
   界面展示用的消息与 `contextId`/`taskId`。
4. **密钥不是配置**：`settings.json` 只有模型名、接口地址、后端类型与 token 文件
   *路径*；API key 以 write-only 输入框经 stdin 写入 WSL 内 0600 文件；本地 token
   在发行版内生成（0600），只经 `wsl` stdout 返回内存；`Debug` 脱敏。
5. **配置只从环境变量读**：WSL 后端仍然只给 infer/boxes/khala 传 `IRIS_<CRATE>__*`
   环境变量（由 `iris-stack render-env` 生成）；Windows 设置单独存
   `settings.json`，不写进服务配置。

## 三、各子系统终态与当前状态

### 1. 桌面应用 `iris-app`（`iris-app/`，独立 Cargo 工作区）

终态：

- 包名 `iris-app`，库 crate `iris_app` + 二进制 `iris-app`；`rust-version = 1.100`
  （GPUI Kit 1.0 的 `gpui-macros` 需要 Rust 1.100 稳定的 `str::trim_prefix`）。
- 根视图：Kit `TitleBar`（自绘、窗口拖动与控制）+ Kit `Sidebar`（五个视图）+ Kit
  `StatusBar`（连接、infer/khala/boxes 健康点与最近提示）；主题亮/暗/跟随系统。
- 本机 shell MCP（`src/local_shell.rs`）：设置里默认关闭；开启且为本地 WSL2 后端时，
  在随机端口上暴露 `/mcp/<随机路径>` + Bearer 令牌的 Streamable HTTP MCP（工具
  `shell`），并把它和 boxes 一起写进聊天请求的 `iris.mcp`；infer 的宿主地址由
  WSL 默认路由自动查出。取消结束子进程。
- 五个视图：**对话**（本地会话持久、智能体选择、A2A 流式 Markdown、思考/进度、
  取消）、**智能体**（卡片 CRUD、默认卡片、`allow_self`、自带 MCP JSON）、
  **图谱**（图列表与详情、运行控制、节点操作、图编辑表单、经验、方法）、
  **沙盒**（多沙箱列表/新建/切换/删除、工作目录浏览、文件读写、目录/删除、前台 shell）、**设置**（多层菜单：主后端 + 四种 boxes 后端、模型、WSL2 一键部署向导、主题、本机工具、关于与状态、停止后端）。
- 后台 worker 在线程内 tokio 运行时里处理连接、聊天流与全部请求；界面用 30ms
  轮询收取事件，只在有事件时重绘；聊天任务与其它请求互不阻塞。
- 界面与 irish 共用 `core::a2a::{Update, Emitter}` 做事件折叠；khala 操作表驱动
  （`KhalaOp` 工具名 + 参数表，不再为每个操作写枚举与 match）。
- 可注入 `CommandRunner` 的 WSL2 控制层，使 `wsl.exe` 交互可在非 Windows 上单测。

- 设置是多层菜单（GPUI Kit `Settings`：分组 → 页面 → 设置组）：连接与后端、模型、
  WSL2 一键部署、外观、本机工具、关于；状态与错误就地显示。
- 沙盒面板管理**多个沙箱**（左侧列表显示运行状态，新建/切换/删除确认框）；每个
  沙箱是一个租户工作目录 + 一个容器，切换后文件区与 `iris.mcp` 的 boxes 端点跟着切。
- boxes 后端四种分别配置：podman（irisOS 原生）、docker、wsl2（AlmaLinux 镜像里的
  podman）、ssh；不再在桌面端单独暴露「另一个 boxes MCP 服务」（转发能力保留在
  boxes 二进制，供 irisOS 侧做代理层）。
- WSL2 一键部署向导（`src/wsl_deploy.rs`）：在新系统联网部署 WSL2 + AlmaLinux 10
  官方 WSL 镜像（校验 SHA-256）+ podman + Iris 后端套件 + AlmaLinux 沙箱镜像 +
  boxes + 初始沙箱容器；步骤进度在设置页实时显示。

已有：上述全部已实现并通过编译；26 项库测试覆盖设置往返与坏文件回退、连接 wire
解析与 token 脱敏、远端 token 文件强制、WSL 命令序列/导入/密钥只走 stdin、
WSL2 部署向导（缓存镜像 + 假 runner 走完八步）、多沙箱客户端与管理接口、会话存储、
卡片 id 与 khala 工具参数映射、图模型解析、状态标签与流式增量规则；`tests/ui.rs`
的 1 项 GPUI Kit 无头界面测试打开应用壳并点导航依次切完五个视图（含设置面板）。
GPUI Kit 官方技能存在 `.agents/skills/gpui-kit` 与 `gpui-kit-design-guides`。

还差：

- Windows 真机上跑 GUI 与 WSL2 的端到端验收（当前 Linux 容器只能编译与逻辑单测，
  没有 Windows 与 WSL2）；向导的联网下载/导入/安装只在假 runner 上测过，需要在
  Windows 真机跑一次完整部署。
- 更多 `#[gpui_kit::test]` 界面回归用例（输入提交、列表点击、表单同步等）：
  已有导航切页用例，其余待补。
- 后续需求（调研线程计划，未在本轮实现）：内置浏览器 + CDP 自动化 + 民警数字
  证书桥、A2A 卡片看板与分布式浏览器调用、跨平台无外部依赖嵌入式数据库（先继续
  用 `rig-memory` 的 `DirStore`）。
- 代码签名、安装器与自动更新；Windows 图标资源。
- 列表较长时的虚拟化（当前用普通滚动列表；数据量小不影响，但不是终态性能）。

验收：`cargo test --manifest-path iris-app/Cargo.toml`（26 库 + 1 界面）+ 编译
`cargo check --lib --bins`；Windows 上 `scripts/build-windows.ps1` 产出 exe（发布时
同时带上 `iris-wsl-backend.tar.gz` 供一键部署）；真机验收首次导入/向导、连接、对话流与取消、
卡片 CRUD、图操作、多沙箱管理/读写/shell。

### 2. 后端传输（root 工作区）

终态：

- 保持 irisOS 默认的 UDS 服务不变；为 Windows 侧新增可选的回环 TCP 入口，全部
  要求 Bearer 凭据：
  - infer：已有 `IRIS_INFER__HTTP__LISTEN` / `TOKEN_FILE` / `PUBLIC_URL`（对外 HTTP）。
  - khala：新增 `IRIS_KHALA__HTTP__LISTEN`（读）、`HTTP__WRITE_LISTEN`（写）、
    `HTTP__READ_TOKEN_FILE`；写端点复用 `WRITE_TOKEN_FILE`。开了监听却缺凭据文件
    启动即失败，不静默降级。
  - boxes：新增 `IRIS_BOXES__HTTP__LISTEN`、`HTTP__TENANT` / `HTTP__TENANTS` /
    `HTTP__ALLOW_ALL_TENANTS`（multitenant / 多沙箱管理）、`HTTP__TOKEN_FILE`；对外
    HTTP 端点每个请求校 Bearer，租户边界由允许列表或 allow-all 决定，并新增
    `GET/POST /sandboxes`、`DELETE /sandboxes/{tenant}` 管理接口。
- 凭据加载统一到 `core::config::EndpointToken`（0600/0400 普通文件、非空、无空白/
  控制字符、常量时间比较、`Debug` 脱敏），khala 与 boxes 共用。
- `core` 跨平台：`daemon`/`safe_fs`/`shell` 在 Unix 下；`store` 是可关的 feature；
  新增 `core::a2a::resolve_card`（HTTP + 可选 Bearer）与 `McpServer::call_tool`
  （直接调工具）供桌面客户端复用。

已有：khala/boxes 的 TCP 入口与凭据、core 的跨平台 cfg 与 client 助手均已实现；
khala 的 TCP 读写端点（Bearer 401/读/写分离/tool 调用）与 boxes 的 TCP 多租户/管理接口
（无凭据 401、租户 403、新建/列表/删除沙箱、同凭据多租户 MCP 隔离）有真实服务测试
并通过；core/khala/boxes 原有测试保持通过。

还差：

- `irisos/render-config.py` 与 `irisos.toml` 尚未把 khala/boxes 的 HTTP 入口字段
  入配置（远端模式目前靠 systemd drop-in 或环境变量手动设置）。
- boxes 对外 HTTP 端点的读/写并发、租户回收后的会话表行为与 UDS 端点一致，但
  未加专门的 TCP 并发/回收测试。

验收：`cargo test -p khala --test mcp 对外_http_…`、
`cargo test -p boxes --lib 对外_http_…`；`iris-app` 的 `KhalaClient` / `BoxesClient`
经这两类端点完成列表与工具调用（在 WSL 或真实服务上）。

### 3. WSL2 后端（`iris-app/wsl/`）

终态：

- `Containerfile` 产自包含 rootfs（最新 AlmaLinux 10 minimal 固定 digest + podman
  + Python3 + diffutils/iproute + infer/boxes/khala + 内置沙箱镜像归档），用户 `iris`
  （uid 1000）带 subuid/subgid。
- `iris-stack.sh` 管理配置、token、env 渲染与进程（podman system service、infer、
  boxes、khala），配置变化标 `restart.needed` 并在下次 `up` 重启；`connection` 输出
  连接 JSON；`logs` 看日志。`up-boxes` 只拉起 boxes（给 boxes 后端选 wsl2 但主后端
  不是同发行版时用），不要求模型配置。
- boxes 多后端：`boxes` 的 `IRIS_BOXES__ENGINE`（auto/podman/docker）与
  `IRIS_BOXES__ENGINE_ENDPOINT`（unix/npipe/ssh）支持 Podman（irisOS 原生）、Docker
  引擎与 SSH 远端引擎；`IRIS_BOXES__UPSTREAM__URL/TOKEN_FILE/TENANT` 进入上游 boxes
  MCP 转发模式（只服务上游那个租户，工具错误与取消透传）。`iris-stack configure`
  接受 `boxes: {engine, endpoint, image}` 并渲染到 `boxes.env`（含 `IRIS_BOXES__IMAGE`、
  `HTTP__ALLOW_ALL_TENANTS=true`）；非本地 podman 端点时不启动发行版里的 `podman system service`。
- `iris-app` 设置是多层菜单，boxes 后端四种分别配置：podman（irisOS 原生）、docker、
  wsl2（AlmaLinux 镜像里的 podman）、ssh；多沙箱管理走 boxes 管理接口；WSL2 一键部署
  向导（`src/wsl_deploy.rs`）联网部署 WSL2 + AlmaLinux 10 + podman + 后端套件 +
  AlmaLinux 沙箱镜像 + boxes + 初始沙箱容器。
- `scripts/build-wsl-rootfs.sh` 在 Linux nix devShell 里构建后端二进制、导出沙箱
  镜像归档、`podman build` 并 `podman export` 出 `iris-wsl-rootfs.tar`。

已有：脚本、Containerfile、构建脚本与 7 项 Python 测试（本地跑 `configure` /
`render-env` / `connection`、权限位、API key 不入配置/env、无模型 `up` 报错、
坏 JSON 拒绝、静态检查 Containerfile 与构建脚本）全部通过；`bash -n` 通过。

还差：

- 真实 WSL2 发行版里的一次完整 `wsl --import` → `iris-stack up` → 四端口就绪
  → boxes 租户容器创建（rootless podman 在 WSL2 内核上的 storage/cgroup 行为）。
- rootfs 镜像构建与 `podman export` 未在本环境实际跑（需要 rootless/rootful podman
  与网络）；脚本只做了静态与语法验证。
- `skill` 未默认放进 rootfs（可选扩展；目前只构建三个服务二进制）。

验收：`bash iris-app/scripts/build-wsl-rootfs.sh` 产出非空 tar；Windows 上
`wsl --import` 后 `iris-stack status` 四个进程 running、`connection` 可读、
`curl http://127.0.0.1:4720/healthz` 返回 ok。

### 4. 远端模式（连 irisOS）

终态：同一套桌面 UI 不区分本地/远端；远端只需填 URL 与本地 token 文件，khala 可
只读（不给写 URL）、boxes 可不接（不给 boxes URL）。填了 URL 而 token 文件缺失/
为空就报错。

已有：`Connection::from_remote` 与设置表单已实现并测试；infer/khala/boxes 客户端
均支持 TCP Bearer。

还差：远端 irisOS 的 systemd 单元与配置渲染器默认不开启 khala/boxes HTTP 入口；
需要一个部署示例/TLS 终结建议（跨机时建议 SSH 隧道或反向代理，不直接暴露明文
HTTP）。

## 四、直接构建它需要什么

### 依赖与工具

- Windows 10 2004+，已启用 WSL2；Rust 稳定版 1.100+（MSVC）与 VS 2022 Build Tools
  （Desktop development with C++）；CMake。
- 构建 WSL rootfs：Linux nix devShell（root 工作区已有 rustc/cargo/gcc/python3）、
  `podman`（或 `skopeo` 导出沙箱镜像）与网络（拉 AlmaLinux 包）。
- 真实模型 API key（写在文件里，不入库）用于真实推理验收。

### 顺序（按依赖，不稀释）

1. 后端传输与 core 助手（已落地）：khala/boxes TCP + Bearer + `core` 跨平台与
   `resolve_card`/`call_tool` → root 工作区测试全绿。
- `iris-app` 库/界面/WSL 控制与脚本（已落地）：Linux 编译 + 26 项库测试 + 1 界面 + 7 项
   Python 部署测试全绿；`scripts/verify.sh` 已接入。
3. 构建 rootfs（Linux）：`bash iris-app/scripts/build-wsl-rootfs.sh` →
   `iris-app/dist/iris-wsl-rootfs.tar`。
4. 构建 Windows 应用（Windows）：`scripts/build-windows.ps1` → `iris-app.exe`；
   与 rootfs tar 放同目录。
5. 真机验收：首次 `wsl --import` → 配置模型 → 对话/卡片/图谱/沙盒各走一遍；
   再接一台 irisOS 验远端模式。
6. 分发化：签名、图标、安装包与 CI（在 Windows 机或虚拟机里跑构建与冒烟）。

### 已知边界

- GPUI 在 Windows 上需要 MSVC 工具链与 Windows SDK；Linux 交叉编译不可靠（与
  final-type 的结论一致：Windows 产物在 Windows 上构建）。
- 本地模式的入口是 WSL2 `localhost` 转发到 WSL 内的回环 TCP；若 WSL2 版本或
  `localhostForwarding` 配置禁止转发，可在设置里改用显式地址/端口或改为远端模式。
- boxes 是共享内核隔离（rootless Podman），不是虚拟机边界；与 irisOS 一致。
- 本文所述“已有”以当前工作树为准；未声明推送/合并状态。
