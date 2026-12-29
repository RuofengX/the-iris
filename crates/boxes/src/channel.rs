//! `<command>` 子进程管道与常驻命令通道（通道 A）。

use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};

use crate::probe::{DialectFamily, ProbeCache, build_shell_argv, prefix_ends_with_shell};

/// 一次性命令的捕获输出。
pub struct CapturedOutput {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// 起一个子进程：stdin/stdout/stderr 管道（或按参数置空），不开伪终端。
pub fn spawn_process(argv: Vec<String>, stdin_piped: bool) -> Result<Child, String> {
    if argv.is_empty() {
        return Err("命令行为空".to_string());
    }
    let mut cmd = core::process::silent_tokio_command(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(if stdin_piped {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    cmd.spawn()
        .map_err(|e| format!("启动连接命令 `{}` 失败：{e}", argv[0]))
}

/// 运行一次性脚本并捕获 stdout/stderr/退出码（内部超时可设）。
pub async fn run_capture(
    argv: Vec<String>,
    stdin_bytes: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<CapturedOutput, String> {
    let mut child = spawn_process(argv, true)?;
    let mut child_stdin = child.stdin.take().ok_or("子进程缺少 stdin")?;
    let mut stdout = child.stdout.take().ok_or("子进程缺少 stdout")?;
    let mut stderr = child.stderr.take().ok_or("子进程缺少 stderr")?;

    let work = async move {
        let write_task = tokio::spawn(async move {
            if let Some(bytes) = stdin_bytes {
                let _ = child_stdin.write_all(&bytes).await;
            }
            let _ = child_stdin.shutdown().await;
        });
        let out_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf).await;
            buf
        });
        let err_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf).await;
            buf
        });
        let code = child.wait().await.map(|s| s.code()).ok().flatten();
        let _ = write_task.await;
        let out = out_task.await.unwrap_or_default();
        let err = err_task.await.unwrap_or_default();
        (code, out, err)
    };

    match tokio::time::timeout(timeout, work).await {
        Ok((code, stdout, stderr)) => Ok(CapturedOutput {
            code,
            stdout,
            stderr,
        }),
        Err(_) => Err(format!("命令在 {} 秒内未完成", timeout.as_secs())),
    }
}

/// 按子进程句柄与 pid 结束本地进程（供流读取提前结束时使用）。
pub async fn kill_local_pid(child: &mut Child, pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
}

/// 杀掉本地子进程及其进程组（尽力）。
pub async fn kill_local_child(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
}

fn nonce_hex() -> String {
    let mut raw = Vec::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    raw.extend_from_slice(&now.to_le_bytes());
    raw.extend_from_slice(&std::process::id().to_le_bytes());
    static CNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    raw.extend_from_slice(
        &CNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_le_bytes(),
    );
    let digest = Sha256::digest(&raw);
    hex::encode(&digest[..8])
}

/// 常驻元数据命令通道（复用同一条 `<command>` shell 进程管道）。
pub struct PersistentChannel {
    child: Child,
    job: Option<core::process::TreeJob>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    family: DialectFamily,
    last_used: std::time::Instant,
}

