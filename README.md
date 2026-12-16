# the-iris

the-iris 项目的 Rust 工作区：以上下文为中心的 agent 基础件，分成六个 crate。

## 工作区结构

```text
crates/
  core/    公用抽象：Context、Inference、TextStore、工具与 MCP 客户端、A2A 卡片工具、共享配置与模型构造
  infer/   A2A 推理服务：单进程多智能体（/agents/<id>/jsonrpc），会话落 rig-sqlite；独占模型密钥
  irish/   人机对话：brush 交互 shell，普通命令本地执行，AI 聊天走 A2A 调 infer
  khala/   图推理框架：SQLite 三库（图/经验/方法）、秘密图 id、读/写/节点三套 MCP 端点，节点经 A2A 交 infer
  skill/   技能库 MCP 服务端：聚合常见 skills 目录，底层 SQLite 索引
  boxes/   rootless Podman 沙盒 MCP 服务（原 agentbox）
```

- `infer`、`irish`、`khala` 共同依赖 `core`；`skill` 与 `boxes` 独立，直接用 `rmcp`。
  `irish` 与 `khala` 互不依赖。
- `irish` 是交互 shell，AI 聊天经 A2A 调 `infer`，不持有模型密钥；节点推理也由
  `khala` 经 A2A 交给 `infer`。智能体可用的工具（`boxes`/`skill`/`khala` 的 MCP
  端点）由 `infer` 的 `[[infer.agents.mcp]]` 配置；`khala mcp`（可加 `--endpoint read`
  或 `--endpoint write`）是 khala 的 stdio 代理。
- 不设步数、回合数、深度、上下文窗口、token 预算、单任务超时之类硬上限，只做取消
  （`CancelTask`）。
- 操作系统/裸金属层面的集成留给 the-iris OS 项目（见 [`irisos/README.md`](irisos/README.md)）。

## 配置

各模块读自己的配置文件，不共用一份 `config.toml`；集成（把配置分发到各模块）
由 irisOS 负责：

| 模块 | 缺省文件（`--config` 可覆盖） | 段 |
| --- | --- | --- |
| `infer` | `~/.config/iris/infer.toml` | `[provider]`、`[providers.<name>]`、`[infer]` |
| `khala` | `~/.config/iris/khala.toml` | `[daemon]`、`[agent]`、`[khala]` |
| `irish` | `~/.config/iris/irish.toml` | `[a2a]` |
| `skill` | `~/.config/iris/skill.toml` | skill 自己的字段 |
| `boxes` | `~/.config/iris/boxes.toml` | boxes 自己的字段 |

- 优先级（低到高）：代码默认值 < `/etc/iris/<模块>.toml`（irisOS 分发）<
  用户配置（上表的缺省路径或 `--config`）< 内核 cmdline 的 `irisos.*`（仅 core 读）
  < `IRIS_*` 环境变量。
- 环境变量名就是配置路径的大写、层级用双下划线：`IRIS_INFER__LISTEN`、
  `IRIS_KHALA__A2A__CARD_URL`、`IRIS_A2A__SANDBOX__URL`。
- `infer` 与 `khala` 不生成默认文件（文件不存在就按默认值跑）；`skill`、`boxes`
  缺文件时首次运行生成默认配置。
- 示例：`docs/examples/` 下的 `infer.toml`、`khala.toml`、`irish.toml`；irisOS 的
  集成配置见 [`irisos/config/irisos.toml`](irisos/config/irisos.toml)。

## 构建与测试

```sh
nix develop
cargo build
cargo test

cargo run -p infer --bin infer -- serve
cargo run -p khala --bin khala -- serve
cargo run -p irish --bin irish
cargo run -p skill --bin skill -- serve
cargo run -p boxes --bin boxes -- serve
```

## 文档

- [`docs/guide/khala.md`](docs/guide/khala.md)：khala 用户指南（配置、MCP 端点与工具、节点 A2A、存储恢复、示例）。
- [`docs/guide/irisos.md`](docs/guide/irisos.md)：irisOS 部署指南。
- [`docs/plan/khala.md`](docs/plan/khala.md)：多图守护进程与 MCP 接口计划（早期草案，文首有现状说明）。
- [`docs/design/khala-concepts.md`](docs/design/khala-concepts.md)：从同名 khala 项目合并的概念（共享经验库）。
- [`docs/examples/`](docs/examples)：各模块的示例配置（`infer.toml`、`khala.toml`、`irish.toml`）。
- [`crates/skill/README.md`](crates/skill/README.md)、[`crates/boxes/README.md`](crates/boxes/README.md)：两个独立服务的配置与接口。

## 服务套接字与跨 UID 接入

`boxes`、`skill`、`khala` 的默认套接字路径仍在 `~/.agents/`；缺省套接字权限为
`0660`（同组可读写），不再硬编码 `0600`。要让以不同 UID 运行的系统服务（如
`iris-infer`）连接，请把套接字放到共享目录并配上共享组（irisOS 部署用
`/run/iris/sockets` 与 `iris-services` 组，见 [`irisos/README.md`](irisos/README.md)）：

- `boxes`（`boxes.toml`）：`socket_mode = "0660"`、`socket_dir = "/run/iris/sockets"`、
  `socket_group = "iris-services"`；文件名仍取 `socket_path` 的文件名。
- `skill`（`skill.toml`）：`socket_mode = "0660"`、`socket_dir = "/run/iris/sockets"`、
  `socket_group = "iris-services"`；文件名仍取 `socket` 的文件名。
- `khala`（`khala.toml`）：控制端点路径沿用 core 的 `[daemon].socket_path`，在
  `[khala]` 配 `socket_mode = "0660"`、`socket_group = "iris-services"`，可选
  `socket_dir = "/run/iris/sockets"`（非空时只替换目录、保留原文件名）；写端点是
  该路径加 `.write` 后缀。节点作用域套接字：
  `node_socket_dir = "/run/iris/sockets/khala-nodes"`、`node_socket_mode = "0660"`、
  `node_socket_group = "iris-services"`；跨 UID 需要目录可穿过时把
  `node_socket_dir_mode` 设为 `"0750"`（默认 `0700`）。

共享目录应由管理员或 systemd `tmpfiles.d` 预先创建为合适的组与权限；
服务启动时会按配置设置套接字（及节点套接字）的权限与组。

## 图 id 是写凭据（读即写）

khala 的秘密图 id 是「持有即能写」的凭据，而读端点（`list_graphs`、`get_graph` 等）
仍会列出图 id：**能访问读端点就等于能写图**。分享读端点或图 id 时按读写同一凭据
处理（详见 [`docs/guide/khala.md`](docs/guide/khala.md)）。
