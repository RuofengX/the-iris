//! 对话上下文：一块文本存储上的消息记录表。
//!
//! 上下文保存整段对话的消息。每条消息占一行 JSON，用的是 `rig` 的
//! `Message` 序列化格式。所以底层文本既是可读的对话记录，也是无损的存档。
//! 推理时只读 `messages()` 交给 rig。
//!
//! 消息列表是活状态，底层文本是它的序列化镜像。两个方向都只走本模块的方法，
//! 所以文本和消息不会各说一套。底层由类型参数决定，见 [`crate::store`]。

use std::fmt;
use std::fs;
use std::io;
use std::ops::Index;
use std::path::Path;

use rig_core::completion::Message;
use thiserror::Error;

use crate::store::{FileStore, TextStore};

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

    /// 读写文件失败。
    #[error("读写上下文文件失败: {0}")]
    Io(#[from] io::Error),

    /// 消息下标越界。
    #[error("消息下标越界: {index}")]
    Index {
        /// 被拒绝的下标。
        index: usize,
    },
}

/// 一段对话的全部消息，附一块保存序列化文本的存储。
///
/// 底层由类型参数 `S` 决定，默认 `String`。每加一条消息就整体重写一次底层。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Context<S: TextStore = String> {
    store: S,
    messages: Vec<Message>,
}

impl Context {
    /// 空上下文，底层是 `String`。
    pub fn new() -> Self {
        Self::with_store(String::new())
    }

    /// 用一批消息建上下文，底层是 `String`。
    pub fn from_messages(messages: impl IntoIterator<Item = Message>) -> Self {
        let mut context = Self::new();
        context.extend(messages);
        context
    }

    /// 从 JSON 行文本恢复上下文。空行跳过。
    ///
    /// 解析后会重写底层文本，所以格式会被统一。
    pub fn parse(text: impl Into<String>) -> Result<Self, ContextError> {
        let text = text.into();
        Self::parse_with(String::new(), &text)
    }

    /// 从文件读回上下文。
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ContextError> {
        Self::parse(fs::read_to_string(path)?)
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

    /// 接管一块已经装着文本的底层存储，解析成上下文。
    pub fn from_store(store: S) -> Result<Self, ContextError> {
        let messages = parse_lines(store.as_str())?;
        Ok(Self { store, messages }.synced())
    }

    /// 用 `store` 当底层，解析 `text`。
    fn parse_with(store: S, text: &str) -> Result<Self, ContextError> {
        let messages = parse_lines(text)?;
        Ok(Self { store, messages }.synced())
    }

    /// 把内容落到持久层。`String` 与内存存储不做任何事。
    pub fn flush(&mut self) -> Result<(), ContextError> {
        self.store.flush()?;
        Ok(())
    }

    /// 把上下文写入文件，每条消息一行 JSON。
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), ContextError> {
        fs::write(path, self.store.as_str())?;
        Ok(())
    }

    // -- 读取 --------------------------------------------------------------

    /// 整段对话，按 any 请求需要的顺序。
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// 缓冲区里的完整文本。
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

    // -- 修改 --------------------------------------------------------------

    /// 在末尾追加一条消息。
    pub fn push(&mut self, message: Message) {
        self.messages.push(message);
        self.store.replace(&serialize(&self.messages));
    }

    /// 在末尾追加多条消息。
    pub fn extend(&mut self, messages: impl IntoIterator<Item = Message>) {
        self.messages.extend(messages);
        self.store.replace(&serialize(&self.messages));
    }

    /// 在 `index` 处插入一条消息。下标超出末尾时追加到末尾。
    pub fn insert(&mut self, index: usize, message: Message) {
        let index = index.min(self.messages.len());
        self.messages.insert(index, message);
        self.store.replace(&serialize(&self.messages));
    }

    /// 换掉 `index` 处的消息。
    pub fn set(&mut self, index: usize, message: Message) -> Result<(), ContextError> {
        let slot = self
            .messages
            .get_mut(index)
            .ok_or(ContextError::Index { index })?;
        *slot = message;
        self.store.replace(&serialize(&self.messages));
        Ok(())
    }

    /// 删掉 `index` 处的消息并返回它。
    pub fn remove(&mut self, index: usize) -> Option<Message> {
        if index >= self.messages.len() {
            return None;
        }
        let message = self.messages.remove(index);
        self.store.replace(&serialize(&self.messages));
        Some(message)
    }

    /// 删掉最后一条消息并返回它。
    pub fn pop(&mut self) -> Option<Message> {
        let message = self.messages.pop()?;
        self.store.replace(&serialize(&self.messages));
        Some(message)
    }

    /// 删掉全部消息。
    pub fn clear(&mut self) {
        self.messages.clear();
        self.store.replace("");
    }

