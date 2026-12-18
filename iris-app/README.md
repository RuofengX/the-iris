# iris-app：Windows 10+ 的 Iris 桌面智能体

运行在 Windows 10 及以上、基于 **GPUI Kit 1.0**（`gpui-kit`）的桌面应用，集成
**infer**（A2A 推理）、**boxes**（多后端沙盒：Podman / Docker / WSL2+AlmaLinux podman / SSH，
可管理多个沙箱）与 **khala**（图推理框架）。
与 `irisos/` 的 Linux appliance 平行：Linux 侧保持 UDS 与系统服务，Windows 侧用
同机的 WSL2 发行版跑同一套后端二进制，通过 **WSL2 本机端口转发 + Bearer** 直连
对外 HTTP 入口；也可以连远端 irisOS 的对外 HTTP 入口。设置里有「WSL2 一键部署」向导，
在新系统上联网部署 WSL2 + AlmaLinux 10 + podman + 沙箱容器。

## 架构

```text
Windows 10+
  iris-app.exe（GPUI Kit 1.0 桌面端：iris-app/）
    |  本机回环 TCP（WSL2 localhost 转发，全带 Bearer 凭据）
    |  127.0.0.1:4720 infer  /cards、/agents/<id>/jsonrpc、/healthz
    |  127.0.0.1:4721 khala 读端点 /mcp
    |  127.0.0.1:4722 khala 写端点 /mcp
    |  127.0.0.1:4723 boxes 多租户 MCP /tenants/<tenant>/mcp + 沙箱管理 /sandboxes
    v
WSL2 发行版 iris-app（自包含 rootfs：最新 AlmaLinux 10 minimal + podman：iris-app/wsl/）
    iris-stack（配置、token、env 渲染、进程管理）
    infer   --HTTP 入口自动注入 boxes 沙箱工具--> boxes --rootless podman--> 租户容器
    infer   <--A2A 节点推理-- khala
    skill   （可选；随 rootfs 分发，不默认拉起）
```

远端模式把同一组 HTTP 入口换成已部署的 irisOS 对外地址与本地 token 文件。

## 视图与能力

| 视图 | 能力 |
| --- | --- |
| 对话 | 本地会话持久（`sessions/*.json`）、智能体选择器、A2A 流式回答（Markdown）、思考/进度/终态显示、取消（`CancelTask`）、继续同一 `contextId` |
| 智能体 | 卡片列表与表单编辑器：增删改、默认卡片、`allow_self`、自带 MCP JSON、id/温度校验；经 infer 对外 HTTP `/cards` 落库并即时生效 |
| 图谱 | 图列表与新建、详情（节点、拓扑、统计、日志）、自动推进/单步/暂停/验收/结束/删除、节点领取/提交/失败/取消/重试/取代、加智能体/节点/连边/写上下文条目、经验搜索、方法列表与详情 |
| 沙盒 | 多沙箱：左侧列表（运行状态）+ 新建/切换/删除（弹确认框，删容器与工作目录）；每个沙箱独立工作目录浏览、新建/删除目录、文件读取编辑保存、前台 shell 命令与输出 |
| 设置 | GPUI Kit `Settings` 多层菜单（分组 → 页面 → 设置组）：连接与后端（本地 WSL2 / 远端 irisOS；boxes 四种后端分别配置）、模型、WSL2 一键部署向导、外观（主题即时生效并保存）、本机工具、关于；保存并连接 / 停止本地后端 |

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
    settings.rs           # settings.json（不含密钥）
    connection.rs         # 连接信息端点与凭据（Debug 脱敏）
    backend.rs            # WSL2 控制（wsl.exe、--import、iris-stack），可注入 runner 测试
    wsl_deploy.rs         # WSL2 一键部署向导：联网下载 AlmaLinux 10、装 podman、上传后端、启动 boxes
    worker.rs             # 独立线程 tokio 运行时：连接、聊天流、图/沙盒请求、部署向导
    model.rs              # 卡片/图/方法/沙盒模型与 KhalaOp → MCP 工具参数
    session.rs            # 本地会话存储
    format.rs / theme.rs  # 展示文本与主题应用
    client/               # infer（A2A + /cards）、khala、boxes、MCP 小工具
    ui/                   # 对话/智能体/图谱/沙盒/设置视图与共用 widget
  wsl/
    Containerfile         # WSL2 rootfs：AlmaLinux 10 minimal + podman + 后端二进制 + 沙箱镜像
    iris-stack.sh         # configure / render-env / up / up-boxes / down / status / connection / logs
  scripts/
    build-wsl-rootfs.sh   # 在 Linux nix devShell 里构建并导出 iris-wsl-rootfs.tar
    build-windows.ps1     # 在 Windows（MSVC + Rust 1.100+）上构建 Release
  tests/test_wsl_deploy.py # 脚本/部署文件测试（不需要 Windows/WSL/podman）
  dist/                   # 构建产物（不入库）
