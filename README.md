# the-iris

the-iris 项目的 Rust 工作区：以上下文为中心的 agent 基础件，分成七个 crate（六个服务/库 crate 加一个端到端测试 crate）。
另有一个面向 Windows 10+ 的桌面智能体 `iris-app/`（GPUI Kit 1.0，集成 infer / boxes / khala），是独立的 Cargo 工作区，不进入 root 工作区构建。

## 工作区结构

```text
crates/
  core/    公用抽象：Context、Inference、TextStore、工具与 MCP 客户端、A2A 卡片工具、模型构造
  infer/   A2A 推理服务：单进程多智能体，每张卡片同时提供 JSON-RPC（/agents/<id>/jsonrpc）与官方 HTTP+JSON/REST（/agents/<id>/rest），会话落 rig-sqlite、卡片落 cards_db（可经对外 HTTP 的 /cards 增删改查）；独占模型密钥
  irish/   人机对话：brush 交互 shell，普通命令本地执行，AI 聊天走 A2A 调 infer
  khala/   图推理框架：SQLite 三库（图/经验/方法）、秘密图 id、读/写/节点三套 MCP 端点，节点经 A2A 交 infer
  skill/   技能库 MCP 服务端：聚合常见 skills 目录，底层 SQLite 索引；读/写/dangerous 三端点按配置绑定
  boxes/   rootless Podman 沙盒 MCP 服务（原 toolbox）
  e2e/     跨服务端到端测试：起真实 UDS/TCP 服务，推理模型用 rig 脚本化 mock
iris-app/  Windows 10+ 桌面智能体（独立 Cargo 工作区，lib iris_app + bin iris-app）：GPUI Kit 1.0 界面，对话/智能体/图谱/沙盒/设置；
          infer/boxes/khala 走本机原生进程由应用拉起，boxes 引擎用套接字或命令行接线；见 iris-app/README.md
```

- 各服务都依赖 `core`（公用配置解析、安全文件、MCP 客户端与模型构造）；提供本机 MCP
  服务的 `skill`、`boxes`、`khala` 与 `irish` 本机 shell 都直接基于 `rmcp` 的
  Streamable HTTP 服务端。`irish` 与 `khala` 互不依赖。
- `irish` 是交互 shell，AI 聊天经 A2A 调 `infer`，不持有模型密钥；节点推理也由
  `khala` 经 A2A 交给 `infer`。
  （其他服务与协议的完整说明见下文与 `docs/design/architecture.md`。）`infer` 是纯推理服务：全局 `IRIS_INFER__DEFAULT_MCP` 与每张
  卡片自带的 `mcp` 在建卡时加载（卡片 `mcp` 连接失败使建卡失败、`/cards` 返回 400），
  工具也由调用者在 A2A 请求 metadata 的 `iris.mcp`（`McpConfig` JSON 数组）里按
  请求追加 HTTP MCP 服务（例如 `{"name":"boxes","url":"http://localhost/tenants/iris/mcp","socket":"/run/iris/sockets/boxes.sock"}`）；
  `infer` 不设 MCP 白名单或形状限制，但只接受 HTTP MCP，不接受 stdio 子进程。
  `infer` 默认只监听本机 UDS、免鉴权；`IRIS_INFER__HTTP__LISTEN` 非空时另开对外 HTTP
  入口（默认关闭，除 `/healthz` 外要 Bearer token），卡片存在 SQLite 的 `cards_db` 里，
  可经 HTTP `/cards` 运行时增删改查（`IRIS_INFER__AGENTS` 只是种子）。本机 UDS 按连接方
  uid 分主体、对外入口按 token 摘要分主体，不同主体各有会话空间；能连上 infer 任一入口
  就等于能以 `iris-infer` 身份出网并带任意请求头，套接字权限与 token 是唯一边界。
  各本机服务（boxes、skill、khala、irish 本机 shell）都在自己的 UDS 上提供 Streamable HTTP MCP。
- 不设步数、回合数、深度、上下文窗口、token 预算、单任务超时之类硬上限，只做取消
  （`CancelTask`）。
- 操作系统层集成在 `irisos/`：bootc 镜像定义（`Containerfile`，`BASE_IMAGE` 固定
  digest）、四个 systemd 单元（`iris-infer` 系统服务加 `iris-boxes`/`iris-skill`/
  `iris-khala` 用户单元）、首次启动的 `provision.sh`、把 `irisos.toml` 渲染成 drop-in
  与 irish profile 脚本的 `render-config.py`，以及渲染器、部署文件与验证机脚本的静态测试
  （`python3 -m unittest discover -s irisos/tests`）；端到端验证机在 `irisos/vm-verify/`（Fedora Cloud + cloud-init）与 `irisos/bootc-verify/`（真 bootc 镜像 + bootc-image-builder + 纯 qemu）。部署说明见
  [`irisos/README.md`](irisos/README.md) 与 [`docs/guide/irisos.md`](docs/guide/irisos.md)。

