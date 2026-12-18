//! 外部命令执行抽象：WSL 工具向导用它跑 `wsl.exe`，单测用假执行器。
//!
//! 真实实现不弹控制台窗口（Windows）， stdin 可写文本或二进制。

use std::io::Write as _;
use std::process::Stdio;

/// 一次外部命令的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    /// 退出码（被信号终止时为 -1）。
    pub status: i32,
    /// 标准输出。
    pub stdout: String,
    /// 标准错误。
    pub stderr: String,
}

impl CommandOutput {
    #[cfg(test)]
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            status: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    /// 给用户看的简短错误文本（优先 stderr，其次 stdout）。
    pub fn summary(&self) -> String {
        let stderr = self.stderr.trim();
        let stdout = self.stdout.trim();
        if !stderr.is_empty() {
            stderr.to_string()
        } else if !stdout.is_empty() {
            stdout.to_string()
        } else {
            format!("退出码 {}", self.status)
        }
    }
}

/// 命令执行器（真实环境是 `wsl.exe`，测试里是假实现）。
pub trait CommandRunner: Send + Sync {
    /// 运行一个命令；`stdin` 非空时写入标准输入并关闭。
    fn run(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&str>,
    ) -> Result<CommandOutput, String>;

    /// 运行一个命令，`stdin` 可以是任意字节（上传二进制/压缩包）。
    ///
    /// 默认实现只能处理 UTF-8 文本；真实执行器覆盖它直接写字节。
    fn run_bytes(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<CommandOutput, String> {
        let stdin = match stdin {
            Some(bytes) => Some(
                std::str::from_utf8(bytes)
                    .map_err(|_| "该命令执行器不支持二进制标准输入".to_string())?,
            ),
            None => None,
        };
        self.run(program, args, stdin)
    }
}

/// 真实命令执行器：不弹控制台窗口（Windows）。
pub struct RealRunner;

impl CommandRunner for RealRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&str>,
    ) -> Result<CommandOutput, String> {
        self.run_bytes(program, args, stdin.map(str::as_bytes))
    }

    fn run_bytes(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<CommandOutput, String> {
        let mut command = std::process::Command::new(program);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW：不要在桌面应用后面闪黑窗。
            command.creation_flags(0x0800_0000);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("启动 {program} 失败：{error}"))?;
        if let Some(input) = stdin
            && let Some(mut pipe) = child.stdin.take()
        {
            pipe.write_all(input)
                .map_err(|error| format!("写入 {program} 标准输入失败：{error}"))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|error| format!("等待 {program} 结束失败：{error}"))?;
        Ok(CommandOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}
