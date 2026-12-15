//! 外壳：普通命令、脚本、非 TTY 与登录壳全部直接复用 brush。
//!
//! 不自写最小 shell，也不 `exec` 回退到 bash：`brush-core` 就是完整的
//! POSIX/bash 内核，`brush-builtins` 提供内建命令。这一层只做「怎么启动一个
//! brush shell、把命令交给它、把退出码带回来」。
//!
//! 这些路径都不解析 AI 前缀：非交互模式没有 AI。

use brush_builtins::{BuiltinSet, ShellBuilderExt};
use brush_core::{ExecutionResult, Shell};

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
pub async fn build(settings: Settings) -> Result<Shell, brush_core::Error> {
    let mut builder = Shell::builder()
        .default_builtins(BuiltinSet::BashMode)
        .login(settings.login)
        .interactive(settings.interactive)
        .shell_name(settings.name)
        .shell_version(env!("CARGO_PKG_VERSION").to_string())
        .shell_args(settings.args);
    // brush 默认的 PS1 带它自己的版本号（`\v` 固定展开成 brush 的版本），对用户
    // 没意义；环境里没给 PS1 时换成显示工作目录的提示符。profile/rc 里写的
    // PS1 在之后加载，仍然优先。
    if std::env::var_os("PS1").is_none() {
        builder = builder.var("PS1", brush_core::ShellVariable::new(r"\w $ "));
    }
    builder.build().await
}

/// 跑 `-c 命令`。
pub async fn run_command(
    settings: Settings,
    command: &str,
) -> Result<i32, Box<dyn std::error::Error>> {
    let mut shell = build(settings).await?;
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
    let mut shell = build(settings).await?;
    match shell.run_script(path, args.into_iter()).await {
        Ok(result) => Ok(exit_code(&result)),
        Err(error) => {
            report(&shell, &error);
            Ok(script_exit_code(&error))
        }
    }
}

/// 把一段文本当标准输入里的脚本跑。
pub async fn run_stdin(
    settings: Settings,
    input: &str,
) -> Result<i32, Box<dyn std::error::Error>> {
    let mut shell = build(settings).await?;
    let params = shell.default_exec_params();
    let source = brush_core::SourceInfo::from("stdin");
    match shell.run_string(input, &source, &params).await {
        Ok(result) => Ok(exit_code(&result)),
        Err(error) => {
            report(&shell, &error);
            Ok(1)
        }
    }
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
