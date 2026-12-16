//! 交互壳的输入路由：把一行输入分给 shell 或 AI。
//!
//! 只有行首的 `! ` 与 `^ `（字符后至少一个空白）进 AI；`~/`、`~user`、`!!`、
//! `!foo`、`!$` 这些 shell 写法照旧交给 shell。`$ ` 显式按 shell 命令执行
//! （默认聊天模式下靠它跑命令）。单独的 `?` 在「默认命令」与「默认聊天」
//! 两种模式之间切换。
//!
//! 路由只负责决定去向，不执行。这样它可以单独测试，也让非交互路径（`-c`、
//! 脚本、非 TTY）干脆不经过它。

use serde::{Deserialize, Serialize};

/// 引导符：`!` 进默认的沙盒智能体，`^` 在本机直接问（类似 sudo，风险更高）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Guide {
    /// `!`：默认（沙盒）智能体。
    Sandbox,
    /// `^`：本机直接问。
    Local,
}

impl Guide {
    /// 提示符与历史块里的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Sandbox => "沙盒",
            Self::Local => "本机",
        }
    }

    /// 引导符字符。
    pub fn glyph(self) -> char {
        match self {
            Self::Sandbox => '!',
            Self::Local => '^',
        }
    }

    /// 配置里的地址变量名，用于拼错误提示。
    pub fn url_env(self) -> &'static str {
        match self {
            Self::Sandbox => "IRIS_IRISH__A2A__SANDBOX__URL",
            Self::Local => "IRIS_IRISH__A2A__LOCAL__URL",
        }
    }
}

/// 默认模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// 默认执行普通命令。
    #[default]
    Command,
    /// 默认聊 AI。
    Chat,
}

impl Mode {
    /// 切换后的模式。
    pub fn toggled(self) -> Self {
        match self {
            Self::Command => Self::Chat,
            Self::Chat => Self::Command,
        }
    }
}

/// 一行输入的去向。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// 交给 shell 执行。
    Shell(String),
    /// 交给 AI 聊天；`text` 可能是空串（只输了引导符），由调用方提示用法。
    Chat {
        /// 去哪一侧的智能体。
        guide: Guide,
        /// 问题正文，已去掉前导空白。
        text: String,
    },
    /// `?` 切换了默认模式，这一行没有别的内容。
    Toggled(Mode),
    /// 空行或只有空白。
    Empty,
}

/// 路由状态：记住当前默认模式。
#[derive(Debug, Clone)]
pub struct Router {
    mode: Mode,
}

impl Router {
    /// 从默认模式建一个路由器。
    pub fn new(mode: Mode) -> Self {
        Self { mode }
    }

    /// 当前默认模式。
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// 解析一行输入。`?` 单独出现时切换模式并返回 [`Route::Toggled`]。
    pub fn route(&mut self, line: &str) -> Route {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Route::Empty;
        }
        if trimmed == "?" {
            self.mode = self.mode.toggled();
            return Route::Toggled(self.mode);
        }
        if let Some((guide, text)) = guide_prefix(line) {
            return Route::Chat {
                guide,
                text: text.trim_start().to_string(),
            };
        }
        if let Some(command) = shell_prefix(line) {
            return Route::Shell(command.trim_start().to_string());
        }
        match self.mode {
            Mode::Command => Route::Shell(line.to_string()),
            // 默认聊天模式下没带引导符的输入走默认（沙盒）智能体。
            Mode::Chat => Route::Chat {
                guide: Guide::Sandbox,
                text: trimmed.to_string(),
            },
        }
    }
}

/// 行首引导符：`!` 或 `^` 后面至少跟一个空白才算。
///
/// 只看第 0 个字符：行首有空白的 ` ! 问题` 不算 AI；`!` 后面不是空白的
/// `!!`、`!foo`、`!$` 也不算。
fn guide_prefix(line: &str) -> Option<(Guide, &str)> {
    let mut chars = line.chars();
    let guide = match chars.next()? {
        '!' => Guide::Sandbox,
        '^' => Guide::Local,
        _ => return None,
    };
    let rest = chars.as_str();
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    Some((guide, rest))
}

/// 行首 `$ `：显式按 shell 命令执行。与引导符一样，`$` 后面要有空白；
/// `$HOME`、`$(命令)`、`$((1+2))` 不算。
fn shell_prefix(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('$')?;
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    Some(rest)
}

