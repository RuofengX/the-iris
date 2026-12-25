# the-iris

the-iris 项目的 Rust 工作区：以上下文为中心的 agent 基础件，分成七个 crate（六个服务/库 crate 加一个端到端测试 crate）。
桌面端 `iris-app/` 正在按 React 重构（只有一个会话的极简前端，接入 infer / khala / boxes / skill），PRD 见 [`docs/prd/iris-app.md`](docs/prd/iris-app.md)。桌面应用 `app` 在 `crates/desktop`（Tauri 2，包名与二进制 `iris-app`，内含宿主与四个集成组件）：Linux 打 AppImage（`bash scripts/package-appimage.sh`），macOS 打 app/dmg，Windows 打 nsis/msi。

## 三端打包 CI

`.github/workflows/desktop-build.yml` 在 Linux、Windows、macOS 各自的 GitHub runner 上原生构建安装包（不在 Linux 交叉编 macOS / MinGW）：

- **触发**：手动在 Actions → `desktop-build` → Run workflow，或推送 `v*` / `0.*` 标签（如 `git tag 0.1 && git push origin 0.1`）。
- **平台要求与产物**：Linux（`AppImage`）与 Windows（NSIS `.exe` + MSI `.msi`）为必过项，失败即不出 Release（Linux 额外跑宿主核心单测）；macOS（arm64 `DMG`）标为 `experimental` 允许失败，不阻塞整体与 Release。产物同时上传到 Actions 运行页的 Artifacts（保留 30 天）和对应标签的 GitHub Release（自动附安装包，有 macOS 产物时一并附上）。
- **跨平台本地通信**：Windows 下宿主内部 A2A 与 khala 节点 MCP 走回环 TCP（`127.0.0.1`）替代 Unix 套接字；khala 节点端点用每尝试随机 Bearer token 隔离，POSIX 文件权限设置只在 Unix 下生效。

## 工作区结构

```text
crates/
  core/    公用抽象：Context、Inference、TextStore、工具与 MCP 客户端、A2A 卡片工具、模型构造
  infer/   A2A 推理服务：单进程多智能体，每张卡片同时提供 JSON-RPC（/agents/<id>/jsonrpc）与官方 HTTP+JSON/REST（/agents/<id>/rest），会话落 rig-sqlite、卡片落 cards_db（可经对外 HTTP 的 /cards 增删改查）；独占模型密钥
  irish/   人机对话：brush 交互 shell，普通命令本地执行，AI 聊天走 A2A 调 infer
  khala/   图推理框架：SQLite 三库（图/经验/方法）、秘密图 id、读/写/节点三套 MCP 端点，节点经 A2A 交 infer
  skill/   技能库 MCP 服务端：聚合常见 skills 目录，底层 SQLite 索引；读/写/dangerous 三端点按配置绑定
  boxes/   薄沙箱连接器库：按 command（bash/ssh/podman exec 等）映射 shell 与 fs 工具，不管理容器
  e2e/     跨服务端到端测试：起真实 UDS/TCP 服务，推理模型用 rig 脚本化 mock
iris-app/  桌面端（React 前端；旧 GPUI 实现已删除，重构方向见 docs/prd/iris-app.md）
```

- 各服务都依赖 `core`（公用配置解析、安全文件、MCP 客户端与模型构造）；提供本机 MCP
  服务的 `skill`、`boxes`、`khala` 与 `irish` 本机 shell 都直接基于 `rmcp` 的
  Streamable HTTP 服务端。`irish` 与 `khala` 互不依赖。
- `irish` 是交互 shell，AI 聊天经 A2A 调 `infer`，不持有模型密钥；节点推理也由
  `khala` 经 A2A 交给 `infer`。
  （其他服务与协议的完整说明见下文与 `docs/design/architecture.md`。）`infer` 是纯推理服务：全局 `IRIS_INFER__DEFAULT_MCP` 与每张
  卡片自带的 `mcp` 在建卡时加载（卡片 `mcp` 连接失败使建卡失败、`/cards` 返回 400），
  工具也由调用者在 A2A 请求 metadata 的 `iris.mcp`（`McpConfig` JSON 数组）里按
  请求追加 HTTP MCP 服务（例如 `{"name":"boxes","url":"http://127.0.0.1:<port>/boxes/tenants/default/mcp","authorization":"Bearer <token>"}`）；
  `infer` 不设 MCP 白名单或形状限制，但只接受 HTTP MCP，不接受 stdio 子进程。
  `infer` 默认只监听本机 UDS、免鉴权；`IRIS_INFER__HTTP__LISTEN` 非空时另开对外 HTTP
  入口（默认关闭，除 `/healthz` 外要 Bearer token），卡片存在 SQLite 的 `cards_db` 里，
  可经 HTTP `/cards` 运行时增删改查（`IRIS_INFER__AGENTS` 只是种子）。本机 UDS 按连接方
  uid 分主体、对外入口按 token 摘要分主体，不同主体各有会话空间；能连上 infer 任一入口
  就等于能以 `iris-infer` 身份出网并带任意请求头，套接字权限与 token 是唯一边界。
  本机服务 `skill`/`khala`/`irish` 在各自 UDS 上提供 Streamable HTTP MCP；`boxes` 薄连接器由桌面宿主内嵌挂在回环 HTTP `/boxes` 下（Bearer 鉴权），也可通过 HTTP 管理路由接入。
