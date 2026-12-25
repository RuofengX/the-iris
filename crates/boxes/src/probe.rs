//! 目标命令前缀规范化、shell 方言识别与零配置探测（不探测 `/workspace`）。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::config::Config;

/// shell 方言族（决定生成脚本与 wrapper 的语法）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DialectFamily {
    /// POSIX sh / Bash 等兼容 shell。
    Posix,
    /// Fish shell。
    Fish,
    /// PowerShell（Windows PowerShell 或 pwsh）。
    PowerShell,
    /// Windows cmd 批处理。
    Cmd,
}

/// 探测结果缓存（含规范化前缀与拼接参数转义方式）。
#[derive(Debug, Clone)]
pub struct ProbeCache {
    /// 规范化后的连接前缀 argv（如 `["podman", "exec", "-i", "box"]`）。
    pub base: Vec<String>,
    pub family: DialectFamily,
    /// shell 名字（`bash` / `fish` / `powershell` / `sh` 等）。
    pub shell_name: String,
    /// 给模型看的方言标签（如 `PowerShell 5.1`、`bash`）。
    pub dialect_label: String,
    pub os: String,
    pub arch: String,
    /// 目标内执行脚本的解释器路径或名字。
    pub shell_bin: String,
    /// 目标内默认工作目录（显式 `cwd` 覆盖或 shell 初始目录）。
    pub work_root: String,
    pub home: String,
    pub temp_dir: String,
    /// 追加的 shell `-c` 参数是否需要单引号转义（ssh 等参数二次 join 前缀）。
    pub join_escape: bool,
}

/// 判断可执行 token 是否是已知 shell 名。
pub fn shell_name_of_token(token: &str) -> Option<&'static str> {
    let base = token
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(token)
        .trim_end_matches(".exe");
    match base.to_ascii_lowercase().as_str() {
        "sh" => Some("sh"),
        "bash" => Some("bash"),
        "dash" => Some("dash"),
        "ash" => Some("ash"),
        "zsh" => Some("zsh"),
        "fish" => Some("fish"),
        "powershell" => Some("powershell"),
        "pwsh" => Some("pwsh"),
        "cmd" => Some("cmd"),
        _ => None,
    }
}

/// 前缀最后一个 token 是否本身就是 shell 可执行文件。
pub fn prefix_ends_with_shell(argv: &[String]) -> bool {
    if argv
        .last()
        .filter(|t| !t.starts_with('-'))
        .and_then(|t| shell_name_of_token(t))
        .is_some()
    {
        return true;
    }
    // 本地 shell 带选项参数的形式，如 `powershell -NoProfile`、`bash --noprofile`。
    if let Some(first) = argv.first()
        && shell_name_of_token(first).is_some()
    {
        return argv[1..].iter().all(|a| a.starts_with('-'));
    }
    false
}

fn basename_lower(token: &str) -> String {
    token
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(token)
        .to_ascii_lowercase()
}

/// 找到容器引擎 `exec` 子命令的下标（支持 `podman exec` 与 `wsl ... podman exec`）。
pub fn exec_subcommand_pos(argv: &[String]) -> Option<usize> {
    let engine_idx = argv.iter().position(|t| {
        let b = basename_lower(t);
        b == "podman" || b == "docker"
    })?;
    argv.iter()
        .enumerate()
        .skip(engine_idx + 1)
        .find(|(_, t)| t.as_str() == "exec")
        .map(|(i, _)| i)
}

