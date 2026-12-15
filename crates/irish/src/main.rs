//! irish：交互 shell，也是 AI 聊天入口。
//!
//! 默认执行普通命令（外壳内核直接复用 brush）；要聊 AI 就写引导符：
//! `! 问题` 问沙盒里的智能体，`^ 问题` 在本机直接问，`$ 命令` 显式按 shell 命令
//! 执行，`?` 在默认命令与默认聊天之间切换。AI 聊天通过 A2A 调 `infer`，irish
//! 自己不跑模型、不持密钥。
//!
//! `-c`、脚本、非 TTY 与登录壳全部只走 shell，不解析 AI 前缀。

use std::io::{IsTerminal, Write};

use iris_core::Cancel;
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

    let mut printed = false;
    let result = chat
        .ask(guide, &prompt, &cancel, |update| match update {
            Update::Text(delta) => {
                print!("{delta}");
                let _ = std::io::stdout().flush();
                printed = true;
            }
            // 已经流出去的文本改不了；只有还没输出过时才能直接打印整段。
            Update::Replace(text) => {
                if !printed && !text.is_empty() {
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                    printed = true;
                }
            }
            Update::Progress(_) => {}
        })
        .await;
    watcher.abort();

    match result {
        Ok(turn) => {
            if printed {
                println!();
            } else if !turn.text.is_empty() {
                println!("{}", turn.text);
            }
            if turn.completed() {
                0
            } else {
                eprintln!("这一轮没有正常完成：{}", state_name(&turn));
                1
            }
        }
        Err(ChatError::Cancelled) => {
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

