# the-iris

the-iris 项目的 Rust 工作区：以上下文为中心的 agent 基础件，分成三个 crate。

## 工作区结构

```text
crates/
  iris-core/   公用抽象：Context、Inference、TextStore、工具与 MCP 客户端、共享配置与模型构造
  irish/       人机对话：终端界面、提示词、基础 agent loop（后续兼容 skill、AGENTS.md 生态）
  khala/       图推理框架：多图调度与 MCP 服务端（khala serve / khala mcp）
```

- `irish` 与 `khala` 互不依赖，只共同依赖 `iris-core`。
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
