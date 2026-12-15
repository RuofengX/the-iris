//! 文件存储：写入按时间间隔落盘，不做后台任务。

use std::future::Future;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Instant;

use tokio::fs::OpenOptions;
use tokio::io::AsyncWriteExt;

use super::{FILE_FLUSH_INTERVAL, TextStore};

/// 文件存储。
///
/// 读直接取内存里的副本。每次写入都检查距上次落盘的间隔：超过
/// [`FILE_FLUSH_INTERVAL`] 就立刻写出，没超过就先留在内存，等下一次写入。
/// 追加只写增量；内容被截断过就整份重写。
///
/// 进程退出前要落盘的内容，用 [`TextStore::flush`] 明确写一次。
/// 存储被丢弃时也会把没落盘的部分同步写出去，所以正常作用域结束时不会丢。
pub struct FileStore {
    text: String,
    path: PathBuf,
    /// 已经写进文件的字节数。
    written: usize,
    /// 上次落盘的时刻。
    last_write: Option<Instant>,
}

impl FileStore {
    /// 打开文件当存储。文件不存在时内容为空，第一次写入才创建。
    pub async fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let text = match tokio::fs::read_to_string(&path).await {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        Ok(Self {
            written: text.len(),
            text,
            path,
            last_write: None,
        })
    }

    /// 底层文件的路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 距上次落盘是否已经超过间隔。还没落过盘时总是到点。
    fn due(&self) -> bool {
        self.last_write
            .is_none_or(|last| last.elapsed() >= FILE_FLUSH_INTERVAL)
    }

    /// 到点就落盘。
    async fn write_if_due(&mut self) -> io::Result<()> {
        if self.due() {
            self.write_now().await?;
        }
        Ok(())
    }

    /// 把还没落盘的部分写出去。截断过就整份重写。
    ///
    /// 没有变化时不算一次落盘，`last_write` 保持原样，所以打开文件后的
    /// 第一次真实写入仍然立刻落盘。
    async fn write_now(&mut self) -> io::Result<()> {
        if self.written == self.text.len() {
            return Ok(());
        }

        if self.written < self.text.len() {
            if let Some(parent) = self.path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .await?;
            file.write_all(&self.text.as_bytes()[self.written..])
                .await?;
            file.flush().await?;
        } else {
            tokio::fs::write(&self.path, &self.text).await?;
        }

        self.written = self.text.len();
        self.last_write = Some(Instant::now());
        Ok(())
    }
}

impl Drop for FileStore {
    /// 丢弃时把还没落盘的部分同步写出去。
    ///
    /// `Drop` 不能 await，这里用同步写。对话文本通常只有几十 KB，代价可以忽略。
    /// 失败无法上报，只能忽略；要确认落盘请显式调用 [`TextStore::flush`]。
    fn drop(&mut self) {
        if self.written == self.text.len() {
            return;
        }

        if self.written < self.text.len() {
            if let Some(parent) = self.path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
            {
                let _ = file.write_all(&self.text.as_bytes()[self.written..]);
                let _ = file.flush();
            }
        } else {
            let _ = std::fs::write(&self.path, &self.text);
        }

        self.written = self.text.len();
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
        async move {
            // 写盘失败不能在这里上报，下一次写入或显式 flush 会再试。
            let _ = self.write_if_due().await;
        }
    }

    fn truncate(&mut self, len: usize) -> impl Future<Output = ()> + Send {
        let len = self.text.floor_char_boundary(len.min(self.text.len()));
        self.text.truncate(len);
        async move {
            let _ = self.write_if_due().await;
        }
    }

    async fn flush(&mut self) -> io::Result<()> {
        self.write_now().await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("{name}.{}.{id}", std::process::id()))
    }

    /// 等过落盘间隔，让下一次写入到点。
    async fn wait_interval() {
        tokio::time::sleep(FILE_FLUSH_INTERVAL + Duration::from_millis(60)).await;
    }

    #[tokio::test]
    async fn 首次写入立刻落盘() {
        let path = temp_path("the-iris-file-first.txt");
        let _ = tokio::fs::remove_file(&path).await;

        let mut store = FileStore::open(&path).await.unwrap();
        store.push_str("第一行\n").await;
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "第一行\n");

        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn 间隔内的写入留在内存() {
        let path = temp_path("the-iris-file-window.txt");
        let _ = tokio::fs::remove_file(&path).await;

        let mut store = FileStore::open(&path).await.unwrap();
        store.push_str("第一行\n").await;
        store.push_str("第二行\n").await;
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "第一行\n",
            "间隔内的写入先不写盘"
        );
        assert_eq!(store.as_str(), "第一行\n第二行\n", "内存里是全的");

        wait_interval().await;
        store.push_str("第三行\n").await;
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "第一行\n第二行\n第三行\n"
        );

        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn 显式落盘不受间隔限制() {
        let path = temp_path("the-iris-file-flush.txt");
        let _ = tokio::fs::remove_file(&path).await;

        let mut store = FileStore::open(&path).await.unwrap();
        store.push_str("甲乙丙\n").await;
        store.push_str("丁\n").await;
        store.flush().await.unwrap();
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "甲乙丙\n丁\n"
        );

        store.truncate(3).await;
        store.flush().await.unwrap();
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "甲");

        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn 丢弃时把没落盘的写出去() {
        let path = temp_path("the-iris-file-drop.txt");
        let _ = tokio::fs::remove_file(&path).await;

        let mut store = FileStore::open(&path).await.unwrap();
        store.push_str("第一行\n").await;
        store.push_str("第二行\n").await;
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "第一行\n",
            "第二条还在内存里"
        );

        drop(store);
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "第一行\n第二行\n",
            "丢弃时补齐"
        );

        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn 重新打开读到旧内容() {
        let path = temp_path("the-iris-file-reopen.txt");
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
