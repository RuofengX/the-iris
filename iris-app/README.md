# iris-app：Windows 10+ 的 Iris 桌面智能体

运行在 Windows 10 及以上、基于 **GPUI Kit 1.0**（`gpui-kit`）的桌面应用，集成
**infer**（A2A 推理）、**boxes**（沙盒：可管理多个沙箱）与 **khala**（图推理框架）。

与 `irisos/` 的 Linux appliance 平行：Linux 侧是多个 systemd 服务，桌面端只有**一个进程、
一个可执行文件**——infer / boxes / khala 都作为库编进 `iris-app.exe`，在应用自己的 tokio
运行时里跑（不在 WSL 里跑，也不起子进程）。沙盒用哪种容器引擎由设置里的一个字段决定：
填命令（`docker`、`podman`、`wsl -d iris-app -u iris podman`）就调命令行，填引擎地址
（`unix://…`、`npipe://…`）就直连引擎。设置里的「WSL2 工具」是独立小工具：在新系统上
联网部署 WSL2 + AlmaLinux 10 + podman。

## 架构

```text
iris-app.exe（GPUI Kit 1.0 桌面端 + 三个库，一个进程）
  |  进程内回环 TCP，全带进程内 Bearer 凭据（启动时申请空闲端口，凭据不落盘）
  |  infer  /cards、/agents/<id>/jsonrpc、/healthz
  |  khala  读端点 /mcp、写端点 /mcp
  |  boxes  多租户 MCP /tenants/<tenant>/mcp + 沙箱管理 /sandboxes
  |  本机 Unix 套接字：infer 的 A2A 入口（khala 节点派发用）与 khala 的节点作用域端点
  v
infer   --自动注入 boxes 沙箱工具--> boxes --容器引擎--> 租户容器
infer   <--A2A 节点推理-- khala
容器引擎：命令（docker / podman / wsl -d ... podman）或引擎地址（unix:// / npipe://）
```

后端状态在数据目录的 `backend/` 下：数据库（`infer.db`、`cards.db`、`tasks.db`）、
`khala/`、`khala-nodes/`、沙盒工作目录 `workspaces/`、`provider.key`（0600）与两个
Unix 域套接字（`infer.sock`、内部节点端点）。

## 视图与能力

| 视图 | 能力 |
| --- | --- |
| 对话 | 本地会话持久（`sessions/*.json`）、智能体选择器、A2A 流式回答（Markdown）、思考/进度/终态显示、取消（`CancelTask`）、继续同一 `contextId` |
| 智能体 | 卡片列表与表单编辑器：增删改、默认卡片、`allow_self`、自带 MCP JSON、id/温度校验；经 infer 对外 HTTP `/cards` 落库并即时生效 |
| 图谱 | 图列表与新建、详情（节点、拓扑、统计、日志）、自动推进/单步/暂停/验收/结束/删除、节点领取/提交/失败/取消/重试/取代、加智能体/节点/连边/写上下文条目、经验搜索、方法列表与详情 |
| 沙盒 | 多沙箱：左侧列表（运行状态）+ 新建/切换/删除（弹确认框，删容器与工作目录）；每个沙箱独立工作目录浏览、新建/删除目录、文件读取编辑保存、前台 shell 命令与输出 |
| 设置 | GPUI Kit `Settings` 多层菜单（分组 → 页面 → 设置组）：沙盒引擎（boxes 的套接字或命令行 + 默认租户 + 保存并连接）、模型、WSL2 工具、外观（主题即时生效并保存）、本机工具、关于；保存并连接 / 停止本机后端 |

顶栏是 Kit `TitleBar`（拖动、窗口控制），左侧是 Kit `Sidebar`，底部是 `StatusBar`
（连接、infer/khala/boxes 健康、最近提示）；所有按钮/输入/列表/标签/弹层都用
GPUI Kit 组件。GPUI Kit 的官方技能已存到仓库 `.agents/skills/gpui-kit` 与
`.agents/skills/gpui-kit-design-guides`。

## 目录

