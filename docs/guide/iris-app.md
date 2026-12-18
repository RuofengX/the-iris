# iris-app 用户指南（Windows 10+ 桌面智能体）

`iris-app` 是运行在 Windows 10 及以上的 Iris 桌面应用（GPUI Kit 1.0），集成
infer、boxes 与 khala。本文说明首次启动、各视图用法、本地 WSL2 与远端两种模式、
配置与常见问题；架构与模块见 [`iris-app/README.md`](../../iris-app/README.md)。

## 1. 安装与启动

1. 确认 Windows 已启用 WSL2：管理员 PowerShell 运行 `wsl --install`（若已有
   WSL2 可跳过）。首次启动需要这个，之后完全由应用管理发行版。
2. 构建或取得 `iris-app.exe` 与 `iris-wsl-rootfs.tar`，放在同一目录。
3. 双击 `iris-app.exe`。默认进入「对话」页；底部状态栏显示连接状态与
   infer / khala / boxes 三个健康点。
4. 首次连接会自动导入 WSL 发行版（默认名 `iris-app`）并拉起后端；若还没配
   模型，启动会停在“未配置模型”——到「设置 → 模型」填好模型与 API key，保存并连接。

全新 Windows 没有 WSL2 或没有随应用分发的 rootfs 时，直接打开
「设置 → 部署 → WSL2 一键部署」点「开始部署」：它会联网装好 WSL2 + AlmaLinux 10
+ podman + Iris 后端 + 沙箱镜像 + 初始沙箱容器。

数据保存位置：

- 设置：应用数据目录下的 `settings.json`（不含任何密钥）
- 对话历史：应用数据目录下的 `sessions/<id>.json`
- WSL 发行版：应用数据目录下的 `wsl/<发行版名>`
- 可用环境变量 `IRIS_APP_DATA_DIR` 改整个数据目录；`IRIS_APP_ROOTFS` 指定
  rootfs tar；`IRIS_APP_WSL_EXE` 指定 wsl 可执行文件（测试用）。

## 2. 设置（多层菜单）

「设置」页是 GPUI Kit `Settings` 的多层菜单：左侧按分组列出页面，页内有多个设置的组
可展开为子菜单（也可搜索）。一共六个页面：

1. **连接与后端**
   - 主后端：本地 WSL2 后端（默认）或远端 irisOS；本地模式填 WSL 发行版名与初始
     boxes 租户 id；远端模式出现「远端 irisOS 入口」组：infer URL + token 文件、
     khala 读/写 URL + token 文件、boxes URL + token 文件 + 租户。
   - 沙盒后端（boxes）四种任选一，分别配置：
     - `podman（irisOS 原生）`：跟随主后端（WSL2 发行版里的 rootless podman / 远端 irisOS 原生 boxes），无需额外配置。
     - `docker`：Docker 引擎端点（`unix://`、`npipe://` 或 `ssh://`），下发给本地 WSL2 stack 的 boxes；Docker 不支持的 `keep-id` 与 SELinux `:Z` 自动省掉。
     - `wsl2（AlmaLinux 镜像中的 podman）`：WSL2 发行版名（默认 `iris-app`）；与主后端同发行版时复用，否则按需只拉起 boxes（`iris-stack up-boxes`）。
     - `ssh`：`ssh://user@host[:port]`，下发给本地 WSL2 stack 的 boxes（远端跑 `docker dial-stdio`，引擎种类自动探测）。
   - 「保存并生效」：当前连接状态、保存并连接、停止本地后端；错误就地显示。
2. **模型**：模型名、接口地址（OpenAI 兼容，填到 `/v1`）；**API key 是 write-only**，
   只通过 `wsl` 标准输入写进发行版内 0600 的 `provider.key`，不写 Windows 设置、不进日志；
   留空就是保留已有密钥。页尾也有「保存并生效」。
3. **WSL2 一键部署**（向导）：目标发行版、后端套件地址，以及 9 步进度：
   检查 WSL2 → 必要时启用（需管理员，可能需重启后重试）→ 联网下载并校验 AlmaLinux 10
   官方 WSL 镜像 → 解压导入发行版 → 在 AlmaLinux 里安装 podman 与依赖 → 上传 Iris 后端
   套件（先在应用同目录找 `iris-wsl-backend.tar.gz`，找不到再联网下载）并建 `iris` 用户 →
   联网拉取 AlmaLinux 沙箱镜像并保存归档 → 配置并启动 boxes → 创建初始沙箱容器。
   成功后自动把设置改成新部署的 WSL2 后端；填好模型与 API key 再点「保存并连接」。
