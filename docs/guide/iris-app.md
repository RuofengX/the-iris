# iris-app 用户指南（Windows 10+ 桌面智能体）

`iris-app` 是运行在 Windows 10 及以上的 Iris 桌面应用（GPUI Kit 1.0），集成
infer、boxes 与 khala。infer / boxes / khala 与桌面端同样走本机原生编译（不在 WSL
里跑），由应用自己拉起并连接；沙盒用哪种容器引擎只由 boxes 的引擎接线决定（套接字
或命令行）。本文说明首次启动、各视图用法、配置与常见问题；架构与模块见
[`iris-app/README.md`](../../iris-app/README.md)。

## 1. 安装与启动

1. 准备四个可执行文件放在同一目录：`iris-app.exe` 与原生后端 `infer.exe`、`boxes.exe`、
   `khala.exe`（用 `iris-app/scripts/build-windows.ps1` 构建）。应用按「exe 同目录 →
   `PATH` → `IRIS_APP_BIN_DIR`」的顺序找这三个后端程序。
2. 准备一个容器引擎：Windows 原生 Docker Desktop（套接字
   `npipe:////./pipe/docker_engine`）、或在某条 WSL 发行版里装好的 podman（命令行
   `wsl -d <发行版> -u iris podman`）。没有发行版时用「设置 → WSL2 工具」一键部署。
3. 双击 `iris-app.exe`。默认进入「对话」页；底部状态栏显示连接状态与
   infer / khala / boxes 三个健康点。
4. 打开「设置 → 沙盒引擎」填好引擎接线与模型，点「保存并连接」：应用会拉起
   infer / boxes / khala 并连上它们。

数据保存位置：

- 设置：应用数据目录下的 `settings.json`（不含任何密钥）
- 对话历史：应用数据目录下的 `sessions/<id>.json`
- 后端状态：应用数据目录下的 `backend/`（`logs/<服务>.log`、`run/*.pid`、
  四个 `*.token` 与 `provider.key`（0600）、`state.json`、沙盒工作目录 `workspaces/`）
- 可用环境变量 `IRIS_APP_DATA_DIR` 改整个数据目录；`IRIS_APP_BIN_DIR` 指定后端
  二进制目录；`IRIS_APP_WSL_EXE` 指定 wsl 可执行文件（WSL2 工具用，测试用）。

## 2. 设置（多层菜单）

「设置」页是 GPUI Kit `Settings` 的多层菜单：左侧按分组列出页面，页内有多个设置的组
可展开为子菜单（也可搜索）。一共六个页面：

1. **沙盒引擎**（boxes）
   - 引擎接线方式二选一：
     - `容器引擎套接字`：直接连容器引擎的 API，填 `unix:///var/run/docker.sock`、
       `npipe:////./pipe/docker_engine`（Docker Desktop）或 `ssh://user@host[:port]`。
     - `容器引擎命令行`：调命令行驱动引擎，填 `podman`、`docker` 或带前缀的命令
       `wsl -d iris-app -u iris podman`；命令按空白切成程序与固定参数，由 boxes
       自己解析输出。
   - 默认沙盒租户：初始沙箱的租户 id（默认 `iris`），其余沙箱在沙盒面板里新建、
     切换、删除。
   - 「本机后端」：连接状态、保存并连接、停止本机后端；错误就地显示。
2. **模型**：模型名、接口地址（OpenAI 兼容，填到 `/v1`）；**API key 是 write-only**，
   写进数据目录下 0600 的 `provider.key`（不进 `settings.json`、不进日志）；留空就是
   保留已有密钥。页尾也有「保存并连接」。
3. **WSL2 工具**：目标发行版与 7 步进度：检查 WSL2 → 必要时启用（需管理员，可能需
   重启后重试）→ 联网下载并校验 AlmaLinux 10 官方 WSL 镜像 → 解压导入发行版 →
   在 AlmaLinux 里安装 podman 与依赖 → 创建 `iris` 用户并配 subuid/subgid（rootless
   podman 需要）→ 验证 podman。这是**和 boxes 无关的独立小工具**：它不改动任何设置、
   不启动 boxes、也不建沙箱容器；完成后把结果里的命令（`wsl -d <发行版> -u iris podman`）
   填到「沙盒引擎 → 容器引擎命令行」即可。
4. **外观**：跟随系统 / 亮色 / 暗色，切换即时生效并写入设置。
5. **本机工具**：默认关闭。打开后，桌面端在随机端口上以 Bearer 鉴权的 MCP 端点
   （随机路径 + 随机令牌）暴露本机 `shell` 工具，并在聊天请求的 `iris.mcp` 里连同
   boxes 一起交给 infer。**高风险**：等价于把当前系统账户交给模型。
6. **关于**：连接状态、版本号、数据目录、设置文件路径。

「保存并连接」会写设置、应用主题、把（如有）新 API key 交给后端，然后拉起（或复用）
本机后端的三个进程并重连；「停止本机后端」会停掉这三个进程。

## 3. 五个视图

### 对话

