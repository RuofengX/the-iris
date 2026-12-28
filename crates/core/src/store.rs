//! 会话持久化：rig-memory 的会话日志，落在 rig-sqlite 的 SQLite 库或 rig-memory 的
//! 文件目录（[`rig_memory::DirStore`]）上。
//!
//! 会话格式、并发校验与增量保存都用 `rig-memory` + `rig-sqlite` 的官方实现，
//! 本模块只做三件不属于上游协议的事：
//! - 把数据库路径、连接或目录包装成 [`SessionStore`]，每个模块各自持有自己的库；
//! - 把 [`Context`] 的消息列表与 rig 的 [`Conversation`] 互转；
//! - 在覆盖保存时用官方的 `set_entries` 生成变更，不另造会话格式。
//!
//! 两种存储后端：
//! - SQLite（`store` feature）：`rig-sqlite::SqliteSessionStore` + `tokio-rusqlite`，
//!   服务端默认用这个；
//! - 纯文件目录（`store-dir` feature）：`rig_memory::DirStore`，只有标准库（文件锁与
//!   原子重命名都是 `std::fs`），没有 SQLite 的 C 依赖，Windows 上可用。
//!
//! 内存 [`Context`] 仍可用于测试或临时运行，不碰数据库。
//!
//! # 权限语义
//!
//! 新会话库的父目录按 0700 创建（已存在的目录不改）；新建的库文件创建后收紧到
//! 0600（已存在的文件不改）。权限位仍受进程 umask 再收紧，但结果不会依赖宽松的
//! umask 才不过宽；会话历史不对外共享。Windows 没有 POSIX 权限位，目录按系统默认
//! ACL 创建。

use std::io;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
#[cfg(all(feature = "store", unix))]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use rig_core::completion::Message;
use rig_core::conversation::{Author, Conversation, Entry};
use rig_memory::{SessionError, load_async, save_async};
#[cfg(feature = "store")]
use rig_sqlite::SqliteSessionStore;
use thiserror::Error;
#[cfg(feature = "store")]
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
}

/// 按会话名保存和读取 [`Context`] 的会话存储。
///
/// 底层是 `rig-sqlite` 的 `SqliteSessionStore`（`store` feature）或
/// `rig_memory::DirStore`（`store-dir` feature，纯文件、无 SQLite 依赖），两者都实现
/// `rig_memory::AsyncStore`，读写共用 `load_async` / `save_async`。一个库
/// （数据库或目录）可装多个会话名，每个会话名对应一条 rig-memory 日志；同时保存
/// 多个会话名互不影响。
///
/// 存储只接收调用方给的路径或连接，不硬编码共享数据库。调用方（infer、irish 等）
/// 各自打开自己的库。
#[derive(Clone)]
pub struct SessionStore {
    inner: Inner,
    /// SQLite 底层连接的只读克隆（用于只读列出会话名；DirStore 模式为 None）。
    #[cfg(feature = "store")]
    conn: Option<Connection>,
}

#[derive(Clone)]
enum Inner {
    #[cfg(feature = "store")]
    Sqlite(SqliteSessionStore),
    #[cfg(feature = "store-dir")]
    Dir(rig_memory::DirStore),
}

impl Inner {
    async fn load(&self, name: &str) -> Result<Conversation, SessionError> {
        match self {
            #[cfg(feature = "store")]
            Inner::Sqlite(inner) => load_async(inner, name).await,
            #[cfg(feature = "store-dir")]
            Inner::Dir(inner) => load_async(inner, name).await,
        }
    }

    async fn save(&self, name: &str, conversation: &mut Conversation) -> Result<(), SessionError> {
        match self {
            #[cfg(feature = "store")]
            Inner::Sqlite(inner) => save_async(inner, name, conversation).await,
            #[cfg(feature = "store-dir")]
            Inner::Dir(inner) => save_async(inner, name, conversation).await,
        }
    }
}