/// 规范化命令前缀：容器 exec 补 `-i`、拒绝 `-t`，ssh 补 `BatchMode=yes`。
pub fn normalize_command_argv(mut argv: Vec<String>) -> Result<Vec<String>, String> {
    if argv.is_empty() {
        return Err("command 不能为空".to_string());
    }
    for a in &argv {
        if a.contains('\0') || a.contains('\n') || a.contains('\r') {
            return Err("command 参数不能包含 NUL 或换行".to_string());
        }
    }
    if let Some(exec_pos) = exec_subcommand_pos(&argv) {
        let after = &argv[exec_pos + 1..];
        for a in after {
            let a_str = a.as_str();
            if a_str == "-t" || a_str == "--tty" || a_str == "-it" || a_str == "-ti" {
                return Err("沙箱连接命令不要加 `-t`（伪终端会混入回显和换行符并破坏二进制流），请改用 `-i`，例如去掉 `-t` 后重试".to_string());
            }
            if a_str.starts_with('-')
                && !a_str.starts_with("--")
                && a_str[1..].chars().any(|c| c == 't')
            {
                return Err(format!(
                    "沙箱连接参数 `{a_str}` 含伪终端选项 `t`，请去掉 `-t` 改用纯管道 `-i`"
                ));
            }
        }
        let has_i = after.iter().any(|a| a == "-i" || a == "--interactive");
        if !has_i {
            argv.insert(exec_pos + 1, "-i".to_string());
        }
    }
    let prog = basename_lower(&argv[0]);
    if prog == "ssh" {
        let has_bm = argv.iter().any(|a| a.contains("BatchMode"));
        if !has_bm {
            argv.insert(1, "BatchMode=yes".to_string());
            argv.insert(1, "-o".to_string());
        }
    }
    Ok(argv)
}

/// 未连接探测前按 `command` 静态推断的方言与标签。
pub fn infer_dialect_label(argv: &[String]) -> (DialectFamily, String) {
    let shell_tok = argv
        .last()
        .filter(|&t| shell_name_of_token(t).is_some())
        .or_else(|| argv.first().filter(|&t| shell_name_of_token(t).is_some()));
    if let Some(last) = shell_tok
        && let Some(name) = shell_name_of_token(last)
    {
        return match name {
            "powershell" | "pwsh" => (DialectFamily::PowerShell, "PowerShell".to_string()),
            "fish" => (DialectFamily::Fish, "fish".to_string()),
            "cmd" => (DialectFamily::Cmd, "Windows cmd".to_string()),
            other => (DialectFamily::Posix, other.to_string()),
        };
    }
    (DialectFamily::Posix, "POSIX sh".to_string())
}

fn escape_single(arg: &str) -> String {
    shell_escape::unix::escape(std::borrow::Cow::Borrowed(arg)).into_owned()
}

