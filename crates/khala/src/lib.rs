//! khala：the-iris 的图推理框架。
//!
//! 图是一组带角色的节点与依赖边；节点推理经 A2A 交给 infer，结果写回图。
//! 对外通过 MCP 提供可查询推理图库：读端点（查询）、写端点（图编辑/运行控制/
//! 经验与方法写入）与每尝试的节点作用域端点。存储为三个独立 SQLite 库
//! （图谱/经验/方法），图 id 不可枚举且凭图 id 即能编辑。
//!
//! 公共基础（取消语义、配置加载）来自 `core`。
//!
//! # 两种运行方式
//!
//! - **子进程**：`khala serve` 监听 UDS 读/写端点（Unix；可选对外回环 TCP），
//!   非 Unix（Windows）没有 UDS，只开回环 TCP 读/写端点并各自要求 Bearer 凭据。
//!   见 `crates/khala/src/main.rs`。
//! - **嵌入模式**：宿主进程（`iris-app` 单进程）在自己的 Tokio 运行时里调用
//!   `daemon::serve_embedded`，读/写 MCP 只用宿主申请的回环 TCP 监听与内存 Bearer
//!   凭据，不绑 UDS 读/写套接字；节点作用域端点仍按 `node_socket_dir` 走 UDS
//!   （非 Unix 走回环 TCP + 一次尝试专用的 Bearer 凭据），那是进程内部通路。

pub mod config;
pub mod daemon;
pub mod graph;
pub mod store;
mod util;
