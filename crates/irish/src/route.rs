//! 交互壳的输入路由：把一行输入分给 shell 或 AI。
//!
//! 只有行首的冒号进 AI：一个 `:` 问沙盒智能体（带 boxes MCP），`::` 在本机问
//! （带当前交互 shell 作为本机 MCP）；两个冒号可以是半角与全角任意组合
//! （`::`、`:：`、`：:`、`：：`）。引导符与问题之间不需要空白，`：你好` 与
//! `: 你好` 等价。其余行原样交给 shell：`ls` 就是 `ls`。
//!
//! 路由只负责决定去向，不执行。这样它可以单独测试，也让非交互路径（`-c`、
//! 脚本、非 TTY）干脆不经过它。

/// 引导符：`:` 进默认的沙盒智能体（带 boxes MCP），`::` 在本机直接问
/// （把当前交互 shell 当 MCP 工具给模型，风险更高）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Guide {
    /// `:`：默认（沙盒）智能体。
    Sandbox,
    /// `::`：本机直接问。
    Local,
}

impl Guide {
    /// 回答块上的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Sandbox => "沙盒",
            Self::Local => "本机",
        }
    }

    /// 引导符写法，用于错误提示。
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Sandbox => ":",
            Self::Local => "::",
        }
    }

    /// 配置里的地址变量名，用于拼错误提示。
    pub fn url_env(self) -> &'static str {
        match self {
            Self::Sandbox => "IRIS_IRISH__A2A__SANDBOX__URL",
            Self::Local => "IRIS_IRISH__A2A__LOCAL__URL",
        }
    }

    /// infer 上的智能体路由 id：基础卡地址是 `http://localhost/agents/<id>`。
    pub fn agent_id(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::Local => "host",
        }
    }

    /// 走 Unix 套接字且没配 URL 时的默认 base URL。
    pub fn default_url(self) -> &'static str {
        match self {
            Self::Sandbox => "http://localhost/agents/sandbox",
            Self::Local => "http://localhost/agents/host",
        }
    }
}

/// 一行输入的去向。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// 交给 shell 执行。
    Shell(String),
    /// 交给 AI；`text` 可能是空串（只输了引导符），由调用方提示用法。
    Chat {
        /// 去哪一侧的智能体。
        guide: Guide,
        /// 问题正文，已去掉前导空白。
        text: String,
    },
    /// 空行或只有空白。
    Empty,
}

/// 解析一行输入。
pub fn route(line: &str) -> Route {
    if line.trim().is_empty() {
        return Route::Empty;
    }
    match guide_prefix(line) {
        Some((guide, text)) => Route::Chat {
            guide,
            text: text.trim_start().to_string(),
        },
        None => Route::Shell(line.to_string()),
    }
}

/// 冒号：半角与全角都算。
fn is_colon(c: char) -> bool {
    c == ':' || c == '：'
}

/// 行首引导符：一个冒号是沙盒，两个冒号是本机。
///
/// 只看行首：前面有空白的 ` : 问题` 不算 AI；只看前两个冒号，问题里的冒号留在
/// 正文里。
fn guide_prefix(line: &str) -> Option<(Guide, &str)> {
    let mut chars = line.chars();
    if !chars.next().is_some_and(is_colon) {
        return None;
    }
    let rest = chars.as_str();
    match rest.strip_prefix(is_colon) {
        Some(after) => Some((Guide::Local, after)),
        None => Some((Guide::Sandbox, rest)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 普通输入走_shell() {
        assert_eq!(route("ls -la"), Route::Shell("ls -la".into()));
        assert_eq!(route("  ls"), Route::Shell("  ls".into()));
    }

    #[test]
    fn 单冒号问沙盒_双冒号问本机() {
        assert_eq!(
            route(": 看看磁盘"),
            Route::Chat {
                guide: Guide::Sandbox,
                text: "看看磁盘".into()
            }
        );
        assert_eq!(
            route(":: 本机进程"),
            Route::Chat {
                guide: Guide::Local,
                text: "本机进程".into()
            }
        );
        // 引导符与问题之间不必有空白。
        assert_eq!(
            route(":你好"),
            Route::Chat {
                guide: Guide::Sandbox,
                text: "你好".into()
            }
        );
        assert_eq!(
            route("::你好"),
            Route::Chat {
                guide: Guide::Local,
                text: "你好".into()
            }
        );
        // 只给了引导符：去向是 AI，正文为空，由调用方提示用法。
        assert_eq!(
            route(":   "),
            Route::Chat {
                guide: Guide::Sandbox,
                text: String::new()
            }
        );
        assert_eq!(
            route("::"),
            Route::Chat {
                guide: Guide::Local,
                text: String::new()
            }
        );
    }

    #[test]
    fn 全角半角冒号任意组合() {
        for line in [":: 问题", ":： 问题", "：: 问题", "：： 问题"] {
            assert_eq!(
                route(line),
                Route::Chat {
                    guide: Guide::Local,
                    text: "问题".into()
                },
                "应走本机：{line}"
            );
        }
        for line in [": 问题", "： 问题", "：问题"] {
            assert_eq!(
                route(line),
                Route::Chat {
                    guide: Guide::Sandbox,
                    text: "问题".into()
                },
                "应走沙盒：{line}"
            );
        }
    }

    #[test]
    fn 正文里的冒号原样保留() {
        assert_eq!(
            route(": 解释 a:b 是什么"),
            Route::Chat {
                guide: Guide::Sandbox,
                text: "解释 a:b 是什么".into()
            }
        );
        assert_eq!(
            route(": 解释 ::x"),
            Route::Chat {
                guide: Guide::Sandbox,
                text: "解释 ::x".into()
            }
        );
        // 单个冒号后面紧跟着的第二个冒号算引导符，不会留在正文里。
        assert_eq!(
            route(":：: 三个冒号"),
            Route::Chat {
                guide: Guide::Local,
                text: ": 三个冒号".into()
            }
        );
    }

    #[test]
    fn 非行首冒号与旧引导符都保持_shell_原义() {
        for line in [
            " : 问题",
            "  ：问题",
            "ls",
            "echo a:b",
            "/bin/ls",
            "! 问题",
            "^ 问题",
            "?",
        ] {
            assert_eq!(
                route(line),
                Route::Shell(line.to_string()),
                "应保持 shell 原义：{line}"
            );
        }
    }

    #[test]
    fn 空行不进入任何一边() {
        assert_eq!(route(""), Route::Empty);
        assert_eq!(route("   \t "), Route::Empty);
    }
}
