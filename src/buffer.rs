//! 内存中的 UTF-8 文本流，用作上下文与后续持久化的底层缓冲。

use std::io::{self, Read, Seek, SeekFrom, Write};

/// 基于 `String` 的文本流。实现了 `Write`、`Read`、`Seek`。
///
/// 偏移量按字节计算。写入只接受合法 UTF-8。
/// 位置不在字符边界时写入报 `InvalidInput`，文本不会被破坏。
/// 读取按字节流语义工作，一次读取可能切开一个多字节字符。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BufferTextIO {
    text: String,
    pos: usize,
}

impl BufferTextIO {
    /// 空流，位置在起点。
    pub fn new() -> Self {
        Self::default()
    }

    /// 用现成文本建流，位置停在末尾，方便继续追加。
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

impl Write for BufferTextIO {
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

impl Read for BufferTextIO {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let bytes = self.text.as_bytes();
        let available = bytes.len().saturating_sub(self.pos);
        let count = available.min(out.len());
        out[..count].copy_from_slice(&bytes[self.pos..self.pos + count]);
        self.pos += count;
        Ok(count)
    }
}

impl Seek for BufferTextIO {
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

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 逐字节读取与定位() {
        let mut io = BufferTextIO::from_text("第一行\n第二行\n");
        assert_eq!(io.position(), 20);
        io.rewind().unwrap();

        let mut line = String::new();
        // Read 与 Write 都提供 by_ref，这里显式选 Read。
        let mut head = Read::by_ref(&mut io).take(10);
        head.read_to_string(&mut line).unwrap();
        assert_eq!(line, "第一行\n");
        assert_eq!(io.position(), 10);

        io.seek(SeekFrom::End(-1)).unwrap();
        let mut tail = String::new();
        io.read_to_string(&mut tail).unwrap();
        assert_eq!(tail, "\n");
    }

    #[test]
    fn 写入与覆盖() {
        let mut io = BufferTextIO::new();
        io.write_all("第一".as_bytes()).unwrap();
        io.write_all("行".as_bytes()).unwrap();
        assert_eq!(io.as_str(), "第一行");

        io.seek(SeekFrom::Start(0)).unwrap();
        io.write_all("次".as_bytes()).unwrap();
        assert_eq!(io.as_str(), "次一行");

        io.seek(SeekFrom::Start(1)).unwrap();
        assert!(io.write_all("x".as_bytes()).is_err());
        assert_eq!(io.as_str(), "次一行");
    }

    #[test]
    fn 截断与清空() {
        let mut io = BufferTextIO::from_text("第一行\n第二行\n");
        io.truncate(9).unwrap();
        assert_eq!(io.as_str(), "第一行");
        assert_eq!(io.position(), 9);

        assert!(io.truncate(10).is_err());
        assert_eq!(io.as_str(), "第一行");

        io.clear();
        assert!(io.is_empty());
        assert_eq!(io.position(), 0);
    }
}