```text
iris-app/                 # 独立 Cargo 工作区（不进入 root 工作区构建）
  Cargo.toml              # 包名 iris-app，lib crate iris_app，bin iris-app；rust-version 1.100
  src/
    main.rs               # GPUI 启动，窗口与主题
    app.rs                # 根视图：导航、状态栏、事件轮询、事件分发
    lib.rs                # 模块树
    settings.rs           # settings.json（不含密钥）：容器引擎、模型、WSL2 工具选项
    connection.rs         # 连接信息端点与凭据（Debug 脱敏）
    backend.rs            # 单进程后端：在应用运行时里起 infer / boxes / khala 三个库、申请端口、内存凭据
    command.rs            # 外部命令执行抽象（经 CommandRunner 注入，测试用假实现）
    wsl.rs                # WSL2 原语：启停/导入发行版、在发行版里跑命令
    wsl_deploy.rs         # WSL2 工具：联网下载 AlmaLinux 10、导入、装 podman、建 iris 用户
    worker.rs             # 独立线程 tokio 运行时：连接、聊天流、图/沙盒请求、WSL2 工具
    model.rs              # 卡片/图/方法/沙盒模型与 KhalaOp → MCP 工具参数
    session.rs            # 本地会话存储
    format.rs / theme.rs  # 展示文本与主题应用
    client/               # infer（A2A + /cards）、khala、boxes、MCP 小工具
    ui/                   # 对话/智能体/图谱/沙盒/设置视图与共用 widget
  scripts/
    build-windows.ps1     # 在 Windows（MSVC + Rust 1.100+）上构建 iris-app.exe
  tests/ui.rs             # 无头 GPUI 界面冒烟测试（开应用壳并切完五个视图）
  dist/                   # 构建产物（不入库）
```

## 构建

### Windows（在 Windows 上原生构建）

要求：

- Windows 10 2004 及以上
- Rust 稳定版 **1.100+**，MSVC 工具链（`rustup default stable-msvc`）；GPUI Kit 1.0
  的 `gpui-macros` 使用 Rust 1.100 稳定的 `str::trim_prefix`，不要用 nightly 代替。
- Visual Studio 2022 Build Tools/Community 的「使用 C++ 的桌面开发」工作负载（MSVC +
  Windows SDK），CMake 在 `PATH` 里。
- 可选：`wsl --install` 启用 WSL2（只在用「WSL2 工具」时需要）。

```powershell
powershell -ExecutionPolicy Bypass -File iris-app/scripts/build-windows.ps1
```

产物在 `iris-app/dist/windows/`：只有一个 `iris-app.exe`（infer / boxes / khala 已经
编进里面）。

GPUI 在 Windows 上自带 Common-Controls 6.0 应用清单（`windows-manifest` 特性），
因此不需要额外的 manifest 或 `build.rs`。

### Linux 上的逻辑检查

root nix devShell 的 rustc 是 1.99.1，低于 GPUI Kit 1.0 需要的 1.100；Linux 下做
`cargo check/test` 需要 Rust 1.100+ 与 GPUI 的 Linux 系统依赖（fontconfig、freetype、
libxkbcommon、wayland、X11、vulkan-loader、mesa 等，可参考 GPUI Kit 安装文档）。
在 Linux 上用 1.102.0-nightly 跑过 clippy、33 项库测试与 1 项无头界面测试（`tests/ui.rs`）。

## 运行与首次连接

1. 准备容器引擎：Docker Desktop，或某条 WSL 发行版里的 podman。也可以留空（自动找
   `docker` / `podman`）。
2. 启动 `iris-app.exe`，到「设置 → 开始使用」填模型名与 API key（引擎留空会自动识别），
   到「设置 → WSL2 工具」可在没有容器引擎的电脑上装一个，点「保存并开始」。
3. 首次启动会在数据目录 `backend/` 下建数据库、申请四个回环端口、生成进程内 Bearer
   凭据，把 infer / boxes / khala 三个库挂到这些端口上；API key 只写进 0600 的
   `provider.key`，不进 `settings.json`。
4. 到「智能体」页（首次启动 infer 会种一张默认卡片 `iris`），或新建卡片；再到「对话」
   页提问。推理请求没自带沙箱工具时，infer 会自动挂上进程内 boxes 的沙箱工具。

数据目录：`%APPDATA%\the-iris\iris-app` 一类平台目录；可用 `IRIS_APP_DATA_DIR`
覆盖（便携部署与测试）。设置文件、历史会话、数据库与沙盒工作目录都在其下。

## 设置项

| 项 | 说明 |
| --- | --- |
| 容器引擎 | 一个字段：填命令（`docker`、`podman`、`wsl -d iris-app -u iris podman`）或引擎地址（`unix://…`、`npipe://…`），留空自动识别 |
| 模型 / 接口地址 | infer 默认 provider 的非敏感配置（OpenAI 兼容） |
| API key | 只写不读；留空保留已有密钥；只写 `provider.key`（0600） |
| WSL2 工具 | 独立小工具：目标发行版；联网下载校验 AlmaLinux 10 官方镜像、导入、装 podman、建 `iris` 用户（subuid/subgid）、验证 podman；完成后给出 `wsl -d <发行版> -u iris podman` |
| 主题 | 跟随系统 / 亮色 / 暗色；即时生效并保存 |
| 本机工具 | 默认关闭；开启后允许模型直接操作这台电脑（在本机执行 shell 命令，不经过沙箱） |

### 多沙箱

