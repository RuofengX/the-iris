//! 会话持久化：rig-memory 的会话日志，落在 rig-sqlite 的 SQLite 库上。
//!
//! 会话格式、并发校验与增量保存都用 `rig-memory` + `rig-sqlite` 的官方实现，
//! 本模块只做三件不属于上游协议的事：
//! - 把数据库路径或连接包装成 [`SessionStore`]，每个模块各自持有自己的库；
//! - 把 [`Context`] 的消息列表与 rig 的 [`Conversation`] 互转；
//! - 在覆盖保存时用官方的 `set_entries` 生成变更，不另造会话格式。
//!
//! 内存 [`Context`] 仍可用于测试或临时运行，不碰数据库。

use std::io;
use std::path::Path;

use rig_core::completion::Message;
use rig_core::conversation::{Author, Conversation, Entry};
use rig_memory::{SessionError, load_async, save_async};
use rig_sqlite::SqliteSessionStore;
use thiserror::Error;
use tokio_rusqlite::Connection;

use crate::context::Context;

/// 会话存储错误。
#[derive(Debug, Error)]
pub enum StoreError {
    /// 数据库打不开或建表失败。
    #[error("打开会话数据库失败: {0}")]
    Open(#[source] io::Error),

    /// rig-memory 读写会话失败（格式、并发修改、存储层失败等）。
    #[error("读写会话失败: {0}")]
    Session(#[from] SessionError),

    /// 列举会话失败。
    #[error("列出会话失败: {0}")]
    Io(#[from] io::Error),
}

/// 按会话名保存和读取 [`Context`] 的 SQLite 会话存储。
///
/// 底层是 `rig-sqlite` 的 `SqliteSessionStore`（实现 `rig_memory::AsyncStore`）
/// 与 `rig_memory::load_async` / `save_async`。一个数据库可装多个会话名，
/// 每个会话名对应一条 rig-memory 日志；同时保存多个会话名互不影响。
///
/// 存储只接收调用方给的路径或连接，不硬编码共享数据库。调用方（infer、irish 等）
/// 各自打开自己的库。
#[derive(Clone)]
pub struct SessionStore {
    inner: SqliteSessionStore,
    /// 同一个库的另一条连接，只用于列举日志名（`AsyncStore` 没有列名接口）。
    conn: Connection,
}

impl SessionStore {
    /// 打开（或创建）指定路径的 SQLite 数据库。父目录不存在时先建目录。
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(StoreError::Open)?;
        }
        let conn = Connection::open(path)
            .await
            .map_err(|error| StoreError::Open(io::Error::other(error.to_string())))?;
        Self::from_connection(conn).await
    }

    /// 接管一条已经打开的 `tokio-rusqlite` 连接。
    pub async fn from_connection(conn: Connection) -> Result<Self, StoreError> {
        let list_conn = conn.clone();
        let inner = SqliteSessionStore::open(conn)
            .await
            .map_err(StoreError::Open)?;
        Ok(Self {
            inner,
            conn: list_conn,
        })
    }

    /// 按会话名读回上下文。会话不存在时返回空上下文。
    pub async fn load(&self, name: &str) -> Result<Context, StoreError> {
        let conversation = load_async(&self.inner, name).await?;
        let messages: Vec<Message> = conversation
            .messages()
            .iter()
            .map(|message| message.as_ref().clone())
            .collect();
        Ok(Context::from_messages(messages).await)
    }

    /// 按会话名保存上下文。支持新增、追加与覆盖（包括删掉或改写中间消息）。
    ///
    /// 保存时先读回同名的现有日志：内容完全相同时不写；新会话直接写整段；
    /// 只追加时走增量追加；内容有其他变动时用 `Conversation::set_entries`
    /// 生成官方变更记录再保存，保留未变动消息的 id。并发写由 rig-memory 的
    /// 日志长度校验拒绝，不会静默覆盖另一个写入者。
    pub async fn save(&self, name: &str, context: &Context) -> Result<(), StoreError> {
        let desired = context.messages();
        let mut stored = load_async(&self.inner, name).await?;
        if same_messages(&stored, desired) {
            return Ok(());
        }

        // 空日志（新会话）可以直接用官方 from_messages 整段保存。
        if stored.messages().is_empty() {
            let mut conversation = Conversation::from_messages(desired.iter().cloned());
            save_async(&self.inner, name, &mut conversation).await?;
            return Ok(());
        }

        // 最长公共前缀：现有日志是新内容的子序列开头时直接增量追加。
        let mut common = 0;
        while common < stored.messages().len()
            && common < desired.len()
            && stored.messages()[common].as_ref() == &desired[common]
        {
            common += 1;
        }
        if common == stored.messages().len() {
            stored.extend(desired[common..].iter().cloned());
        } else {
            // 有改写、删除或重排：未变位置保留原 Entry（含 id），其余换新 Entry，
            // 交给官方的 set_entries 只拼接真正变动的区间。
            let mut entries = Vec::with_capacity(desired.len());
            for (index, message) in desired.iter().enumerate() {
                let unchanged =
                    index < stored.messages().len() && stored.messages()[index].as_ref() == message;
                if unchanged {
                    if let Some(entry) = stored.entry(index) {
                        entries.push(entry);
                        continue;
                    }
                }
                entries.push(Entry::from(message.clone()));
            }
            stored.set_entries(entries, Author::plugin("iris-core"));
        }
        save_async(&self.inner, name, &mut stored).await?;
        Ok(())
    }

    /// 列出这个数据库里保存过的会话名，按字典序。
    ///
    /// 底层 `rig-memory::AsyncStore` 没有列名接口，这里读 `rig-sqlite` 会话存储
    /// 建好的 `rig_memory_logs` 表。表结构是 rig-sqlite 的存储细节，升级依赖时
    /// 若表名变化需要跟着调整。
    pub async fn list(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.conn.clone();
        let names = conn
            .call(|conn| {
                let mut statement =
                    conn.prepare("SELECT name FROM rig_memory_logs ORDER BY name")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                let mut names = Vec::new();
                for row in rows {
                    names.push(row?);
                }
                Ok(names)
            })
            .await
            .map_err(|error| StoreError::Io(io::Error::other(error.to_string())))?;
        Ok(names)
    }
}

/// 已存会话的消息与目标消息是否逐条相同。
fn same_messages(stored: &Conversation, desired: &[Message]) -> bool {
    stored.messages().len() == desired.len()
        && stored
            .messages()
            .iter()
            .zip(desired)
            .all(|(left, right)| left.as_ref() == right)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rig_core::completion::message::{
        AssistantContent, AssistantMessage, Reasoning, ToolCall, ToolFunction, ToolName,
        ToolResultContent,
    };
    use serde_json::json;

    use super::*;

    fn temp_db(label: &str) -> std::path::PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "the-iris-store-{label}-{}-{id}.db",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn 写入后重开加载一致() {
        let path = temp_db("reopen");
        let _ = std::fs::remove_file(&path);
        let context = Context::from_messages([
            Message::system("规则"),
            Message::user("你好"),
            Message::assistant("你好。"),
        ])
        .await;

        {
            let store = SessionStore::open(&path).await.unwrap();
            assert!(store.load("chat").await.unwrap().is_empty());
            store.save("chat", &context).await.unwrap();
        }

        // 重新打开同一个数据库文件。
        let reopened = SessionStore::open(&path).await.unwrap();
        let loaded = reopened.load("chat").await.unwrap();
        assert_eq!(loaded, context);
        assert_eq!(reopened.list().await.unwrap(), vec!["chat".to_string()]);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn 覆盖保存与删除消息() {
        let path = temp_db("overwrite");
        let _ = std::fs::remove_file(&path);
        let store = SessionStore::open(&path).await.unwrap();

        let first = Context::from_messages([
            Message::user("一"),
            Message::assistant("二"),
            Message::user("三"),
        ])
        .await;
        store.save("chat", &first).await.unwrap();

        // 追加一条。
        let mut appended = first.clone();
        appended.push(Message::assistant("四")).await;
        store.save("chat", &appended).await.unwrap();
        assert_eq!(store.load("chat").await.unwrap(), appended);

        // 改写中间消息并删掉末尾。
        let mut changed = appended.clone();
        changed.set(1, Message::assistant("改过")).await.unwrap();
        changed.pop().await;
        store.save("chat", &changed).await.unwrap();
        assert_eq!(store.load("chat").await.unwrap(), changed);

        // 整段换成另一组消息。
        let replaced =
            Context::from_messages([Message::system("重开"), Message::user("全新")]).await;
        store.save("chat", &replaced).await.unwrap();
        assert_eq!(store.load("chat").await.unwrap(), replaced);

        // 原样再存一次不报错。
        store.save("chat", &replaced).await.unwrap();
        assert_eq!(store.load("chat").await.unwrap(), replaced);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn 多个会话名隔离() {
        let path = temp_db("isolation");
        let _ = std::fs::remove_file(&path);
        let store = SessionStore::open(&path).await.unwrap();

        let alice = Context::from_messages([Message::user("我是 alice")]).await;
        let bob =
            Context::from_messages([Message::user("我是 bob"), Message::assistant("嗨")]).await;
        store.save("alice", &alice).await.unwrap();
        store.save("bob", &bob).await.unwrap();

        let mut alice_changed = alice.clone();
        alice_changed.push(Message::assistant("更新")).await;
        store.save("alice", &alice_changed).await.unwrap();

        assert_eq!(store.load("alice").await.unwrap(), alice_changed);
        assert_eq!(store.load("bob").await.unwrap(), bob);
        assert_eq!(
            store.list().await.unwrap(),
            vec!["alice".to_string(), "bob".to_string()]
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn 工具与思考消息保真往返() {
        let path = temp_db("fidelity");
        let _ = std::fs::remove_file(&path);
        let call = ToolCall::from_wire(
            "call_1",
            ToolFunction::new(ToolName::new("add").unwrap(), json!({"a": 1, "b": 2})),
        );
        let result = call.result(vec![
            ToolResultContent::text("3"),
            ToolResultContent::json(json!({"ok": true})),
        ]);
        let assistant = Message::Assistant(AssistantMessage::new(vec![
            AssistantContent::Reasoning(Reasoning::new("先想一下")),
            AssistantContent::text("算一下"),
            AssistantContent::ToolCall(call),
        ]));
        let messages = vec![
            Message::system("规则"),
            Message::user("1 加 2 是多少"),
            assistant,
            Message::tool_results(vec![result]),
            Message::assistant("等于 3"),
        ];
        let context = Context::from_messages(messages.clone()).await;

        {
            let store = SessionStore::open(&path).await.unwrap();
            store.save("tools", &context).await.unwrap();
        }
        let reopened = SessionStore::open(&path).await.unwrap();
        let loaded = reopened.load("tools").await.unwrap();
        assert_eq!(loaded.messages(), messages.as_slice());

        // 工具结果里保留了调用 id、工具名与多种内容块。
        let results: Vec<_> = loaded
            .messages()
            .iter()
            .flat_map(Message::results)
            .collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name.as_str(), "add");
        assert_eq!(results[0].content.len(), 2);
        let _ = std::fs::remove_file(&path);
    }
}
