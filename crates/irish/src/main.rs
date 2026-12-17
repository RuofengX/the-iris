//! irish：交互 shell，也是 AI 聊天入口。
//!
//! 默认执行普通命令（外壳内核直接复用 brush）；要聊 AI 就在行首写冒号：
//! `: 问题` 问沙盒智能体（把 boxes MCP 配置带给 infer），`:: 问题` 在本机问
//! （把当前交互 shell 包装成本机 MCP 给 infer，工具输出与模型文字按时间先后
//! 在同一个终端交错；全角半角冒号通用）。AI 聊天通过 A2A 调 `infer`，irish
//! 自己不跑模型、不持密钥。本机 MCP 直接开在随机 Unix 套接字上的 Streamable
//! HTTP 端点（`/mcp`），不需要 stdio 子进程桥接。
//!
//! `-c`、脚本、非 TTY 与登录壳全部只走 shell，不解析 AI 前缀。
//! `-p/--print` 的标准输出只有最终回答：思考、进度与本机命令回显/输出都不写进去
//! （本机命令回显与输出走 stderr）。

use std::io::IsTerminal;
use std::sync::Arc;

use core::Cancel;
use core::tool::McpConfig;
use irish::chat::{self, Chat, ChatError, Turn, Update};
use irish::cli::{self, Invocation};
use irish::config::Config;
use irish::host_mcp::HostMcp;
use irish::route::Guide;
use irish::shell::{self, Settings};
use irish::stream::{LineWriter, Printed};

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
///
/// 命令由 shell 自己一条条从标准输入读，不先把标准输入读尽：脚本里的命令
/// （`cat`、`read`）还要从同一个标准输入取数据。
async fn read_stdin(login: bool, name: String, args: Vec<String>) -> i32 {
    let settings = Settings::new(login, name, args);
    outcome(shell::run_stdin(settings).await)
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
    let mut chat = Chat::new(config.a2a.clone());
    if let Err(error) = chat.check(guide) {
        eprintln!("✗ {error}");
        return 1;
    }

    // 本轮 MCP 配置：沙盒带 boxes；本机用临时 brush shell 启动本机 MCP 服务，
    // 退出时由 HostMcp 的 Drop 清理套接字。
    let line = LineWriter::stdout();
    let mut host = None;
    let mcps: Vec<McpConfig> = match guide {
        Guide::Sandbox => match chat::sandbox_mcp(&config.boxes) {
            Ok(mcp) => vec![mcp],
            Err(error) => {
                eprintln!("✗ {error}");
                return 1;
            }
        },
        Guide::Local => {
            let settings = Settings::new(false, "irish".to_string(), Vec::new());
            let shell = match shell::build(settings, false).await {
                Ok(shell) => shell,
                Err(error) => {
                    eprintln!("✗ 启动临时 shell 失败：{error}");
                    return 1;
                }
            };
            let shell = Arc::new(tokio::sync::Mutex::new(shell));
            // `-p` 的标准输出只给最终回答：本机命令的回显与输出走 stderr，
            // 不混进答案；交互模式才和模型文字共用同一个输出器。
            let host_line = LineWriter::stderr();
            match HostMcp::start(shell, &config.host, host_line).await {
                Ok(started) => {
                    // `-p` 的标准输出只给答案，提示写 stderr；交互模式把同一句画在
                    // 回答前（见 `interactive::chat_local`）。
                    if let Some(note) = started.note() {
                        eprintln!("irish：{note}");
                    }
                    host = Some(started);
                }
                Err(error) => {
                    eprintln!("✗ {error}");
                    return 1;
                }
            }
            let socket = host
                .as_ref()
                .expect("刚启动本机 MCP")
                .socket_path()
                .to_path_buf();
            match chat::local_mcp(&socket) {
                Ok(mcp) => vec![mcp],
                Err(error) => {
                    eprintln!("✗ {error}");
                    return 1;
                }
            }
        }
    };
    let _host = host;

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

    let sink_line = line.clone();
    let mut out = Printed::new(move |text: &str| sink_line.write_str(text));
    let result = chat
        .ask_with_mcp(guide, &prompt, &mcps, &cancel, |update| match update {
            Update::Text(delta) => out.text(&delta),
            Update::Replace(text) => out.replace(&text),
            // 标准输出只有最终回答：思考与进度不写进去。
            Update::Reasoning(_) | Update::ReplaceReasoning(_) | Update::Progress(_) => {}
        })
        .await;
    watcher.abort();

    match result {
        Ok(turn) => {
            out.settle(&turn.text);
            line.ensure_newline();
            if turn.completed() {
                0
            } else {
                eprintln!("这一轮没有正常完成：{}", state_name(&turn));
                1
            }
        }
        Err(ChatError::Cancelled) => {
            // 已经流出去的内容保持原样，不再拿任何旧内容去覆盖它。
            line.ensure_newline();
            eprintln!("已中断");
            130
        }
        Err(error) => {
            line.ensure_newline();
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