fn ps_encoded_arg(script: &str) -> String {
    use base64::Engine as _;
    let mut u16le = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        u16le.extend_from_slice(&unit.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(u16le)
}

/// 按方言把脚本拼接到连接前缀后（PowerShell 用 `-EncodedCommand` 免引号问题）。
pub fn build_shell_argv(
    base: &[String],
    family: DialectFamily,
    shell_bin: &str,
    script: &str,
    join_escape: bool,
) -> Vec<String> {
    let mut out = base.to_vec();
    match family {
        DialectFamily::PowerShell => {
            let b64 = ps_encoded_arg(script);
            let args = vec!["-NoProfile".to_string(), "-EncodedCommand".to_string(), b64];
            out.extend(args);
        }
        DialectFamily::Posix | DialectFamily::Fish => {
            let arg = if join_escape {
                escape_single(script)
            } else {
                script.to_string()
            };
            let ends_shell = prefix_ends_with_shell(base);
            let is_fish_script = family == DialectFamily::Fish;
            if ends_shell {
                out.push("-c".to_string());
                out.push(arg);
            } else {
                out.push(shell_bin.to_string());
                out.push("-c".to_string());
                out.push(arg);
            }
            let _ = is_fish_script;
        }
        DialectFamily::Cmd => {
            if prefix_ends_with_shell(base) {
                out.push("/C".to_string());
            } else {
                out.push(shell_bin.to_string());
                out.push("/C".to_string());
            }
            out.push(script.to_string());
        }
    }
    out
}

/// 构建元数据 POSIX 脚本调用（Fish 沙箱也通过 `sh -c` 执行内部 POSIX 脚本）。
pub fn build_posix_meta_argv(
    base: &[String],
    shell_bin: &str,
    posix_script: &str,
    join_escape: bool,
    family: DialectFamily,
) -> Vec<String> {
    if family == DialectFamily::Fish {
        // fish -c "sh -c '<escaped>'"：把 POSIX 元数据脚本交给目标 sh 跑。
        let inner = format!("{shell_bin} -c {}", escape_single(posix_script));
        return build_shell_argv(base, DialectFamily::Fish, shell_bin, &inner, join_escape);
    }
    if family == DialectFamily::PowerShell {
        return build_shell_argv(
            base,
            DialectFamily::PowerShell,
            shell_bin,
            posix_script,
            join_escape,
        );
    }
    build_shell_argv(
        base,
        DialectFamily::Posix,
        shell_bin,
        posix_script,
        join_escape,
    )
}

fn parse_kv(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let l = line.trim_end_matches('\r');
        if let Some(rest) = l.strip_prefix("__CAP_")
            && let Some((k, v)) = rest.split_once('=')
        {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

async fn run_probe_script(
    argv: Vec<String>,
    timeout: std::time::Duration,
) -> (Option<i32>, String, String) {
    match crate::channel::run_capture(argv, None, timeout).await {
        Ok(out) => (
            out.code,
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ),
        Err(e) => (None, String::new(), e),
    }
}

fn posix_probe_script() -> &'static str {
    r#"b=$(command -v sh 2>/dev/null || echo sh)
printf '__CAP_canary=%s\n' 'a"b$HOME'
printf '__CAP_shell_bin=%s\n' "$b"
printf '__CAP_os=%s\n' "$(uname -s 2>/dev/null || echo unknown)"
printf '__CAP_arch=%s\n' "$(uname -m 2>/dev/null || echo unknown)"
printf '__CAP_cwd=%s\n' "$PWD"
printf '__CAP_home=%s\n' "$HOME"
printf '__CAP_temp=%s\n' "${TMPDIR:-/tmp}"
"#
}

fn fish_probe_script() -> String {
    "printf '__CAP_canary=%s\\n' 'a\"b$HOME'\nprintf '__CAP_shell_bin=%s\\n' sh\nprintf '__CAP_os=%s\\n' (uname -s)\nprintf '__CAP_arch=%s\\n' (uname -m)\nprintf '__CAP_cwd=%s\\n' \"$PWD\"\nprintf '__CAP_home=%s\\n' \"$HOME\"\nprintf '__CAP_temp=%s\\n' \"$TMPDIR\"\n".to_string()
}

fn ps_probe_script() -> String {
    r#"$shellPath = (Get-Process -Id $PID).Path
$osName = if ($env:OS -eq 'Windows_NT') { 'Windows' } else { $PSVersionTable.Platform }
Write-Output ('__CAP_canary=' + 'a"b$HOME')
Write-Output ('__CAP_shell_bin=' + $shellPath)
Write-Output ('__CAP_os=' + $osName)
Write-Output ('__CAP_arch=' + $env:PROCESSOR_ARCHITECTURE)
Write-Output ('__CAP_cwd=' + (Get-Location).Path)
Write-Output ('__CAP_home=' + $HOME)
Write-Output ('__CAP_temp=' + $(if ($env:TEMP) { $env:TEMP } else { [IO.Path]::GetTempPath() }))
Write-Output ('__CAP_psver=' + $PSVersionTable.PSVersion.ToString())
"#
    .to_string()
}

const CANARY_EXPECTED: &str = "a\"b$HOME";

fn cache_from_kv(
    base: Vec<String>,
    kv: &HashMap<String, String>,
    family: DialectFamily,
    join_escape: bool,
    cwd_override: Option<&str>,
) -> Result<ProbeCache, String> {
    if kv.get("canary").map(String::as_str) != Some(CANARY_EXPECTED) {
        return Err("探针输出校验未通过".to_string());
    }
    let shell_bin = kv
        .get("shell_bin")
        .cloned()
        .unwrap_or_else(|| "sh".to_string());
    let work_root = match cwd_override {
        Some(c) if !c.trim().is_empty() => c.to_string(),
        _ => kv.get("cwd").cloned().unwrap_or_else(|| ".".to_string()),
    };
    let (shell_name, dialect_label) = match family {
        DialectFamily::PowerShell => {
            let ver = kv.get("psver").cloned().unwrap_or_default();
            let label = if ver.is_empty() {
                "PowerShell".to_string()
            } else {
                format!("PowerShell {ver}")
            };
            ("powershell".to_string(), label)
        }
        DialectFamily::Fish => {
            let is_named = base
                .last()
                .and_then(|t| shell_name_of_token(t))
                .or_else(|| base.first().and_then(|t| shell_name_of_token(t)))
                .unwrap_or("fish");
            (is_named.to_string(), "fish".to_string())
        }
        DialectFamily::Posix => {
            let name = base
                .last()
                .and_then(|t| shell_name_of_token(t))
                .or_else(|| base.first().and_then(|t| shell_name_of_token(t)))
                .unwrap_or("sh");
            let label = if name == "sh" {
                "POSIX sh".to_string()
            } else {
                name.to_string()
            };
            (name.to_string(), label)
        }
        DialectFamily::Cmd => ("cmd".to_string(), "Windows cmd".to_string()),
    };
    Ok(ProbeCache {
        base,
        family,
        shell_name,
        dialect_label,
        os: kv.get("os").cloned().unwrap_or_default(),
        arch: kv.get("arch").cloned().unwrap_or_default(),
        shell_bin,
        work_root,
        home: kv.get("home").cloned().unwrap_or_default(),
        temp_dir: kv
            .get("temp")
            .cloned()
            .unwrap_or_else(|| "/tmp".to_string()),
        join_escape,
    })
}

/// 探测目标环境（惰性调用；不查 `/workspace`，默认工作目录用 shell 自身目录）。
pub async fn probe_target(
    _config: &Config,
    command: &crate::config::CommandSpec,
    cwd_override: Option<&str>,
) -> Result<ProbeCache, String> {
    let raw_argv = command.to_argv()?;
    let base = normalize_command_argv(raw_argv)?;
    let (hint_family, _) = infer_dialect_label(&base);
    let timeout = std::time::Duration::from_secs(15);

    let mut posix_errors = Vec::new();
    let try_posix_order: Vec<(DialectFamily, String, bool)> = if hint_family == DialectFamily::Fish
    {
        vec![(DialectFamily::Fish, fish_probe_script(), false)]
    } else {
        vec![
            (
                DialectFamily::Posix,
                posix_probe_script().to_string(),
                false,
            ),
            (DialectFamily::Posix, posix_probe_script().to_string(), true),
        ]
    };

    for (family, script, join_escape) in try_posix_order {
        let argv = build_shell_argv(&base, family, "sh", &script, join_escape);
        let (code, stdout, stderr) = run_probe_script(argv, timeout).await;
        if code == Some(0)
            && let Ok(cache) = cache_from_kv(
                base.clone(),
                &parse_kv(&stdout),
                family,
                join_escape,
                cwd_override,
            )
        {
            return Ok(cache);
        }
        posix_errors.push(format!(
            "{:?} (exit {:?}): {}",
            if join_escape {
                "posix-escaped"
            } else {
                "posix"
            },
            code,
            stderr.trim()
        ));
    }

    // 再试 PowerShell（-EncodedCommand 不受中间引号影响）。
    let ps_script = ps_probe_script();
    let ps_argv = build_shell_argv(
        &base,
        DialectFamily::PowerShell,
        "powershell",
        &ps_script,
        false,
    );
    let (code, stdout, stderr) = run_probe_script(ps_argv, timeout).await;
    if code == Some(0)
        && let Ok(cache) = cache_from_kv(
            base.clone(),
            &parse_kv(&stdout),
            DialectFamily::PowerShell,
            false,
            cwd_override,
        )
    {
        return Ok(cache);
    }

    let ps_hint = if hint_family == DialectFamily::PowerShell {
        "（已按 PowerShell 尝试）"
    } else {
        ""
    };
    Err(format!(
        "连接命令探测失败{ps_hint}：POSIX 尝试 {}；PowerShell 尝试退出码 {:?}，stderr：{}。请确认 command 能在目标环境正常执行（本机 bash/powershell、ssh user@host 或 podman exec -i 容器名）",
        posix_errors.join(" | "),
        code,
        stderr.trim()
    ))
}

/// 用连接前缀执行一段内层脚本（自动使用已缓存方言、转义方式与 shell_bin）。
pub fn exec_script_argv(cache: &ProbeCache, script: &str) -> Vec<String> {
    let family = match cache.family {
        DialectFamily::Fish => DialectFamily::Posix,
        other => other,
    };
    if cache.family == DialectFamily::Fish {
        // Fish 沙箱执行用户命令走 fish -c（用户命令本身是 Fish 语法）。
        return build_shell_argv(
            &cache.base,
            DialectFamily::Fish,
            &cache.shell_bin,
            script,
            cache.join_escape,
        );
    }
    build_shell_argv(
        &cache.base,
        family,
        &cache.shell_bin,
        script,
        cache.join_escape,
    )
}