impl PersistentChannel {
    /// 打开常驻 shell 通道。
    pub async fn open(cache: &ProbeCache) -> Result<Self, String> {
        let mut argv = cache.base.clone();
        let family = match cache.family {
            DialectFamily::PowerShell => DialectFamily::PowerShell,
            DialectFamily::Fish => DialectFamily::Fish,
            _ => DialectFamily::Posix,
        };
        if prefix_ends_with_shell(&argv) {
            if family == DialectFamily::PowerShell && !argv.iter().any(|a| a == "-NoProfile") {
                argv.push("-NoProfile".to_string());
            }
        } else {
            match family {
                DialectFamily::PowerShell => {
                    argv.push("powershell".to_string());
                    argv.push("-NoProfile".to_string());
                }
                _ => argv.push(cache.shell_bin.clone()),
            }
        }

        let mut child = spawn_process(argv, true)?;
        let job = core::process::TreeJob::attach(&child);
        // spawn_process 默认 stderr piped；元数据脚本内部已 2>&1 合并到 stdout，另起排空防管道满。
        if let Some(mut stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                }
            });
        }
        let stdin = child.stdin.take().ok_or("常驻子进程缺少 stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("常驻子进程缺少 stdout")?);
        let mut ch = Self {
            child,
            job,
            stdin,
            stdout,
            family,
            last_used: std::time::Instant::now(),
        };

        if ch.family == DialectFamily::PowerShell {
            // 关掉交互提示符（残留 banner 会在读标记时被跳过）。
            ch.stdin
                .write_all(b"$function:prompt = { '' }\n")
                .await
                .map_err(|e| format!("写入 PowerShell 初始化失败：{e}"))?;
            ch.stdin.flush().await.map_err(|e| e.to_string())?;
        }
        Ok(ch)
    }

    pub fn idle_secs(&self) -> u64 {
        self.last_used.elapsed().as_secs()
    }

    /// 执行一段元数据脚本（POSIX 族传 POSIX 脚本；PowerShell 传 PS 脚本）。
    pub async fn run_meta(
        &mut self,
        body: &str,
        timeout: Duration,
    ) -> Result<(String, i32), String> {
        let n = nonce_hex();
        let begin = format!("__B_{n}__");
        let end_prefix = format!("__E_{n}__: ");
        let end_prefix_plain = format!("__E_{n}__:");

        let framed = match self.family {
            DialectFamily::Posix => format!(
                "printf '%s\\n' '__B_{n}__'; ( {body} ) 2>&1 < /dev/null; __rc=$?; printf '%s:%s\\n' '__E_{n}__' \"$__rc\"\n"
            ),
            DialectFamily::Fish => {
                let esc = shell_escape::unix::escape(std::borrow::Cow::Borrowed(body)).into_owned();
                format!(
                    "printf '%s\\n' '__B_{n}__'\nsh -c {esc} 2>&1 < /dev/null\nset -l __rc $status\nprintf '%s:%s\\n' '__E_{n}__' \"$__rc\"\n"
                )
            }
            DialectFamily::PowerShell => format!(
                "Write-Output '__B_{n}__'; $ErrorActionPreference = 'Stop'; $global:LASTEXITCODE = $null; $ok = $true; try {{ & {{ {body} }} 2>&1 | ForEach-Object {{ [Console]::Out.WriteLine([string]$_) }} }} catch {{ [Console]::Out.WriteLine([string]$_.Exception.Message); $ok = $false }}; $rc = 0; if (-not $ok) {{ $rc = 1 }} elseif ($null -ne $global:LASTEXITCODE) {{ $rc = $global:LASTEXITCODE }}; [Console]::Out.WriteLine('__E_{n}__:' + [string]$rc)\n"
            ),
            DialectFamily::Cmd => {
                return Err("Cmd 沙箱不使用常驻元数据通道".to_string());
            }
        };

        self.stdin
            .write_all(framed.as_bytes())
            .await
            .map_err(|e| format!("常驻通道写入失败：{e}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| format!("常驻通道刷新失败：{e}"))?;

        let read_fut = async {
            let mut started = false;
            let mut lines: Vec<String> = Vec::new();
            let mut bytes_total = 0usize;
            loop {
                let mut line = String::new();
                let nread = self
                    .stdout
                    .read_line(&mut line)
                    .await
                    .map_err(|e| format!("常驻通道读取失败：{e}"))?;
                if nread == 0 {
                    return Err("常驻通道意外关闭（EOF）".to_string());
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if !started {
                    if trimmed == begin {
                        started = true;
                    }
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix(&end_prefix_plain) {
                    let code = rest.trim().parse::<i32>().unwrap_or(1);
                    let mut text = lines.join("\n");
                    // 去掉因换行边界拼入的末尾空行差异
                    if text.is_empty() {
                        text.clear();
                    }
                    let _ = end_prefix;
                    return Ok((text, code));
                }
                bytes_total += line.len();
                if bytes_total > 8 * 1024 * 1024 {
                    return Err("单次元数据输出超过 8 MiB 上限".to_string());
                }
                lines.push(trimmed.to_string());
            }
        };

        let result = tokio::time::timeout(timeout, read_fut)
            .await
            .map_err(|_| format!("常驻命令通道操作超时（{} 秒）", timeout.as_secs()))??;
        self.last_used = std::time::Instant::now();
        Ok(result)
    }

    /// 关闭常驻通道（杀本地进程及其进程树，Windows 下用 Job Object 不拉 taskkill）。
    pub async fn close(mut self) {
        let _ = self.stdin.shutdown().await;
        core::process::kill_tree(&mut self.child, self.job.as_ref()).await;
    }
}

/// 供 fs 一次性脚本复用 shell argv 构造。
pub fn meta_script_argv(cache: &ProbeCache, posix_or_ps_script: &str) -> Vec<String> {
    match cache.family {
        DialectFamily::PowerShell => build_shell_argv(
            &cache.base,
            DialectFamily::PowerShell,
            &cache.shell_bin,
            posix_or_ps_script,
            false,
        ),
        DialectFamily::Fish => crate::probe::build_posix_meta_argv(
            &cache.base,
            &cache.shell_bin,
            posix_or_ps_script,
            cache.join_escape,
            DialectFamily::Fish,
        ),
        _ => build_shell_argv(
            &cache.base,
            DialectFamily::Posix,
            &cache.shell_bin,
            posix_or_ps_script,
            cache.join_escape,
        ),
    }
}
