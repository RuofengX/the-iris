//! 上下文的文本存储：内存与文件两种。
//!
//! 上下文只要求底层做到四件事：读全文、整体替换、量字节数、落盘。
//! 任何做到这四件的类型都能当底层。本模块给出两个现成的选择：
//! [`MemoryStore`] 把文本放在内存里，[`FileStore`] 把它放在文件里。
//! `String` 也实现了这套接口，是最省事的一种。

use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// 上下文的底层文本存储。
pub trait TextStore {
    /// 全部文本。
    fn as_str(&self) -> &str;

    /// 用 `text` 整体替换现有内容。
    fn replace(&mut self, text: &str);

    /// 字节数。
    fn len(&self) -> usize;

    /// 是否没有任何内容。
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 把内容落到持久层。内存存储不做任何事。
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl TextStore for String {
    fn as_str(&self) -> &str {
        String::as_str(self)
    }

    fn replace(&mut self, text: &str) {
        self.clear();
        self.push_str(text);
    }

    fn len(&self) -> usize {
        String::len(self)
    }
}

/// 内存存储：一段 `String` 加一个读写位置。
///
/// 偏移量按字节计算。写入只接受合法 UTF-8。
/// 位置不在字符边界时写入报 `InvalidInput`，文本不会被破坏。
/// 读取按字节流语义工作，一次读取可能切开一个多字节字符。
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

    /// 用现成文本建存储，位置停在末尾，方便继续追加。
    pub fn from_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let pos = text.len();
        Self { text, pos }
    }

    /// 全部文本。
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// 全部字节。
    pub fn as_bytes(&self) -> &[u8] {
        self.text.as_bytes()
    }

    /// 当前读写位置，单位是字节。
    pub fn position(&self) -> u64 {
        self.pos as u64
    }

    /// 文本长度，单位是字节。
    pub fn len(&self) -> usize {
        self.text.len()
    }

    /// 是否没有任何内容。
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// 清空内容，位置回到起点。
    pub fn clear(&mut self) {
        self.text.clear();
        self.pos = 0;
    }

    /// 截断到 `len` 字节。`len` 必须落在字符边界上。
    pub fn truncate(&mut self, len: usize) -> io::Result<()> {
        if !self.text.is_char_boundary(len) {
            return Err(invalid_input("截断位置不在字符边界"));
        }
        self.text.truncate(len);
        self.pos = self.pos.min(len);
        Ok(())
    }

    /// 把整段文本换掉，位置移到末尾。
    pub fn replace_with(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.pos = self.text.len();
    }
}

impl Write for MemoryStore {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let chunk = std::str::from_utf8(buf).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "写入内容不是合法 UTF-8".to_string(),
            )
        })?;
        if self.pos > self.text.len() {
            return Err(invalid_input("写入位置超出文本末尾"));
        }
        if !self.text.is_char_boundary(self.pos) {
            return Err(invalid_input("写入位置不在字符边界"));
        }
        let end = (self.pos + chunk.len()).min(self.text.len());
        if !self.text.is_char_boundary(end) {
            return Err(invalid_input("覆盖范围切开了字符"));
        }
        self.text.replace_range(self.pos..end, chunk);
        self.pos += chunk.len();
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for MemoryStore {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let bytes = self.text.as_bytes();
        let available = bytes.len().saturating_sub(self.pos);
        let count = available.min(out.len());
        out[..count].copy_from_slice(&bytes[self.pos..self.pos + count]);
        self.pos += count;
        Ok(count)
    }
}

impl Seek for MemoryStore {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let end = self.text.len() as i128;
        let current = self.pos as i128;
        let target = match from {
            SeekFrom::Start(offset) => offset as i128,
            SeekFrom::Current(offset) => current + offset as i128,
            SeekFrom::End(offset) => end + offset as i128,
        };
        if target < 0 {
            return Err(invalid_input("位置不能为负"));
        }
        self.pos = target as usize;
        Ok(self.pos as u64)
    }
}

