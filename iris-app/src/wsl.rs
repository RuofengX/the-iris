//! WSL2 原语：启停/导入发行版、在发行版里跑命令。
//!
//! 只给 WSL2 工具向导（[`crate::wsl_deploy`]）用：它在新系统里部署 WSL2 +
//! AlmaLinux + podman。所有命令经 [`CommandRunner`] 注入，便于在非 Windows 环境
//! 用假 runner 单测。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::command::{CommandOutput, CommandRunner};

/// 一条 WSL 发行版的控制句柄。
#[derive(Clone)]
pub struct Wsl {
    runner: Arc<dyn CommandRunner>,
    distro: String,
    install_dir: PathBuf,
}

impl Wsl {
    /// 构造控制句柄。`install_dir` 是 `wsl --import` 的安装目录。
    pub fn new(
        runner: Arc<dyn CommandRunner>,
        distro: impl Into<String>,
        install_dir: PathBuf,
    ) -> Self {
        Self {
            runner,
            distro: distro.into(),
            install_dir,
        }
    }

    /// 发行版名。
    pub fn distro(&self) -> &str {
        &self.distro
    }

    /// `wsl.exe` 的路径（可用 `IRIS_APP_WSL_EXE` 覆盖，测试/便携用）。
    fn wsl_exe() -> String {
        std::env::var("IRIS_APP_WSL_EXE").unwrap_or_else(|_| "wsl.exe".to_string())
    }

    fn run_wsl(&self, args: &[String], stdin: Option<&str>) -> Result<CommandOutput, String> {
        let exe = Self::wsl_exe();
        self.runner
            .run(&exe, args, stdin)
            .map_err(|error| wsl_hint(&error))
    }

    /// 运行 `wsl.exe` 原始子命令。
    pub fn wsl_raw(&self, args: &[String], stdin: Option<&str>) -> Result<CommandOutput, String> {
        self.run_wsl(args, stdin)
    }

    /// `wsl --status`：能跑通说明 WSL 已启用；失败时返回错误文本。
    pub fn wsl_status(&self) -> Result<String, String> {
        let output = self.wsl_raw(&["--status".to_string()], None)?;
        let text = format!("{}\n{}", output.stdout, output.stderr).replace('\0', "");
        if output.status != 0 {
            let trimmed = text.trim();
            return Err(if trimmed.is_empty() {
                format!("wsl --status 退出码 {}", output.status)
            } else {
                trimmed.to_string()
            });
        }
        Ok(text.trim().to_string())
    }

    /// `wsl --version`（旧版 WSL 不支持时返回错误文本，不影响调用方降级）。
    pub fn wsl_version(&self) -> Result<String, String> {
        let output = self.wsl_raw(&["--version".to_string()], None)?;
        let text = format!("{}\n{}", output.stdout, output.stderr).replace('\0', "");
        if output.status != 0 {
            return Err(text.trim().to_string());
        }
        Ok(text.trim().to_string())
    }

    /// 尝试以非交互方式启用 WSL2（`wsl --install --no-distribution`）。
    ///
    /// 需要管理员权限；调用方根据结果提示用户以管理员 PowerShell 重试并重启。
    pub fn install_wsl(&self) -> Result<CommandOutput, String> {
        self.wsl_raw(
            &["--install".to_string(), "--no-distribution".to_string()],
            None,
        )
    }

    /// 列出 WSL 发行版（去掉 wsl.exe 输出的 UTF-16 NUL 字节）。
    pub fn list_distros(&self) -> Result<Vec<String>, String> {
        let args = vec!["-l".to_string(), "-q".to_string()];
        let output = self.run_wsl(&args, None)?;
        if output.status != 0 {
            return Err(format!(
                "列 WSL 发行版失败：{}。请确认已安装 WSL2（管理员 PowerShell：wsl --install）",
                output.summary()
            ));
        }
        Ok(parse_distro_list(&output.stdout))
    }

    /// 发行版是否已导入。
    pub fn distro_exists(&self) -> Result<bool, String> {
        Ok(self.list_distros()?.iter().any(|name| name == &self.distro))
    }

    /// 从 rootfs tar 导入发行版，并确认导入后可执行命令。
    pub fn import_rootfs(&self, tar: &Path) -> Result<(), String> {
        std::fs::create_dir_all(&self.install_dir).map_err(|error| {
            format!(
                "创建 WSL 安装目录 {} 失败：{error}",
                self.install_dir.display()
            )
        })?;
        let args = vec![
            "--import".to_string(),
            self.distro.clone(),
            self.install_dir.display().to_string(),
            tar.display().to_string(),
            "--version".to_string(),
            "2".to_string(),
        ];
        let output = self.run_wsl(&args, None)?;
        if output.status != 0 {
            return Err(format!(
                "导入 WSL 发行版 {} 失败：{}（需要 Windows 10 2004+ 与已启用的 WSL2）",
                self.distro,
                output.summary()
            ));
        }
        // 导入后以 root 跑一条命令，确认发行版真的能启动。
        let probe = self.run_in_distro("root", "true")?;
        if probe.status != 0 {
            return Err(format!(
                "导入后的发行版 {} 无法启动：{}",
                self.distro,
                probe.summary()
            ));
        }
        Ok(())
    }

    /// 在发行版里以指定用户执行 `sh -c <script>`。
    pub fn run_in_distro(&self, user: &str, script: &str) -> Result<CommandOutput, String> {
        let args = vec![
            "-d".to_string(),
            self.distro.clone(),
            "-u".to_string(),
            user.to_string(),
            "--".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            script.to_string(),
        ];
        self.run_wsl(&args, None)
    }
}

fn parse_distro_list(stdout: &str) -> Vec<String> {
    stdout
        .replace('\0', "")
        .lines()
        .map(|line| line.trim().trim_start_matches('*').trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

fn wsl_hint(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("no such file") || lower.contains("not found") || lower.contains("os error 2")
    {
        format!("{error}。没找到 wsl.exe：请先安装 WSL2（管理员 PowerShell 运行 wsl --install）")
    } else {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 发行版列表会去掉_utf16_的_nul_和默认星号() {
        let list = parse_distro_list("Ubuntu\0\r\n* iris-app\0\r\n");
        assert_eq!(list, vec!["Ubuntu".to_string(), "iris-app".to_string()]);
    }

    #[test]
    fn 没装_wsl_时给出安装提示() {
        let hint = wsl_hint("启动 wsl.exe 失败：No such file or directory (os error 2)");
        assert!(hint.contains("wsl --install"), "实际：{hint}");
    }
}