/// 提示符前缀：当前模式，加上 `!`/`^`/`?`/`$` 各自的含义。
pub fn prompt_prefix(mode: Mode) -> String {
    match mode {
        Mode::Command => "命令 !沙盒 ^本机 ?聊天".to_string(),
        // 聊天模式下普通行都去 AI，所以在这里多提示一句 `$` 能跑命令。
        Mode::Chat => "聊天 $命令 !沙盒 ^本机 ?切命令".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command_mode() -> Router {
        Router::new(Mode::Command)
    }

    #[test]
    fn 命令模式下的普通输入走_shell() {
        let mut router = command_mode();
        assert_eq!(router.route("ls -la"), Route::Shell("ls -la".into()));
        assert_eq!(router.route("  ls"), Route::Shell("  ls".into()));
        assert_eq!(router.mode(), Mode::Command);
    }

    #[test]
    fn 叹号与尖号后跟空白才进_ai() {
        let mut router = command_mode();
        assert_eq!(
            router.route("! 看看磁盘"),
            Route::Chat {
                guide: Guide::Sandbox,
                text: "看看磁盘".into()
            }
        );
        assert_eq!(
            router.route("^ 本机进程"),
            Route::Chat {
                guide: Guide::Local,
                text: "本机进程".into()
            }
        );
        assert_eq!(
            router.route("!\t制表符分开"),
            Route::Chat {
                guide: Guide::Sandbox,
                text: "制表符分开".into()
            }
        );
        // 多个空白也只算一个分隔。
        assert_eq!(
            router.route("!   多空格"),
            Route::Chat {
                guide: Guide::Sandbox,
                text: "多空格".into()
            }
        );
        // 只给了引导符：去向是 AI，正文为空，由调用方提示用法。
        assert_eq!(
            router.route("!   "),
            Route::Chat {
                guide: Guide::Sandbox,
                text: String::new()
            }
        );
    }

    #[test]
    fn shell_的叹号与波浪号写法保持原义() {
        let mut router = command_mode();
        for line in [
            "!!",
            "!foo",
            "!$ ",
            "!true",
            "~/看下磁盘",
            "~user/bin",
            "~",
            "/bin/ls",
            " ! 行首有空白的也不算",
            "^foo",
            "^~/x",
        ] {
            assert_eq!(
                router.route(line),
                Route::Shell(line.to_string()),
                "应保持 shell 原义：{line}"
            );
        }
        // 引导符后没有空白、或者不是行首，都不进 AI。
        assert_eq!(router.mode(), Mode::Command);
    }

    #[test]
    fn 问号单独一行切换默认模式() {
        let mut router = command_mode();
        assert_eq!(router.route("?"), Route::Toggled(Mode::Chat));
        assert_eq!(router.mode(), Mode::Chat);
        assert_eq!(router.route(" ? "), Route::Toggled(Mode::Command));
        assert_eq!(router.mode(), Mode::Command);
        // 不是单独的 `?` 仍是 shell（`?` 是通配符）。
        assert_eq!(router.route("?o"), Route::Shell("?o".into()));
        assert_eq!(router.route("echo ?"), Route::Shell("echo ?".into()));
        assert_eq!(router.mode(), Mode::Command);
    }

    #[test]
    fn 默认聊天模式下普通输入走沙盒_ai() {
        let mut router = Router::new(Mode::Chat);
        assert_eq!(
            router.route("帮我看看日志"),
            Route::Chat {
                guide: Guide::Sandbox,
                text: "帮我看看日志".into()
            }
        );
        // 显式引导符照样优先。
        assert_eq!(
            router.route("^ 本机的事"),
            Route::Chat {
                guide: Guide::Local,
                text: "本机的事".into()
            }
        );
        assert_eq!(
            router.route("! 沙盒的事"),
            Route::Chat {
                guide: Guide::Sandbox,
                text: "沙盒的事".into()
            }
        );
        // 切回命令模式后，同样的输入改走 shell。
        assert_eq!(router.route("?"), Route::Toggled(Mode::Command));
        assert_eq!(router.route("ls"), Route::Shell("ls".into()));
    }

    #[test]
    fn 空行不进入任何一边() {
        let mut router = command_mode();
        assert_eq!(router.route(""), Route::Empty);
        assert_eq!(router.route("   \t "), Route::Empty);
        assert_eq!(router.mode(), Mode::Command);
    }

    #[test]
    fn 引导符不粘滞() {
        let mut router = command_mode();
        let _ = router.route("! 问一句");
        // 下一次没写引导符，照旧走 shell。
        assert_eq!(router.mode(), Mode::Command);
        assert_eq!(router.route("ls"), Route::Shell("ls".into()));
    }

    #[test]
    fn 提示符前缀写明模式与四个引导符() {
        let command = prompt_prefix(Mode::Command);
        assert!(command.contains("命令"), "实际: {command}");
        assert!(command.contains("!沙盒"), "实际: {command}");
        assert!(command.contains("^本机"), "实际: {command}");
        assert!(command.contains("?聊天"), "实际: {command}");

        let chat = prompt_prefix(Mode::Chat);
        assert!(chat.contains("聊天"), "实际: {chat}");
        assert!(chat.contains("$命令"), "实际: {chat}");
        assert!(chat.contains("?切命令"), "实际: {chat}");
    }

    #[test]
    fn 美元后跟空白显式按_shell_命令执行() {
        let mut router = command_mode();
        assert_eq!(router.route("$ echo hi"), Route::Shell("echo hi".into()));
        assert_eq!(router.route("$   ls -la"), Route::Shell("ls -la".into()));
        // 不是 `$ ` 的美元写法不是显式前缀，命令模式下照旧整行交 shell。
        for line in ["$HOME", "$(echo hi)", "$((1+2))", "$"] {
            assert_eq!(
                router.route(line),
                Route::Shell(line.to_string()),
                "应保持 shell 原义：{line}"
            );
        }
        // 默认聊天模式下 `$ ` 能跑命令，其余仍走 AI。
        let mut chat = Router::new(Mode::Chat);
        assert_eq!(chat.route("$ ls"), Route::Shell("ls".into()));
        assert!(matches!(chat.route("随便问"), Route::Chat { .. }));
    }

    #[test]
    fn 模式序列化用小写词() {
        let parsed: Mode = serde_json::from_str("\"chat\"").unwrap();
        assert_eq!(parsed, Mode::Chat);
        assert_eq!(
            serde_json::to_string(&Mode::Command).unwrap(),
            "\"command\""
        );
        assert_eq!(Mode::default(), Mode::Command);
    }
}