4. **外观**：跟随系统 / 亮色 / 暗色，切换即时生效并写入设置。
5. **本机工具**：默认关闭。打开后，桌面端在随机端口上以 Bearer 鉴权的 MCP 端点
   （随机路径 + 随机令牌）暴露本机 `shell` 工具，并在聊天请求的 `iris.mcp` 里连同
   boxes 一起交给 infer；只在本地 WSL2 后端可用（远端模式没有反向隧道）。
   **高风险**：等价于把当前 Windows 账户交给模型。
6. **关于**：连接状态、版本号、数据目录、设置文件路径。

「保存并连接」会写设置、应用主题，并把（如有）新 API key 交给后端；「停止本地
后端」会停掉 WSL 里的四个进程；远端模式则是断开连接。

远端模式的 token 文件是本地路径（`~` 可展开）；**填了 URL 就必须给可读的 token 文件**，
不会静默降级成匿名访问。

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
- 只读模式（没配写端点）下写操作会报错，不会静默失败。

### 沙盒（boxes，多沙箱）

- 左侧第一列是**沙箱列表**：每个沙箱一行，带运行状态（运行中 / 未启动）；上方可
  新建沙箱（输入名称点「新建」），点一行切换当前沙箱，当前沙箱可用垃圾桶删除
  （弹确认框：会停止并删除容器并删掉 `/workspace`，不可恢复）。
- 中间列是当前沙箱工作目录 `/workspace` 的文件树：点目录进入，点文件打开；
  「上级」「刷新」「新建目录」「删除选中」（可开递归）。
- 右侧是文件编辑区与底部 shell：前台执行命令，结束后显示输出。
- 切换沙箱时文件区与 `iris.mcp` 里的 boxes 端点跟着切到新沙箱；沙盒面板需要 boxes
  对外 HTTP 端点（本地 WSL 自动配好；远端模式看设置）。
- 多个沙箱由 boxes 对外 HTTP 管理接口支撑（`GET/POST /sandboxes`、`DELETE /sandboxes/{tenant}`），
  与 MCP 端点共用同一份 Bearer 凭据。

## 4. 本地 WSL2 后端

发行版里的 `/usr/libexec/iris/iris-stack` 管理后端：

| 命令 | 作用 |
| --- | --- |
| `configure` | 从 stdin 读 JSON（provider、api_key、tenant），写 0600 的 `config.json` / `provider.key` |
| `render-env` | 生成/更新三个服务的环境变量文件与随机 token（不启动） |
| `up` | 配置校验 → 生成 token/env → 必要时重启 → 起 podman 服务与 infer/boxes/khala → 等端口就绪 |
| `down` | 停掉四个进程 |
| `status` | 看进程状态 |
| `connection` | 输出连接信息 JSON（含 token） |
| `logs [name]` | 看日志（infer/boxes/khala/podman） |

排查时可直接进发行版：`wsl -d iris-app -u iris -- /usr/libexec/iris/iris-stack status`
或 `logs infer`。

## 5. 常见问题

- **提示“没找到 wsl.exe”**：确认已安装 WSL2（Windows 10 2004+），或直接运行
  「设置 → WSL2 一键部署」（需管理员权限，必要时重启 Windows 后重试）。
- **提示找不到后端套件**：把 `iris-wsl-backend.tar.gz` 放到 exe 同目录，或在向导里
  填它的下载地址/本地路径；旧方式仍可用 `iris-wsl-rootfs.tar` + `IRIS_APP_ROOTFS`。
- **提示未配置模型**：到「设置 → 模型提供方」填模型名并保存；API key 可同时填或
  保持已有。
- **远端模式报“需要 infer token 文件 / 配置了 URL 但没有 token 文件”**：填上对应
  的本地 token 文件路径；文件必须可读且非空。
- **khala / boxes 健康点是红的**：看状态栏提示与设置里的连接状态；本地模式看
  `iris-stack logs boxes` / `logs khala`；远端模式确认服务器端已开启对应的 HTTP
  环境变量并且只绑回环地址。
- **改了模型/接口地址不生效**：保存并连接会写配置并触发后端重启；如果只改了
  Windows 侧设置而未连接，重启应用或点「保存并连接」。
