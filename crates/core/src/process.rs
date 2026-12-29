//! 子进程命令构造辅助：Windows 下隐藏后台命令的控制台窗口。

use std::ffi::OsStr;
use std::process::Command as StdCommand;
use std::time::Duration;

use tokio::process::{Child, Command as TokioCommand};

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

/// Windows Job Object 句柄包装（跨平台同名结构，非 Windows 为空实现）。
///
/// Windows 下创建 Job 时设置 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 并把子进程绑进 Job：
/// 之后结束进程树只需 `TerminateJobObject` 一次系统调用，不再拉起 `taskkill.exe`；
/// 句柄关闭时操作系统也会自动收掉 Job 里还没退出的子进程。
pub struct TreeJob {
    #[cfg(windows)]
    handle: usize,
}

impl TreeJob {
    /// 为刚 spawn 的子进程创建并绑定 Job；创建或绑定失败时返回 None（调用方回退普通 kill）。
    pub fn attach(child: &Child) -> Option<Self> {
        #[cfg(windows)]
        {
            use std::ptr::{null, null_mut};
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_BASIC_LIMIT_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectExtendedLimitInformation, SetInformationJobObject,
            };
            let Some(raw_handle) = child.raw_handle() else {
                return None;
            };
            // SAFETY: 均为 Win32 系统调用，空属性/空名字表示匿名非继承 Job 句柄。
            unsafe {
                let job = CreateJobObjectW(null(), null_mut());
                if job.is_null() {
                    return None;
                }
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
                    BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
                        LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                if SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &mut info as *mut _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) == 0
                {
                    let _ = CloseHandle(job);
                    return None;
                }
                if AssignProcessToJobObject(job, raw_handle as _) == 0 {
                    let _ = CloseHandle(job);
                    return None;
                }
                Some(Self { handle: job as usize })
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            Some(Self {})
        }
    }

    /// 立即终止 Job 内全部进程树（Windows 下为同步系统调用，不启动任何外部进程）。
    pub fn terminate(&self) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;
            if self.handle != 0 {
                // SAFETY: handle 由 attach 创建且未关闭。
                unsafe {
                    let _ = TerminateJobObject(self.handle as _, 1);
                }
            }
        }
    }
}

impl Drop for TreeJob {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::CloseHandle;
            if self.handle != 0 {
                // SAFETY: 仅关闭一次句柄；KILL_ON_JOB_CLOSE 同时收掉残留子进程。
                unsafe {
                    let _ = CloseHandle(self.handle as _);
                }
            }
        }
    }
}

/// 杀掉子进程及其整棵进程树并回收（异步等待退出，不新拉 `taskkill` 进程）。
pub async fn kill_tree(child: &mut Child, job: Option<&TreeJob>) {
    #[cfg(unix)]
    if let Some(pid) = child.id()
        && pid > 0
    {
        // SAFETY: 子进程已用 process_group(0) 独立成组；忽略已退出导致的 ESRCH。
        unsafe {
            let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    if let Some(job) = job {
        job.terminate();
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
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

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_tree_回收整棵子进程树() {
        let mut cmd = super::silent_tokio_command("/bin/bash");
        cmd.arg("-c")
            .arg("sleep 30 & sleep 30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.process_group(0);
        let mut child = cmd.spawn().unwrap();
        let job = super::TreeJob::attach(&child);
        super::kill_tree(&mut child, job.as_ref()).await;
        assert!(child.try_wait().unwrap().is_some(), "主进程应已被回收");
    }
}