impl TextStore for MemoryStore {
    fn as_str(&self) -> &str {
        MemoryStore::as_str(self)
    }

    fn replace(&mut self, text: &str) {
        self.replace_with(text);
    }

    fn len(&self) -> usize {
        MemoryStore::len(self)
    }
}

/// 文件存储：文件内容缓存在内存，改动经 [`TextStore::flush`] 落盘。
///
/// 打开时读入现有内容，文件不存在就当空文件。替换只改内存，
/// 所以一次推理中途不会反复写盘；要持久化时调 `Context::flush`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStore {
    path: PathBuf,
    text: String,
}

impl FileStore {
    /// 打开文件当底层。文件不存在时内容为空，第一次落盘才创建文件。
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        Ok(Self { path, text })
    }

    /// 底层文件的路径。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl TextStore for FileStore {
    fn as_str(&self) -> &str {
        &self.text
    }

    fn replace(&mut self, text: &str) {
        self.text.clear();
        self.text.push_str(text);
    }

    fn len(&self) -> usize {
        self.text.len()
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&self.path, &self.text)
    }
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 内存存储逐字节读取与定位() {
        let mut store = MemoryStore::from_text("第一行\n第二行\n");
        assert_eq!(store.position(), 20);
        store.rewind().unwrap();

        let mut line = String::new();
        // Read 与 Write 都提供 by_ref，这里显式选 Read。
        let mut head = Read::by_ref(&mut store).take(10);
        head.read_to_string(&mut line).unwrap();
        assert_eq!(line, "第一行\n");
        assert_eq!(store.position(), 10);

        store.seek(SeekFrom::End(-1)).unwrap();
        let mut tail = String::new();
        store.read_to_string(&mut tail).unwrap();
        assert_eq!(tail, "\n");
    }

    #[test]
    fn 内存存储写入与覆盖() {
        let mut store = MemoryStore::new();
        store.write_all("第一".as_bytes()).unwrap();
        store.write_all("行".as_bytes()).unwrap();
        assert_eq!(store.as_str(), "第一行");

        store.seek(SeekFrom::Start(0)).unwrap();
        store.write_all("次".as_bytes()).unwrap();
        assert_eq!(store.as_str(), "次一行");

        store.seek(SeekFrom::Start(1)).unwrap();
        assert!(store.write_all("x".as_bytes()).is_err());
        assert_eq!(store.as_str(), "次一行");
    }

    #[test]
    fn 内存存储替换与截断() {
        let mut store = MemoryStore::from_text("第一行\n第二行\n");
        store.truncate(9).unwrap();
        assert_eq!(store.as_str(), "第一行");
        assert_eq!(store.position(), 9);

        assert!(store.truncate(10).is_err());
        assert_eq!(store.as_str(), "第一行");

        TextStore::replace(&mut store, "换过");
        assert_eq!(TextStore::as_str(&store), "换过");
        assert_eq!(store.position(), 6);

        store.clear();
        assert!(store.is_empty());
        assert_eq!(store.position(), 0);
    }

    #[test]
    fn 文件存储落盘与重开() {
        let path = std::env::temp_dir().join("the-iris-file-store.txt");
        let _ = fs::remove_file(&path);

        let mut store = FileStore::open(&path).unwrap();
        assert_eq!(TextStore::as_str(&store), "");
        assert!(!path.exists());

        TextStore::replace(&mut store, "第一行\n");
        assert!(!path.exists(), "替换只改内存，不写盘");

        store.flush().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "第一行\n");

        let reopened = FileStore::open(&path).unwrap();
        assert_eq!(TextStore::as_str(&reopened), "第一行\n");
        assert_eq!(reopened.path(), path.as_path());

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn 字符串也是存储() {
        let mut store = String::new();
        TextStore::replace(&mut store, "甲");
        store.push('乙');
        assert_eq!(TextStore::as_str(&store), "甲乙");
        assert_eq!(TextStore::len(&store), 6);
        store.flush().unwrap();
    }
}
