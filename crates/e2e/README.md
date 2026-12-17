# e2e：跟服务端到端集成测试

验证多个服务串起来时的真实行为（不是各 crate 自己的单元测试）：每个场景都起真实的本机
服务（Unix 域套接字上的 Streamable HTTP MCP / A2A JSON-RPC，或 TCP 上的对外 HTTP
入口），推理模型用 rig 自带的 `MockCompletionModel` 按脚本发工具调用。

## 跑全部场景

```sh
cargo test -p e2e
```

集成测试每个场景一个文件，可单独跑：

```sh
cargo test -p e2e --test skill_mcp
cargo test -p e2e --test khala_mcp
cargo test -p e2e --test http_cards
cargo test -p e2e --test irish_shell
```

测试之间互不干扰：每个测试自己的临时目录（`/tmp/iris-e2e-<pid>-<序号>-<标签>`，
`TempDir` 的 `Drop` 递归删除）、自己的随机端口与随机套接字；服务任务用
`AbortOnDrop` 在 `Drop` 时关掉。模型不连真 provider、不读环境变量。

## 场景

| 文件 | 串起来的服务 | 验什么 |
| --- | --- | --- |
| `tests/skill_mcp.rs` | infer（进程内）+ 真实 skill 读端点（UDS） | 请求 metadata 的 `iris.mcp` 指向 skill 套接字；模型提议 `skills_list`，工具真的经 UDS MCP 被调用，第二轮模型请求里能读到带真实技能名的工具结果，任务 `Completed` |
| `tests/khala_mcp.rs` | infer（进程内）+ 真实 khala 读端点（UDS） | 先建一张图，再经 `iris.mcp` 调 `list_graphs`，第二轮模型请求的工具结果带 khala 库里的真实图 id |
| `tests/http_cards.rs` | 对外 HTTP 入口（真实 TCP）+ 卡片 CRUD + 鉴权 | `/healthz` 不鉴权；无/错 token 401；`POST/GET/PUT/DELETE /cards` 状态码 201/200/204/404/409；新建的卡片立即能跑 A2A；两个不同 `ExternalAuth` 入口的主体各自会话隔离 |
| `tests/irish_shell.rs` | infer（进程内）+ 真实 irish 本机 shell MCP（UDS） | 用 irish 公开 API（`shell::build` + `HostMcp::start`）起本机 MCP；经 `iris.mcp` 调 `shell` 工具执行命令，输出回到模型；drop 时套接字与专用目录被清理 |

## 共享夹具

`src/lib.rs`：`TempDir`、`AbortOnDrop`、`mock_model`（同时留下能读 `requests()`
的原句柄）、`tool_results`（从 `CompletionRequest` 里读工具结果）、`open_registry`、
`RunningInfer`（本机 UDS 入口）、`ask_over_uds`（走 `core::a2a`）、`serve_tcp`、
`wait_saved`。

## 公开 API 边界

- infer 的 UDS 主体中间件（`SO_PEERCRED` uid）是 `server` 内部实现，且
  `InferServer` 只能由 `build(config)` 构造（模型工厂固定读环境变量里的真实
  provider）。所以“本机 UDS 上不同 uid 主体隔离”没法用 mock 模型端到端验证；
  主体隔离在对外 HTTP 入口用两个 `ExternalAuth` 验（`tests/http_cards.rs`）。
  若要补本机 UID 隔离的端到端测试，最小需要把 `uds_principal` 中间件（或一个
  接受 `ModelFactory` 的 `InferServer` 构造器）暴露出来。
- 其余场景都只用各 crate 已有的公开 API（`infer::{Registry, RegistryOptions,
  agents_router, external_router, ExternalAuth}`、`skill::daemon::{serve_unix,
  SkillHandler}`、`khala::daemon::{App::from_config, Handler, Surface, serve_mcp}`、
  `irish::{shell::build, host_mcp::HostMcp::start}`），没有为测试改其它 crate。

## 不设上限

本 crate 不引入任何推理类硬上限（步数/回合/深度/上下文窗口/token 预算/单任务
超时）；`wait_saved` 的等待只用于同步落库断言，不是产品行为。
