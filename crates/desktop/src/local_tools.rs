//! 本机层工具（`local_*`）：`local_shell` 与 `local_fs_*`，限定在本机工作目录根下。
//!
//! - `local_fs_*` 直接用 `core::dir_ops`（目录 FD + openat2）作用在工作目录根；
//! - `local_shell`：Linux 在 Landlock 限制下跑 `/bin/bash`；macOS/其他 Unix 跑本地
//!   bash/sh；Windows 复用 `boxes` 常驻 PowerShell 通道池，不为每条命令新建进程。
//!
//! 这些工具按策略集逐条 `allow / ask / deny`，默认 `standard` 下是 `ask`。

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

/// 本机工作目录的根。
#[derive(Clone)]
pub struct LocalTools {
    /// `workspace/` 根（`local_fs_*` 的边界、`local_shell` 的 cwd）。
    pub root: PathBuf,
    /// Windows 下复用的空闲 PowerShell 常驻通道（取还时短暂加锁，执行期间不持锁）。
    #[cfg(windows)]
    ps_pool: std::sync::Arc<tokio::sync::Mutex<Vec<boxes::channel::PersistentChannel>>>,
}

impl std::fmt::Debug for LocalTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalTools")
            .field("root", &self.root)
            .finish()
    }
}

impl LocalTools {
    pub fn new(root: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&root);
        Self {
            root,
            #[cfg(windows)]
            ps_pool: std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new())),
        }
    }

    /// `local_shell`：执行本机命令，返回退出码与合并输出。
    pub async fn shell(
        &self,
        command: &str,
        timeout_secs: u64,
        cancel: Option<core::Cancel>,
    ) -> Result<String, String> {
        #[cfg(windows)]
        {
            return self.shell_powershell(command, timeout_secs, cancel).await;
        }
        #[cfg(unix)]
        {
            self.shell_unix(command, timeout_secs, cancel).await
        }
    }

    #[cfg(windows)]
    async fn shell_powershell(
        &self,
        command: &str,
        timeout_secs: u64,
        cancel: Option<core::Cancel>,
    ) -> Result<String, String> {
        use boxes::channel::PersistentChannel;
        use boxes::probe::{DialectFamily, ProbeCache};

        // 从空闲池取一条还活着且不太久没用的通道；没有才启动新 PowerShell。
        let mut channel = {
            let mut pool = self.ps_pool.lock().await;
            let mut picked = None;
            while let Some(ch) = pool.pop() {
                if ch.idle_secs() > 300 {
                    tokio::spawn(ch.close());
                    continue;
                }
                picked = Some(ch);
                break;
            }
            picked
        };
        if channel.is_none() {
            let cache = ProbeCache {
                base: vec!["powershell".to_string()],
                family: DialectFamily::PowerShell,
                shell_name: "powershell".to_string(),
                dialect_label: "PowerShell".to_string(),
                os: "windows".to_string(),
                arch: std::env::consts::ARCH.to_string(),
                shell_bin: "powershell".to_string(),
                work_root: self.root.display().to_string(),
                home: std::env::var("USERPROFILE").unwrap_or_default(),
                temp_dir: std::env::var("TEMP").unwrap_or_default(),
                join_escape: false,
            };
            channel = Some(
                PersistentChannel::open(&cache)
                    .await
                    .map_err(|error| format!("启动常驻 PowerShell 失败: {error}"))?,
            );
        }
        let mut ch = channel.expect("已确认通道存在");

        let root_lit = format!("'{}'", self.root.display().to_string().replace('\'', "''"));
        // run_meta 默认设 ErrorActionPreference=Stop，这里改回 Continue 保持与旧 `-Command` 一致的容错行为。
        let script = format!(
            "$ErrorActionPreference = 'Continue'; $ProgressPreference = 'SilentlyContinue'; Set-Location -LiteralPath {root_lit};\n{command}"
        );
        let timeout_dur = Duration::from_secs(timeout_secs.max(1));
        let cancelled = async {
            match &cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        enum RunEnd {
            Done(Result<(String, i32), String>),
            Cancelled,
        }
        let end = {
            tokio::pin!(cancelled);
            tokio::select! {
                biased;
                _ = &mut cancelled => RunEnd::Cancelled,
                res = ch.run_meta(&script, timeout_dur) => RunEnd::Done(res),
            }
        };

        match end {
            RunEnd::Done(Ok((output, code))) => {
                let mut pool = self.ps_pool.lock().await;
                if pool.len() < 4 {
                    pool.push(ch);
                } else {
                    drop(pool);
                    tokio::spawn(ch.close());
                }
                let output = truncate_text(&output, 64 * 1024);
                Ok(json!({
                    "exit_code": code,
                    "output": output,
                })
                .to_string())
            }
            RunEnd::Done(Err(error)) => {
                // 超时或通道出错后管道状态不可信，直接关闭这条 PowerShell，下次按需重开。
                tokio::spawn(ch.close());
                if error.contains("超时") && timeout_secs > 0 {
                    Err(format!("命令超过 {timeout_secs} 秒未结束（已终止进程）"))
                } else {
                    Err(format!("执行命令失败: {error}"))
                }
            }
            RunEnd::Cancelled => {
                tokio::spawn(ch.close());
                Err("已取消".to_string())
            }
        }
    }

    #[cfg(unix)]
    async fn shell_unix(
        &self,
        command: &str,
        timeout_secs: u64,
        cancel: Option<core::Cancel>,
    ) -> Result<String, String> {
        use tokio::io::AsyncReadExt;

        let root = self.root.clone();
        #[allow(unused_variables)]
        let root_for_child = root.clone();
        #[cfg(target_os = "linux")]
        let mut cmd = {
            let mut c = core::process::silent_tokio_command("/bin/bash");
            c.arg("--noprofile").arg("--norc").arg("-c").arg(command);
            unsafe {
                c.pre_exec(move || {
                    let write_roots: Vec<&std::path::Path> =
                        vec![root_for_child.as_path(), std::path::Path::new("/tmp")];
                    crate::landlock::restrict(&write_roots).map_err(std::io::Error::other)
                });
            }
            c
        };
        #[cfg(all(unix, not(target_os = "linux")))]
        let mut cmd = {
            let shell = if std::path::Path::new("/bin/bash").exists() {
                "/bin/bash"
            } else {
                "/bin/sh"
            };
            let mut c = core::process::silent_tokio_command(shell);
            c.arg("-c").arg(command);
            c
        };
        cmd.current_dir(&root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()),
            );
        cmd.env("HOME", std::env::var("HOME").unwrap_or_default())
            .env("TERM", "dumb");
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|error| format!("启动本机命令失败: {error}"))?;

        enum Stop {
            Done(std::io::Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)>),
            Timeout,
            Cancelled,
        }
        let outcome = {
            let work = async {
                let mut out_pipe = child.stdout.take().expect("stdout 已 pipe");
                let mut err_pipe = child.stderr.take().expect("stderr 已 pipe");
                let status = child.wait();
                let pipes = async {
                    let mut out = Vec::new();
                    let mut err = Vec::new();
                    tokio::try_join!(
                        out_pipe.read_to_end(&mut out),
                        err_pipe.read_to_end(&mut err)
                    )?;
                    Ok::<(Vec<u8>, Vec<u8>), std::io::Error>((out, err))
                };
                let (status, (out, err)) = tokio::try_join!(status, pipes)?;
                Ok::<_, std::io::Error>((status, out, err))
            };
            let timeout_dur = Duration::from_secs(timeout_secs.max(1));
            let timed = async {
                if timeout_secs > 0 {
                    tokio::time::timeout(timeout_dur, work).await.ok()
                } else {
                    Some(work.await)
                }
            };
            let cancelled = async {
                match &cancel {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(timed);
            tokio::pin!(cancelled);
            tokio::select! {
                biased;
                _ = &mut cancelled => Stop::Cancelled,
                res = &mut timed => match res {
                    Some(inner) => Stop::Done(inner),
                    None => Stop::Timeout,
                },
            }
        };

        let (status, stdout_bytes, stderr_bytes) = match outcome {
            Stop::Done(result) => result.map_err(|error| format!("执行命令失败: {error}"))?,
            Stop::Timeout => {
                kill_and_reap(&mut child).await;
                return Err(format!("命令超过 {timeout_secs} 秒未结束（已终止进程组）"));
            }
            Stop::Cancelled => {
                kill_and_reap(&mut child).await;
                return Err("已取消".to_string());
            }
        };

        let stdout = String::from_utf8_lossy(&stdout_bytes);
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let combined = match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
            (true, true) => String::new(),
            (false, true) => stdout.to_string(),
            (true, false) => stderr.to_string(),
            (false, false) => format!("{stdout}\n{stderr}"),
        };
        let combined = truncate_text(&combined, 64 * 1024);
        Ok(json!({
            "exit_code": status.code(),
            "output": combined,
        })
        .to_string())
    }

    fn root_fd(&self) -> Result<core::dir_ops::DirHandle, String> {
        core::dir_ops::open_root(&self.root).map_err(|error| format!("打开工作目录失败: {error}"))
    }

    /// `local_fs_read`：读工作目录内文件的一段。
    pub fn fs_read(
        &self,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<String, String> {
        let root = self.root_fd()?;
        let file = core::dir_ops::open_file_read(&root, path)
            .map_err(|error| format!("读取失败: {error}"))?;
        use std::io::Read;
        let mut text = String::new();
        let mut reader = std::io::BufReader::new(file);
        reader
            .read_to_string(&mut text)
            .map_err(|error| error.to_string())?;
        let lines: Vec<&str> = text.lines().collect();
        let start = offset.unwrap_or(0).min(lines.len());
        let end = match limit {
            Some(limit) => (start + limit).min(lines.len()),
            None => lines.len(),
        };
        Ok(lines[start..end].join("\n"))
    }

    /// `local_fs_write`：覆盖写工作目录内文件。
    pub fn fs_write(&self, path: &str, content: &str) -> Result<String, String> {
        let root = self.root_fd()?;
        let mut file = core::dir_ops::open_file_write(&root, path)
            .map_err(|error| format!("写入失败: {error}"))?;
        use std::io::Write;
        file.write_all(content.as_bytes())
            .map_err(|error| error.to_string())?;
        Ok(format!("已写入 {path}（{} 字节）", content.len()))
    }

    /// `local_fs_edit`：把文件里恰好出现一次的 `old_string` 换成 `new_string`。
    pub fn fs_edit(
        &self,
        path: &str,
        old_string: &str,
        new_string: &str,
        replace_all: bool,
    ) -> Result<String, String> {
        let root = self.root_fd()?;
        let file = core::dir_ops::open_file_read(&root, path)
            .map_err(|error| format!("读取失败: {error}"))?;
        use std::io::Read;
        let mut text = String::new();
        let mut reader = std::io::BufReader::new(file);
        reader
            .read_to_string(&mut text)
            .map_err(|error| error.to_string())?;
        let count = text.matches(old_string).count();
        if count == 0 {
            return Err("没找到要替换的文本".to_string());
        }
        if count > 1 && !replace_all {
            return Err(format!("要替换的文本出现了 {count} 次，请提供更长的上下文"));
        }
        let next = if replace_all {
            text.replace(old_string, new_string)
        } else {
            text.replacen(old_string, new_string, 1)
        };
        let mut file = core::dir_ops::open_file_write(&root, path)
            .map_err(|error| format!("写入失败: {error}"))?;
        use std::io::Write;
        file.write_all(next.as_bytes())
            .map_err(|error| error.to_string())?;
        Ok(format!("已编辑 {path}（替换 {count} 处）"))
    }

    /// `local_fs_list`：列目录。
    pub fn fs_list(
        &self,
        path: &str,
        recursive: bool,
        max_depth: Option<usize>,
    ) -> Result<String, String> {
        let root = self.root_fd()?;
        let dir = core::dir_ops::open_dir(
            &root,
            if path.trim().is_empty() || path == "." {
                ""
            } else {
                path
            },
        )
        .map_err(|error| format!("打开目录失败: {error}"))?;
        let mut out = Vec::new();
        list_recursive(
            &dir,
            "",
            if recursive {
                max_depth.unwrap_or(usize::MAX)
            } else {
                0
            },
            &mut out,
        )?;
        if out.is_empty() {
            Ok("（空目录）".to_string())
        } else {
            Ok(out.join("\n"))
        }
    }

    /// `local_fs_stat`：看路径元数据。
    pub fn fs_stat(&self, path: &str) -> Result<String, String> {
        let root = self.root_fd()?;
        let info =
            core::dir_ops::stat(&root, path).map_err(|error| format!("查看失败: {error}"))?;
        Ok(json!({
            "kind": format!("{:?}", info.kind),
            "size": info.size,
            "symlink": info.symlink,
        })
        .to_string())
    }

    /// `local_fs_mkdir`：建目录。
    pub fn fs_mkdir(&self, path: &str) -> Result<String, String> {
        let root = self.root_fd()?;
        core::dir_ops::mkdir_all(&root, path).map_err(|error| format!("建目录失败: {error}"))?;
        Ok(format!("已建目录 {path}"))
    }

    /// `local_fs_remove`：删文件或目录。
    pub fn fs_remove(&self, path: &str, recursive: bool) -> Result<String, String> {
        let root = self.root_fd()?;
        core::dir_ops::remove(&root, path, recursive)
            .map_err(|error| format!("删除失败: {error}"))?;
        Ok(format!("已删除 {path}"))
    }
}