多沙箱由进程内 boxes 的回环管理接口驱动；初始沙箱是 `iris`：

`boxes` 对外 HTTP 端点同时提供同 Bearer 凭据保护的管理接口
`GET/POST /sandboxes`、`DELETE /sandboxes/{tenant}`；桌面端默认开
`IRIS_BOXES__HTTP__ALLOW_ALL_TENANTS=true`（仍要求 Bearer 凭据）。沙盒面板左侧
列出所有沙箱（容器运行状态），可新建沙箱（建工作目录与容器并切过去）、切换（工作
文件区与 `iris.mcp` 里的 boxes 端点跟着当前沙箱走）、删除（弹确认框；停删容器并删
工作目录）。上游 boxes MCP 转发（`IRIS_BOXES__UPSTREAM__URL`）仍在 `boxes` 二进制里
保留，供 irisOS 侧做代理层；`iris-app` 设置界面不暴露它。

### WSL2 工具

设置页「工具 → WSL2 工具」：

1. 检查 WSL2；未启用时尝试 `wsl --install --no-distribution`，提示需管理员权限/重启；
2. 从 `AlmaLinux/wsl-images` 最新 10.x 发布下载 x64 `.wsl` 镜像并校验 `.sha256sum`
   （缓存在数据目录 `wsl/almalinux-10-x64.wsl`，重复部署不重新下载）；
3. 解压成 rootfs tar 并 `wsl --import <发行版>`；
4. 在 AlmaLinux 里 `dnf install podman diffutils`（联网）；
5. 建 `iris` 用户（uid 1000）并写 subuid/subgid（rootless podman 需要）；
6. 以 `iris` 身份跑 `podman --version` 验证。

它不改动任何设置、不启动 boxes、也不建沙箱容器；完成后把结果里的命令填到
「沙盒引擎 → 容器引擎命令行」即可。

## 安全边界

- **回环 + Bearer**：infer / khala / boxes 的后端入口都只绑 `127.0.0.1`，每个请求
  必须带对应 Bearer 凭据（缺凭据或凭据不对返回 401）。
- **凭据落盘最小化**：四个 token 与 `provider.key` 都在数据目录 `backend/` 下、权限
  0600（Windows 按系统默认 ACL）；`settings.json` 不含任何密钥，进程内 `Debug` 脱敏。
- **boxes 租户边界**：对外 HTTP 端点每个请求都要求 Bearer 凭据；租户由允许列表
  （`HTTP__TENANT` + `HTTP__TENANTS`）或 `HTTP__ALLOW_ALL_TENANTS` 决定（桌面端开后者
  以支持多沙箱管理，凭据仍是唯一门槛）；UDS 端点仍按 `SO_PEERCRED` 的 uid 校验租户。
  删除沙箱会删容器与工作目录，界面弹确认框提示不可恢复。
- **khala 读/写分离**：读端点只有查询工具；写端点单独监听并要求写凭据。
- **本机 shell MCP**：默认关闭。开启后只在回环随机端口上监听，每个请求都要求随机
  Bearer 令牌（另有随机路径段）。它会向 infer 暴露当前用户的 shell 执行能力，风险
  高于 boxes 沙箱，只应在信任的本地环境开启。
- 能连上 infer 任一入口（回环端口或本机套接字）就等同于 `iris-infer` 进程身份（可让
  模型经请求指定的 MCP 出网）；入口只绑回环与本机套接字，不要改到对外地址。

## 测试与门禁

```sh
# 库单测（设置/连接/单进程装配/容器引擎字段/WSL2 工具/会话/模型/工具映射/本机 shell MCP）与无头界面冒烟
cargo test --manifest-path iris-app/Cargo.toml
# 格式
cargo fmt --manifest-path iris-app/Cargo.toml --check
```

仓库根的 `scripts/verify.sh` 第 1-4 步会跑 root 工作区的 `cargo test/clippy/fmt`（含
boxes 的引擎套接字/命令行驱动测试）与 iris-app 的 `cargo fmt --check`。

## 已知边界与待办

- **三个后端 crate 还没有 Windows 原生构建**：`infer` / `khala` / `boxes` 目前依赖
  Unix 域套接字、uid 授权与 `openat2` 安全文件操作。桌面端已按「同机原生进程」的形态
  仍跑在进程内（Linux 上可以直接跑通），Windows 上需要先把这三个 crate 的 Unix 依赖
  （域套接字、uid 授权与 `openat2` 安全文件操作）按 Windows 语义重做。
- Windows 真机上的 GUI 端到端、WSL2 工具联网部署与真实 Docker Desktop / `wsl podman`
  还没跑过；已做的是 Linux 上的编译、单测与无头界面测试，以及三个后端的逻辑单测。
- 尚未做代码签名、安装程序与自动更新；目前分发是一个 exe。
