//! 对话上下文：一块文本缓冲区上的消息记录表。
//!
//! 上下文保存整段 any 对话的消息。每条消息占一行 JSON，用的是 `rig` 的
//! `Message` 序列化格式。所以缓冲区既是可读的对话记录，也是无损的存档。
//! 推理时只读 `messages()` 交给 rig。
//!
//! 消息列表是活状态。缓冲区是它的序列化镜像。两个方向都只走本模块的方法，
//! 所以文本和消息不会各说一套。

use std::fmt;
use std::fs;
use std::io;
use std::ops::Index;
use std::path::Path;

use rig_core::completion::Message;
use thiserror::Error;

use crate::buffer::BufferTextIO;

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

/// 一段对话的全部消息，附一块保存序列化文本的缓冲区。
///
/// 构造后每加一条消息，缓冲区就整体重写一次。对话规模小，重写代价可以忽略。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Context {
    buffer: BufferTextIO,
    messages: Vec<Message>,
}

impl Context {
    /// 空上下文。
    pub fn new() -> Self {
        Self::default()
    }

    /// 用一批消息建上下文。
    pub fn from_messages(messages: impl IntoIterator<Item = Message>) -> Self {
        let mut context = Self::new();
        context.extend(messages);
        context
    }

    /// 从 JSON 行文本恢复上下文。空行跳过。
    ///
    /// 解析后会重写缓冲区，所以文本格式会被统一。
    pub fn parse(text: impl Into<String>) -> Result<Self, ContextError> {
        let text = text.into();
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
        Ok(Self {
            buffer: BufferTextIO::new(),
            messages,
        }
        .synced())
    }

    /// 从文件读回上下文。
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ContextError> {
        Self::parse(fs::read_to_string(path)?)
    }

    /// 把上下文写入文件，每条消息一行 JSON。
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), ContextError> {
        fs::write(path, self.buffer.as_str())?;
        Ok(())
    }

    // -- 读取 --------------------------------------------------------------

    /// 整段对话，按 any 请求需要的顺序。
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// 缓冲区里的完整文本。
    pub fn text(&self) -> &str {
        self.buffer.as_str()
    }

    /// 缓冲区本身，只读。
    pub fn buffer(&self) -> &BufferTextIO {
        &self.buffer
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
        self.buffer = serialize(&self.messages);
    }

    /// 在末尾追加多条消息。
    pub fn extend(&mut self, messages: impl IntoIterator<Item = Message>) {
        self.messages.extend(messages);
        self.buffer = serialize(&self.messages);
    }

    /// 在 `index` 处插入一条消息。下标超出末尾时追加到末尾。
    pub fn insert(&mut self, index: usize, message: Message) {
        let index = index.min(self.messages.len());
        self.messages.insert(index, message);
        self.buffer = serialize(&self.messages);
    }

    /// 换掉 `index` 处的消息。
    pub fn set(&mut self, index: usize, message: Message) -> Result<(), ContextError> {
        let slot = self
            .messages
            .get_mut(index)
            .ok_or(ContextError::Index { index })?;
        *slot = message;
        self.buffer = serialize(&self.messages);
        Ok(())
    }

    /// 删掉 `index` 处的消息并返回它。
    pub fn remove(&mut self, index: usize) -> Option<Message> {
        if index >= self.messages.len() {
            return None;
        }
        let message = self.messages.remove(index);
        self.buffer = serialize(&self.messages);
        Some(message)
    }

    /// 删掉最后一条消息并返回它。
    pub fn pop(&mut self) -> Option<Message> {
        let message = self.messages.pop()?;
        self.buffer = serialize(&self.messages);
        Some(message)
    }

    /// 删掉全部消息。
    pub fn clear(&mut self) {
        self.messages.clear();
        self.buffer.clear();
    }

    /// 取出消息列表，不再保留上下文。
    pub fn into_messages(self) -> Vec<Message> {
        self.messages
    }
}

impl Index<usize> for Context {
    type Output = Message;

    fn index(&self, index: usize) -> &Self::Output {
        &self.messages[index]
    }
}

impl<'a> IntoIterator for &'a Context {
    type Item = &'a Message;
    type IntoIter = std::slice::Iter<'a, Message>;

    fn into_iter(self) -> Self::IntoIter {
        self.messages.iter()
    }
}

impl IntoIterator for Context {
    type Item = Message;
    type IntoIter = std::vec::IntoIter<Message>;

    fn into_iter(self) -> Self::IntoIter {
        self.messages.into_iter()
    }
}

impl FromIterator<Message> for Context {
    fn from_iter<I: IntoIterator<Item = Message>>(iter: I) -> Self {
        Self::from_messages(iter)
    }
}

impl Extend<Message> for Context {
    fn extend<I: IntoIterator<Item = Message>>(&mut self, iter: I) {
        Context::extend(self, iter);
    }
}

impl From<Vec<Message>> for Context {
    fn from(messages: Vec<Message>) -> Self {
        Self::from_messages(messages)
    }
}

impl fmt::Display for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.buffer.as_str())
    }
}

impl Context {
    /// 重写缓冲区，再交回自己，便于链式构造。
    fn synced(mut self) -> Self {
        self.buffer = serialize(&self.messages);
        self
    }
}

/// 把消息列表编成 JSON 行文本。
///
/// `Message` 的字段只有字符串、整数和 `serde_json::Value`，序列化不会失败。
fn serialize(messages: &[Message]) -> BufferTextIO {
    let mut text = String::new();
    for message in messages {
        let line = serde_json::to_string(message).expect("消息一定能序列化");
        text.push_str(&line);
        text.push('\n');
    }
    BufferTextIO::from_text(text)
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
