//! 上下文的文本存储：内存与文件两种。
//!
//! 接口形状照着 `String`：读用 `as_str`，写用 `push_str`，另有 `truncate`、
//! `clear`、`len`。进出都是 `&str`，本层不碰字节与编码，边界与长度怎么算
//! 由底层实现决定。落盘也是底层的事。
//!
//! 两个现成实现：[`MemoryStore`] 放在内存里，[`FileStore`] 放在文件里。
//! 文件实现把写入合并成每 [`FILE_FLUSH_INTERVAL`] 一次落盘。

mod file;
mod memory;

pub use file::FileStore;
pub use memory::MemoryStore;

use std::future::Future;
use std::io;
use std::time::Duration;

/// 文件底层的落盘间隔。写完不等，最多攒这么久写一次。
pub const FILE_FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// 像 `String` 一样的文本存储。
pub trait TextStore: Send + Sync {
    /// 全部文本。
    fn as_str(&self) -> &str;

    /// 长度。单位由实现决定。
    fn len(&self) -> usize;

    /// 是否没有任何内容。
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 在末尾追加一段文本。
    fn push_str(&mut self, chunk: &str) -> impl Future<Output = ()> + Send;

    /// 截断到 `len`。越界或落在字符中间时怎么办，由实现决定。
    fn truncate(&mut self, len: usize) -> impl Future<Output = ()> + Send;

    /// 清空内容。
    fn clear(&mut self) -> impl Future<Output = ()> + Send {
        async move { self.truncate(0).await }
    }

    /// 立刻把缓冲写出去。内存实现是空操作。
    fn flush(&mut self) -> impl Future<Output = io::Result<()>> + Send;
}