```

## 构建

### Windows 应用（在 Windows 上原生构建）

要求：

- Windows 10 2004 及以上（WSL2）
- Rust 稳定版 **1.100+**，MSVC 工具链（`rustup default stable-msvc`）；GPUI Kit 1.0
  的 `gpui-macros` 使用 Rust 1.100 稳定的 `str::trim_prefix`，不要用 nightly 代替。
- Visual Studio 2022 Build Tools/Community 的「使用 C++ 的桌面开发」工作负载（MSVC +
  Windows SDK），CMake 在 `PATH` 里。

```powershell
powershell -ExecutionPolicy Bypass -File iris-app/scripts/build-windows.ps1
```

产物在 `iris-app/dist/windows/`：`iris-app.exe`，若已有 rootfs tar 会一并复制。
GPUI 在 Windows 上自带 Common-Controls 6.0 应用清单（`windows-manifest` 特性），
因此不需要额外的 manifest 或 `build.rs`。

### WSL2 后端 rootfs（在 Linux 上构建）

在仓库根 nix devShell 里：

```sh
bash iris-app/scripts/build-wsl-rootfs.sh
```

脚本会 `cargo build --release --locked --bin infer --bin boxes --bin khala`，准备
沙箱镜像归档（与 irisOS 同一份固定 digest 的 `quay.io/fedora/fedora-minimal:42`），
用 `iris-app/wsl/Containerfile` 构建 rootfs，并 `podman export` 成
`iris-app/dist/iris-wsl-rootfs.tar`。把 `iris-app.exe` 与 `iris-wsl-rootfs.tar`
放在同一目录（或设 `IRIS_APP_ROOTFS`）即可分发。

### Linux 上的逻辑检查

root nix devShell 的 rustc 是 1.99.1，低于 GPUI Kit 1.0 需要的 1.100；Linux 下
做 `cargo check/test` 需要 Rust 1.100+ 稳定版与 GPUI 的 Linux 系统依赖
（fontconfig、freetype、libxkbcommon、wayland、X11、vulkan-loader、mesa 等，可参考
GPUI Kit 安装文档）。本工作树的 Linux 校验环境没有 1.100 稳定版，用 1.102.0-nightly 完成了编译、
18 项库测试与 1 项无头界面测试（`tests/ui.rs`：开应用壳并点导航切完五个视图）；
Windows 构建请用稳定版 1.100+（`build-windows.ps1` 会检查版本与 MSVC 工具链）。

## 运行与首次连接

1. 启动 `iris-app.exe`。默认配置是本机 WSL2 后端（发行版 `iris-app`、租户 `iris`）。
2. 首次连接会：找不到发行版时 `wsl --import iris-app <安装目录> <rootfs tar>`；
   把模型配置写入发行版；生成四个随机 token（infer、khala 读/写、boxes）；启动
   `podman system service` 与 infer/boxes/khala；等四个回环端口就绪。
3. 在「设置 → 模型提供方」填入模型名、接口地址与 API key，点「保存并连接」。
   模型名与接口地址保存在 `settings.json`；API key 只通过 `wsl` 的**标准输入**
   写入发行版内 0600 的 `provider.key`，不写 Windows 磁盘、不进命令行参数。
4. 到「智能体」页（首次连接 infer 会种一张默认卡片 `iris`），或新建卡片；
   再到「对话」页提问。infer 对外 HTTP 入口在请求没有自带 `iris.mcp` 时会自动
   注入 boxes 沙箱工具，所以对话里可以直接让智能体读写沙盒工作目录。

数据目录：`%APPDATA%\the-iris\iris-app` 一类平台目录；可用 `IRIS_APP_DATA_DIR`
覆盖（便携部署与测试）。设置文件、历史会话、WSL 安装目录都在其下。

## 设置项

| 项 | 说明 |
| --- | --- |
| 后端类型 | 本地 WSL2 后端（默认）或远端 irisOS；设置页用 GPUI Kit `Settings` 分页分组的二级菜单 |
| 沙盒后端（boxes） | 四种任选一，各自独立配置：`podman`（irisOS 原生，跟随主后端）、`docker`（Docker 引擎端点，如 `unix:///var/run/docker.sock` 或 `npipe:////./pipe/docker_engine`）、`wsl2`（最新 AlmaLinux + podman 的 WSL2 发行版，默认 `iris-app`）、`SSH`（`ssh://user@host[:port]` 远端引擎） |
| WSL 发行版名 / boxes 租户 | 默认 `iris-app` / `iris`；发行版名只允许普通名字。初始租户之外，可在沙盒面板新建/切换/删除多个沙箱 |
| 模型 / 接口地址 | infer 默认 provider 的非敏感配置（OpenAI 兼容） |
| API key | write-only；留空保留已有密钥；只走 stdin |
| 远端入口 | infer URL + token 文件、khala 读/写 URL + token 文件、boxes URL + token 文件 + 租户；填了 URL 就必须给对应 token 文件 |
| WSL2 一键部署 | 向导页：目标发行版 + 后端套件地址；联网下载校验 AlmaLinux 10 官方 WSL 镜像、导入、装 podman、上传后端套件、拉取 AlmaLinux 沙箱镜像、启动 boxes、创建初始沙箱 |
| 主题 | 跟随系统 / 亮色 / 暗色；即时生效并保存 |
| 本机 shell 工具 | 默认关闭；开启后暴露本机 `shell` MCP 端点（随机路径 + 随机 Bearer 令牌），经 `iris.mcp` 交给 infer；只在本地 WSL2 后端可用 |

