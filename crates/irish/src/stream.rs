//! AI 输出的顺序流式辅助：文本对齐、终端行状态与进度格式。
//!
//! `-p/--print` 与双冒号本机模式都不进 raw mode，模型文本直接写到 stdout；
//! [`LineWriter`] 记录当前是否停在行首，让模型输出、本机 shell 命令输出与进度行
//! 之间不会粘在一起。`-p` 模式的标准输出只留最终回答，本机 shell 的命令回显与
//! 输出走 [`LineWriter::stderr`]，不混进 stdout；交互 `::` 两者共用同一个 stdout
//! 写出器，才能在终端上按时间顺序交错。

use std::io::Write;
use std::sync::{Arc, Mutex};

use crate::chat::Update;

/// 底层写出回调（测试可换成内存缓冲）。
type WriteSink = Arc<dyn Fn(&[u8]) + Send + Sync>;
/// 回答文本增量回调（`SequentialPrinter` 需要能跨任务传）。
type TextSink = Box<dyn FnMut(&str) + Send>;

/// 串行写 stdout 并记录是否停在行首的输出器。
#[derive(Clone)]
pub struct LineWriter {
    at_line_start: Arc<Mutex<bool>>,
    write: WriteSink,
}

impl LineWriter {
    /// 写标准输出，每次写完都 flush。
    pub fn stdout() -> Self {
        Self::with_sink(|bytes| {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(bytes);
            let _ = out.flush();
        })
    }

    /// 写标准错误，每次写完都 flush。
    ///
    /// 给 `-p/--print` 的本机 shell MCP 用：命令回显与命令输出写 stderr，stdout
    /// 只留最终回答。
    pub fn stderr() -> Self {
        Self::with_sink(|bytes| {
            let mut err = std::io::stderr().lock();
            let _ = err.write_all(bytes);
            let _ = err.flush();
        })
    }

    /// 自定义写出目标（测试用）。
    pub fn with_sink(write: impl Fn(&[u8]) + Send + Sync + 'static) -> Self {
        Self {
            at_line_start: Arc::new(Mutex::new(true)),
            write: Arc::new(write),
        }
    }

    /// 原样写字节，并更新行首状态。
    pub fn write_bytes(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut at_line_start = self
            .at_line_start
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (self.write)(bytes);
        *at_line_start = bytes.ends_with(b"\n");
    }

    /// 写一段字符串。
    pub fn write_str(&self, text: &str) {
        self.write_bytes(text.as_bytes());
    }

    /// 如果当前不在行首，先补一个换行。
    pub fn ensure_newline(&self) {
        let mut at_line_start = self
            .at_line_start
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !*at_line_start {
            (self.write)(b"\n");
            *at_line_start = true;
        }
    }

    /// 写一整行：不在行首先换行，末尾没换行也补上。
    pub fn write_line(&self, text: &str) {
        let mut at_line_start = self
            .at_line_start
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !*at_line_start {
            (self.write)(b"\n");
        }
        (self.write)(text.as_bytes());
        if !text.ends_with('\n') {
            (self.write)(b"\n");
        }
        *at_line_start = true;
    }

