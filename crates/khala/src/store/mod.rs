//! SQLite 存储层。
//!
//! khala 有三类对象，按模块分开存放在各自的 SQLite 库文件里，不混库混表：
//!
//! - `graphs.db`：运行图（[`graph::GraphStore`]）；
//! - `experiences.db`：结构化经验（[`experience::ExperienceStore`]）；
//! - `methods.db`：可复用的方法图（[`method::MethodStore`]）。
//!
//! 数据库是唯一真源，不再是「TOML 权威 + 派生索引」。三个库各自打开自己的
//! `tokio_rusqlite::Connection`，连接可克隆，内部由各自的线程串行执行。

use std::path::Path;

use thiserror::Error;

pub mod experience;
pub mod graph;
pub mod method;

pub use experience::{
    Experience, ExperienceInput, ExperienceLink, ExperienceQuery, ExperienceStore, Scope,
    Verification,
};
pub use graph::GraphStore;
pub use method::{
    Method, MethodEdge, MethodInput, MethodNode, MethodQuery, MethodStatus, MethodStore,
};

/// 存储层错误。
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite 操作失败：{0}")]
    Sql(#[from] tokio_rusqlite::Error),
    #[error("读写数据库目录失败：{0}")]
    Io(#[from] std::io::Error),
    #[error("数据不合法：{0}")]
    Data(String),
    #[error("不存在：{0}")]
    NotFound(String),
}

/// 公共存储错误导出。
pub use StoreError as Error;

/// 三类模块库的集合。
#[derive(Clone)]
pub struct Stores {
    /// 运行图库。
    pub graphs: GraphStore,
    /// 经验库。
    pub experiences: ExperienceStore,
    /// 方法图库。
    pub methods: MethodStore,
}

impl Stores {
    /// 打开或创建 `dir` 下的三个独立数据库。
    pub async fn open(dir: &Path) -> Result<Self, StoreError> {
        tokio::fs::create_dir_all(dir).await?;
        Ok(Self {
            graphs: GraphStore::open(dir.join("graphs.db")).await?,
            experiences: ExperienceStore::open(dir.join("experiences.db")).await?,
            methods: MethodStore::open(dir.join("methods.db")).await?,
        })
    }
}