    /// 取出消息列表，不再保留上下文。
    pub fn into_messages(self) -> Vec<Message> {
        self.messages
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

impl<S: TextStore + Default> FromIterator<Message> for Context<S> {
    fn from_iter<I: IntoIterator<Item = Message>>(iter: I) -> Self {
        let mut context = Self::with_store(S::default());
        context.extend(iter);
        context
    }
}

impl<S: TextStore> Extend<Message> for Context<S> {
    fn extend<I: IntoIterator<Item = Message>>(&mut self, iter: I) {
        Context::<S>::extend(self, iter);
    }
}

impl From<Vec<Message>> for Context {
    fn from(messages: Vec<Message>) -> Self {
        Self::from_messages(messages)
    }
}

impl<S: TextStore> fmt::Display for Context<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.store.as_str())
    }
}

impl Context<FileStore> {
    /// 用文件当底层：读入现有内容，之后的改动由 `flush` 落盘。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ContextError> {
        Self::from_store(FileStore::open(path)?)
    }
}

impl<S: TextStore> Context<S> {
    /// 重写底层文本，再交回自己，便于链式构造。
    fn synced(mut self) -> Self {
        self.store.replace(&serialize(&self.messages));
        self
    }
}

/// 把消息列表编成 JSON 行文本。
///
/// `Message` 的字段只有字符串、整数和 `serde_json::Value`，序列化不会失败。
fn serialize(messages: &[Message]) -> String {
    let mut text = String::new();
    for message in messages {
        let line = serde_json::to_string(message).expect("消息一定能序列化");
        text.push_str(&line);
        text.push('\n');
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

#[cfg(test)]
mod tests {
    use super::*;

    fn 行数(context: &Context) -> usize {
        context.text().lines().count()
    }

    #[test]
    fn 追加后缓冲区同步() {
        let mut context = Context::new();
        assert!(context.is_empty());

        context.push(Message::system("用中文简短回答。"));
        context.push(Message::user("你好\n世界"));
        context.push(Message::assistant("你好。"));

        assert_eq!(context.len(), 3);
        assert_eq!(行数(&context), 3);
        assert_eq!(context.text().matches('\n').count(), 3);
        assert!(context.text().contains("你好\\n世界"));
        assert_eq!(context.last(), Some(&Message::assistant("你好。")));
    }

    #[test]
    fn 插入替换删除() {
        let mut context = Context::from_messages([Message::user("一"), Message::assistant("二")]);
        context.insert(1, Message::user("中间"));
        assert_eq!(context.len(), 3);
        assert_eq!(context[1], Message::user("中间"));

        context.set(1, Message::assistant("换过")).unwrap();
        assert_eq!(context[1], Message::assistant("换过"));
        assert!(context.set(9, Message::user("x")).is_err());
        assert_eq!(context.len(), 3);

        context.insert(99, Message::user("末尾"));
        assert_eq!(context.last(), Some(&Message::user("末尾")));

        assert_eq!(context.remove(1), Some(Message::assistant("换过")));
        assert_eq!(context.remove(99), None);
        assert_eq!(context.pop(), Some(Message::user("末尾")));
        assert_eq!(行数(&context), 2);

        context.clear();
        assert!(context.is_empty());
        assert!(context.text().is_empty());
    }

    #[test]
    fn 文本往返() {
        let messages = vec![
            Message::system("规则"),
            Message::user("第一问"),
            Message::assistant("第一答"),
            Message::user("第二问"),
        ];
        let context = Context::from_messages(messages.clone());
        let again = Context::parse(context.text()).unwrap();
        assert_eq!(again.messages(), messages.as_slice());
        assert!(!again.is_empty());
        assert_eq!(again, context);
    }

    #[test]
    fn 坏行报出行号() {
        let text =
            "{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"好\"}]}\n不是 JSON\n";
        match Context::parse(text) {
            Err(ContextError::Line { line, .. }) => assert_eq!(line, 2),
            other => panic!("期望行号错误，实得 {other:?}"),
        }
    }

    #[test]
    fn 文件底层落盘() {
        let path = std::env::temp_dir().join("the-iris-context-file-store.jsonl");
        let _ = fs::remove_file(&path);

        let mut context = Context::<FileStore>::open(&path).unwrap();
        assert!(context.is_empty());

        context.push(Message::user("存盘"));
        context.push(Message::assistant("读回"));
        assert!(!path.exists(), "替换只改内存，不写盘");

        context.flush().unwrap();
        let reopened = Context::<FileStore>::open(&path).unwrap();
        assert_eq!(reopened.messages(), context.messages());
        assert_eq!(reopened.text(), context.text());

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn 存盘与读盘() {
        let path = std::env::temp_dir().join("the-iris-context-test.jsonl");
        let context = Context::from_messages([Message::user("存盘"), Message::assistant("读回")]);
        context.save(&path).unwrap();

        let again = Context::load(&path).unwrap();
        assert_eq!(again, context);
        assert_eq!(again.text(), context.text());
        fs::remove_file(&path).unwrap();
    }
}
