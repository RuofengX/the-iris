//! 对话上下文：一块流式文本存储上的消息记录表。
//!
//! 上下文保存整段对话的消息。每条消息占一行 JSON，用的是 `rig` 的
//! `Message` 序列化格式。所以底层文本既是可读的对话记录，也是无损的存档。
//! 推理时只读 `messages()` 交给 rig。
//!
//! 消息列表是活状态，底层文本是它的镜像。两个方向都只走本模块的方法。
//! 写入是流式的：加一条消息就追加一行，立刻交给存储，落盘时机由存储决定。
//! 需要重排记录的操作（插入、替换、删除）才整段重写。

use std::ops::Index;
use std::path::Path;

use rig_core::completion::Message;
use thiserror::Error;

use crate::store::{FileStore, MemoryStore, TextStore};

/// 上下文操作可能出现的错误。
#[derive(Debug, Error)]
pub enum ContextError {
    /// 某一行不是合法的消息 JSON。
    #[error("上下文第 {line} 行不是合法消息: {source}")]
    Line {
        /// 行号，从 1 开始。
        line: usize,
        /// 解析失败的原因。
        #[source]
        source: serde_json::Error,
    },

    /// 读写存储失败。
    #[error("读写上下文失败: {0}")]
    Io(#[from] std::io::Error),

    /// 消息下标越界。
    #[error("消息下标越界: {index}")]
    Index {
        /// 被拒绝的下标。
        index: usize,
    },
}

/// 一段对话的全部消息，附一块流式文本存储。
///
/// 底层由类型参数 `S` 决定，默认 [`MemoryStore`]。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Context<S: TextStore = MemoryStore> {
    store: S,
    messages: Vec<Message>,
}

impl Context {
    /// 空上下文，底层是内存存储。
    pub fn new() -> Self {
        Self::with_store(MemoryStore::new())
    }

    /// 用一批消息建上下文，底层是内存存储。
    pub async fn from_messages(messages: impl IntoIterator<Item = Message>) -> Self {
        let mut context = Self::new();
        context.extend(messages).await;
        context
    }

    /// 从 JSON 行文本恢复上下文。空行跳过。
    pub fn parse(text: impl Into<String>) -> Result<Self, ContextError> {
        let store = MemoryStore::from_text(text);
        let messages = parse_lines(store.as_str())?;
        Ok(Self { store, messages })
    }

    /// 从文件读回上下文。
    pub async fn load(path: impl AsRef<Path>) -> Result<Self, ContextError> {
        Self::parse(tokio::fs::read_to_string(path).await?)
    }
}

impl Context<FileStore> {
    /// 用文件当底层：读入现有内容，之后的改动由存储按固定间隔落盘。
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, ContextError> {
        Self::from_store(FileStore::open(path).await?)
    }
}

impl<S: TextStore> Context<S> {
    /// 用自定义底层建空上下文。
    pub fn with_store(store: S) -> Self {
        Self {
            store,
            messages: Vec::new(),
        }
    }

    /// 接管一块已经装着文本的存储，解析成上下文。
    ///
    /// 只读不写：存储里的文本已经是对应的记录，重写只会把文件清空。
    pub fn from_store(store: S) -> Result<Self, ContextError> {
        let messages = parse_lines(store.as_str())?;
        Ok(Self { store, messages })
    }

    // -- 读取 --------------------------------------------------------------

    /// 整段对话，按 rig 请求需要的顺序。
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// 底层存储里的完整文本。
    pub fn text(&self) -> &str {
        self.store.as_str()
    }

    /// 底层存储本身，只读。
    pub fn store(&self) -> &S {
        &self.store
    }

    /// 消息条数。
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// 是否没有任何消息。
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// 按下标取一条消息。
    pub fn get(&self, index: usize) -> Option<&Message> {
        self.messages.get(index)
    }

    /// 最新的一条消息。
    pub fn last(&self) -> Option<&Message> {
        self.messages.last()
    }