- 不设步数、回合数、深度、上下文窗口、token 预算、单任务超时之类硬上限，只做取消
  （`CancelTask`）。
- 操作系统发行形态 `irisOS` **暂缓实现，只保留 PRD 文档**：见
  [`docs/prd/irisos.md`](docs/prd/irisos.md)。原镜像构建、provisioning、systemd 单元、
  配置渲染器与验证机脚本已移除，未来优先做好 `iris-app` 后再重新立项实现。

## 配置

各 Rust 进程只从**环境变量**读自己的配置，不读配置文件、没有 `--config`。环境变量
契约见 [`docs/design/config.md`](docs/design/config.md)（其中涉及 irisOS `irisos.toml`
渲染器的段落属于暂缓实现的归档方案，以 `docs/prd/irisos.md` 为准）。

| 进程 | 变量前缀 | 例 |
| --- | --- | --- |
| `infer` | `IRIS_INFER__` | `IRIS_INFER__SOCKET`、`IRIS_INFER__CARDS_DB`、`IRIS_INFER__HTTP__LISTEN`、`IRIS_INFER__PROVIDER__MODEL` |
| `khala` | `IRIS_KHALA__` | `IRIS_KHALA__SOCKET`、`IRIS_KHALA__A2A__SOCKET`、`IRIS_KHALA__WRITE_TOKEN_FILE` |
| `irish` | `IRIS_IRISH__` | `IRIS_IRISH__A2A__SOCKET` |
| `skill` | `IRIS_SKILL__` | `IRIS_SKILL__SOCKET`、`IRIS_SKILL__ROOTS` |
| `boxes`（连接器库） | `IRIS_BOXES__` | `IRIS_BOXES__SANDBOXES`、`IRIS_BOXES__LOCAL_ROOT`、`IRIS_BOXES__PERSISTENT_SHELL` |

- 各进程命令行统一走 `IRIS_*` 环境变量。
- Windows 侧可选的回环 TCP 入口：khala 的 `IRIS_KHALA__HTTP__LISTEN` /
  `IRIS_KHALA__HTTP__WRITE_LISTEN` / `IRIS_KHALA__HTTP__READ_TOKEN_FILE`（写端点复用
  `IRIS_KHALA__WRITE_TOKEN_FILE`）；开了监听必须有对应凭据文件，详见 [`docs/design/config.md`](docs/design/config.md)。
  `boxes` 不再单独起守护进程，由桌面宿主挂载 `/boxes` 回环路由（`HttpToken` 内存凭据保护）。

- 层级用双下划线连接；列表/映射用一个环境变量装 JSON 文本。
- 密钥不是配置：环境变量里只放 `api_key_env` / `api_key_file` 之类变量名或凭证名；
  `infer.default_mcp` 里的 `authorization` / `headers` 由渲染器直接拒绝。
- `core` 不再有共享的大配置结构；各 crate 自己定义自己的配置。

## 构建与测试

```sh
nix develop
# 需要从网上下载 crates 时才指定代理（环境里已有 http_proxy 时自动沿用）：
# NIX_ENV_PROXY=http://127.0.0.1:7890 nix develop
cargo build --locked
cargo test --locked
```

- 跨服务端到端测试：`cargo test -p e2e`（场景见 [`crates/e2e/README.md`](crates/e2e/README.md)，也可单独跑 `cargo test -p e2e --test skill_mcp` 等）。
- 一键门禁：`bash scripts/verify.sh`（三步：`cargo test --workspace --locked`、clippy、fmt；`VERIFY_SKIP_CARGO=1` 只跑离线脚本语法检查）。
- `nix flake check` 复用离线步骤（`VERIFY_SKIP_CARGO=1 bash scripts/verify.sh` 加逐文件 `rustfmt --check`），不需要网络。

cargo run 示例：

```sh
cargo run -p infer --bin infer -- serve
cargo run -p khala --bin khala -- serve
cargo run -p irish --bin irish
cargo run -p skill --bin skill -- serve
```

构建必须进 nix devShell（容器里没有 `cc`）。一键验证脚本与静态检查入口见上（`scripts/verify.sh`、`nix flake check`）。

## 文档

