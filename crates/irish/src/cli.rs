//! 命令行解析：照 shell 的习惯，不用 GNU 选项风格。
//!
//! 这里没借用 clap：作为登录 shell，irish 要遵守的是 shell 的约定——`argv[0]`
//! 以 `-` 开头即登录壳、`-lc` 合写、`-c` 后面第一个非选项是 `$0` 剩下的才是
//! 位置参数、`-` 与 `--` 结束选项。clap 面向 GNU 选项风格，这些语义逐个绕开
//! 反而比一个只走一遍参数的小函数难懂。

use crate::route::Guide;

/// 这次启动要干什么。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    /// 打印用法。
    Help,
    /// 打印版本。
    Version,
    /// `-c 命令 [名字 [参数...]]`：跑一段命令就退出，不启用 AI 前缀。
    Command {
        /// 要跑的命令文本。
        command: String,
        /// `-c` 后面的第一个参数，当 `$0`；没给就用启动时的 `argv[0]`。
        name: Option<String>,
        /// 剩下的参数，当 `$1` 起的位置参数。
        args: Vec<String>,
        /// 登录壳。
        login: bool,
    },
    /// `irish 脚本 [参数...]`：跑脚本文件，不启用 AI 前缀。
    Script {
        /// 脚本路径。
        path: String,
        /// 传给脚本的位置参数。
        args: Vec<String>,
        /// 登录壳。
        login: bool,
    },
    /// 从标准输入读命令（`-s` 或 stdin 不是终端），不启用 AI 前缀。
    Stdin {
        /// 位置参数。
        args: Vec<String>,
        /// 登录壳。
        login: bool,
    },
    /// 交互壳。stdin 不是终端时调用方会退回 [`Invocation::Stdin`]。
    Interactive {
        /// 登录壳。
        login: bool,
    },
    /// `-p/--print 问题`：调一次 AI，答案写到标准输出。
    Ask {
        /// 问题。
        prompt: String,
        /// 去哪一侧的智能体。
        guide: Guide,
    },
    /// `irish mcp --socket 路径`：把 stdio 桥接到本机 shell MCP 套接字。
    Mcp {
        /// 本机 MCP 套接字路径。
        socket: String,
    },
}

impl Invocation {
    /// 是不是登录壳。
    pub fn login(&self) -> bool {
        match self {
            Self::Command { login, .. }
            | Self::Script { login, .. }
            | Self::Stdin { login, .. }
            | Self::Interactive { login } => *login,
            _ => false,
        }
    }
}

/// 用法文本。
pub const USAGE: &str = "用法：\n\
  irish                      交互 shell；默认执行普通命令\n\
  irish -c 命令 [名字 [参数]]  跑一段命令就退出\n\
  irish 脚本 [参数...]         跑脚本文件\n\
  irish -p 问题               调一次 AI，答案写到标准输出\n\
  irish mcp --socket 路径     把 stdin/stdout 桥接到本机壳 MCP 套接字\n\n\
交互壳里普通行就是 shell 命令；行首冒号进 AI：\n\
  : 问题    问沙盒里的智能体（模型拿到 boxes MCP 工具）\n\
  :: 问题   在本机问（把当前 shell 当 MCP 工具给模型）\n\
  （冒号全角半角都行，`：` 与 `:：` 一样生效）\n\n\
其他选项：\n\
  -l, --login   登录壳：读 profile\n\
  -i            强制交互（仍需终端）\n\
  -s            从标准输入读命令\n\
  --local       和 -p 一起用：走本机智能体而不是沙盒\n\
  -h, --help    看这份用法\n\
  -V, --version 看版本\n";

