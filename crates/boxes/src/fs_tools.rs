//! 模型 `fs_*` 与二进制传输工具逻辑（运行在目标环境内，不直写宿主目录）。

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::Config;
use crate::probe::{DialectFamily, ProbeCache};
use crate::service::SandboxInstance;

const READ_MEMORY_LIMIT_BYTES: usize = 1024 * 1024;
const EDIT_MEMORY_LIMIT_BYTES: usize = 32 * 1024 * 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn default_list_path() -> String {
    ".".to_string()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReadEncoding {
    #[default]
    Auto,
    Text,
    Base64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WriteEncoding {
    #[default]
    Utf8,
    Base64,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    /// 沙箱工作目录内的相对路径或目标内绝对路径
    pub path: String,
    /// 文本为行偏移，base64 为字节偏移，默认 0
    #[serde(default)]
    pub offset: Option<u64>,
    /// 文本为行数，base64 为字节数；不给就读到文件末尾（单次上限 1 MiB）
    #[serde(default)]
    pub limit: Option<usize>,
    /// 输出编码，默认 auto（非文本自动转 base64）
    #[serde(default)]
    pub encoding: ReadEncoding,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteArgs {
    /// 目标路径
    pub path: String,
    /// 要写入的内容
    pub content: String,
    /// content 编码，默认 utf8
    #[serde(default)]
    pub encoding: WriteEncoding,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListArgs {
    /// 目录相对路径，默认 .
    #[serde(default = "default_list_path")]
    pub path: String,
    /// 是否递归列举，默认 false
    #[serde(default)]
    pub recursive: bool,
    /// 递归时最多深入子目录层数（0 只列一层，1 再进一层；不给遍历全部）
    #[serde(default)]
    pub max_depth: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatArgs {
    /// 目标路径
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MkdirArgs {
    /// 目录路径
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveArgs {
    /// 要删除的路径
    pub path: String,
    /// 递归删除目录，默认 false
    #[serde(default)]
    pub recursive: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditArgs {
    /// 目标文件路径
    pub path: String,
    /// 被替换的字符串
    pub old_string: String,
    /// 新字符串
    pub new_string: String,
    /// 替换全部出现，默认 false（默认要求恰好一次）
    #[serde(default)]
    pub replace_all: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PushArgs {
    /// 宿主侧源文件（`local/<路径>` 或宿主工作目录内相对路径）
    pub local_path: String,
    /// 目标沙箱内目标路径
    pub path: String,
    /// 是否覆盖已存在文件，默认 true
    #[serde(default = "default_true")]
    pub overwrite: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PullArgs {
    /// 目标沙箱内源文件路径
    pub path: String,
    /// 宿主侧目标文件（`local/<路径>` 或宿主工作目录内相对路径）
    pub local_path: String,
    /// 是否覆盖已存在文件，默认 true
    #[serde(default = "default_true")]
    pub overwrite: bool,
}

fn quote_posix(s: &str) -> String {
    shell_escape::unix::escape(std::borrow::Cow::Borrowed(s)).into_owned()
}

fn quote_ps(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// 把工作目录根与相对 `rel` 拼成目标绝对路径（SaveSpace 写入用，rel 已校验无越界）。
pub fn join_work_root(work_root: &str, rel: &Path, _family: DialectFamily) -> String {
    let sep = if work_root.contains('\\') { '\\' } else { '/' };
    let base = work_root.trim_end_matches(['/', '\\']);
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if rel_str.is_empty() {
        return base.to_string();
    }
    if sep == '\\' {
        format!("{base}\\{}", rel_str.replace('/', "\\"))
    } else {
        format!("{base}/{rel_str}")
    }
}

fn is_abs_target(input: &str, family: DialectFamily) -> bool {
    if input.starts_with('/') || input.starts_with("\\\\") {
        return true;
    }
    if family == DialectFamily::PowerShell && input.len() >= 2 && input.as_bytes()[1] == b':' {
        return true;
    }
    false
}

fn normalize_target_string(path: &str, family: DialectFamily) -> String {
    let is_win_style = family == DialectFamily::PowerShell || path.contains('\\');
    let unified = if is_win_style {
        path.replace('\\', "/")
    } else {
        path.to_string()
    };
    let prefix = if unified.starts_with('/') {
        "/".to_string()
    } else if unified.len() >= 2 && unified.as_bytes()[1] == b':' {
        format!("{}/", &unified[..2])
    } else {
        String::new()
    };
    let rest = unified.strip_prefix(&prefix).unwrap_or(&unified);
    let mut parts: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if parts.last().is_some_and(|p| *p != "..") {
                parts.pop();
            } else if prefix.is_empty() {
                parts.push("..");
            }
        } else {
            parts.push(seg);
        }
    }
    if prefix.is_empty() {
        if parts.is_empty() {
            ".".to_string()
        } else {
            parts.join("/")
        }
    } else {
        format!("{prefix}{}", parts.join("/"))
    }
}

/// 解析模型传入的目标路径：相对路径基于沙箱默认工作根 `work_root`，绝对路径原样规范化。
pub fn resolve_target_path(
    work_root: &str,
    input: &str,
    family: DialectFamily,
) -> Result<String, String> {
    if input.contains('\0') {
        return Err("路径不能包含 NUL 字符".to_string());
    }
    if input.trim().is_empty() {
        return Err("路径不能为空".to_string());
    }
    let full = if is_abs_target(input, family) {
        input.to_string()
    } else {
        format!("{}/{}", work_root.trim_end_matches(['/', '\\']), input)
    };
    Ok(normalize_target_string(&full, family))
}

async fn meta_on(
    inst: &Arc<SandboxInstance>,
    cache: &ProbeCache,
    persistent: bool,
    body: &str,
) -> Result<(String, i32), String> {
    inst.run_meta_script(cache, body, persistent).await
}

struct TargetStat {
    kind: String,
    size: u64,
    symlink: bool,
}

async fn stat_target(
    inst: &Arc<SandboxInstance>,
    cache: &ProbeCache,
    persistent: bool,
    target: &str,
    display: &str,
) -> Result<TargetStat, String> {
    let body = match cache.family {
        DialectFamily::PowerShell => {
            let q = quote_ps(target);
            format!(
                "try {{ $i = Get-Item -LiteralPath {q} -Force -ErrorAction Stop }} catch {{ exit 44 }}; $sl = if ($i.LinkType) {{ 1 }} else {{ 0 }}; $k = if ($i.PSIsContainer) {{ 'dir' }} elseif ($i -is [IO.FileInfo]) {{ 'file' }} else {{ 'other' }}; $sz = if ($i.PSIsContainer) {{ 0 }} else {{ $i.Length }}; Write-Output \"$k $sz $sl\""
            )
        }
        _ => {
            let q = quote_posix(target);
            format!(
                "if [ ! -e {q} ] && [ ! -L {q} ]; then exit 44; fi; sl=0; [ -L {q} ] && sl=1; if [ -f {q} ]; then k=file; elif [ -d {q} ]; then k=dir; elif [ -L {q} ]; then k=symlink; else k=other; fi; sz=0; if [ \"$k\" = file ]; then sz=$(wc -c < {q} 2>/dev/null || echo 0); fi; printf '%s %s %s\\n' \"$k\" \"$sz\" \"$sl\""
            )
        }
    };
    let (out, code) = meta_on(inst, cache, persistent, &body).await?;
    if code == 44 {
        return Err(format!("路径不存在: {display}"));
    }
    if code != 0 {
        return Err(format!("查看路径失败（退出码 {code}）: {out}"));
    }
    let line = out.lines().next().unwrap_or("").trim().to_string();
    let mut parts = line.split_whitespace();
    let kind = parts.next().unwrap_or("file").to_string();
    let size = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let symlink = parts.next() == Some("1");
    Ok(TargetStat {
        kind,
        size,
        symlink,
    })
}

async fn stream_read_to_vec(
    cache: &ProbeCache,
    target: &str,
    skip_bytes: u64,
    max_bytes: usize,
) -> Result<(Vec<u8>, u64, bool), String> {
    let script = match cache.family {
        DialectFamily::PowerShell => {
            format!(
                "$s = [IO.File]::OpenRead({}); try {{ $s.CopyTo([Console]::OpenStandardOutput()) }} finally {{ $s.Dispose() }}",
                quote_ps(target)
            )
        }
        _ => format!("cat {}", quote_posix(target)),
    };
    let argv = crate::channel::meta_script_argv(cache, &script);
    let mut child = crate::channel::spawn_process(argv, false)?;
    let mut stdout = child.stdout.take().ok_or("缺少 stdout")?;
    let pid = child.id();

    let read_job = async move {
        if skip_bytes > 0 {
            let mut remaining = skip_bytes;
            let mut junk = [0u8; 65536];
            while remaining > 0 {
                let want = remaining.min(junk.len() as u64) as usize;
                match tokio::io::AsyncReadExt::read(&mut stdout, &mut junk[..want]).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => remaining -= n as u64,
                }
            }
        }
        let mut out = Vec::new();
        let mut buf = [0u8; 32768];
        loop {
            if out.len() >= max_bytes {
                break;
            }
            let want = (max_bytes - out.len()).min(buf.len());
            match tokio::io::AsyncReadExt::read(&mut stdout, &mut buf[..want]).await {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) => return Err(format!("读取目标文件流失败：{e}")),
            }
        }
        Ok(out)
    };

    let out = tokio::time::timeout(std::time::Duration::from_secs(60), read_job)
        .await
        .map_err(|_| "读取目标文件超时".to_string())??;
    // 关闭连接管道（本机子进程由 kill_on_drop 结束；远端 cat 收到 EOF/SIGPIPE）。
    crate::channel::kill_local_pid(&mut child, pid).await;
    let got = out.len() as u64;
    Ok((out, skip_bytes + got, false))
}

pub async fn read(
    inst: &Arc<SandboxInstance>,
    cache: &ProbeCache,
    persistent: bool,
    args: ReadArgs,
) -> Result<String, String> {
    let target = resolve_target_path(&cache.work_root, &args.path, cache.family)?;
    let st = stat_target(inst, cache, persistent, &target, &args.path).await?;
    if st.kind != "file" {
        return Err(format!("不是普通文件: {}", args.path));
    }
    let size = st.size;
    match args.encoding {
        ReadEncoding::Base64 => {
            read_base64_page(cache, &args.path, target, size, args.offset, args.limit).await
        }
        ReadEncoding::Text => {
            match read_text_page(cache, &args.path, &target, size, args.offset, args.limit).await? {
                Some(s) => Ok(s),
                None => Err(format!(
                    "文件不是 UTF-8 文本（含 NUL 字节或不是合法 UTF-8），请用 encoding=base64: {}",
                    args.path
                )),
            }
        }
        ReadEncoding::Auto => {
            match read_text_page(cache, &args.path, &target, size, args.offset, args.limit).await? {
                Some(s) => Ok(s),
                None => {
                    read_base64_page(cache, &args.path, target, size, args.offset, args.limit).await
                }
            }
        }
    }
}

async fn read_base64_page(
    cache: &ProbeCache,
    path_field: &str,
    target: String,
    size: u64,
    offset: Option<u64>,
    limit: Option<usize>,
) -> Result<String, String> {
    let start = offset.unwrap_or(0).min(size);
    let wanted = limit
        .unwrap_or(READ_MEMORY_LIMIT_BYTES)
        .min(READ_MEMORY_LIMIT_BYTES);
    let (data, _, _) = stream_read_to_vec(cache, &target, start, wanted).await?;
    let actual_end = start + data.len() as u64;
    let filled = data.len();
    serde_json::to_string_pretty(&json!({
        "path": path_field,
        "encoding": "base64",
        "content": STANDARD.encode(&data),
        "offset": start,
        "limit": filled,
        "size": size,
        "truncated": actual_end < size,
    }))
    .map_err(|e| e.to_string())
}

struct Utf8Check {
    tail: Vec<u8>,
}
impl Utf8Check {
    fn new() -> Self {
        Self { tail: Vec::new() }
    }
    fn feed(&mut self, bytes: &[u8]) -> bool {
        if self.tail.is_empty() {
            match std::str::from_utf8(bytes) {
                Ok(_) => true,
                Err(e) if e.error_len().is_some() => false,
                Err(e) => {
                    self.tail.extend_from_slice(&bytes[e.valid_up_to()..]);
                    true
                }
            }
        } else {
            self.tail.extend_from_slice(bytes);
            match std::str::from_utf8(&self.tail) {
                Ok(_) => {
                    self.tail.clear();
                    true
                }
                Err(e) if e.error_len().is_some() => false,
                Err(e) => {
                    let rest = self.tail.split_off(e.valid_up_to());
                    self.tail = rest;
                    true
                }
            }
        }
    }
    fn finish(&self) -> bool {
        self.tail.is_empty()
    }
}

fn wants_line(
    line_index: usize,
    start_req: usize,
    limit: Option<usize>,
    selected: usize,
    stopped: bool,
) -> bool {
    !stopped && line_index >= start_req && limit.is_none_or(|l| selected < l)
}

fn scan_text_stream<R: Read>(
    reader: &mut R,
    offset: Option<u64>,
    limit: Option<usize>,
    original: &str,
) -> Result<Option<(String, usize, usize, usize)>, String> {
    let start_req = usize::try_from(offset.unwrap_or(0)).unwrap_or(usize::MAX);
    let mut chunk = vec![0u8; 65536];
    let mut utf8 = Utf8Check::new();
    let mut content: Vec<u8> = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut total_lines = 0usize;
    let mut selected_lines = 0usize;
    let mut line_index = 0usize;
    let mut has_pending = false;
    let mut stopped_by_cap = false;
    let mut storing = wants_line(line_index, start_req, limit, selected_lines, false);

    loop {
        let read = reader
            .read(&mut chunk)
            .map_err(|e| format!("读取文件失败: {e}"))?;
        let eof = read == 0;
        if read > 0 {
            let bytes = &chunk[..read];
            if bytes.contains(&0) || !utf8.feed(bytes) {
                return Ok(None);
            }
            for &byte in bytes {
                if byte == b'\n' {
                    if storing && content.len() + current.len() + 1 > READ_MEMORY_LIMIT_BYTES {
                        if content.is_empty() {
                            return Err(format!(
                                "文件单行超过 fs_read 内存上限 {READ_MEMORY_LIMIT_BYTES} 字节，请用 encoding=base64 按字节 offset/limit 分页读取: {original}"
                            ));
                        }
                        current.clear();
                        storing = false;
                        stopped_by_cap = true;
                    }
                    if storing {
                        content.extend_from_slice(&current);
                        content.push(b'\n');
                        selected_lines += 1;
                    }
                    current.clear();
                    total_lines += 1;
                    line_index += 1;
                    has_pending = false;
                    storing =
                        wants_line(line_index, start_req, limit, selected_lines, stopped_by_cap);
                } else {
                    has_pending = true;
                    if storing {
                        if content.len() + current.len() >= READ_MEMORY_LIMIT_BYTES {
                            if content.is_empty() {
                                return Err(format!(
                                    "文件单行超过 fs_read 内存上限 {READ_MEMORY_LIMIT_BYTES} 字节，请用 encoding=base64 按字节 offset/limit 分页读取: {original}"
                                ));
                            }
                            current.clear();
                            storing = false;
                            stopped_by_cap = true;
                        } else {
                            current.push(byte);
                        }
                    }
                }
            }
        }
        if eof {
            if has_pending {
                if storing {
                    content.extend_from_slice(&current);
                    selected_lines += 1;
                }
                total_lines += 1;
            }
            break;
        }
    }
    if !utf8.finish() {
        return Ok(None);
    }
    let start = start_req.min(total_lines);
    let end = start + selected_lines;
    let content = String::from_utf8(content).map_err(|_| "内部 UTF-8 错误".to_string())?;
    Ok(Some((content, total_lines, start, end)))
}

async fn read_text_page(
    cache: &ProbeCache,
    path_field: &str,
    target: &str,
    size: u64,
    offset: Option<u64>,
    limit: Option<usize>,
) -> Result<Option<String>, String> {
    let script = match cache.family {
        DialectFamily::PowerShell => {
            format!(
                "$s = [IO.File]::OpenRead({}); try {{ $s.CopyTo([Console]::OpenStandardOutput()) }} finally {{ $s.Dispose() }}",
                quote_ps(target)
            )
        }
        _ => format!("cat {}", quote_posix(target)),
    };
    let argv = crate::channel::meta_script_argv(cache, &script);
    let mut child = crate::channel::spawn_process(argv, false)?;
    let stdout = child.stdout.take().ok_or("缺少 stdout")?;
    let pid = child.id();
    let path_field = path_field.to_string();
    let original = path_field.clone();
    let path_for_out = path_field.clone();
    let handle = tokio::task::spawn_blocking(move || {
        let mut bridge = tokio_util::io::SyncIoBridge::new(stdout);
        scan_text_stream(&mut bridge, offset, limit, &original)
    });
    let res = tokio::time::timeout(std::time::Duration::from_secs(60), handle)
        .await
        .map_err(|_| "文本扫描超时".to_string())?
        .map_err(|e| format!("扫描任务异常：{e}"))?;
    // 扫描结束管道 EOF 后回收子进程。
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
    crate::channel::kill_local_pid(&mut child, pid).await;
    match res? {
        Some((content, total_lines, start, end)) => {
            let s = serde_json::to_string_pretty(&json!({
                "path": path_for_out,
                "encoding": "utf8",
                "content": content,
                "offset": start,
                "limit": end - start,
                "total_lines": total_lines,
                "size": size,
                "truncated": end < total_lines,
            }))
            .map_err(|e| e.to_string())?;
            Ok(Some(s))
        }
        None => Ok(None),
    }
}

/// 将原始字节经独立子进程 stdin 写入目标文件（原子替换）。
pub async fn write_raw_bytes_to_target(
    cache: &ProbeCache,
    target: &str,
    bytes: &[u8],
) -> Result<usize, String> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let script = match cache.family {
        DialectFamily::PowerShell => {
            let parent = target
                .rsplit_once(['/', '\\'])
                .map(|(p, _)| p)
                .unwrap_or("");
            let tmp = format!("{parent}/.boxes-w-{}-{seq}.tmp", std::process::id());
            let qtmp = quote_ps(&tmp);
            let qdest = quote_ps(target);
            format!(
                "$parent = {}; if ($parent -and -not (Test-Path -LiteralPath $parent)) {{ New-Item -ItemType Directory -Force -Path $parent | Out-Null }}; $in = [Console]::OpenStandardInput(); $out = [IO.File]::Create({qtmp}); try {{ $in.CopyTo($out) }} finally {{ $out.Dispose() }}; Move-Item -LiteralPath {qtmp} -Destination {qdest} -Force",
                quote_ps(parent)
            )
        }
        _ => {
            let parent = target.rsplit_once('/').map(|(p, _)| p).unwrap_or(".");
            let tmp = format!("{parent}/.boxes-w-{}-{seq}.tmp", std::process::id());
            format!(
                "pdir={}; mkdir -p \"$pdir\" || exit 1; t={}; trap 'rm -f \"$t\"' EXIT; cat > \"$t\" && mv -f \"$t\" {}",
                quote_posix(parent),
                quote_posix(&tmp),
                quote_posix(target)
            )
        }
    };
    let argv = crate::channel::meta_script_argv(cache, &script);
    let mut child = crate::channel::spawn_process(argv, true)?;
    let mut stdin = child.stdin.take().ok_or("缺少 stdin")?;
    let mut stderr = child.stderr.take().ok_or("缺少 stderr")?;
    let pid = child.id();

    let write_job = async {
        for chunk in bytes.chunks(65536) {
            stdin
                .write_all(chunk)
                .await
                .map_err(|e| format!("写目标传输管道失败：{e}"))?;
        }
        stdin.shutdown().await.map_err(|e| e.to_string())?;
        drop(stdin);
        let mut err_buf = Vec::new();
        let _ = stderr.read_to_end(&mut err_buf).await;
        let status = child.wait().await.map_err(|e| e.to_string())?;
        Ok::<(bool, String), String>((
            status.success(),
            String::from_utf8_lossy(&err_buf).into_owned(),
        ))
    };
    match tokio::time::timeout(std::time::Duration::from_secs(120), write_job).await {
        Ok(Ok((true, _))) => Ok(bytes.len()),
        Ok(Ok((false, err))) => Err(format!("写入目标文件失败：{err}")),
        _ => {
            crate::channel::kill_local_pid(&mut child, pid).await;
            Err("写入目标文件超时或子进程异常退出".to_string())
        }
    }
}

pub async fn write(
    _inst: &Arc<SandboxInstance>,
    cache: &ProbeCache,
    args: WriteArgs,
) -> Result<String, String> {
    let target = resolve_target_path(&cache.work_root, &args.path, cache.family)?;
    let data = match args.encoding {
        WriteEncoding::Utf8 => args.content.into_bytes(),
        WriteEncoding::Base64 => STANDARD
            .decode(args.content.as_bytes())
            .map_err(|e| format!("content 不是合法 base64: {e}"))?,
    };
    let bytes_written = write_raw_bytes_to_target(cache, &target, &data).await?;
    serde_json::to_string_pretty(&json!({"path": args.path, "bytes_written": bytes_written}))
        .map_err(|e| e.to_string())
}

pub async fn edit(
    inst: &Arc<SandboxInstance>,
    cache: &ProbeCache,
    persistent: bool,
    args: EditArgs,
) -> Result<String, String> {
    if args.old_string.is_empty() {
        return Err("old_string 不能为空".to_string());
    }
    let target = resolve_target_path(&cache.work_root, &args.path, cache.family)?;
    let (data, _, _) = stream_read_to_vec(cache, &target, 0, EDIT_MEMORY_LIMIT_BYTES + 1).await?;
    if data.len() > EDIT_MEMORY_LIMIT_BYTES {
        return Err(format!(
            "文件超过 fs_edit 大小上限 {} 字节，请改用 shell 工具处理: {}",
            EDIT_MEMORY_LIMIT_BYTES, args.path
        ));
    }
    let text =
        String::from_utf8(data).map_err(|_| format!("只能编辑 UTF-8 文本文件: {}", args.path))?;
    let matches = text.matches(&args.old_string).count();
    if matches == 0 {
        return Err(format!("文件中没有找到 old_string: {}", args.path));
    }
    if !args.replace_all && matches > 1 {
        return Err(format!(
            "old_string 在文件中出现 {matches} 次，请提供更多上下文或设置 replace_all=true"
        ));
    }
    let replaced = matches;
    let new_text = if args.replace_all {
        text.replace(&args.old_string, &args.new_string)
    } else {
        text.replacen(&args.old_string, &args.new_string, 1)
    };
    let bytes_written = write_raw_bytes_to_target(cache, &target, new_text.as_bytes()).await?;
    let _ = (inst, persistent);
    serde_json::to_string_pretty(
        &json!({"path": args.path, "replaced": replaced, "bytes_written": bytes_written}),
    )
    .map_err(|e| e.to_string())
}

fn rel_display_for_child(
    base_input: &str,
    target_abs: &str,
    child_under: &str,
    family: DialectFamily,
) -> (String, String) {
    // 返回（path 字段, name 字段）
    let clean_child = child_under
        .trim_start_matches(['/', '\\'])
        .replace('\\', "/");
    let name = clean_child.rsplit('/').next().unwrap_or("").to_string();
    let base_disp = base_input
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();
    let path_field = if base_disp.is_empty() || base_disp == "." {
        clean_child.clone()
    } else if is_abs_target(base_input, family) {
        format!(
            "{}/{}",
            target_abs.replace('\\', "/").trim_end_matches('/'),
            clean_child
        )
    } else {
        format!("{base_disp}/{clean_child}")
    };
    (path_field, name)
}

pub async fn list(
    inst: &Arc<SandboxInstance>,
    cache: &ProbeCache,
    persistent: bool,
    args: ListArgs,
) -> Result<String, String> {
    let target = resolve_target_path(&cache.work_root, &args.path, cache.family)?;
    let body = match cache.family {
        DialectFamily::PowerShell => {
            let q = quote_ps(&target);
            format!(
                "$r = {q}.TrimEnd([char[]]@('\\','/')); if (-not (Test-Path -LiteralPath $r -PathType Container)) {{ exit 42 }}; Get-ChildItem -LiteralPath $r -Recurse -Force -ErrorAction SilentlyContinue | ForEach-Object {{ $sl = if ($_.LinkType) {{ 1 }} else {{ 0 }}; $k = if ($sl -eq 1) {{ 'symlink' }} elseif ($_.PSIsContainer) {{ 'dir' }} elseif ($_.PSIsContainer -eq $false -and $_ -is [IO.FileInfo]) {{ 'file' }} else {{ 'other' }}; $sz = if ($_.PSIsContainer) {{ 0 }} else {{ $_.Length }}; $rel = $_.FullName.Substring($r.Length).TrimStart([char[]]@('\\','/')); Write-Output \"$k $sz $rel\" }}"
            )
        }
        _ => {
            let q = quote_posix(&target);
            format!(
                "t={q}; if [ ! -d \"$t\" ]; then exit 42; fi; find \"$t\" 2>/dev/null | while IFS= read -r p; do if [ \"$p\" = \"$t\" ]; then continue; fi; if [ -L \"$p\" ]; then k=symlink; s=0; elif [ -d \"$p\" ]; then k=dir; s=0; elif [ -f \"$p\" ]; then k=file; s=$(wc -c < \"$p\" 2>/dev/null || echo 0); else k=other; s=0; fi; rel=${{p#\"$t\"/}}; printf '%s %s %s\\n' \"$k\" \"$s\" \"$rel\"; done"
            )
        }
    };
    let (out, code) = meta_on(inst, cache, persistent, &body).await?;
    if code == 42 {
        return Err(format!("路径不存在或不是目录: {}", args.path));
    }
    if code != 0 {
        return Err(format!("列举目录失败（退出码 {code}）: {out}"));
    }

    let max_levels: Option<usize> = if args.recursive {
        args.max_depth.map(|d| d + 1)
    } else {
        Some(1)
    };
    let mut entries: Vec<Value> = Vec::new();
    for line in out.lines() {
        let l = line.trim_end_matches('\r');
        if l.is_empty() {
            continue;
        }
        let mut parts = l.splitn(3, ' ');
        let kind = parts.next().unwrap_or("other").to_string();
        let size = parts
            .next()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let rel = parts.next().unwrap_or("").to_string();
        if rel.is_empty() {
            continue;
        }
        let levels = rel.split('/').filter(|s| !s.is_empty()).count();
        if let Some(max_l) = max_levels
            && levels > max_l
        {
            continue;
        }
        let (path_field, name) = rel_display_for_child(&args.path, &target, &rel, cache.family);
        entries.push(json!({"path": path_field, "name": name, "kind": kind, "size": size}));
    }
    entries.sort_by(|a, b| {
        a["path"]
            .as_str()
            .unwrap_or("")
            .cmp(b["path"].as_str().unwrap_or(""))
    });
    serde_json::to_string_pretty(&json!({"path": args.path, "entries": entries}))
        .map_err(|e| e.to_string())
}

pub async fn stat(
    inst: &Arc<SandboxInstance>,
    cache: &ProbeCache,
    persistent: bool,
    args: StatArgs,
) -> Result<String, String> {
    let target = resolve_target_path(&cache.work_root, &args.path, cache.family)?;
    let st = stat_target(inst, cache, persistent, &target, &args.path).await?;
    serde_json::to_string_pretty(
        &json!({"path": args.path, "kind": st.kind, "size": st.size, "symlink": st.symlink}),
    )
    .map_err(|e| e.to_string())
}

pub async fn mkdir(
    inst: &Arc<SandboxInstance>,
    cache: &ProbeCache,
    persistent: bool,
    args: MkdirArgs,
) -> Result<String, String> {
    let target = resolve_target_path(&cache.work_root, &args.path, cache.family)?;
    let body = match cache.family {
        DialectFamily::PowerShell => {
            let q = quote_ps(&target);
            format!(
                "if (Test-Path -LiteralPath {q}) {{ if ((Get-Item -LiteralPath {q}).PSIsContainer) {{ Write-Output 'EXISTS' }} else {{ exit 3 }} }} else {{ New-Item -ItemType Directory -Force -Path {q} -ErrorAction Stop | Out-Null; Write-Output 'CREATED' }}"
            )
        }
        _ => {
            let q = quote_posix(&target);
            format!(
                "if [ -d {q} ]; then printf 'EXISTS\\n'; elif [ -e {q} ]; then exit 3; else mkdir -p {q} && printf 'CREATED\\n'; fi"
            )
        }
    };
    let (out, code) = meta_on(inst, cache, persistent, &body).await?;
    if code != 0 {
        return Err(format!(
            "创建目录失败（路径可能已被非目录占用）: {}",
            args.path
        ));
    }
    let created = out.lines().any(|l| l.trim() == "CREATED");
    serde_json::to_string_pretty(&json!({"path": args.path, "created": created}))
        .map_err(|e| e.to_string())
}

pub async fn remove(
    inst: &Arc<SandboxInstance>,
    cache: &ProbeCache,
    persistent: bool,
    args: RemoveArgs,
) -> Result<String, String> {
    let target = resolve_target_path(&cache.work_root, &args.path, cache.family)?;
    if target == normalize_target_string(&cache.work_root, cache.family)
        || target == "/"
        || target.ends_with(":/")
    {
        return Err("不能删除沙箱默认工作目录本身或根目录".to_string());
    }
    let body = match cache.family {
        DialectFamily::PowerShell => {
            let q = quote_ps(&target);
            let rec = if args.recursive { "-Recurse" } else { "" };
            format!(
                "if (-not (Test-Path -LiteralPath {q})) {{ exit 44 }}; Remove-Item -LiteralPath {q} -Force {rec} -ErrorAction Stop"
            )
        }
        _ => {
            let q = quote_posix(&target);
            if args.recursive {
                format!("if [ ! -e {q} ] && [ ! -L {q} ]; then exit 44; fi; rm -rf {q}")
            } else {
                format!(
                    "if [ ! -e {q} ] && [ ! -L {q} ]; then exit 44; fi; if [ -d {q} ] && [ ! -L {q} ]; then rmdir {q} || exit 45; else rm -f {q}; fi"
                )
            }
        }
    };
    let (_out, code) = meta_on(inst, cache, persistent, &body).await?;
    if code == 44 {
        return Err(format!("路径不存在: {}", args.path));
    }
    if code == 45 {
        return Err(format!(
            "目录非空，需要 recursive=true 才能删除: {}",
            args.path
        ));
    }
    if code != 0 {
        return Err(format!("删除路径失败（退出码 {code}）: {}", args.path));
    }
    serde_json::to_string_pretty(&json!({"path": args.path, "removed": true}))
        .map_err(|e| e.to_string())
}

/// 把模型给的宿主侧路径（`local/...` 或相对路径）解析为限制在 `local_root` 内的安全绝对路径。
pub fn resolve_host_local_path(
    local_root: &Path,
    input: &str,
    for_write: bool,
) -> Result<PathBuf, String> {
    let trimmed = input.trim().replace('\\', "/");
    let rel_str = trimmed.strip_prefix("local/").unwrap_or(&trimmed);
    if rel_str.is_empty() || rel_str.contains('\0') {
        return Err("宿主侧路径不能为空".to_string());
    }
    let rel_path = Path::new(rel_str);
    let mut norm = PathBuf::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(s) => norm.push(s),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("宿主侧路径只允许在宿主工作目录内（{rel_str}）"));
            }
        }
    }
    if !norm.is_absolute() {
        // 拼上 local_root 并做根包含检查（写入时父目录 canonicalize）。
        let joined = local_root.join(&norm);
        let root_canon = local_root
            .canonicalize()
            .unwrap_or_else(|_| local_root.to_path_buf());
        if for_write {
            let parent = joined.parent().unwrap_or(local_root);
            std::fs::create_dir_all(parent).map_err(|e| format!("创建宿主目录失败：{e}"))?;
            let parent_canon = parent
                .canonicalize()
                .map_err(|e| format!("解析宿主父目录失败：{e}"))?;
            if !parent_canon.starts_with(&root_canon) {
                return Err("宿主路径符号链接逃逸被拒绝".to_string());
            }
            let fname = joined.file_name().ok_or("缺少文件名")?;
            return Ok(parent_canon.join(fname));
        } else {
            let canon = joined
                .canonicalize()
                .map_err(|e| format!("宿主文件不存在：{joined:?}（{e}）"))?;
            if !canon.starts_with(&root_canon) {
                return Err("宿主路径越出允许的工作目录".to_string());
            }
            return Ok(canon);
        }
    }
    Err("不支持绝对宿主路径，请传 `local/<相对路径>` 或宿主工作目录内相对路径".to_string())
}

pub async fn push(
    _config: &Config,
    local_root: &Path,
    cache: &ProbeCache,
    copy_cfg: Option<&crate::config::CopyConfig>,
    args: PushArgs,
) -> Result<String, String> {
    let host_src = resolve_host_local_path(local_root, &args.local_path, false)?;
    let target = resolve_target_path(&cache.work_root, &args.path, cache.family)?;
    let method =
        crate::copy::push_from_local_to_target(cache, copy_cfg, &host_src, &target, args.overwrite)
            .await?;
    let sha = crate::copy::sha256_file(&host_src).await?;
    let size = tokio::fs::metadata(&host_src)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    serde_json::to_string_pretty(
        &json!({"path": args.path, "bytes_written": size, "sha256": sha, "method": method}),
    )
    .map_err(|e| e.to_string())
}

pub async fn pull(
    local_root: &Path,
    cache: &ProbeCache,
    copy_cfg: Option<&crate::config::CopyConfig>,
    args: PullArgs,
) -> Result<String, String> {
    let target = resolve_target_path(&cache.work_root, &args.path, cache.family)?;
    let host_dst = resolve_host_local_path(local_root, &args.local_path, true)?;
    let (size, sha, method) =
        crate::copy::pull_target_to_local(cache, copy_cfg, &target, &host_dst, args.overwrite)
            .await?;
    serde_json::to_string_pretty(&json!({"local_path": args.local_path, "bytes_written": size, "sha256": sha, "method": method})).map_err(|e| e.to_string())
}