- [`docs/prd/iris-app.md`](docs/prd/iris-app.md)：桌面端 `app` PRD（Tauri 单应用、单会话极简界面、拼接账本与审批、上下文归档、配置与存储边界）。
- 组件契约 PRD：[`docs/prd/components.md`](docs/prd/components.md)（总纲）、[`infer.md`](docs/prd/infer.md)、[`khala.md`](docs/prd/khala.md)、[`skill.md`](docs/prd/skill.md)、[`boxes.md`](docs/prd/boxes.md)。
- [`docs/guide/infer.md`](docs/guide/infer.md)：infer 用户指南（路由与两个绑定、卡片 CRUD 与 `mcp`、会话与任务隔离、工具合并、boxes 注入、客户端接入、已知边界）。
- [`docs/guide/khala.md`](docs/guide/khala.md)：khala 用户指南（配置、MCP 端点与工具、节点 A2A、存储恢复、示例）。
- [`docs/guide/irish.md`](docs/guide/irish.md)：irish 用户指南（命令行参数、输入路由、AI 对话行为、`::` 本机 shell MCP、配置与登录 shell 集成）。
- [`docs/prd/irisos.md`](docs/prd/irisos.md)：irisOS 产品需求文档（**暂缓实现，仅 PRD**；含未来重新立项时的架构设想与 milestone 设想）。
- [`docs/design/architecture.md`](docs/design/architecture.md)：架构总览（组件与依赖方向、进程与权限拓扑、入口与路由、对话时序、卡片生命周期、provisioning、安全边界）。
- [`docs/design/threat-model.md`](docs/design/threat-model.md)：威胁模型（资产、主体与信任边界、已接受风险与残余风险、验证方式）。
- [`docs/plan/final-state.md`](docs/plan/final-state.md)：终态目标（不拆简化版 v1）、已
有与还差的能力、直接构建它需要的东西与验收方式。
- [`docs/plan/khala.md`](docs/plan/khala.md)：多图守护进程与 MCP 接口计划（早期草案，文首有现状说明）。
- [`docs/audit/current-version.md`](docs/audit/current-version.md)：当前版本审计（基线 35dd6ec）、两批修复记录与本机 qemu VM 冒烟结果。
- [`docs/design/khala-concepts.md`](docs/design/khala-concepts.md)：从同名 khala 项目合并的概念（共享经验库）。
- [`docs/design/config.md`](docs/design/config.md)：配置契约（环境变量命名、各进程的变量表、systemd 写法）。
- [`crates/skill/README.md`](crates/skill/README.md)、[`crates/boxes/README.md`](crates/boxes/README.md)：两个 MCP 服务的配置与接口。
- [`crates/e2e/README.md`](crates/e2e/README.md)：跨服务端到端测试的场景与共享夹具。

## 服务套接字与跨 UID 接入

`skill`、`khala`（及旧 `irish` 对接）的默认套接字路径仍在 `~/.agents/`（`boxes` 连接器已内嵌宿主，不再监听 UDS）；缺省套接字权限为
`0660`（同组可读写）。要让以不同 UID 运行的系统服务（如 `iris-infer`）连接，把
套接字放到共享目录即可（历史 irisOS 设想曾用 `/run/iris/sockets` 与共享组，当前 irisOS 暂缓实现、仅留 PRD，见
[`docs/prd/irisos.md`](docs/prd/irisos.md)）：

- `skill`：`IRIS_SKILL__SOCKET_DIR=/run/iris/sockets`（文件名仍取 `SOCKET` 的文件名）。
- `khala`：控制端点由 `IRIS_KHALA__SOCKET` 指定，写端点是它加 `.write`；跨 UID 配
  `IRIS_KHALA__SOCKET_DIR=/run/iris/sockets`。节点作用域套接字：
  `IRIS_KHALA__NODE_SOCKET_DIR=/run/iris/sockets/khala-nodes`。

套接字权限固定 `0660`，属组继承共享目录的 setgid 组；没有 mode/group 配置项。
共享目录应由管理员或 systemd `tmpfiles.d` 预先创建为合适的组与权限。

## 写凭据、图 id 与读即写边界

khala 的秘密图 id 由 `create_graph` 随机生成、不可枚举。写端点套接字权限与读端点
相同（`0660`），但配置 `IRIS_KHALA__WRITE_TOKEN_FILE` 后要求 `Authorization: Bearer
<写凭据>`（凭据只从 0600/0400 普通文件读，不进环境变量值、日志或镜像）；此时读端点
与它列出的图 id 都不能写图，只读端点永远没有写工具。

**没配置写凭据时**为了向前兼容，写端点保持不鉴权并在启动时打印警告，此时能访问读
端点（列出图 id）就等于能写图；生产部署应配置写凭据。不要把图 id 写进可读库（方法
`source_runs` 与回放记录已遮蔽图 id，经验文本没有自动屏蔽），详见
[`docs/guide/khala.md`](docs/guide/khala.md)。