## 配置

每个 crate 是一个独立进程，各自只从**环境变量**读配置，不读配置文件、不读内核命令行、
没有 `--config`。irisOS 部署时，所有服务配置的唯一来源是仓库根的 `irisos.toml`
（字段全集见 `irisos.example.toml`）；`irisos/render-config.py` 在 provisioning 时把它
渲染成各服务的 systemd drop-in（`/etc/systemd/.../10-config.conf`）与 irish 的
`/etc/profile.d/60-iris-irish.sh`。完整契约与变量表见 [`docs/design/config.md`](docs/design/config.md)。

| 进程 | 变量前缀 | 例 |
| --- | --- | --- |
| `infer` | `IRIS_INFER__` | `IRIS_INFER__SOCKET`、`IRIS_INFER__CARDS_DB`、`IRIS_INFER__HTTP__LISTEN`、`IRIS_INFER__PROVIDER__MODEL` |
| `khala` | `IRIS_KHALA__` | `IRIS_KHALA__SOCKET`、`IRIS_KHALA__A2A__SOCKET`、`IRIS_KHALA__WRITE_TOKEN_FILE` |
| `irish` | `IRIS_IRISH__` | `IRIS_IRISH__A2A__SOCKET` |
| `skill` | `IRIS_SKILL__` | `IRIS_SKILL__SOCKET`、`IRIS_SKILL__ROOTS` |
| `boxes` | `IRIS_BOXES__` | `IRIS_BOXES__SOCKET_PATH`、`IRIS_BOXES__TENANTS` |

- Windows 桌面端 `iris-app` 的设置存在 `settings.json`（不含密钥），不是 `IRIS_*` 环境变量；
  它拉起的本机 infer/boxes/khala 仍用同一套 `IRIS_*` 变量（由 `iris-app/src/backend.rs` 组装后
  传进子进程；boxes 引擎接线走 `IRIS_BOXES__ENGINE_ENDPOINT` 或 `IRIS_BOXES__ENGINE_CLI`）。
- Windows 侧可选的回环 TCP 入口：khala 的 `IRIS_KHALA__HTTP__LISTEN` /
  `IRIS_KHALA__HTTP__WRITE_LISTEN` / `IRIS_KHALA__HTTP__READ_TOKEN_FILE`（写端点复用
  `IRIS_KHALA__WRITE_TOKEN_FILE`），boxes 的 `IRIS_BOXES__HTTP__LISTEN` /
  `IRIS_BOXES__HTTP__TENANT` / `IRIS_BOXES__HTTP__TOKEN_FILE`；开了监听必须有对应
  凭据文件，详见 [`docs/design/config.md`](docs/design/config.md)。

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