impl SessionStore {
    /// 打开（或创建）指定路径的 SQLite 数据库。父目录不存在时先建目录。
    ///
    /// 新建的目录为 0700、新建的库文件收紧到 0600（均受 umask 再收紧）；
    /// 已存在的目录与文件不改。
    #[cfg(feature = "store")]
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        ensure_private_parent(&path).await?;
        let existed = tokio::fs::try_exists(&path).await.unwrap_or(false);
        let conn = Connection::open(&path)
            .await
            .map_err(|error| StoreError::Open(io::Error::other(error.to_string())))?;
        if !existed {
            // Windows 没有 POSIX 权限位，文件权限由用户目录的 ACL 决定；
            // Unix 上新建的库文件收紧到 0600。
            #[cfg(unix)]
            tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .await
                .map_err(StoreError::Open)?;
        }
        Self::from_connection(conn).await
    }

    /// 打开（或创建）指定目录的纯文件会话存储（`rig_memory::DirStore`）。
    ///
    /// 日志写成 `logs/<会话名>.jsonl`，附件在 `files/`；并发锁与原子写用的是
    /// rig-memory 的官方实现（`std::fs::File::lock` 与重命名），不需要 SQLite 或 C
    /// 编译器。新目录按 0700 创建（Unix；已存在的目录不改）。
    #[cfg(feature = "store-dir")]
    pub fn open_dir(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let dir = dir.as_ref().to_path_buf();
        if !dir.as_os_str().is_empty() {
            create_private_dir(&dir).map_err(StoreError::Open)?;
        }
        let inner = rig_memory::DirStore::open(&dir)?;
        Ok(Self {
            inner: Inner::Dir(inner),
            #[cfg(feature = "store")]
            conn: None,
        })
    }

    /// 接管一条已经打开的 `tokio-rusqlite` 连接。
    #[cfg(feature = "store")]
    pub async fn from_connection(conn: Connection) -> Result<Self, StoreError> {
        let inner = SqliteSessionStore::open(conn.clone())
            .await
            .map_err(StoreError::Open)?;
        Ok(Self {
            inner: Inner::Sqlite(inner),
            #[cfg(feature = "store")]
            conn: Some(conn.clone()),
        })
    }

    /// 按会话名读回上下文。会话不存在时返回空上下文。
    pub async fn load(&self, name: &str) -> Result<Context, StoreError> {
        let conversation = self.inner.load(name).await?;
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
        let mut stored = self.inner.load(name).await?;
        if same_messages(&stored, desired) {
            return Ok(());
        }

        // 空日志（新会话）可以直接用官方 from_messages 整段保存。
        if stored.messages().is_empty() {
            let mut conversation = Conversation::from_messages(desired.iter().cloned());
            self.inner.save(name, &mut conversation).await?;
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
                if unchanged && let Some(entry) = stored.entry(index) {
                    entries.push(entry);
                    continue;
                }
                entries.push(Entry::from(message.clone()));
            }
            stored.set_entries(entries, Author::plugin("core"));
        }
        self.inner.save(name, &mut stored).await?;
        Ok(())
    }

    /// 只读列出库里现有的全部会话名（键名）。
    ///
    /// 不改表结构、不写数据；用于宿主在重启换 token 或跨入口主体变化时，
    /// 按会话键后缀找回同一条底层 `context_id` 的真实会话。
    pub async fn list_names(&self) -> Result<Vec<String>, StoreError> {
        match &self.inner {
            #[cfg(feature = "store")]
            Inner::Sqlite(_) => {
                let conn = self.conn.clone().ok_or_else(|| {
                    StoreError::Open(io::Error::other("sqlite 会话库缺少连接句柄"))
                })?;
                let names = conn
                    .call(|conn| -> tokio_rusqlite::Result<Vec<String>> {
                        let exists: bool = conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='rig_memory_logs')",
                            [],
                            |row| row.get(0),
                        )?;
                        if !exists {
                            return Ok(Vec::new());
                        }
                        let mut stmt = conn.prepare("SELECT name FROM rig_memory_logs")?;
                        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                        let mut out = Vec::new();
                        for r in rows {
                            out.push(r?);
                        }
                        Ok(out)
                    })
                    .await
                    .map_err(|error| StoreError::Open(io::Error::other(error.to_string())))?;
                Ok(names)
            }
            #[cfg(feature = "store-dir")]
            Inner::Dir(_) => Ok(Vec::new()),
        }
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

/// 建父目录：Unix 上新建目录为 0700，Windows 按默认 ACL。
#[cfg(feature = "store")]
async fn ensure_private_parent(path: &Path) -> Result<(), StoreError> {
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };
    let parent = parent.to_path_buf();
    tokio::task::spawn_blocking(move || create_private_dir(&parent))
        .await
        .map_err(|error| StoreError::Open(io::Error::other(error)))?
        .map_err(StoreError::Open)
}

/// 建目录（已存在不报错）；Unix 上新建目录收紧到 0700。
#[cfg(any(feature = "store", feature = "store-dir"))]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

