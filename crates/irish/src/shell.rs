//! 外壳：普通命令、脚本、非 TTY 与登录壳全部直接复用 brush。
//!
//! 不自写最小 shell，也不 `exec` 回退到 bash：`brush-core` 就是完整的
//! POSIX/bash 内核，`brush-builtins` 提供内建命令。这一层只做「怎么启动一个
//! brush shell、把命令交给它、把退出码带回来」。
//!
//! 这些路径都不解析 AI 前缀：非交互模式没有 AI。

use std::collections::HashMap;
use std::io::{ErrorKind, Read as _};
use std::os::fd::AsFd as _;
use std::sync::Arc;

use brush_builtins::{BuiltinSet, ShellBuilderExt};
use brush_core::parser::ParseError;
use brush_core::{ExecutionResult, Shell};
use brush_interactive::{
    InputBackend, InteractiveOptions, InteractivePrompt, InteractiveShell, ReadResult, ShellError,
    ShellRef,
};

/// 一次启动的 shell 形态。
#[derive(Debug, Clone)]
pub struct Settings {
    /// 登录壳：读 profile。
    pub login: bool,
    /// 交互壳：带行编辑与历史（只有交互路径设 true）。
    pub interactive: bool,
    /// `$0`。
    pub name: String,
    /// `$1` 起的位置参数。
    pub args: Vec<String>,
}

impl Settings {
    /// 非交互的默认设置。
    pub fn new(login: bool, name: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            login,
            interactive: false,
            name: name.into(),
            args,
        }
    }
}

/// 建一个 brush shell：bash 模式的内建、登录/交互选项、`$0` 与位置参数。
///
/// `read_commands_from_stdin` 对应 shell 的 `-s` 选项：命令从标准输入读时打开。
pub async fn build(
    settings: Settings,
    read_commands_from_stdin: bool,
) -> Result<Shell, brush_core::Error> {
    build_with(settings, read_commands_from_stdin, None).await
}

/// 同 [`build`]；`stdin` 给定时用它当 shell 的标准输入（内建 `read` 与外部
/// 命令都读它），而不是 `std::io::stdin()` 的全局缓冲。
async fn build_with(
    settings: Settings,
    read_commands_from_stdin: bool,
    stdin: Option<std::fs::File>,
) -> Result<Shell, brush_core::Error> {
    build_inner(settings, read_commands_from_stdin, stdin, false).await
}

/// 同 [`build`]，但跳过 profile/rc 与历史文件读取。
///
/// 测试用：交互循环测试不该被宿主的 `.bashrc` 或 `/etc/bash.bashrc` 影响。
#[cfg(test)]
pub(crate) async fn build_isolated(settings: Settings) -> Result<Shell, brush_core::Error> {
    build_inner(settings, false, None, true).await
}

async fn build_inner(
    settings: Settings,
    read_commands_from_stdin: bool,
    stdin: Option<std::fs::File>,
    skip_startup: bool,
) -> Result<Shell, brush_core::Error> {
    let fds: HashMap<_, _> = stdin
        .into_iter()
        .map(|file| {
            (
                brush_core::openfiles::OpenFiles::STDIN_FD,
                brush_core::openfiles::OpenFile::from(file),
            )
        })
        .collect();
    let profile = if skip_startup {
        brush_core::ProfileLoadBehavior::Skip
    } else {
        brush_core::ProfileLoadBehavior::LoadDefault
    };
    let rc = if skip_startup {
        brush_core::RcLoadBehavior::Skip
    } else {
        brush_core::RcLoadBehavior::LoadDefault
    };
    let mut builder = Shell::builder()
        .default_builtins(BuiltinSet::BashMode)
        .login(settings.login)
        .interactive(settings.interactive)
        .shell_name(settings.name)
        .shell_version(env!("CARGO_PKG_VERSION").to_string())
        .shell_args(settings.args)
        .read_commands_from_stdin(read_commands_from_stdin)
        // 嵌入的交互 shell：命令 future 被丢弃（例如本机 MCP 取消）时结束直接
        // 子进程，不让它继续占着输出管道。
        .kill_external_commands_on_drop(true)
        .profile(profile)
        .rc(rc)
        .fds(fds);
    // brush 自己的默认 PS1 带版本号（`\v`），跟 bash 不一样；环境里没给 PS1 时
    // 用 bash 的默认提示符 `[\u@\h \W]\$ `。profile/rc 里写的 PS1 在之后加载，
    // 仍然优先。
    if std::env::var_os("PS1").is_none() {
        builder = builder.var("PS1", brush_core::ShellVariable::new(r"[\u@\h \W]\$ "));
    }
    builder.build().await
}

