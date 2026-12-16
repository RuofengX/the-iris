//! the-iris 技能库：多根目录聚合 + 零拷贝读取 + SQLite 元数据索引 + MCP 服务端。
//!
//! - [`config`]：`IRIS_SKILL__*` 环境变量配置与默认根。
//! - [`frontmatter`]：`SKILL.md` 的宽松解析、校验与写回。
//! - [`scanner`]：多根扫描、symlink、隐藏目录、嵌套与去重。
//! - [`index`]：SQLite 索引（不存 `SKILL.md` 正文）。
//! - [`library`]：异步运行时：刷新、读取、写入。
//! - [`tools`]：兼容性工具面。
//! - [`daemon`]：`serve`（Unix 套接字）与 `mcp`（stdio 代理）以及 SEP-2640 handler。

pub mod config;
pub mod daemon;
pub mod frontmatter;
pub mod index;
pub mod library;
pub mod model;
mod safe_fs;
pub mod scanner;
pub mod tools;
pub mod uri;

pub use config::{Config, ConfigError, Root};
pub use library::Library;
pub use model::ToolError;