#[cfg(all(test, feature = "store"))]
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

    #[cfg(unix)]
    #[tokio::test]
    async fn 新建目录与库文件权限收紧() {
        use std::os::unix::fs::PermissionsExt;

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let base =
            std::env::temp_dir().join(format!("the-iris-store-perm-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let path = base.join("nested/dir/infer.db");

        let store = SessionStore::open(&path).await.unwrap();
        drop(store);
        let dir_mode = std::fs::metadata(base.join("nested"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            dir_mode & 0o077,
            0,
            "新建父目录应只给当前用户: {dir_mode:o}"
        );
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "新会话库文件应只给当前用户");
        let _ = std::fs::remove_dir_all(&base);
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
        assert!(reopened.load("别处").await.unwrap().is_empty());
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
        assert!(store.load("carol").await.unwrap().is_empty());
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

    /// 两个写入者先后基于同一份旧读取保存：后写的一方被 rig-memory 拒绝，
    /// 不静默覆盖先写的。
    #[cfg(feature = "store")]
    #[tokio::test]
    async fn 并发写冲突报_changed() {
        let path = temp_db("conflict");
        let _ = std::fs::remove_file(&path);
        let left = SessionStore::open(&path).await.unwrap();
        let right = SessionStore::open(&path).await.unwrap();

        let base = Context::from_messages([Message::user("一")]).await;
        left.save("chat", &base).await.unwrap();

        // 另一个写入者读到同一份日志后，这边先追加一条。
        let mut stale = right.inner.load("chat").await.unwrap();
        let mut fresh = base.clone();
        fresh.push(Message::assistant("二")).await;
        left.save("chat", &fresh).await.unwrap();

        // 基于旧读取的保存被拒绝。
        stale.extend([Message::user("别处的三")]);
        let error = right.inner.save("chat", &mut stale).await.unwrap_err();
        assert!(
            matches!(error, SessionError::Changed { ref log } if log == "chat"),
            "实际: {error:?}"
        );
        assert_eq!(
            left.load("chat").await.unwrap(),
            fresh,
            "先写的内容不能被覆盖"
        );

        // 两个写入者都从空日志开始：后写的一方也报冲突。
        let mut newcomer = right.inner.load("fresh").await.unwrap();
        left.save("fresh", &base).await.unwrap();
        newcomer.extend([Message::user("另一个人")]);
        let error = right.inner.save("fresh", &mut newcomer).await.unwrap_err();
        assert!(
            matches!(error, SessionError::Changed { ref log } if log == "fresh"),
            "实际: {error:?}"
        );
        assert_eq!(left.load("fresh").await.unwrap(), base);
        let _ = std::fs::remove_file(&path);
    }

    /// 非法会话名（空名、带 `/`、`.`/`..`）被 rig-memory 拒绝。
    #[tokio::test]
    async fn 非法会话名被拒() {
        let path = temp_db("bad-name");
        let _ = std::fs::remove_file(&path);
        let store = SessionStore::open(&path).await.unwrap();
        let context = Context::from_messages([Message::user("你好")]).await;
        let invalid_input = |error: &StoreError| {
            matches!(
                error,
                StoreError::Session(SessionError::Io(io_error))
                    if io_error.kind() == std::io::ErrorKind::InvalidInput
            )
        };
        for name in ["", "a/b", "../up", ".", ".."] {
            let saved = store.save(name, &context).await.unwrap_err();
            assert!(invalid_input(&saved), "保存 {name:?} 应被拒: {saved:?}");
            let loaded = store.load(name).await.unwrap_err();
            assert!(invalid_input(&loaded), "加载 {name:?} 应被拒: {loaded:?}");
        }
        // 正常名字照常能存。
        store.save("chat", &context).await.unwrap();
        assert_eq!(store.load("chat").await.unwrap(), context);
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(all(test, feature = "store-dir"))]
mod dir_tests {
    use super::*;
    use rig_core::completion::Message;

    /// 纯文件目录存储（rig-memory 的 DirStore）：读写、覆盖与重启后重开一致。
    #[cfg(feature = "store-dir")]
    #[tokio::test]
    async fn 目录存储读写与重开一致() {
        let dir = std::env::temp_dir().join(format!(
            "the-iris-store-dir-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = SessionStore::open_dir(&dir).unwrap();
        assert!(store.load("chat").await.unwrap().is_empty());

        let first = Context::from_messages([
            Message::system("规则"),
            Message::user("你好"),
            Message::assistant("你好。"),
        ])
        .await;
        store.save("chat", &first).await.unwrap();
        assert_eq!(store.load("chat").await.unwrap(), first);

        let mut appended = first.clone();
        appended.push(Message::assistant("还有")).await;
        store.save("chat", &appended).await.unwrap();

        // 重开目录读回同一份内容；日志写成 logs/chat.jsonl。
        let reopened = SessionStore::open_dir(&dir).unwrap();
        assert_eq!(reopened.load("chat").await.unwrap(), appended);
        assert!(dir.join("logs").join("chat.jsonl").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[cfg(all(test, feature = "store"))]
    mod list_names_tests {
        use super::*;

        #[tokio::test]
        async fn list_names_返回已保存的会话键名() {
            let dir = std::env::temp_dir().join(format!(
                "core-store-list-names-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let store = SessionStore::open(dir.join("s.db")).await.unwrap();
            assert!(
                store.list_names().await.unwrap().is_empty(),
                "新库未建表时也返回空列表"
            );
            let mut ctx = Context::new();
            ctx.push(Message::user("你好")).await;
            store.save("tok!iris!ctx-1", &ctx).await.unwrap();
            store.save("uid:1000!iris!ctx-2", &ctx).await.unwrap();
            let mut names = store.list_names().await.unwrap();
            names.sort();
            assert_eq!(
                names,
                vec![
                    "tok!iris!ctx-1".to_string(),
                    "uid:1000!iris!ctx-2".to_string()
                ]
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