fn list_recursive(
    dir: &core::dir_ops::DirHandle,
    prefix: &str,
    depth: usize,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let entries = core::dir_ops::list_dir(dir).map_err(|error| error.to_string())?;
    for entry in entries {
        let path = if prefix.is_empty() {
            entry.name.clone()
        } else {
            format!("{prefix}/{}", entry.name)
        };
        let suffix = match entry.kind {
            core::dir_ops::EntryKind::Dir => "/",
            core::dir_ops::EntryKind::Symlink => "@",
            _ => "",
        };
        out.push(format!("{path}{suffix}"));
        if entry.kind == core::dir_ops::EntryKind::Dir && depth > 0 {
            let child = core::dir_ops::open_child_dir(dir, &entry.name)
                .map_err(|error| error.to_string())?;
            list_recursive(&child, &path, depth - 1, out)?;
        }
    }
    Ok(())
}

fn truncate_text(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…（输出过长已截断）", &text[..end])
}

/// 生成 `local_*` 工具的清单（名字、描述、参数 schema），供 `/api/state` 分组与提示使用。
pub fn tool_specs() -> Vec<(String, String)> {
    vec![
        ("local_shell".into(), "执行本机 shell 命令".into()),
        ("local_fs_read".into(), "读本机工作目录内的文件".into()),
        ("local_fs_write".into(), "写本机工作目录内的文件".into()),
        (
            "local_fs_edit".into(),
            "编辑本机工作目录内的文本文件".into(),
        ),
        ("local_fs_list".into(), "列出本机工作目录".into()),
        ("local_fs_stat".into(), "查看本机路径元数据".into()),
        ("local_fs_mkdir".into(), "在本机工作目录建目录".into()),
        (
            "local_fs_remove".into(),
            "删除本机工作目录内的文件或目录".into(),
        ),
    ]
}