/// 解析命令行。`argv[0]` 可以是 `-irish`（登录壳叫法）。
pub fn parse(argv: &[String]) -> Result<Invocation, String> {
    let argv0 = argv.first().map(String::as_str).unwrap_or("irish");
    let mut login = argv0.starts_with('-');
    let mut print = false;
    let mut local = false;
    let mut help = false;
    let mut version = false;
    let mut stdin_mode = false;
    let mut command: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();

    let mut index = 1;
    while index < argv.len() {
        let arg = argv[index].as_str();
        // `-` 与 `--` 都结束选项；后面的全是位置参数。
        if arg == "--" || arg == "-" {
            rest.extend_from_slice(&argv[index + 1..]);
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            match long {
                "login" => login = true,
                "print" => print = true,
                "local" => local = true,
                "help" => help = true,
                "version" => version = true,
                "interactive" => {}
                "stdin" => stdin_mode = true,
                other => return Err(format!("不认识的选项：--{other}")),
            }
            index += 1;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            let mut chars = arg[1..].chars();
            while let Some(flag) = chars.next() {
                match flag {
                    'l' => login = true,
                    'i' => {}
                    's' => stdin_mode = true,
                    'p' => print = true,
                    'h' => help = true,
                    'V' => version = true,
                    'c' => {
                        // `-c` 的值为同词剩下的部分；没有就取下一个参数。
                        let tail: String = chars.collect();
                        let value = if tail.is_empty() {
                            index += 1;
                            argv.get(index)
                                .cloned()
                                .ok_or_else(|| "-c 后面缺命令".to_string())?
                        } else {
                            tail
                        };
                        command = Some(value);
                        break;
                    }
                    other => return Err(format!("不认识的选项：-{other}")),
                }
            }
            index += 1;
            // `-c` 之后的参数都是位置参数，不再当选项解析。
            if command.is_some() {
                rest.extend_from_slice(&argv[index..]);
                break;
            }
            continue;
        }
        // 第一个非选项参数开始全是位置参数（脚本名）。
        rest.extend_from_slice(&argv[index..]);
        break;
    }

    if help {
        return Ok(Invocation::Help);
    }
    if version {
        return Ok(Invocation::Version);
    }
    if print {
        let prompt = rest.join(" ");
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Err("-p 后面缺问题，例如 irish -p 看下磁盘".into());
        }
        return Ok(Invocation::Ask {
            prompt: prompt.to_string(),
            guide: if local { Guide::Local } else { Guide::Sandbox },
        });
    }
    if local {
        return Err("--local 只和 -p 一起用".into());
    }
    if let Some(command) = command {
        let mut rest = rest.into_iter();
        let name = rest.next();
        return Ok(Invocation::Command {
            command,
            name,
            args: rest.collect(),
            login,
        });
    }
    if stdin_mode {
        return Ok(Invocation::Stdin { args: rest, login });
    }
    // `mcp` 子命令要在脚本判断之前解析，别把它当脚本文件；普通的 `-c/-l/-s`
    // 行为不变。
    if rest.first().map(String::as_str) == Some("mcp") {
        return parse_mcp(&rest[1..]);
    }
    if let Some((path, args)) = rest.split_first() {
        return Ok(Invocation::Script {
            path: path.clone(),
            args: args.to_vec(),
            login,
        });
    }
    // `-i` 在这里与不带参数的交互壳没有区别；stdin 不是终端时由调用方
    // 退回读标准输入，不会进入 AI 输入层。
    Ok(Invocation::Interactive { login })
}