    /// 按顺序遍历消息。
    pub fn iter(&self) -> std::slice::Iter<'_, Message> {
        self.messages.iter()
    }

    // -- 写入 --------------------------------------------------------------

    /// 在末尾追加一条消息。只追加，不重写。
    pub async fn push(&mut self, message: Message) {
        let line = encode(&message);
        self.store.push_str(&line).await;
        self.messages.push(message);
    }

    /// 在末尾追加多条消息。
    pub async fn extend(&mut self, messages: impl IntoIterator<Item = Message>) {
        let mut text = String::new();
        let mut added = Vec::new();
        for message in messages {
            text.push_str(&encode(&message));
            added.push(message);
        }
        self.store.push_str(&text).await;
        self.messages.extend(added);
    }

    /// 在 `index` 处插入一条消息。下标超出末尾时追加到末尾。
    pub async fn insert(&mut self, index: usize, message: Message) {
        let position = index.min(self.messages.len());
        self.messages.insert(position, message);
        self.rewrite().await;
    }

    /// 换掉 `index` 处的消息。
    pub async fn set(&mut self, index: usize, message: Message) -> Result<(), ContextError> {
        let position = check_index(index, self.messages.len())?;
        self.messages[position] = message;
        self.rewrite().await;
        Ok(())
    }

    /// 删掉 `index` 处的消息并返回它。
    pub async fn remove(&mut self, index: usize) -> Result<Message, ContextError> {
        let position = check_index(index, self.messages.len())?;
        let message = self.messages.remove(position);
        self.rewrite().await;
        Ok(message)
    }

    /// 删掉最后一条消息并返回它。
    pub async fn pop(&mut self) -> Option<Message> {
        let message = self.messages.pop()?;
        self.rewrite().await;
        Some(message)
    }

    /// 删掉全部消息。
    pub async fn clear(&mut self) {
        self.messages.clear();
        self.store.clear().await;
    }

    /// 把上下文写入文件，每条消息一行 JSON。
    pub async fn save(&self, path: impl AsRef<Path>) -> Result<(), ContextError> {
        tokio::fs::write(path, self.text()).await?;
        Ok(())
    }

    /// 取出消息列表，不再保留上下文。
    pub fn into_messages(self) -> Vec<Message> {
        self.messages
    }

    // -- 内部实现 ----------------------------------------------------------

    /// 整段重写底层文本。只有结构变动才走这条路。
    async fn rewrite(&mut self) {
        let text = serialize(&self.messages);
        self.store.clear().await;
        self.store.push_str(&text).await;
    }
}

impl<S: TextStore> Index<usize> for Context<S> {
    type Output = Message;

    fn index(&self, index: usize) -> &Self::Output {
        &self.messages[index]
    }
}

impl<'a, S: TextStore> IntoIterator for &'a Context<S> {
    type Item = &'a Message;
    type IntoIter = std::slice::Iter<'a, Message>;

    fn into_iter(self) -> Self::IntoIter {
        self.messages.iter()
    }
}

impl<S: TextStore> IntoIterator for Context<S> {
    type Item = Message;
    type IntoIter = std::vec::IntoIter<Message>;

    fn into_iter(self) -> Self::IntoIter {
        self.messages.into_iter()
    }
}

/// 把一条消息编成一行 JSON。
///
/// `Message` 的字段只有字符串、整数和 `serde_json::Value`，序列化不会失败。
fn encode(message: &Message) -> String {
    let mut line = serde_json::to_string(message).expect("消息一定能序列化");
    line.push('\n');
    line
}

/// 把消息列表编成 JSON 行文本。
fn serialize(messages: &[Message]) -> String {
    let mut text = String::new();
    for message in messages {
        text.push_str(&encode(message));
    }
    text
}

/// JSON 行还原成消息列表，空行跳过。
fn parse_lines(text: &str) -> Result<Vec<Message>, ContextError> {
    let mut messages = Vec::new();
    for (offset, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let message =
            serde_json::from_str::<Message>(line).map_err(|source| ContextError::Line {
                line: offset + 1,
                source,
            })?;
        messages.push(message);
    }
    Ok(messages)
}

