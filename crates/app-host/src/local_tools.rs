//! 本机层工具（`local_*`）：`local_shell` 与 `local_fs_*`，限定在本机工作目录根下。
//!
//! - `local_fs_*` 直接用 `core::safe_fs`（目录 FD + openat2）作用在工作目录根；
//! - `local_shell` 在 `landlock` 限制下跑 `/bin/bash -lc`，只允许写工作目录与
//!   `/tmp`；内核不支持 Landlock 时直接拒绝执行（不静默降级）。
//!
//! 这些工具按策略集逐条 `allow / ask / deny`，默认 `standard` 下是 `ask`。

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

/// 本机工作目录的根。
#[derive(Debug, Clone)]
pub struct LocalTools {
    /// `workspace/` 根（`local_fs_*` 的边界、`local_shell` 的 cwd）。
    pub root: PathBuf,
}

impl LocalTools {
    pub fn new(root: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&root);
        Self { root }
    }

    /// `local_shell`：在 Landlock 限制下执行命令，返回退出码与合并输出。
    pub async fn shell(&self, command: &str, timeout_secs: u64) -> Result<String, String> {
        let root = self.root.clone();
        let root_for_child = root.clone();
        let mut child = tokio::process::Command::new("/bin/bash");
        child
            .arg("--noprofile")
            .arg("--norc")
            .arg("-c")
            .arg(command)
            .current_dir(&root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()))
            .env("HOME", std::env::var("HOME").unwrap_or_default())
            .env("TERM", "dumb");
        // 子进程里套 Landlock：只读根 + 可写工作目录 + /tmp。
        unsafe {
            child.pre_exec(move || {
                let mut write_roots: Vec<&std::path::Path> = vec![root_for_child.as_path()];
                let tmp = std::path::Path::new("/tmp");
                write_roots.push(tmp);
                crate::landlock::restrict(&write_roots).map_err(std::io::Error::other)
            });
        }
        let future = child.output();
        let output = if timeout_secs > 0 {
            match tokio::time::timeout(Duration::from_secs(timeout_secs), future).await {
                Ok(result) => result.map_err(|error| format!("执行命令失败: {error}"))?,
                Err(_) => return Err(format!("命令超过 {timeout_secs} 秒未结束")),
            }
        } else {
            future.await.map_err(|error| format!("执行命令失败: {error}"))?
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
            (true, true) => String::new(),
            (false, true) => stdout.to_string(),
            (true, false) => stderr.to_string(),
            (false, false) => format!("{stdout}\n{stderr}"),
        };
        let combined = truncate_text(&combined, 64 * 1024);
        Ok(json!({
            "exit_code": output.status.code(),
            "output": combined,
        })
        .to_string())
    }

    fn root_fd(&self) -> Result<std::os::fd::OwnedFd, String> {
        core::safe_fs::open_root(&self.root).map_err(|error| format!("打开工作目录失败: {error}"))
    }

    /// `local_fs_read`：读工作目录内文件的一段。
    pub fn fs_read(&self, path: &str, offset: Option<usize>, limit: Option<usize>) -> Result<String, String> {
        let root = self.root_fd()?;
        let file = core::safe_fs::open_file_read(&root, path).map_err(|error| format!("读取失败: {error}"))?;
        use std::io::Read;
        let mut text = String::new();
        let mut reader = std::io::BufReader::new(file);
        reader.read_to_string(&mut text).map_err(|error| error.to_string())?;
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
        let mut file =
            core::safe_fs::open_file_write(&root, path).map_err(|error| format!("写入失败: {error}"))?;
        use std::io::Write;
        file.write_all(content.as_bytes()).map_err(|error| error.to_string())?;
        Ok(format!("已写入 {path}（{} 字节）", content.len()))
    }

    /// `local_fs_edit`：把文件里恰好出现一次的 `old_string` 换成 `new_string`。
    pub fn fs_edit(&self, path: &str, old_string: &str, new_string: &str, replace_all: bool) -> Result<String, String> {
        let root = self.root_fd()?;
        let file = core::safe_fs::open_file_read(&root, path).map_err(|error| format!("读取失败: {error}"))?;
        use std::io::Read;
        let mut text = String::new();
        let mut reader = std::io::BufReader::new(file);
        reader.read_to_string(&mut text).map_err(|error| error.to_string())?;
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
        let mut file =
            core::safe_fs::open_file_write(&root, path).map_err(|error| format!("写入失败: {error}"))?;
        use std::io::Write;
        file.write_all(next.as_bytes()).map_err(|error| error.to_string())?;
        Ok(format!("已编辑 {path}（替换 {count} 处）"))
    }

    /// `local_fs_list`：列目录。
    pub fn fs_list(&self, path: &str, recursive: bool, max_depth: Option<usize>) -> Result<String, String> {
        let root = self.root_fd()?;
        let dir = core::safe_fs::open_dir(&root, if path.trim().is_empty() || path == "." { "" } else { path })
            .map_err(|error| format!("打开目录失败: {error}"))?;
        let mut out = Vec::new();
        list_recursive(&dir, "", if recursive { max_depth.unwrap_or(usize::MAX) } else { 0 }, &mut out)?;
        if out.is_empty() {
            Ok("（空目录）".to_string())
        } else {
            Ok(out.join("\n"))
        }
    }

    /// `local_fs_stat`：看路径元数据。
    pub fn fs_stat(&self, path: &str) -> Result<String, String> {
        let root = self.root_fd()?;
        let info = core::safe_fs::stat(&root, path).map_err(|error| format!("查看失败: {error}"))?;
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
        core::safe_fs::mkdir_all(&root, path).map_err(|error| format!("建目录失败: {error}"))?;
        Ok(format!("已建目录 {path}"))
    }

    /// `local_fs_remove`：删文件或目录。
    pub fn fs_remove(&self, path: &str, recursive: bool) -> Result<String, String> {
        let root = self.root_fd()?;
        core::safe_fs::remove(&root, path, recursive).map_err(|error| format!("删除失败: {error}"))?;
        Ok(format!("已删除 {path}"))
    }
}

fn list_recursive(
    dir: &std::os::fd::OwnedFd,
    prefix: &str,
    depth: usize,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let entries = core::safe_fs::list_dir(dir).map_err(|error| error.to_string())?;
    for entry in entries {
        let path = if prefix.is_empty() {
            entry.name.clone()
        } else {
            format!("{prefix}/{}", entry.name)
        };
        let suffix = match entry.kind {
            core::safe_fs::EntryKind::Dir => "/",
            core::safe_fs::EntryKind::Symlink => "@",
            _ => "",
        };
        out.push(format!("{path}{suffix}"));
        if entry.kind == core::safe_fs::EntryKind::Dir && depth > 0 {
            let child = core::safe_fs::open_child_dir(dir, &entry.name)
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
        ("local_fs_edit".into(), "编辑本机工作目录内的文本文件".into()),
        ("local_fs_list".into(), "列出本机工作目录".into()),
        ("local_fs_stat".into(), "查看本机路径元数据".into()),
        ("local_fs_mkdir".into(), "在本机工作目录建目录".into()),
        ("local_fs_remove".into(), "删除本机工作目录内的文件或目录".into()),
    ]
}

/// 参数校验用的公共小工具：把可选参数转成 `Value`。
pub fn option_value(value: Option<usize>) -> Value {
    match value {
        Some(number) => json!(number),
        None => Value::Null,
    }
}
