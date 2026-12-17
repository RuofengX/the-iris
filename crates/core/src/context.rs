//! 对话上下文：一次对话的消息列表。
//!
//! 消息列表是运行时的唯一状态，用 rig 的 `Message` 类型，推理时整段交给 rig。
//! 持久化不在这里做：需要落盘时交给 [`crate::store::SessionStore`] 按会话名
//! 保存和读取，上下文本身不持有第二份文本镜像。
//!
//! 写入只改内存列表；同一批消息按顺序追加，结构变动（插入、替换、删除）也一样。

use std::ops::Index;

use rig_core::completion::Message;
use thiserror::Error;

/// 上下文操作可能出现的错误。
#[derive(Debug, Error)]
pub enum ContextError {
    /// 消息下标越界。
    #[error("消息下标越界: {index}")]
    Index {
        /// 被拒绝的下标。
        index: usize,
    },
}

/// 一段对话的全部消息。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Context {
    messages: Vec<Message>,
}

impl Context {
    /// 空上下文。
    pub fn new() -> Self {
        Self::default()
    }

    /// 用一批消息建上下文。
    pub async fn from_messages(messages: impl IntoIterator<Item = Message>) -> Self {
        Self {
            messages: messages.into_iter().collect(),
        }
    }

    // -- 读取 --------------------------------------------------------------

    /// 整段对话，按 rig 请求需要的顺序。
    pub fn messages(&self) -> &[Message] {
        &self.messages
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

    /// 在末尾追加一条消息。
    pub async fn push(&mut self, message: Message) {
        self.messages.push(message);
    }

    /// 在末尾追加多条消息。
    pub async fn extend(&mut self, messages: impl IntoIterator<Item = Message>) {
        self.messages.extend(messages);
    }

    /// 在 `index` 处插入一条消息。下标超出末尾时追加到末尾。
    pub async fn insert(&mut self, index: usize, message: Message) {
        let position = index.min(self.messages.len());
        self.messages.insert(position, message);
    }

    /// 换掉 `index` 处的消息。
    pub async fn set(&mut self, index: usize, message: Message) -> Result<(), ContextError> {
        let position = check_index(index, self.messages.len())?;
        self.messages[position] = message;
        Ok(())
    }

    /// 删掉 `index` 处的消息并返回它。
    pub async fn remove(&mut self, index: usize) -> Result<Message, ContextError> {
        let position = check_index(index, self.messages.len())?;
        Ok(self.messages.remove(position))
    }

    /// 删掉最后一条消息并返回它。
    pub async fn pop(&mut self) -> Option<Message> {
        self.messages.pop()
    }

    /// 删掉全部消息。
    pub async fn clear(&mut self) {
        self.messages.clear();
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
    async fn 追加后消息顺序不变() {
        let mut context = Context::new();
        assert!(context.is_empty());

        context.push(Message::system("规则")).await;
        context.push(Message::user("你好\n世界")).await;
        context.push(Message::assistant("你好。")).await;

        assert_eq!(context.len(), 3);
        assert_eq!(context.last(), Some(&Message::assistant("你好。")));
        assert_eq!(context.iter().count(), 3);
        assert_eq!(context[1], Message::user("你好\n世界"));
        assert_eq!(context.get(9), None);
    }

    #[tokio::test]
    async fn 插入替换删除与清空() {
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
        assert_eq!(context.len(), 2);

        context.clear().await;
        assert!(context.is_empty());
    }

    #[tokio::test]
    async fn 追加多条与取出消息() {
        let mut context = Context::new();
        context
            .extend([Message::user("一"), Message::assistant("二")])
            .await;
        assert_eq!(context.len(), 2);
        let messages = context.clone().into_messages();
        assert_eq!(
            messages,
            vec![Message::user("一"), Message::assistant("二")]
        );
        let collected: Vec<Message> = context.into_iter().collect();
        assert_eq!(collected, messages);
    }

    #[tokio::test]
    async fn 空消息列表建空上下文() {
        let from_empty: Context = Context::from_messages(std::iter::empty::<Message>()).await;
        assert!(from_empty.is_empty());
        assert_eq!(from_empty.len(), 0);
        assert_eq!(from_empty, Context::new());
        assert_eq!(from_empty.get(0), None);
        assert_eq!(from_empty.last(), None);
        assert_eq!(from_empty.iter().count(), 0);

        let from_vec: Context = Context::from_messages(Vec::<Message>::new()).await;
        assert_eq!(from_vec, from_empty);
        assert_eq!(from_vec.into_messages(), Vec::<Message>::new());
    }

    /// `&Context` 也能直接迭代，拿到的是消息引用。
    #[tokio::test]
    async fn 引用上下文可迭代() {
        let context = Context::from_messages([Message::user("一"), Message::assistant("二")]).await;

        let collected: Vec<&Message> = (&context).into_iter().collect();
        assert_eq!(collected, context.messages().iter().collect::<Vec<_>>());

        let mut for_loop = Vec::new();
        for message in &context {
            for_loop.push(message.clone());
        }
        assert_eq!(for_loop, context.messages().to_vec());
        assert_eq!(context.iter().count(), 2);
    }

    /// `Index` 越界按 Rust 惯例 panic，而不是静静返回最后一条。
    #[tokio::test]
    #[should_panic(expected = "index out of bounds")]
    async fn 下标越界时_panic() {
        let context = Context::from_messages([Message::user("一")]).await;
        let _ = &context[1];
    }
}