/// 解析 `irish mcp --socket <路径>`。
fn parse_mcp(args: &[String]) -> Result<Invocation, String> {
    const EXPECTED: &str = "用法：irish mcp --socket 路径";
    let mut socket = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let value = if arg == "--socket" {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("mcp 的 --socket 后面缺路径（{EXPECTED}）"))?
        } else if let Some(value) = arg.strip_prefix("--socket=") {
            value.to_string()
        } else {
            return Err(format!("mcp 不认识的参数：{arg}（{EXPECTED}）"));
        };
        if value.trim().is_empty() {
            return Err(format!("mcp 的 --socket 路径不能为空（{EXPECTED}）"));
        }
        if socket.replace(value).is_some() {
            return Err(format!("mcp 的 --socket 只能给一次（{EXPECTED}）"));
        }
        index += 1;
    }
    let socket = socket.ok_or_else(|| format!("mcp 需要 --socket 路径（{EXPECTED}）"))?;
    Ok(Invocation::Mcp { socket })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_argv(argv: &[&str]) -> Result<Invocation, String> {
        let owned: Vec<String> = argv.iter().map(|arg| (*arg).to_string()).collect();
        parse(&owned)
    }

    #[test]
    fn 没参数就是交互壳() {
        assert_eq!(
            parse_argv(&["irish"]).unwrap(),
            Invocation::Interactive { login: false }
        );
        assert_eq!(
            parse_argv(&["irish", "-i"]).unwrap(),
            Invocation::Interactive { login: false }
        );
    }

    #[test]
    fn 登录壳有两种叫法() {
        assert_eq!(
            parse_argv(&["-irish"]).unwrap(),
            Invocation::Interactive { login: true }
        );
        assert_eq!(
            parse_argv(&["irish", "-l"]).unwrap(),
            Invocation::Interactive { login: true }
        );
        assert_eq!(
            parse_argv(&["irish", "--login"]).unwrap(),
            Invocation::Interactive { login: true }
        );
        assert!(parse_argv(&["-irish"]).unwrap().login());
    }

    #[test]
    fn 短选项可以合写() {
        let parsed = parse_argv(&["irish", "-lc", "echo hi", "名字", "一", "二"]).unwrap();
        assert_eq!(
            parsed,
            Invocation::Command {
                command: "echo hi".into(),
                name: Some("名字".into()),
                args: vec!["一".into(), "二".into()],
                login: true,
            }
        );
        // `-c` 的值可以紧跟在同一词里。
        assert_eq!(
            parse_argv(&["irish", "-cecho hi"]).unwrap(),
            Invocation::Command {
                command: "echo hi".into(),
                name: None,
                args: Vec::new(),
                login: false,
            }
        );
    }

    #[test]
    fn 减_c_后面以横线开头的参数也算位置参数() {
        let parsed = parse_argv(&["irish", "-c", "echo $0 $1", "-l", "-x"]).unwrap();
        assert_eq!(
            parsed,
            Invocation::Command {
                command: "echo $0 $1".into(),
                name: Some("-l".into()),
                args: vec!["-x".into()],
                login: false,
            }
        );
    }

    #[test]
    fn 位置参数当脚本() {
        assert_eq!(
            parse_argv(&["irish", "脚本.sh", "一", "二"]).unwrap(),
            Invocation::Script {
                path: "脚本.sh".into(),
                args: vec!["一".into(), "二".into()],
                login: false,
            }
        );
        // `--` 之后的减号开头参数是脚本名。
        assert_eq!(
            parse_argv(&["irish", "--", "-奇怪名字"]).unwrap(),
            Invocation::Script {
                path: "-奇怪名字".into(),
                args: Vec::new(),
                login: false,
            }
        );
    }

    #[test]
    fn 从标准输入读命令() {
        assert_eq!(
            parse_argv(&["irish", "-s", "一"]).unwrap(),
            Invocation::Stdin {
                args: vec!["一".into()],
                login: false,
            }
        );
        assert_eq!(
            parse_argv(&["irish", "-ls"]).unwrap(),
            Invocation::Stdin {
                args: Vec::new(),
                login: true,
            }
        );
    }

    #[test]
    fn 一次问_ai() {
        assert_eq!(
            parse_argv(&["irish", "-p", "看下", "磁盘"]).unwrap(),
            Invocation::Ask {
                prompt: "看下 磁盘".into(),
                guide: Guide::Sandbox,
            }
        );
        // 选项写到位置参数前面：和 shell 一样，碰到第一个位置参数就不再当选项。
        assert_eq!(
            parse_argv(&["irish", "--local", "-p", "本机的事"]).unwrap(),
            Invocation::Ask {
                prompt: "本机的事".into(),
                guide: Guide::Local,
            }
        );
        assert_eq!(
            parse_argv(&["irish", "-p", "--", "-f", "x"]).unwrap(),
            Invocation::Ask {
                prompt: "-f x".into(),
                guide: Guide::Sandbox,
            }
        );
    }

    #[test]
    fn 用法与版本() {
        assert_eq!(parse_argv(&["irish", "-h"]).unwrap(), Invocation::Help);
        assert_eq!(parse_argv(&["irish", "--help"]).unwrap(), Invocation::Help);
        assert_eq!(parse_argv(&["irish", "-V"]).unwrap(), Invocation::Version);
        assert_eq!(
            parse_argv(&["irish", "--version"]).unwrap(),
            Invocation::Version
        );
        assert!(USAGE.contains(": 问题"));
        assert!(USAGE.contains(":: 问题"));
        assert!(USAGE.contains("irish mcp --socket"));
    }

    #[test]
    fn 解析_mcp_子命令而不是脚本() {
        assert_eq!(
            parse_argv(&["irish", "mcp", "--socket", "/tmp/irish.sock"]).unwrap(),
            Invocation::Mcp {
                socket: "/tmp/irish.sock".into(),
            }
        );
        assert_eq!(
            parse_argv(&["irish", "mcp", "--socket=/tmp/irish.sock"]).unwrap(),
            Invocation::Mcp {
                socket: "/tmp/irish.sock".into(),
            }
        );
        assert!(parse_argv(&["irish", "mcp"]).is_err(), "缺 --socket");
        assert!(parse_argv(&["irish", "mcp", "--socket"]).is_err());
        assert!(parse_argv(&["irish", "mcp", "--socket", " "]).is_err());
        assert!(parse_argv(&["irish", "mcp", "--nope"]).is_err());
        assert!(
            parse_argv(&["irish", "mcp", "--socket", "/a", "--socket", "/b"]).is_err(),
            "--socket 只能给一次"
        );
        // 真正的脚本名仍然是脚本。
        assert!(matches!(
            parse_argv(&["irish", "scripts/mcp", "一"]).unwrap(),
            Invocation::Script { .. }
        ));
        assert!(
            !parse_argv(&["irish", "mcp", "--socket", "/a"])
                .unwrap()
                .login()
        );
    }

    #[test]
    fn 写错选项就报错() {
        let error = parse_argv(&["irish", "-x"]).unwrap_err();
        assert!(error.to_string().contains("-x"), "实际: {error}");
        assert!(parse_argv(&["irish", "--nope"]).is_err());
        assert!(parse_argv(&["irish", "-c"]).is_err(), "-c 缺命令");
        assert!(parse_argv(&["irish", "-p"]).is_err(), "-p 缺问题");
        assert!(
            parse_argv(&["irish", "--local"]).is_err(),
            "--local 要配合 -p"
        );
    }
}
