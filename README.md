# the-iris

the-iris 项目的 Rust 工作区：以上下文为中心的 agent 基础件，分成三个 crate。

## 工作区结构

```text
crates/
  core/   公用抽象：Context、Inference、TextStore、工具与 MCP 客户端、共享配置与模型构造
  irish/       人机对话：终端界面、提示词、基础 agent loop（后续兼容 skill、AGENTS.md 生态）
  khala/       图推理框架：多图调度与 MCP 服务端（khala serve / khala mcp）
```

- `irish` 与 `khala` 互不依赖，只共同依赖 `core`。
- `irish` 不做 `khala` 的启动流程；用户在 irish 配置里写 `[[mcp.servers]]`，以 stdio 调用 `khala mcp` 接入图推理能力。
- 操作系统/裸金属层面的集成留给 the-iris OS 项目。

## 构建与测试

```sh
nix develop
cargo build
cargo test

cargo run -p khala --bin khala -- serve
cargo run -p irish --bin irish
```

## 文档

- [`docs/guide/khala.md`](docs/guide/khala.md)：khala 用户指南（配置、MCP 接口、节点智能体、存储恢复、示例）。
- [`docs/plan/khala.md`](docs/plan/khala.md)：多图守护进程与 MCP 接口计划。
- [`docs/design/khala-concepts.md`](docs/design/khala-concepts.md)：从同名 khala 项目合并的概念（共享经验库）。
- [`docs/examples/khala.toml`](docs/examples/khala.toml)：示例配置。

## 服务套接字与跨 UID 接入

`boxes`、`skill`、`khala` 的默认套接字路径仍可在 `~/.agents/`；缺省套接字权限为
`0660`（同组可读写），不再硬编码 `0600`。要让以不同 UID 运行的系统服务（如
`iris-infer`）连接，请把套接字放到共享目录并配上共享组：

- `boxes`（`boxes.toml`）：`socket_mode = "0660"`、`socket_dir = "/run/iris/boxes"`、
  `socket_group = "iris"`；文件名仍取 `socket_path` 的文件名。
- `skill`（`skill.toml`）：`socket_mode = "0660"`、`socket_dir = "/run/iris/skill"`、
  `socket_group = "iris"`；文件名仍取 `socket` 的文件名。
- `khala`（`config.toml`）：控制端点路径沿用 core 的 `[daemon].socket_path`，在
  `[khala]` 配 `socket_mode = "0660"`、`socket_group = "iris"`，可选
  `socket_dir = "/run/iris/khala"`（非空时只替换目录、保留原文件名）。节点作用域
  套接字：`node_socket_dir = "/run/iris/khala/node-sockets"`、
  `node_socket_mode = "0660"`、`node_socket_group = "iris"`；跨 UID 需要目录可穿过时
  把 `node_socket_dir_mode` 设为 `"0750"`（默认 `0700`）。

`/run/iris/<服务>/` 目录应由管理员或 systemd `tmpfiles.d` 预先创建为合适的组与权限；
服务启动时会按配置设置套接字（及节点套接字）的权限与组。

## 图 id 是写凭据（读即写）

khala 的秘密图 id 是「持有即能写」的凭据，而读端点（`list_graphs`、`get_graph` 等）
仍会列出图 id：**能访问读端点就等于能写图**。分享读端点或图 id 时按读写同一凭据
处理（详见 [`docs/guide/khala.md`](docs/guide/khala.md)）。