### 沙盒后端（boxes 四种后端）与多沙箱

设置里的「连接与后端 → 沙盒后端（boxes）」决定沙盒容器跑在哪里；四种都由后端
stack 的 `boxes` 进程落地（`iris-stack configure` 里的 `boxes: {engine, endpoint, image}`
→ `IRIS_BOXES__ENGINE` / `ENGINE_ENDPOINT` / `IMAGE`）：

| 选项 | 作用 | 落地 |
| --- | --- | --- |
| podman（irisOS 原生） | 跟随主后端（WSL2 发行版里的 rootless podman / 远端 irisOS 的原生 boxes） | 默认 `ENGINE=auto` + `unix://.../podman/podman.sock` |
| docker | `boxes` 用 Docker 引擎；Docker 不支持的 `userns=keep-id` 与 SELinux `:Z` 自动省掉 | `ENGINE=docker` + 填写的端点（`unix://`、`npipe://` 或 `ssh://`） |
| wsl2（AlmaLinux 镜像中的 podman） | 在 WSL2 发行版里跑 boxes；与主后端同发行版直接复用，否则按需 `iris-stack up-boxes`（不需要模型配置） | 最新 AlmaLinux 10 minimal rootfs |
| SSH | `boxes` 经 `ssh://user@host` 连远端 Docker 兼容引擎（对端 `docker dial-stdio`） | `ENGINE=auto` + `ssh://...` 端点 |

多沙箱：`boxes` 对外 HTTP 端点同时提供同 Bearer 凭据保护的管理接口
`GET/POST /sandboxes`、`DELETE /sandboxes/{tenant}`；`iris-stack` 默认开
`IRIS_BOXES__HTTP__ALLOW_ALL_TENANTS=true`（仍要求 Bearer 凭据）。沙盒面板左侧
列出所有沙箱（容器运行状态），可新建沙箱（建工作目录与容器并切过去）、切换（工作
文件区与 `iris.mcp` 里的 boxes 端点跟着当前沙箱走）、删除（弹确认框；停删容器并删
工作目录）。上游 boxes MCP 转发（`IRIS_BOXES__UPSTREAM__URL`）仍在 `boxes` 二进制里
保留，供 irisOS 侧做代理层；`iris-app` 设置界面不再单独暴露它。

### WSL2 一键部署向导

设置页「部署 → WSL2 一键部署」（或直接打开右侧向导页）：

1. 检查 WSL2；未启用时尝试 `wsl --install --no-distribution`，提示需管理员权限/重启；
2. 从 `AlmaLinux/wsl-images` 最新 10.x 发布下载 x64 `.wsl` 镜像并校验 `.sha256sum`
   （缓存在数据目录 `wsl/almalinux-10-x64.wsl`，重复部署不重新下载）；
3. 解压成 rootfs tar 并 `wsl --import <发行版>`；
4. 在 AlmaLinux 里 `dnf install podman diffutils`（联网）；
5. 上传 Iris 后端套件 `iris-wsl-backend.tar.gz`（顺序：环境变量
   `IRIS_APP_BACKEND_BUNDLE` → 数据目录缓存 → exe 同目录 / `share/` / 当前目录 →
   向导里的下载地址或本地路径），建 `iris` 用户与 subuid/subgid；
6. 在 AlmaLinux 里 `podman pull docker.io/library/almalinux:10-minimal` 并保存
   `/usr/share/iris/boxes/sandbox-image.tar`；
7. `iris-stack configure`（包括 `boxes.image`）并 `up-boxes`；
8. 用 boxes 管理接口创建初始沙箱容器，向导把设置改成新部署的 WSL2 后端。

