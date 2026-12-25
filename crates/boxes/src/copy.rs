//! 统一二进制复制抽象（BinaryCopy）：宿主文件系统 ↔ 目标文件系统。
//!
//! 字节不经过模型 token。默认按 `command` 自动选原生复制（本地直写、`podman cp`、
//! `docker cp`、SSH SFTP、WSL UNC），失败回退通用 raw 流；高级配置 `copy` 可自定义模板。

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::channel::{kill_local_child, run_capture, spawn_process};
use crate::config::{CommandSpec, Config, CopyConfig};
use crate::probe::{DialectFamily, ProbeCache, exec_subcommand_pos, shell_name_of_token};

fn basename_lower(s: &str) -> String {
    s.rsplit(['/', '\\'])
        .next()
        .unwrap_or(s)
        .to_ascii_lowercase()
}

/// 解析 `podman exec` / `docker exec` 前缀得到 `<cp 前缀>`, 容器名, 方法名。
pub fn parse_engine_cp(base: &[String]) -> Option<(Vec<String>, String, String)> {
    let exec_pos = exec_subcommand_pos(base)?;
    let engine_pos = (0..exec_pos).rev().find(|&i| {
        let b = basename_lower(&base[i]);
        b == "podman" || b == "docker"
    })?;
    let engine_name = basename_lower(&base[engine_pos]);
    let method = if engine_name == "podman" {
        "podman_cp"
    } else {
        "docker_cp"
    };

    // 解析容器名：跳过 exec 选项及带值参数。
    let value_flags = [
        "-u",
        "--user",
        "-w",
        "--workdir",
        "-e",
        "--env",
        "--detach-keys",
    ];
    let mut i = exec_pos + 1;
    let mut container: Option<String> = None;
    while i < base.len() {
        let tok = &base[i];
        if tok.starts_with('-') {
            let key = tok.split_once('=').map(|(k, _)| k).unwrap_or(tok.as_str());
            if value_flags.contains(&key) && !tok.contains('=') {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        container = Some(tok.clone());
        break;
    }
    let container = container?;
    if container.is_empty() {
        return None;
    }
    let mut cp_prefix: Vec<String> = base[..=engine_pos].to_vec();
    cp_prefix.push("cp".to_string());
    Some((cp_prefix, container, method.to_string()))
}

/// 把 `ssh` 前缀转成 `sftp` 参数（`-p` 端口转大写 `-P`）。
pub fn build_sftp_argv(base: &[String]) -> Option<Vec<String>> {
    if base.is_empty() || basename_lower(&base[0]) != "ssh" {
        return None;
    }
    let value_flags = [
        "-p", "-o", "-i", "-F", "-l", "-J", "-c", "-L", "-R", "-W", "-D", "-m", "-S", "-b", "-I",
        "-B", "-E",
    ];
    let mut flags: Vec<String> = Vec::new();
    let mut dest: Option<String> = None;
    let mut i = 1;
    while i < base.len() {
        let tok = &base[i];
        if dest.is_some() {
            // ssh 目标后的远端命令参数忽略（连接只应配到主机）。
            i += 1;
            continue;
        }
        if tok.starts_with('-') && tok.len() > 1 {
            if tok == "-p" {
                flags.push("-P".to_string());
                if let Some(v) = base.get(i + 1) {
                    flags.push(v.clone());
                }
                i += 2;
                continue;
            }
            flags.push(tok.clone());
            if value_flags.contains(&tok.as_str()) && !tok.contains('=') && i + 1 < base.len() {
                flags.push(base[i + 1].clone());
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        dest = Some(tok.clone());
        i += 1;
    }
    let dest = dest?;
    let mut out = vec!["sftp".to_string()];
    out.extend(flags);
    out.push("-b".to_string());
    out.push("-".to_string());
    out.push(dest);
    Some(out)
}

fn quote_sftp(path: &str) -> String {
    format!("\"{}\"", path.replace('\\', "/").replace('"', ""))
}

/// 模板占位符替换：支持字符串或 argv 数组。
pub fn render_command_template(
    tpl: &CommandSpec,
    local: &str,
    remote: &str,
) -> Result<Vec<String>, String> {
    let raw: Vec<String> = match tpl {
        CommandSpec::Str(s) => {
            shlex::split(s).ok_or_else(|| "自定义复制模板引号不配对".to_string())?
        }
        CommandSpec::Argv(v) => v.clone(),
    };
    let mut out = Vec::with_capacity(raw.len());
    for token in raw {
        if token == "{local}" {
            out.push(local.to_string());
        } else if token == "{remote}" {
            out.push(remote.to_string());
        } else {
            out.push(token.replace("{local}", local).replace("{remote}", remote));
        }
    }
    if out.is_empty() {
        return Err("自定义复制模板不能为空".to_string());
    }
    Ok(out)
}

pub(crate) async fn sha256_file(path: &Path) -> Result<String, String> {
    let p = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<String, String> {
        use std::io::Read;
        let mut f =
            std::fs::File::open(&p).map_err(|e| format!("读取宿主文件计算哈希失败：{e}"))?;
        let mut h = Sha256::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        Ok(hex::encode(h.finalize()))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn is_local_target(caps: &ProbeCache) -> bool {
    caps.base
        .first()
        .and_then(|t| shell_name_of_token(t))
        .is_some()
}

async fn stream_push_local_to_target(
    caps: &ProbeCache,
    host_src: &Path,
    target_abs: &str,
) -> Result<String, String> {
    let script = match caps.family {
        DialectFamily::PowerShell => {
            let qtmp = quote_ps_ps(&format!("{target_abs}.boxes-tmp"));
            let qdest = quote_ps_ps(target_abs);
            format!(
                "$in = [Console]::OpenStandardInput(); $out = [IO.File]::Create({qtmp}); try {{ $in.CopyTo($out) }} finally {{ $out.Dispose() }}; Move-Item -LiteralPath {qtmp} -Destination {qdest} -Force"
            )
        }
        _ => {
            let qdest =
                shell_escape::unix::escape(std::borrow::Cow::Borrowed(target_abs)).into_owned();
            let qtmp = shell_escape::unix::escape(std::borrow::Cow::Borrowed(&format!(
                "{target_abs}.boxes-tmp"
            )))
            .into_owned();
            format!(
                "if [ -L {qdest} ]; then echo '不允许通过符号链接写入' >&2; exit 3; fi; cat > {qtmp} && mv -f {qtmp} {qdest}"
            )
        }
    };
    let argv = crate::channel::meta_script_argv(caps, &script);
    let mut child = spawn_process(argv, true)?;
    let mut stdin = child.stdin.take().ok_or("缺少 stdin")?;
    let mut src = tokio::fs::File::open(host_src)
        .await
        .map_err(|e| format!("打开宿主源文件失败：{e}"))?;

    let pump = async {
        let mut buf = vec![0u8; 65536];
        loop {
            let n = src
                .read(&mut buf)
                .await
                .map_err(|e| format!("读宿主文件失败：{e}"))?;
            if n == 0 {
                break;
            }
            stdin
                .write_all(&buf[..n])
                .await
                .map_err(|e| format!("写目标传输管道失败：{e}"))?;
        }
        stdin.shutdown().await.map_err(|e| e.to_string())?;
        Ok::<(), String>(())
    };
    let pump_res = tokio::time::timeout(std::time::Duration::from_secs(600), pump).await;
    if pump_res.is_err() || pump_res.unwrap().is_err() {
        kill_local_child(&mut child).await;
        return Err("Stream 上传传输超时或中断".to_string());
    }
    let status = tokio::time::timeout(std::time::Duration::from_secs(60), child.wait()).await;
    match status {
        Ok(Ok(s)) if s.success() => Ok("stream".to_string()),
        Ok(Ok(s)) => Err(format!("Stream 上传目标端退出码 {:?}", s.code())),
        _ => {
            kill_local_child(&mut child).await;
            Err("Stream 上传等待目标落盘超时".to_string())
        }
    }
}

fn quote_ps_ps(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// 上传宿主本地文件到目标路径，返回使用的复制方式标识。
pub async fn push_from_local_to_target(
    caps: &ProbeCache,
    copy_cfg: Option<&CopyConfig>,
    host_src: &Path,
    target_abs: &str,
    overwrite: bool,
) -> Result<String, String> {
    if !overwrite {
        // 目标存在检查交给本地或远端脚本；本地直接查。
        if is_local_target(caps) && tokio::fs::try_exists(target_abs).await.unwrap_or(false) {
            return Err(format!("目标文件已存在：{target_abs}"));
        }
    }

    if let Some(custom) = copy_cfg.and_then(|c| c.upload.as_ref()) {
        let argv = render_command_template(custom, &host_src.to_string_lossy(), target_abs)?;
        let label = format!("{:?}", argv.first());
        let out = run_capture(argv, None, std::time::Duration::from_secs(600)).await?;
        if out.code != Some(0) {
            return Err(format!(
                "自定义 upload 复制命令（{label}）失败，退出码 {:?}：{}",
                out.code,
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        return Ok("custom".to_string());
    }

    // 1. 本地目标直接复制。
    if is_local_target(caps) {
        let dest = PathBuf::from(target_abs);
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("创建目标父目录失败：{e}"))?;
        }
        let tmp = dest.with_file_name(format!(
            ".boxes-copy-{}-{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        tokio::fs::copy(host_src, &tmp)
            .await
            .map_err(|e| format!("本地复制失败：{e}"))?;
        #[cfg(windows)]
        if tokio::fs::try_exists(&dest).await.unwrap_or(false) {
            let _ = tokio::fs::remove_file(&dest).await;
        }
        tokio::fs::rename(&tmp, &dest).await.map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("替换目标文件失败：{e}")
        })?;
        return Ok("local".to_string());
    }

    // 2. 原生容器 cp / SSH SFTP。
    if let Some((mut cp_prefix, container, method)) = parse_engine_cp(&caps.base) {
        cp_prefix.push(host_src.to_string_lossy().into_owned());
        cp_prefix.push(format!("{container}:{target_abs}"));
        if let Ok(out) = run_capture(cp_prefix, None, std::time::Duration::from_secs(600)).await
            && out.code == Some(0)
        {
            return Ok(method);
        }
        // 内置默认失败自动回退 Stream。
    } else if let Some(sftp) = build_sftp_argv(&caps.base)
        && !target_abs.contains('"')
    {
        let line = format!(
            "put {} {}\n",
            quote_sftp(&host_src.to_string_lossy()),
            quote_sftp(target_abs)
        );
        if let Ok(out) = run_capture(
            sftp,
            Some(line.into_bytes()),
            std::time::Duration::from_secs(600),
        )
        .await
            && out.code == Some(0)
        {
            return Ok("sftp".to_string());
        }
    }

    // 3. 通用 raw 流兜底。
    stream_push_local_to_target(caps, host_src, target_abs).await
}

/// 供内存字节写入（如 `SaveSpace` 沙箱写入）上传，返回复制方式。
pub async fn push_bytes_to_target(
    config: &Config,
    caps: &ProbeCache,
    copy_cfg: Option<&CopyConfig>,
    target_abs: &str,
    bytes: &[u8],
    overwrite: bool,
) -> Result<String, String> {
    let base = config.state_dir.clone().unwrap_or_else(std::env::temp_dir);
    tokio::fs::create_dir_all(&base)
        .await
        .map_err(|e| format!("创建临时目录失败：{e}"))?;
    let tmp = base.join(format!(
        "bytes-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    tokio::fs::write(&tmp, bytes)
        .await
        .map_err(|e| format!("写临时文件失败：{e}"))?;
    let res = push_from_local_to_target(caps, copy_cfg, &tmp, target_abs, overwrite).await;
    let _ = tokio::fs::remove_file(&tmp).await;
    res
}

/// 下载目标文件到宿主本地文件，返回（字节数、sha256、复制方式）。
pub async fn pull_target_to_local(
    caps: &ProbeCache,
    copy_cfg: Option<&CopyConfig>,
    source_abs: &str,
    host_dst: &Path,
    overwrite: bool,
) -> Result<(u64, String, String), String> {
    if overwrite {
        // 先写到宿主同目录临时文件，完成后原子替换。
    }
    if let Some(parent) = host_dst.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("创建宿主目标目录失败：{e}"))?;
    }
    let host_tmp = host_dst.with_file_name(format!(
        ".boxes-pull-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));

    if let Some(custom) = copy_cfg.and_then(|c| c.download.as_ref()) {
        let argv = render_command_template(custom, &host_tmp.to_string_lossy(), source_abs)?;
        let out = run_capture(argv, None, std::time::Duration::from_secs(600)).await?;
        if out.code != Some(0) {
            let _ = tokio::fs::remove_file(&host_tmp).await;
            return Err(format!(
                "自定义 download 复制命令失败，退出码 {:?}：{}",
                out.code,
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        finish_host_tmp(&host_tmp, host_dst, overwrite).await?;
        let sha = sha256_file(host_dst).await?;
        let size = tokio::fs::metadata(host_dst)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        return Ok((size, sha, "custom".to_string()));
    }

    let mut method: Option<String> = None;
    if is_local_target(caps) {
        if !overwrite && tokio::fs::try_exists(host_dst).await.unwrap_or(false) {
            return Err(format!("宿主目标文件已存在：{}", host_dst.display()));
        }
        tokio::fs::copy(source_abs, &host_tmp)
            .await
            .map_err(|e| format!("本地复制失败：{e}"))?;
        method = Some("local".to_string());
    } else if let Some((mut cp_prefix, container, m)) = parse_engine_cp(&caps.base) {
        cp_prefix.push(format!("{container}:{source_abs}"));
        cp_prefix.push(host_tmp.to_string_lossy().into_owned());
        if let Ok(out) = run_capture(cp_prefix, None, std::time::Duration::from_secs(600)).await
            && out.code == Some(0)
        {
            method = Some(m);
        }
    } else if let Some(sftp) = build_sftp_argv(&caps.base)
        && !source_abs.contains('"')
    {
        let line = format!(
            "get {} {}\n",
            quote_sftp(source_abs),
            quote_sftp(&host_tmp.to_string_lossy())
        );
        if let Ok(out) = run_capture(
            sftp,
            Some(line.into_bytes()),
            std::time::Duration::from_secs(600),
        )
        .await
            && out.code == Some(0)
            && tokio::fs::try_exists(&host_tmp).await.unwrap_or(false)
        {
            method = Some("sftp".to_string());
        }
    }

    if method.is_none() {
        // Stream 下载：子进程 stdout 直接是原始字节流。
        let script = match caps.family {
            DialectFamily::PowerShell => {
                format!(
                    "$s = [IO.File]::OpenRead({}); try {{ $s.CopyTo([Console]::OpenStandardOutput()) }} finally {{ $s.Dispose() }}",
                    quote_ps_ps(source_abs)
                )
            }
            _ => format!(
                "cat {}",
                shell_escape::unix::escape(std::borrow::Cow::Borrowed(source_abs))
            ),
        };
        let argv = crate::channel::meta_script_argv(caps, &script);
        let mut child = spawn_process(argv, false)?;
        let mut stdout = child.stdout.take().ok_or("缺少 stdout")?;
        let mut out_file = tokio::fs::File::create(&host_tmp)
            .await
            .map_err(|e| format!("创建宿主临时文件失败：{e}"))?;
        let copy_res = tokio::time::timeout(std::time::Duration::from_secs(600), async {
            let mut buf = vec![0u8; 65536];
            loop {
                let n = stdout.read(&mut buf).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                out_file
                    .write_all(&buf[..n])
                    .await
                    .map_err(|e| e.to_string())?;
            }
            out_file.flush().await.map_err(|e| e.to_string())?;
            Ok::<(), String>(())
        })
        .await;
        drop(out_file);
        let code = tokio::time::timeout(std::time::Duration::from_secs(60), child.wait()).await;
        if copy_res.is_err()
            || code.is_err()
            || !code.unwrap().map(|s| s.success()).unwrap_or(false)
        {
            kill_local_child(&mut child).await;
            let _ = tokio::fs::remove_file(&host_tmp).await;
            return Err(format!("Stream 下载目标文件失败：{source_abs}"));
        }
        method = Some("stream".to_string());
    }

    let method_str = method.unwrap_or_else(|| "stream".to_string());
    finish_host_tmp(&host_tmp, host_dst, overwrite).await?;
    let sha = sha256_file(host_dst).await?;
    let size = tokio::fs::metadata(host_dst)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    Ok((size, sha, method_str))
}

async fn finish_host_tmp(tmp: &Path, dst: &Path, overwrite: bool) -> Result<(), String> {
    if !overwrite && tokio::fs::try_exists(dst).await.unwrap_or(false) {
        let _ = tokio::fs::remove_file(tmp).await;
        return Err(format!("目标文件已存在：{}", dst.display()));
    }
    #[cfg(windows)]
    if overwrite && tokio::fs::try_exists(dst).await.unwrap_or(false) {
        tokio::fs::remove_file(dst)
            .await
            .map_err(|e| format!("替换宿主文件失败：{e}"))?;
    }
    tokio::fs::rename(tmp, dst)
        .await
        .map_err(|e| format!("落盘目标文件失败：{e}"))
}
