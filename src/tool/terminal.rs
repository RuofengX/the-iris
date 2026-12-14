//! 自带终端会话：PTY 加屏幕模拟，不依赖 tmux 之类的外部程序。
//!
//! 一块伪终端跑子进程，读到的字节交给 `vt100` 的屏幕模拟器。所以取输出时
//! 拿到的是渲染后的屏幕内容，而不是带转义序列的原始字节，和 `capture-pane`
//! 的语义一样。写输入直接写进 PTY，交互式程序照常工作。

use std::io;
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;
use vt100::Parser;

/// 会话窗口的行数。
const ROWS: u16 = 50;

/// 会话窗口的列数。
const COLS: u16 = 160;

/// 可以回看的历史行数。
const SCROLLBACK: usize = 2000;

/// 一个终端会话。
pub struct Terminal {
    /// 往 PTY 写。
    input: Arc<tokio::sync::Mutex<pty_process::OwnedWritePty>>,
    /// 渲染后的屏幕。
    parser: Arc<Mutex<Parser>>,
    child: Child,
}

impl Terminal {
    /// 在一个新 PTY 上启动命令。
    pub fn spawn(command: pty_process::Command) -> io::Result<Self> {
        let (pty, pts) = pty_process::open().map_err(io::Error::other)?;
        pty.resize(pty_process::Size::new(ROWS, COLS))
            .map_err(io::Error::other)?;
        let (mut reader, writer) = pty.into_split();
        let child = command.spawn(pts).map_err(io::Error::other)?;

        let rows = NonZeroU16::new(ROWS).expect("行数不为零");
        let cols = NonZeroU16::new(COLS).expect("列数不为零");
        let parser = Arc::new(Mutex::new(Parser::new(rows, cols, SCROLLBACK)));
        let screen = Arc::clone(&parser);
        tokio::spawn(async move {
            let mut buffer = [0u8; 8192];
            loop {
                match reader.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        if let Ok(mut parser) = screen.lock() {
                            parser.process(&buffer[..count]);
                        }
                    }
                }
            }
        });

        Ok(Self {
            input: Arc::new(tokio::sync::Mutex::new(writer)),
            parser,
            child,
        })
    }

    /// 发一行输入。没带换行就补一个回车。
    pub async fn send(&self, text: &str) -> io::Result<()> {
        let mut input = self.input.lock().await;
        input.write_all(text.as_bytes()).await?;
        if !text.ends_with('\n') {
            input.write_all(b"\r").await?;
        }
        input.flush().await
    }

    /// 发原始字节，不补回车。方向键、Ctrl-C 这类控制序列用它。
    pub async fn send_raw(&self, bytes: &[u8]) -> io::Result<()> {
        let mut input = self.input.lock().await;
        input.write_all(bytes).await?;
        input.flush().await
    }

    /// 当前屏幕的文本。
    pub fn screen(&self) -> String {
        self.parser
            .lock()
            .map(|parser| parser.screen().contents())
            .unwrap_or_default()
    }

    /// 子进程是否还在跑。
    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// 结束子进程。
    pub async fn kill(&mut self) -> io::Result<()> {
        self.child.kill().await
    }
}