/// 把下标换算成正数，越界就报错。
fn check_index(index: usize, length: usize) -> Result<usize, ContextError> {
    if index >= length {
        return Err(ContextError::Index { index });
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn 追加后文本同步() {
        let mut context = Context::new();
        assert!(context.is_empty());

        context.push(Message::system("规则")).await;
        context.push(Message::user("你好\n世界")).await;
        context.push(Message::assistant("你好。")).await;

        assert_eq!(context.len(), 3);
        let text = context.text();
        assert_eq!(text.lines().count(), 3);
        assert!(text.contains("你好\\n世界"));
        assert_eq!(context.last(), Some(&Message::assistant("你好。")));
    }

    #[tokio::test]
    async fn 插入替换删除整段重写() {
        let mut context =
            Context::from_messages([Message::user("一"), Message::assistant("二")]).await;
        context.insert(1, Message::user("中间")).await;
        assert_eq!(context.len(), 3);
        assert_eq!(context[1], Message::user("中间"));

        context.set(1, Message::assistant("换过")).await.unwrap();
        assert_eq!(context[1], Message::assistant("换过"));
        assert!(matches!(
            context.set(9, Message::user("x")).await,
            Err(ContextError::Index { index: 9 })
        ));
        assert_eq!(context.len(), 3);

        context.insert(99, Message::user("末尾")).await;
        assert_eq!(context.last(), Some(&Message::user("末尾")));

        assert_eq!(context.remove(1).await.unwrap(), Message::assistant("换过"));
        assert!(matches!(
            context.remove(99).await,
            Err(ContextError::Index { index: 99 })
        ));
        assert_eq!(context.pop().await, Some(Message::user("末尾")));
        assert_eq!(context.text().lines().count(), 2);

        context.clear().await;
        assert!(context.is_empty());
        assert!(context.text().is_empty());
    }

    #[tokio::test]
    async fn 文本往返() {
        let messages = vec![
            Message::system("规则"),
            Message::user("第一问"),
            Message::assistant("第一答"),
            Message::user("第二问"),
        ];
        let context = Context::from_messages(messages.clone()).await;
        let text = context.text();
        let again = Context::parse(text).unwrap();
        assert_eq!(again.messages(), messages.as_slice());
        assert_eq!(again, context);
    }

    #[tokio::test]
    async fn 坏行报出行号() {
        let text =
            "{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"好\"}]}\n不是 JSON\n";
        match Context::parse(text) {
            Err(ContextError::Line { line, .. }) => assert_eq!(line, 2),
            other => panic!("期望行号错误，实得 {other:?}"),
        }
    }

    #[tokio::test]
    async fn 存盘与读盘() {
        let path = std::env::temp_dir().join(format!(
            "the-iris-context-test-{}.jsonl",
            std::process::id()
        ));
        let context =
            Context::from_messages([Message::user("存盘"), Message::assistant("读回")]).await;
        context.save(&path).await.unwrap();

        let again = Context::load(&path).await.unwrap();
        assert_eq!(again, context);
        assert_eq!(again.text(), context.text());
        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn 文件底层按间隔落盘() {
        let path = std::env::temp_dir().join(format!(
            "the-iris-context-file-store-{}.jsonl",
            std::process::id()
        ));
        let _ = tokio::fs::remove_file(&path).await;

        let mut context = Context::<FileStore>::open(&path).await.unwrap();
        assert!(context.is_empty());

        // 首次写入立刻落盘。
        context.push(Message::user("一")).await;
        let reopened = Context::<FileStore>::open(&path).await.unwrap();
        assert_eq!(reopened.len(), 1);

        // 间隔内的写入先留在内存。
        context.push(Message::assistant("二")).await;
        let reopened = Context::<FileStore>::open(&path).await.unwrap();
        assert_eq!(reopened.len(), 1);
        assert_eq!(context.len(), 2);

        // 过了间隔再写一条，前两条一起落盘。
        tokio::time::sleep(
            crate::store::FILE_FLUSH_INTERVAL + std::time::Duration::from_millis(60),
        )
        .await;
        context.push(Message::user("三")).await;
        let reopened = Context::<FileStore>::open(&path).await.unwrap();
        assert_eq!(reopened.len(), 3);

        tokio::fs::remove_file(&path).await.unwrap();
    }
}