/// 参数校验用的公共小工具：把可选参数转成 `Value`。
pub fn option_value(value: Option<usize>) -> Value {
    match value {
        Some(number) => json!(number),
        None => Value::Null,
    }
}

#[cfg(unix)]
async fn kill_and_reap(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id()
        && pid > 0
        && let Some(raw) = rustix::process::Pid::from_raw(pid as i32)
    {
        let _ = rustix::process::kill_process_group(raw, rustix::process::Signal::KILL);
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

#[cfg(all(test, unix))]
mod shell_tests {
    #[tokio::test]
    async fn timeout_and_cancel_kill_process_group() {
        let dir = std::env::temp_dir().join(format!("iris-local-sh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let tools = super::LocalTools::new(dir.clone());
        if tools.shell("printf ok", 5, None).await.is_ok() {
            assert!(
                tools
                    .shell("sleep 30 & sleep 30", 1, None)
                    .await
                    .unwrap_err()
                    .contains("超过")
            );
            let cancel = core::Cancel::new();
            let trigger = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                trigger.cancel();
            });
            assert_eq!(
                tools.shell("sleep 30", 0, Some(cancel)).await.unwrap_err(),
                "已取消"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Landlock 读白名单：工作目录可读可写，兄弟目录里的秘密读不到。
    ///
    /// 测试目录必须放在 `/tmp` 之外：读白名单按设计包含 `/tmp`（bash / git 需要
    /// 临时文件），所以 `/tmp` 下的「秘密」本来就可读。生产数据目录在
    /// `$XDG_DATA_HOME/iris-app`，落在 `$HOME` 下且不在白名单里。
    #[tokio::test]
    async fn landlock_read_whitelist_hides_sibling_secrets() {
        let home = std::env::var("HOME").unwrap_or_default();
        if home.trim().is_empty() {
            eprintln!("跳过：没有 HOME，选不到非 /tmp 的测试目录");
            return;
        }
        let dir = std::path::PathBuf::from(home)
            .join(".cache")
            .join(format!("iris-landlock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let workspace = dir.join("workspace");
        let peer_dir = dir.join("peer");
        std::fs::create_dir_all(&peer_dir).unwrap();
        std::fs::write(peer_dir.join("identity.seed"), "SUPER-SECRET-SEED").unwrap();
        std::fs::write(dir.join("config.json"), "SECRET-CONFIG").unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("hello.txt"), "hi").unwrap();
        let tools = super::LocalTools::new(workspace.clone());

        let ok: serde_json::Value = serde_json::from_str(
            &tools
                .shell(
                    "echo hi > test.txt && cat test.txt && ls /usr/bin > /dev/null && echo DONE",
                    10,
                    None,
                )
                .await
                .expect("工作目录内读写与系统只读目录仍可用"),
        )
        .unwrap();
        assert_eq!(ok["exit_code"], 0, "正常命令应成功：{ok}");
        assert!(ok["output"].as_str().unwrap_or_default().contains("DONE"));

        // 读兄弟目录里的秘密：应失败，输出里绝不能含秘密。
        for secret in [peer_dir.join("identity.seed"), dir.join("config.json")] {
            let outcome = tools
                .shell(&format!("cat {}", secret.display()), 10, None)
                .await;
            if let Ok(text) = outcome {
                assert!(
                    !text.contains("SUPER-SECRET-SEED") && !text.contains("SECRET-CONFIG"),
                    "不应读出秘密 {secret:?}：{text}"
                );
                let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_ne!(parsed["exit_code"], 0, "cat 秘密应非零退出");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