# irisOS 的配置渲染器、部署文件与验证机脚本静态测试（不需要 VM；当前 48 项）
python3 -m unittest discover -s irisos/tests -v
# iris-app 的 WSL 后端脚本与部署文件测试（不需要 Windows/WSL/podman；当前 6 项）
python3 -m unittest discover -s iris-app/tests -v
# iris-app 的库/界面单测（18 + 1 项；需要 Rust 1.100+ 的独立环境，见 iris-app/README.md）
cargo test --manifest-path iris-app/Cargo.toml
```

- `irisos/tests` 当前 48 项：`test_render_config.py` 26 项 + `test_deploy_files.py` 8 项 + `test_vm_verify.py` 10 项 + `test_bootc_verify.py` 4 项。
- 跨服务端到端测试：`cargo test -p e2e`（场景见 [`crates/e2e/README.md`](crates/e2e/README.md)，也可单独跑 `cargo test -p e2e --test skill_mcp` 等）。
- 一键门禁：`bash scripts/verify.sh`（六步：`cargo test --workspace --locked`、clippy、fmt、irisos 单测、`bash -n irisos/provision.sh`、`render-config.py --check`；`VERIFY_SKIP_CARGO=1` 只跑离线部分）。
- `nix flake check` 复用同一份离线步骤（`scripts/verify.sh` 加 `rustfmt --check`），不需要网络。
- 纯 qemu 端到端验证机（云镜像路线）：`irisos/vm-verify/`（`stage.sh` → `serve.py` → `launch.sh`，步骤与环境变量见 [`irisos/vm-verify/README.md`](irisos/vm-verify/README.md)）。
- bootc 真机镜像验证（产物路线）：`irisos/bootc-verify/`（宿主 rootful podman 构建 `irisos:dev` → `bootc-image-builder` 转 qcow2 → 纯 qemu 起动 → SSH 驱动 `verify.sh`，步骤见 [`irisos/bootc-verify/README.md`](irisos/bootc-verify/README.md)）。

```sh
cargo run -p infer --bin infer -- serve
cargo run -p khala --bin khala -- serve
cargo run -p irish --bin irish
cargo run -p skill --bin skill -- serve
cargo run -p boxes --bin boxes -- serve
```

构建必须进 nix devShell（容器里没有 `cc`）。一键验证脚本与静态检查入口见上（`scripts/verify.sh`、`nix flake check`、`irisos/vm-verify`、`irisos/bootc-verify`）；配置检查可单独跑 `irisos/render-config.py --config irisos.example.toml --check`。

## 文档

- [`docs/guide/iris-app.md`](docs/guide/iris-app.md)：iris-app 用户指南（Windows 10+ 桌面智能体：设置、五个视图、boxes 引擎接线、WSL2 工具、排错）。
- [`iris-app/README.md`](iris-app/README.md)：iris-app 架构、目录、构建（Windows MSVC + 1.100，含三个原生后端）、安全边界与测试。
- [`docs/plan/iris-app.md`](docs/plan/iris-app.md)：iris-app 终态目标、已有与还差的能力、直接构建它需要的东西。
- [`.agents/skills/gpui-kit/SKILL.md`](.agents/skills/gpui-kit/SKILL.md) 与 [`.agents/skills/gpui-kit-design-guides/SKILL.md`](.agents/skills/gpui-kit-design-guides/SKILL.md)：GPUI Kit 官方技能（编码与设计指南）。
- [`docs/guide/infer.md`](docs/guide/infer.md)：infer 用户指南（路由与两个绑定、卡片 CRUD 与 `mcp`、会话与任务隔离、工具合并、boxes 注入、客户端接入、已知边界）。
- [`docs/guide/khala.md`](docs/guide/khala.md)：khala 用户指南（配置、MCP 端点与工具、节点 A2A、存储恢复、示例）。
- [`docs/guide/irish.md`](docs/guide/irish.md)：irish 用户指南（命令行参数、输入路由、AI 对话行为、`::` 本机 shell MCP、配置与登录 shell 集成）。
- [`docs/guide/irisos.md`](docs/guide/irisos.md)：irisOS 部署指南。
- [`docs/design/architecture.md`](docs/design/architecture.md)：架构总览（组件与依赖方向、进程与权限拓扑、入口与路由、对话时序、卡片生命周期、provisioning、安全边界）。
- [`docs/design/threat-model.md`](docs/design/threat-model.md)：威胁模型（资产、主体与信任边界、已接受风险与残余风险、验证方式）。
- [`docs/plan/final-state.md`](docs/plan/final-state.md)：终态目标（不拆简化版 v1）、已
有与还差的能力、直接构建它需要的东西与验收方式。
- [`docs/plan/irisos-todo.md`](docs/plan/irisos-todo.md)：irisOS 下一 TODO milestone（视觉效果提升、`::` 的 systemd 运维技能、A2A 自签 TLS、防火墙配置）。
- [`docs/plan/khala.md`](docs/plan/khala.md)：多图守护进程与 MCP 接口计划（早期草案，文首有现状说明）。
- [`docs/audit/current-version.md`](docs/audit/current-version.md)：当前版本审计（基线 35dd6ec）、两批修复记录与本机 qemu VM 冒烟结果。
- [`docs/design/khala-concepts.md`](docs/design/khala-concepts.md)：从同名 khala 项目合并的概念（共享经验库）。
- [`docs/design/config.md`](docs/design/config.md)：配置契约（环境变量命名、各进程的变量表、systemd 写法）。
- [`.agents/skills/irisos-build/SKILL.md`](.agents/skills/irisos-build/SKILL.md)：用 `irisos.toml` 构建 irisOS 镜像的 skill（配置渲染、二进制与镜像打包）。
- [`crates/skill/README.md`](crates/skill/README.md)、[`crates/boxes/README.md`](crates/boxes/README.md)：两个 MCP 服务的配置与接口。
- [`crates/e2e/README.md`](crates/e2e/README.md)：跨服务端到端测试的场景与共享夹具。

## 服务套接字与跨 UID 接入

`boxes`、`skill`、`khala` 的默认套接字路径仍在 `~/.agents/`；缺省套接字权限为
`0660`（同组可读写）。要让以不同 UID 运行的系统服务（如 `iris-infer`）连接，把
套接字放到共享目录即可（irisOS 部署用 `/run/iris/sockets` 与 `iris-services` 组，共享目录为 3775 setgid+sticky，只允许属主/root 删改别人的套接字，见
[`irisos/README.md`](irisos/README.md)）：

- `boxes`：`IRIS_BOXES__SOCKET_DIR=/run/iris/sockets`（文件名仍取 `SOCKET_PATH` 的文件名）。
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