/// 跑 `-c 命令`。
pub async fn run_command(
    settings: Settings,
    command: &str,
) -> Result<i32, Box<dyn std::error::Error>> {
    let mut shell = build(settings, false).await?;
    match shell.run_dash_c_command(command).await {
        Ok(result) => Ok(exit_code(&result)),
        Err(error) => {
            report(&shell, &error);
            Ok(1)
        }
    }
}

/// 跑脚本文件。文件读不出来时按 shell 习惯给 127（找不到）/ 126（没权限）。
pub async fn run_script(
    settings: Settings,
    path: &str,
    args: Vec<String>,
) -> Result<i32, Box<dyn std::error::Error>> {
    let mut shell = build(settings, false).await?;
    match shell.run_script(path, args.into_iter()).await {
        Ok(result) => Ok(exit_code(&result)),
        Err(error) => {
            report(&shell, &error);
            Ok(script_exit_code(&error))
        }
    }
}

/// 把标准输入当命令流跑：命令与命令读取的数据共用同一个标准输入。
///
/// 走 brush 自己的命令循环：一条一条从标准输入读，凑成一条完整命令就交给
/// shell 执行，所以 `cat`、`read` 还能从同一个标准输入继续读后面的内容
/// （与 `bash` 一致）。不能先把整个标准输入读成字符串再执行，那样命令就读
/// 不到数据了。
///
/// 非交互时没有提示符，`PROMPT_COMMAND` 与 `PS1` 也不展开（与 `bash` 的
/// `-s` 一致）。
pub async fn run_stdin(settings: Settings) -> Result<i32, Box<dyn std::error::Error>> {
    // 命令本身（内建 `read`、外部程序）要读同一个标准输入，所以给 shell 一个
    // 不复用 `std::io::stdin()` 全局缓冲的副本；命令循环另用一份。
    let shell = build_with(settings, true, Some(stdin_copy()?)).await?;
    let shell: ShellRef = Arc::new(tokio::sync::Mutex::new(shell));
    let mut input = StdinInput {
        file: stdin_copy()?,
    };
    let mut interactive =
        InteractiveShell::new(&shell, &mut input, &InteractiveOptions::default())?;
    let result = interactive.run_interactively().await;
    drop(interactive);
    result?;
    Ok(i32::from(shell.lock().await.last_exit_status()))
}

/// 标准输入的一个副本：读它推进的是同一个文件偏移，但不带缓冲。
fn stdin_copy() -> std::io::Result<std::fs::File> {
    let fd = std::io::stdin().as_fd().try_clone_to_owned()?;
    Ok(std::fs::File::from(fd))
}

/// 从标准输入读命令的输入后端。
///
/// 不用 `brush_interactive::MinimalInputBackend`：它经 `std::io::stdin()` 带缓冲
/// 地读行，一次会把管道里后面的数据也读进缓冲，命令自己（`cat`、外部程序）
/// 就看不到本该属于它的输入了。这里直接读文件描述符，读到换行就停，把剩下的
/// 留给命令；换行续行、多行结构靠 brush 的解析器判断还没读完。
struct StdinInput {
    /// 标准输入的一个副本。读它推进的是同一个文件偏移，但不用 `std::io::stdin()`
    /// 的全局缓冲。
    file: std::fs::File,
}