- 左侧是本地会话列表：「新建」开会话，「垃圾桶」删当前会话。
- 顶部显示当前会话标题与智能体按钮；切换智能体会清空该会话的 `contextId`
 （新会话继续用新选的智能体）。
- 回答用 Markdown 渲染；思考内容单独灰框，工具/工作态进度按行显示；失败或取消
  会显示错误并用红色提示。
- 输入框：Enter 发送，Shift+Enter 换行；有一轮在跑时显示「取消」按钮。
- 没有步数、回合、上下文窗口或 token 预算上限，只有取消。

### 智能体

- 左侧卡片列表（默认卡片带「默认」标签）；右侧编辑器。
- 字段：卡片 id（编辑时不可改名）、名称、描述、版本、模型、系统提示词、
  温度（留空不传）、允许自调用、设为默认卡片、自带 MCP（McpConfig JSON 数组，
  只接受 HTTP MCP）。
- 「保存」经 infer 对外 HTTP `/cards` 新建或覆盖，落库并即时生效；保存后卡片
  列表会自动刷新。

### 图谱（khala）

- 三个子页签：图谱 / 经验 / 方法。
- 图谱：左侧新建图与图列表；右侧详情。运行控制：「自动推进」「单步」「暂停」
  「验收通过」「结束图」「删除图」。
- 节点列表：点一个节点看指令/结果/备注，并可「领取」「提交结果」「失败」「取消」
  「重试」「取代」（提交结果用「节点备注 / 提交结果」输入框的值）。
- 图编辑：加智能体（planner/scout/worker/deliverer）、加节点（逗号分隔依赖）、
  连边（needs/joins）、写上下文条目；写操作需要 rev，界面自动取当前图的 rev。
- 经验：输入问题（可空）搜索；结果以 JSON 展示。
- 方法：左侧方法列表，右侧详情 JSON。
- 读写端点都由应用自己拉起的 khala 提供，写端点带着独立凭据。

### 沙盒（boxes，多沙箱）

- 左侧第一列是**沙箱列表**：每个沙箱一行，带运行状态（运行中 / 未启动）；上方可
  新建沙箱（输入名称点「新建」），点一行切换当前沙箱，当前沙箱可用垃圾桶删除
  （弹确认框：会停止并删除容器并删掉 `/workspace`，不可恢复）。
- 中间列是当前沙箱工作目录 `/workspace` 的文件树：点目录进入，点文件打开；
  「上级」「刷新」「新建目录」「删除选中」（可开递归）。
- 右侧是文件编辑区与底部 shell：前台执行命令，结束后显示输出。
- 切换沙箱时文件区与 `iris.mcp` 里的 boxes 端点跟着切到新沙箱；沙盒面板用的是
  应用自己拉起的 boxes 的对外 HTTP 端点。
- 多个沙箱由 boxes 对外 HTTP 管理接口支撑（`GET/POST /sandboxes`、`DELETE /sandboxes/{tenant}`），
  与 MCP 端点共用同一份 Bearer 凭据。

## 4. 本机后端

应用自己拉起 infer / boxes / khala 三个子进程（`<bin> serve`），配置只走
`IRIS_*` 环境变量，状态目录是 `<数据目录>/backend/`：

- 四个入口各有自己的随机 Bearer 凭据（`*.token`，0600）；端口在启动时申请空闲端口。
- `state.json` 记着端口与「配置指纹」（模型、接口地址、引擎接线、租户、密钥摘要）；
  配置没变且端口都在就直接复用，不重启。换了配置会先停旧进程再起重启。
- 子进程 stdout/stderr 追写到 `logs/<服务>.log`；启动失败或就绪超时会带上日志尾巴。

排查：看 `<数据目录>/backend/logs/infer.log`、`boxes.log`、`khala.log`；停不干净的
残留进程 pid 在 `backend/run/*.pid`，点一次「停止本机后端」会按 pid 文件清理。

## 5. 常见问题

- **连接失败提示“找不到原生后端程序 infer/boxes/khala”**：把三个后端可执行文件放到
  `iris-app.exe` 同目录、放进 `PATH`，或用 `IRIS_APP_BIN_DIR` 指定目录。
- **boxes 报“引擎连接失败”**：套接字模式检查路径（Docker Desktop 是
  `npipe:////./pipe/docker_engine`）；命令行模式在终端里先跑一遍同样的命令
  （例如 `wsl -d iris-app -u iris podman --version`）确认可用。
- **沙盒首次启动很慢**：镜像是首次使用时从注册表拉取的（默认
  `docker.io/library/debian:12-slim`），之后本地有缓存。
- **提示未配置模型**：到「设置 → 模型」填模型名并保存；API key 可同时填或保持已有。
- **WSL2 工具里“启用 WSL2 成功，请重启”**：按提示重启 Windows，再点一次「开始部署」。
- **khala / boxes 健康点是红的**：看状态栏提示与设置里的连接状态；再看
  `backend/logs/` 对应服务的日志。
- **改了模型/接口地址不生效**：保存并连接会写密钥文件并触发后端重启；如果只改了
  设置而未连接，重启应用或点「保存并连接」。