    /// 当前是否停在行首。
    pub fn at_line_start(&self) -> bool {
        *self
            .at_line_start
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

/// 让最终看到的文本与服务端最终 artifact 对齐的写出器。
///
/// 终端写出去了就改不了，所以这里只能“对齐”：增量按顺序写；整段替换是已写
/// 内容的延伸就只补差额，否则先停下增量、等收尾按最终文本补齐。
///
/// 这套对齐规则在 `-p/--print` 与双冒号顺序输出里共用，不重写两份。
pub struct Printed<F: FnMut(&str)> {
    sink: F,
    /// 已经写到标准输出的文本。
    written: String,
    /// 收到过与已写内容对不上的整段替换：先不接增量，等收尾对齐。
    diverged: bool,
}

impl<F: FnMut(&str)> Printed<F> {
    /// 用给定的写出回调建对齐器。
    pub fn new(sink: F) -> Self {
        Self {
            sink,
            written: String::new(),
            diverged: false,
        }
    }

    /// 把一段文本写出去，并记住已经写到哪里。
    fn write(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        (self.sink)(text);
        self.written.push_str(text);
    }

    /// 回答文本增量；已经跑偏时不接在旧内容后面。
    pub fn text(&mut self, delta: &str) {
        if !self.diverged {
            self.write(delta);
        }
    }

    /// 整段替换：是已写内容的延伸就只补新增部分，否则记下跑偏。
    pub fn replace(&mut self, text: &str) {
        match text.strip_prefix(self.written.as_str()).map(str::to_string) {
            Some(suffix) => {
                self.diverged = false;
                self.write(&suffix);
            }
            None => self.diverged = true,
        }
    }

    /// 收尾：按服务端最终 artifact 文本对齐。
    ///
    /// 能补差额就补（已写内容是最终文本的前缀）；对不上时已流出去的内容
    /// 改不了，另起一行把最终文本补上，保证最后看到的就是最终文本。
    pub fn settle(&mut self, final_text: &str) {
        match final_text
            .strip_prefix(self.written.as_str())
            .map(str::to_string)
        {
            Some(suffix) => self.write(&suffix),
            None if final_text != self.written => {
                (self.sink)("\n");
                self.written.clear();
                self.write(final_text);
            }
            None => {}
        }
        self.diverged = false;
    }

    /// 已经写出去的文本。
    pub fn written(&self) -> &str {
        &self.written
    }
}

/// 双冒号本机模式的顺序输出器。
///
/// 模型文本增量直接写终端；进度压成一行；思考不占主输出。
/// 本机 shell 工具自己的输出走同一个 [`LineWriter`]，所以两边按发生顺序交错。
pub struct SequentialPrinter {
    line: LineWriter,
    printed: Printed<TextSink>,
}

impl SequentialPrinter {
    /// 绑定一个共享行输出器。
    pub fn new(line: LineWriter) -> Self {
        let sink_line = line.clone();
        let sink: TextSink = Box::new(move |text: &str| sink_line.write_str(text));
        Self {
            line,
            printed: Printed::new(sink),
        }
    }

    /// 收一条聊天更新。
    pub fn apply(&mut self, update: Update) {
        match update {
            Update::Text(delta) => self.printed.text(&delta),
            Update::Replace(text) => self.printed.replace(&text),
            // 思考不占主输出；需要看思考时用 `-p` 以外的界面。
            Update::Reasoning(_) | Update::ReplaceReasoning(_) => {}
            Update::Progress(text) => {
                let text = progress_text(&text);
                if !text.is_empty() {
                    self.line.write_line(&format!("[{text}]"));
                }
            }
        }
    }

    /// 写一行给用户看的提示（不是模型输出）。
    pub fn notice(&self, text: &str) {
        self.line.write_line(text);
    }

    /// 收尾：按最终回答对齐。
    pub fn settle(&mut self, final_text: &str) {
        self.printed.settle(final_text);
    }

    /// 已经写出去的回答文本。
    pub fn written(&self) -> &str {
        self.printed.written()
    }

    /// 保证输出停在行首，回到 shell 提示符前调用。
    pub fn ensure_newline(&self) {
        self.line.ensure_newline();
    }
}

/// 进度压成一行：压掉所有多余空白。
pub fn progress_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用一个缓冲记下实际写出去的内容。
    fn printed() -> (
        Printed<impl FnMut(&str)>,
        std::rc::Rc<std::cell::RefCell<String>>,
    ) {
        let buffer = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let sink = {
            let buffer = std::rc::Rc::clone(&buffer);
            move |text: &str| buffer.borrow_mut().push_str(text)
        };
        (Printed::new(sink), buffer)
    }

    #[test]
    fn 整段替换是已写出内容的延伸时只补差额() {
        let (mut out, buffer) = printed();
        out.text("回声：");
        out.replace("回声：你好");
        out.replace("回声：你好呀");
        assert_eq!(*buffer.borrow(), "回声：你好呀");
        assert_eq!(out.written(), "回声：你好呀");
    }

    #[test]
    fn 替换对不上时收尾把最终文本补上() {
        let (mut out, buffer) = printed();
        out.text("半截");
        // 服务端整段改成另一份内容：已流出去的改不了，先停下增量。
        out.replace("旧内容");
        out.text("不能再接在旧内容后面");
        assert_eq!(*buffer.borrow(), "半截");
        assert_eq!(out.written(), "半截");
        out.settle("完整最终答案");
        assert_eq!(*buffer.borrow(), "半截\n完整最终答案");
        assert_eq!(out.written(), "完整最终答案");
    }

    #[test]
    fn 收尾时最终文本是已写出内容的延伸只补差额() {
        let (mut out, buffer) = printed();
        out.text("回声：");
        out.settle("回声：你好");
        assert_eq!(*buffer.borrow(), "回声：你好");
        // 最终文本与已写内容一致时不再重复输出。
        out.settle("回声：你好");
        assert_eq!(*buffer.borrow(), "回声：你好");
    }

    #[test]
    fn 没输出过时收尾直接输出最终文本() {
        let (mut out, buffer) = printed();
        out.settle("最终答案");
        assert_eq!(*buffer.borrow(), "最终答案");
    }

    #[test]
    fn 取消不调用收尾_已流出的内容不变() {
        let (mut out, buffer) = printed();
        out.text("半截");
        // 取消路径不 settle；已写出去的内容保持原样，不会被旧内容覆盖。
        assert_eq!(*buffer.borrow(), "半截");
        assert_eq!(out.written(), "半截");
    }

    fn capture_line() -> (LineWriter, Arc<Mutex<Vec<u8>>>) {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let sink_buffer = Arc::clone(&buffer);
        let line = LineWriter::with_sink(move |bytes| {
            sink_buffer.lock().unwrap().extend_from_slice(bytes);
        });
        (line, buffer)
    }

    fn captured(buffer: &Arc<Mutex<Vec<u8>>>) -> String {
        String::from_utf8(buffer.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn 行状态在写文本与补换行之间切换() {
        let (line, buffer) = capture_line();
        assert!(line.at_line_start());
        line.write_str("半行");
        assert!(!line.at_line_start());
        line.ensure_newline();
        assert!(line.at_line_start());
        // 已经在行首时不重复补空行。
        line.ensure_newline();
        assert_eq!(captured(&buffer), "半行\n");

        line.write_line("进度");
        assert_eq!(captured(&buffer), "半行\n进度\n");
    }

    #[test]
    fn 模型文本与工具输出交界处自动补换行() {
        let (line, buffer) = capture_line();
        let mut printer = SequentialPrinter::new(line.clone());
        printer.apply(Update::Text("我先看看".into()));
        // 本机 shell 命令开始：先补换行，再写提示符与命令。
        line.write_line("$ hostname");
        line.write_bytes(b"myhost");
        // 命令输出没有换行结尾时补换行，后续模型文本不会粘在输出后面。
        line.ensure_newline();
        printer.apply(Update::Text("主机名是 myhost。".into()));
        printer.ensure_newline();
        assert_eq!(
            captured(&buffer),
            "我先看看\n$ hostname\nmyhost\n主机名是 myhost。\n"
        );
    }

    #[test]
    fn 进度压成一行并带方括号输出() {
        let (line, buffer) = capture_line();
        let mut printer = SequentialPrinter::new(line);
        printer.apply(Update::Progress("工具  shell\n完成".into()));
        assert_eq!(captured(&buffer), "[工具 shell 完成]\n");
        assert_eq!(progress_text("  "), "");
        // 思考不占主输出。
        printer.apply(Update::Reasoning("先想一下".into()));
        assert_eq!(captured(&buffer), "[工具 shell 完成]\n");
    }
}
