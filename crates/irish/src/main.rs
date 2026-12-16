//! irish：交互 shell，也是 AI 聊天入口。
//!
//! 默认执行普通命令（外壳内核直接复用 brush）；要聊 AI 就写引导符：
//! `! 问题` 问沙盒里的智能体，`^ 问题` 在本机直接问，`$ 命令` 显式按 shell 命令
//! 执行，`?` 在默认命令与默认聊天之间切换。AI 聊天通过 A2A 调 `infer`，irish
//! 自己不跑模型、不持密钥。
//!
//! `-c`、脚本、非 TTY 与登录壳全部只走 shell，不解析 AI 前缀。

use std::io::{IsTerminal, Write};

use core::Cancel;
use irish::chat::{Chat, ChatError, Turn, Update};
use irish::cli::{self, Invocation};
use irish::config::Config;
use irish::route::Guide;
use irish::shell::{self, Settings};

#[tokio::main]
async fn main() {
    std::process::exit(run().await);
}

/// 解析命令行并分发；返回值就是进程退出码。
async fn run() -> i32 {
    let argv: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let argv0 = argv.first().cloned().unwrap_or_else(|| "irish".to_string());

    let invocation = match cli::parse(&argv) {
        Ok(invocation) => invocation,
        Err(error) => {
            eprintln!("irish: {error}");
            eprint!("{}", cli::USAGE);
            return 2;
        }
    };

    match invocation {
        Invocation::Help => {
            print!("{}", cli::USAGE);
            0
        }
        Invocation::Version => {
            println!("irish {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Invocation::Command {
            command,
            name,
            args,
            login,
        } => {
            // `-c` 后面第一个非选项是 `$0`；没给就用启动时的名字。
            let settings = Settings::new(login, name.unwrap_or(argv0), args);
            outcome(shell::run_command(settings, &command).await)
        }
        Invocation::Script { path, args, login } => {
            let settings = Settings::new(login, argv0, Vec::new());
            outcome(shell::run_script(settings, &path, args).await)
        }
        Invocation::Stdin { args, login } => read_stdin(login, argv0, args).await,
        Invocation::Interactive { login } => {
            if std::io::stdin().is_terminal() {
                irish::interactive::run(login, argv0).await
            } else {
                // 非 TTY 不启用 AI 前缀，按读标准输入处理。
                read_stdin(login, argv0, Vec::new()).await
            }
        }
        Invocation::Ask { prompt, guide } => ask_once(prompt, guide).await,
    }
}

/// 把 shell 运行结果（或错误）换成退出码。
fn outcome(result: Result<i32, Box<dyn std::error::Error>>) -> i32 {
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("irish: {error}");
            1
        }
    }
}

/// 从标准输入读命令跑一遍（非交互，不解析 AI 前缀）。
async fn read_stdin(login: bool, name: String, args: Vec<String>) -> i32 {
    let mut input = String::new();
    if let Err(error) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input) {
        eprintln!("irish: 读标准输入失败：{error}");
        return 1;
    }
    let settings = Settings::new(login, name, args);
    outcome(shell::run_stdin(settings, &input).await)
}

/// `-p/--print` 的标准输出状态：保证最终看到的是服务端最终 artifact 文本。
///
/// 终端写出去了就改不了，所以这里只能“对齐”：增量按顺序写；整段替换是已写
/// 内容的延伸就只补差额，否则先停下增量、等收尾按最终文本补齐。
struct Printed<F: FnMut(&str)> {
    sink: F,
    /// 已经写到标准输出的文本。
    written: String,
    /// 收到过与已写内容对不上的整段替换：先不接增量，等收尾对齐。
    diverged: bool,
}

impl<F: FnMut(&str)> Printed<F> {
    fn new(sink: F) -> Self {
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
    fn text(&mut self, delta: &str) {
        if !self.diverged {
            self.write(delta);
        }
    }

    /// 整段替换：是已写内容的延伸就只补新增部分，否则记下跑偏。
    fn replace(&mut self, text: &str) {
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
    fn settle(&mut self, final_text: &str) {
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
}

/// `-p/--print`：调一次 AI，答案流式写到标准输出。
async fn ask_once(prompt: String, guide: Guide) -> i32 {
    let config = match Config::load() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("✗ {error}");
            return 1;
        }
    };
    let mut chat = Chat::new(config.a2a);
    if let Err(error) = chat.check(guide) {
        eprintln!("✗ {error}");
        return 1;
    }

    // Ctrl-C 取消远端任务。
    let cancel = Cancel::new();
    let watcher = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                cancel.cancel();
            }
        })
    };

    let mut out = Printed::new(|text: &str| {
        print!("{text}");
        let _ = std::io::stdout().flush();
    });
    let result = chat
        .ask(guide, &prompt, &cancel, |update| match update {
            Update::Text(delta) => out.text(&delta),
            Update::Replace(text) => out.replace(&text),
            // 标准输出只有最终回答：思考与进度不写进去。
            Update::Reasoning(_) | Update::Progress(_) => {}
        })
        .await;
    watcher.abort();

    match result {
        Ok(turn) => {
            out.settle(&turn.text);
            if !out.written.is_empty() {
                println!();
            }
            if turn.completed() {
                0
            } else {
                eprintln!("这一轮没有正常完成：{}", state_name(&turn));
                1
            }
        }
        Err(ChatError::Cancelled) => {
            // 已经流出去的内容保持原样，不再拿任何旧内容去覆盖它。
            if !out.written.is_empty() {
                println!();
            }
            eprintln!("已中断");
            130
        }
        Err(error) => {
            eprintln!("✗ {error}");
            1
        }
    }
}

/// 非正常结束时的状态名。
fn state_name(turn: &Turn) -> String {
    match &turn.state {
        Some(state) => format!("{state:?}"),
        None => "未给出状态".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::Printed;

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
        assert_eq!(out.written, "回声：你好呀");
    }

    #[test]
    fn 替换对不上时收尾把最终文本补上() {
        let (mut out, buffer) = printed();
        out.text("半截");
        // 服务端整段改成另一份内容：已流出去的改不了，先停下增量。
        out.replace("旧内容");
        out.text("不能再接在旧内容后面");
        assert_eq!(*buffer.borrow(), "半截");
        assert_eq!(out.written, "半截");
        out.settle("完整最终答案");
        assert_eq!(*buffer.borrow(), "半截\n完整最终答案");
        assert_eq!(out.written, "完整最终答案");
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
        assert_eq!(out.written, "半截");
    }
}
