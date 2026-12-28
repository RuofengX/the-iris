//! 子进程命令构造辅助：Windows 下隐藏后台命令的控制台窗口。

use std::ffi::OsStr;
use std::process::Command as StdCommand;

use tokio::process::Command as TokioCommand;

/// Windows `CREATE_NO_WINDOW` 标志（不创建控制台窗口）。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 构造 `std::process::Command`；Windows 下自动加 `CREATE_NO_WINDOW` 防止后台命令弹出黑终端。
pub fn silent_command<S: AsRef<OsStr>>(program: S) -> StdCommand {
    #[allow(unused_mut)]
    let mut command = StdCommand::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// 构造 `tokio::process::Command`；Windows 下自动加 `CREATE_NO_WINDOW`。
pub fn silent_tokio_command<S: AsRef<OsStr>>(program: S) -> TokioCommand {
    #[allow(unused_mut)]
    let mut command = TokioCommand::new(program);
    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(test)]
mod tests {
    #[test]
    fn 构造命令保留目标程序() {
        let std_cmd = super::silent_command("iris-nonexistent-program");
        assert_eq!(std_cmd.get_program(), "iris-nonexistent-program");
        let tokio_cmd = super::silent_tokio_command("iris-nonexistent-program");
        assert_eq!(tokio_cmd.as_std().get_program(), "iris-nonexistent-program");
    }
}