impl InputBackend for StdinInput {
    async fn read_line(
        &mut self,
        shell_ref: &ShellRef<impl brush_core::ShellExtensions>,
        _prompt: InteractivePrompt,
    ) -> Result<ReadResult, ShellError> {
        let mut program = String::new();
        loop {
            let Some(line) = self.read_one_line()? else {
                break;
            };
            program.push_str(&line);
            if !needs_more_input(shell_ref, &program).await {
                break;
            }
        }
        if program.is_empty() {
            Ok(ReadResult::Eof)
        } else {
            Ok(ReadResult::Input(program))
        }
    }
}

impl StdinInput {
    /// 读一行（含换行）；到标准输入末尾返回 `None`。
    ///
    /// 一次只读一个字节，不预读：剩下的输入留给脚本里的命令。
    fn read_one_line(&mut self) -> Result<Option<String>, ShellError> {
        let input_error = |error: std::io::Error| ShellError::InputError(error);
        let mut bytes = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match self.file.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => {
                    bytes.push(byte[0]);
                    if byte[0] == b'\n' {
                        break;
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(input_error(error)),
            }
        }
        if bytes.is_empty() {
            return Ok(None);
        }
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|error| input_error(std::io::Error::new(ErrorKind::InvalidData, error)))
    }
}

/// 这串输入是不是还没写完、要再读一行才能交给 shell。
///
/// 规则跟 brush 自己的输入后端一样（`brush-interactive` 里那份是私有的）：解析器
/// 说输入没到完、或者末尾是个续行的反斜杠换行，就接着读。用的是 brush 的公开
/// 解析入口 `Shell::parse_string` 与它的 `ParseError`。
async fn needs_more_input(
    shell_ref: &ShellRef<impl brush_core::ShellExtensions>,
    input: &str,
) -> bool {
    let shell = shell_ref.lock().await;
    match shell.parse_string(input) {
        // 还没到完：引号没关、here-document 没结束之类。
        Err(ParseError::Tokenizing { inner, .. }) if inner.is_incomplete() => true,
        Err(ParseError::ParsingAtEndOfInput) => true,
        Err(_) => false,
        Ok(_) => ends_with_line_continuation(&shell, input),
    }
}

/// 行尾的反斜杠换行是续行：解析器在输入末尾会把它吞掉，去掉换行再问一次，
/// 仍不完整才说明那个反斜杠真的在续行。
fn ends_with_line_continuation(
    shell: &Shell<impl brush_core::ShellExtensions>,
    input: &str,
) -> bool {
    let Some(truncated) = input.strip_suffix('\n') else {
        return false;
    };
    if !truncated.ends_with('\\') {
        return false;
    }
    matches!(
        shell.parse_string(truncated),
        Err(ParseError::Tokenizing { inner, .. }) if inner.is_incomplete()
    )
}

/// 执行结果里的退出码。
fn exit_code(result: &ExecutionResult) -> i32 {
    i32::from(u8::from(&result.exit_code))
}

/// 脚本读不到时的退出码：找不到命令 127，没权限 126，其余 1。
fn script_exit_code(error: &brush_core::Error) -> i32 {
    if let brush_core::ErrorKind::FailedSourcingFile(_, source) = error.kind() {
        match source.kind() {
            std::io::ErrorKind::NotFound => 127,
            std::io::ErrorKind::PermissionDenied => 126,
            _ => 1,
        }
    } else {
        1
    }
}

/// 把 shell 的错误按它自己的格式写到标准错误。
fn report(shell: &Shell, error: &brush_core::Error) {
    let mut stderr = std::io::stderr();
    if shell.display_error(&mut stderr, error).is_err() {
        eprintln!("irish: {error}");
    }
}