远端模式需要在 irisOS / 服务器端启用新增的环境变量（详见 `docs/design/config.md`）：

```sh
# khala
IRIS_KHALA__HTTP__LISTEN=127.0.0.1:4721
IRIS_KHALA__HTTP__WRITE_LISTEN=127.0.0.1:4722
IRIS_KHALA__HTTP__READ_TOKEN_FILE=/run/iris/secrets/khala-read-token
IRIS_KHALA__WRITE_TOKEN_FILE=/run/iris/secrets/khala-write-token
# boxes
IRIS_BOXES__HTTP__LISTEN=127.0.0.1:4723
IRIS_BOXES__HTTP__TENANT=iris
IRIS_BOXES__HTTP__ALLOW_ALL_TENANTS=true   # 多沙箱管理；仍由 Bearer 凭据保护
IRIS_BOXES__HTTP__TOKEN_FILE=/run/iris/secrets/boxes-token
```

桌面端的 boxes 管理接口与 MCP 端点共用同一份 Bearer 凭据；UDS 端点行为不变。

以及 infer 已有的 `IRIS_INFER__HTTP__LISTEN` / `IRIS_INFER__HTTP__TOKEN_FILE` /
`IRIS_INFER__HTTP__PUBLIC_URL`（卡片里的接口地址指向可被 Windows 访问的地址）。

## 安全边界

- **回环 + Bearer**：WSL2 里的 khala 读/写与 boxes 只绑 `127.0.0.1`，且每个请求
  必须带对应 Bearer 凭据；缺凭据或凭据不对返回 401。Windows 只通过 WSL2 的
  本机端口转发访问它们。
- **凭据不进 Windows 磁盘**：本地模式的 token 由 `iris-stack` 在发行版内生成
  （0600），通过 `wsl` 的 stdout 输出给桌面端，只存在进程内存；API key 同样只经
  stdin 写入发行版内 0600 文件。远端模式只保存 token 文件的**路径**。
- **boxes 租户边界**：对外 HTTP 端点每个请求都要求 Bearer 凭据；租户由允许列表
  （`HTTP__TENANT` + `HTTP__TENANTS`）或 `HTTP__ALLOW_ALL_TENANTS` 决定（`iris-stack`
  对回环端点开后者以支持多沙箱管理，凭据仍是唯一门槛）；UDS 端点仍按 `SO_PEERCRED`
  的 uid 校验租户。删除沙箱会删容器与工作目录，界面弹确认框提示不可恢复。
- **khala 读/写分离**：读端点只有查询工具；写端点单独监听并要求写凭据。
- **本机 shell MCP**：默认关闭。开启后只在随机端口上监听，且每个请求都要求随机
  Bearer 令牌（另有随机路径段）；令牌只存在进程内存。它会向 infer 暴露当前用户的
  shell 执行能力，风险高于 boxes 沙箱，只应在信任的本地环境开启。
- 能连上 infer 任一入口就等同于 `iris-infer` 进程身份（可让模型经请求指定的 MCP
  出网）；不要把 infer 入口暴露给不受信任的调用方。

## 测试与门禁

```sh
# 库单测（设置/连接/后端命令/部署向导/多沙箱客户端/wire 协议/会话/模型/工具映射/本机 shell MCP，26 项）与无头界面冒烟（1 项）
cargo test --manifest-path iris-app/Cargo.toml
# WSL stack 脚本与部署文件测试（7 项）
python3 -m unittest discover -s iris-app/tests -v
# 格式
cargo fmt --manifest-path iris-app/Cargo.toml --check
```

仓库根的 `scripts/verify.sh` 已接入 iris-app 的 Python 测试与 `bash -n` 检查；
root 工作区测试仍覆盖 khala/boxes 新增 TCP 端点的真实服务测试。

## 已知边界与待办

- GUI 的像素级验收与 Windows 真机自动化还没有：已做的是完整编译与逻辑单测；
  需在 Windows 10/11 + WSL2 真机里跑一遍首次导入、四服务连接、流式对话与图/沙盒面板。
- WSL2 里的 rootless Podman 依赖发行版内核的用户命名空间与 cgroups；脚本默认用
  `STORAGE_DRIVER=vfs` 换稳定，真实性能需在 WSL2 内核上验证。
- 尚未做代码签名、安装程序与自动更新；目前分发是 exe + rootfs tar。
- 远端模式要求服务器端手动启用 khala/boxes 的 TCP 入口与凭据；`irisos/render-config.py`
  尚未把这些写成 `irisos.toml` 字段（可直接在 systemd drop-in 或环境里设）。
