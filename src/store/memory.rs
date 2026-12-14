//! 内存存储：一段 `String` 加一个读写位置。

use std::future::Future;
use std::io;

use super::TextStore;

/// 内存存储：文本与位置都放在内存里。
///
/// 长度与截断都用字节口径，和 `String` 一致。截断落在字符中间时向下取到
/// 最近的字符边界，不会切坏文本。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryStore {
    text: String,
    pos: usize,
}

impl MemoryStore {
    /// 空存储，位置在起点。
    pub fn new() -> Self {
        Self::default()
    }

    /// 用现成文本建存储，位置停在末尾。
    pub fn from_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let pos = text.len();
        Self { text, pos }
    }

    /// 全部文本。
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// 当前读写位置，单位是字节。
    pub fn position(&self) -> usize {
        self.pos
    }

    /// 把位置移到 `pos`。越界就夹到末尾，位置落在字符中间就向下取整。
    pub fn seek(&mut self, pos: usize) {
        let pos = pos.min(self.text.len());
        self.pos = self.text.floor_char_boundary(pos);
    }

    /// 从当前位置到末尾的文本。
    pub fn remaining(&self) -> &str {
        &self.text[self.pos..]
    }

    /// 把整段文本换掉，位置移到末尾。
    pub fn replace_with(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.pos = self.text.len();
    }
}

impl TextStore for MemoryStore {
    fn as_str(&self) -> &str {
        MemoryStore::as_str(self)
    }

    fn len(&self) -> usize {
        self.text.len()
    }

    fn push_str(&mut self, chunk: &str) -> impl Future<Output = ()> + Send {
        self.text.push_str(chunk);
        self.pos = self.text.len();
        async {}
    }

    fn truncate(&mut self, len: usize) -> impl Future<Output = ()> + Send {
        let len = self.text.floor_char_boundary(len.min(self.text.len()));
        self.text.truncate(len);
        self.pos = self.pos.min(len);
        async {}
    }

    async fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn 追加与位置() {
        let mut store = MemoryStore::new();
        assert_eq!(store.position(), 0);

        store.push_str("第一行\n").await;
        store.push_str("第二行\n").await;
        assert_eq!(store.as_str(), "第一行\n第二行\n");
        assert_eq!(TextStore::len(&store), 20);
        assert_eq!(store.position(), 20);

        store.seek(10);
        assert_eq!(store.remaining(), "第二行\n");

        store.seek(11);
        assert_eq!(store.position(), 10, "落在字符中间时向下取整");

        store.seek(99);
        assert_eq!(store.position(), 20);
        assert!(store.remaining().is_empty());
    }

    #[tokio::test]
    async fn 截断与清空() {
        let mut store = MemoryStore::from_text("第一行\n第二行\n");
        store.truncate(10).await;
        assert_eq!(TextStore::as_str(&store), "第一行\n");

        store.truncate(11).await;
        assert_eq!(TextStore::as_str(&store), "第一行\n", "字符中间向下取整");

        store.clear().await;
        assert!(store.is_empty());
        assert_eq!(store.position(), 0);
    }

    #[tokio::test]
    async fn 换掉整段文本() {
        let mut store = MemoryStore::new();
        store.replace_with("甲乙丙");
        assert_eq!(TextStore::as_str(&store), "甲乙丙");
        assert_eq!(store.position(), 9);
        store.flush().await.unwrap();
    }
}
