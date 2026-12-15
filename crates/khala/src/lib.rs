//! khala：the-iris 的图推理框架。
//!
//! 图是一组带角色的节点与依赖边；节点智能体在独立上下文里推理，结果写回图。
//! 对外通过 MCP 提供 `graphs` 与 `graph` 两个工具：`khala serve` 是守护进程，
//! `khala mcp` 是 stdio 到 Unix 套接字的薄代理。
//!
//! 公共抽象（上下文、推理、存储、工具、配置与模型构造）来自 `iris-core`。

pub mod daemon;
pub mod graph;
