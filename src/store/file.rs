//! 文件存储：读走内存里的副本，写交给按固定间隔落盘的后台任务。

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::fs::OpenOptions;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

use super::{FILE_FLUSH_INTERVAL, TextStore};

/// 交给落盘任务的指令。
enum Command {
    /// 追加一段。
    Append(String),
    /// 整份换成这段。
    Rewrite(String),
    /// 立刻落盘，完成后回报。
    Flush(oneshot::Sender<io::Result<()>>),
}

/// 文件存储。
///
/// 打开时读入现有内容，读操作直接取内存里的副本。写操作只改副本，同时把
/// 改动交给后台任务；任务每 [`FILE_FLUSH_INTERVAL`] 落盘一次，追加的部分
/// 只写增量，整份替换过的就重写文件。调用方不用关心落盘时机。
pub struct FileStore {
    text: String,
    path: Arc<PathBuf>,
    commands: mpsc::UnboundedSender<Command>,
}

impl FileStore {
    /// 打开文件当存储。文件不存在时内容为空，第一次落盘才创建。
    pub async fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = Arc::new(path.as_ref().to_path_buf());
        let text = match tokio::fs::read_to_string(path.as_path()).await {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        let (commands, receiver) = mpsc::unbounded_channel();
        spawn_writer(Arc::clone(&path), receiver, text.clone());
        Ok(Self {
            text,
            path,
            commands,
        })
    }

    /// 底层文件的路径。
    pub fn path(&self) -> &Path {
        self.path.as_path()
    }

    fn tell(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

impl TextStore for FileStore {
    fn as_str(&self) -> &str {
        &self.text
    }

    fn len(&self) -> usize {
        self.text.len()
    }

    fn push_str(&mut self, chunk: &str) -> impl Future<Output = ()> + Send {
        self.text.push_str(chunk);
        self.tell(Command::Append(chunk.to_string()));
        async {}
    }

    fn truncate(&mut self, len: usize) -> impl Future<Output = ()> + Send {
        let len = self.text.floor_char_boundary(len.min(self.text.len()));
        self.text.truncate(len);
        self.tell(Command::Rewrite(self.text.clone()));
        async {}
    }

    fn flush(&mut self) -> impl Future<Output = io::Result<()>> + Send {
        let (done, wait) = oneshot::channel();
        self.tell(Command::Flush(done));
        async move {
            wait.await
                .unwrap_or_else(|_| Err(io::Error::other("落盘任务已退出")))
        }
    }
}

/// 起落盘任务。没有 tokio 运行时不启动，写入只留在内存里。
fn spawn_writer(path: Arc<PathBuf>, mut commands: mpsc::UnboundedReceiver<Command>, text: String) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }

    tokio::spawn(async move {
        let mut text = text;
        let mut written = text.len();
        let mut waiters: Vec<oneshot::Sender<io::Result<()>>> = Vec::new();
        let mut ticker = tokio::time::interval(FILE_FLUSH_INTERVAL);

        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(Command::Append(chunk)) => text.push_str(&chunk),
                    Some(Command::Rewrite(full)) => text = full,
                    Some(Command::Flush(done)) => waiters.push(done),
                    None => break,
                },
                _ = ticker.tick() => {
                    let result = write_pending(path.as_path(), &text, &mut written).await;
                    settle(&mut waiters, &result);
                }
            }
        }

        let result = write_pending(path.as_path(), &text, &mut written).await;
        settle(&mut waiters, &result);
    });
}

/// 把还没落盘的部分写出去。截断过就整份重写。
async fn write_pending(path: &Path, text: &str, written: &mut usize) -> io::Result<()> {
    if *written == text.len() {
        return Ok(());
    }

    if *written > text.len() {
        tokio::fs::write(path, text).await?;
    } else {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await?;
        file.write_all(&text.as_bytes()[*written..]).await?;
        file.flush().await?;
    }

    *written = text.len();
    Ok(())
}

/// 把这次落盘的结果交给等待者。
fn settle(waiters: &mut Vec<oneshot::Sender<io::Result<()>>>, result: &io::Result<()>) {
    for waiter in waiters.drain(..) {
        let outcome = match result {
            Ok(()) => Ok(()),
            Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
        };
        let _ = waiter.send(outcome);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(name)
    }

    #[tokio::test]
    async fn 写入由后台任务落盘() {
        let path = temp_path("the-iris-file-store-async.txt");
        let _ = tokio::fs::remove_file(&path).await;

        let mut store = FileStore::open(&path).await.unwrap();
        store.push_str("第一行\n").await;
        store.push_str("第二行\n").await;
        assert_eq!(store.as_str(), "第一行\n第二行\n");
        assert!(!path.exists(), "写入先进副本，等后台任务落盘");

        tokio::time::sleep(FILE_FLUSH_INTERVAL + Duration::from_millis(150)).await;
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "第一行\n第二行\n"
        );

        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn 显式落盘立刻可见() {
        let path = temp_path("the-iris-file-store-flush.txt");
        let _ = tokio::fs::remove_file(&path).await;

        let mut store = FileStore::open(&path).await.unwrap();
        store.push_str("甲乙丙\n").await;
        store.flush().await.unwrap();
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "甲乙丙\n");

        store.truncate(3).await;
        store.push_str("丁\n").await;
        store.flush().await.unwrap();
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "甲丁\n");

        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn 重新打开读到旧内容() {
        let path = temp_path("the-iris-file-store-reopen.txt");
        let _ = tokio::fs::remove_file(&path).await;

        let mut store = FileStore::open(&path).await.unwrap();
        store.push_str("留着\n").await;
        store.flush().await.unwrap();
        drop(store);

        let reopened = FileStore::open(&path).await.unwrap();
        assert_eq!(reopened.as_str(), "留着\n");
        assert_eq!(reopened.path(), path.as_path());

        tokio::fs::remove_file(&path).await.unwrap();
    }
}
