//! 上下文归档：`<数据目录>/memory/` 下的话题 Markdown 与索引 `index.md`。
//!
//! 模型通过 `memory_write` / `memory_search` / `memory_read` 三个工具读写；
//! 宿主也用它自动归档过长的活上下文。路径安全用 `core::dir_ops` 限定在
//! 数据目录的 `memory/` 根下。

use std::path::PathBuf;
use std::sync::Arc;

use core::dir_ops;

/// 归档存储。
#[derive(Debug, Clone)]
pub struct Memory {
    /// 数据目录（`memory/` 的父目录）。
    dir: PathBuf,
}

impl Memory {
    /// 用数据目录建归档存储；目录不存在时先建。
    pub fn new(dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(dir.join("memory"));
        Self { dir }
    }

    fn memory_root(&self) -> Result<core::dir_ops::DirHandle, dir_ops::DirError> {
        let memory = self.dir.join("memory");
        std::fs::create_dir_all(&memory).map_err(dir_ops::DirError::Io)?;
        dir_ops::open_root(&memory)
    }

    /// 话题名 → 文件名：只保留安全的字符，其余替换成 `-`。
    fn file_name(topic: &str) -> String {
        let cleaned: String = topic
            .trim()
            .chars()
            .map(|ch| {
                if ch.is_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                    ch
                } else {
                    '-'
                }
            })
            .collect();
        let cleaned = cleaned.trim_matches('.').trim_matches('-');
        if cleaned.is_empty() {
            "topic".to_string()
        } else {
            cleaned.to_string()
        }
    }

    /// 写或追加一条归档（`memory_write`）。返回写入的文件名与字节数。
    pub fn write(&self, topic: &str, title: &str, content: &str) -> Result<String, String> {
        let root = self.memory_root().map_err(|error| error.to_string())?;
        let name = format!("{}.md", Self::file_name(topic));
        let existing = dir_ops::open_file_read(&root, &name)
            .ok()
            .and_then(|mut file| {
                use std::io::Read;
                let mut text = String::new();
                file.read_to_string(&mut text).ok().map(|_| text)
            });
        let body = match existing {
            Some(mut text) => {
                if !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&format!("\n## {title}\n\n{content}\n"));
                text
            }
            None => format!("# {title}\n\n{content}\n"),
        };
        let mut file = dir_ops::open_file_write(&root, &name).map_err(|error| error.to_string())?;
        use std::io::Write;
        file.write_all(body.as_bytes())
            .map_err(|error| error.to_string())?;
        self.update_index(&root, &name, title)?;
        Ok(name)
    }

    /// 更新 `index.md`：追加一行「- [标题](文件名)」。
    fn update_index(
        &self,
        root: &core::dir_ops::DirHandle,
        file_name: &str,
        title: &str,
    ) -> Result<(), String> {
        let existing = dir_ops::open_file_read(root, "index.md")
            .ok()
            .and_then(|mut file| {
                use std::io::Read;
                let mut text = String::new();
                file.read_to_string(&mut text).ok().map(|_| text)
            })
            .unwrap_or_else(|| "# 归档索引\n".to_string());
        let marker = format!("({file_name})");
        let next = if existing.contains(&marker) {
            existing
        } else {
            format!("{existing}- [{title}]({file_name})\n")
        };
        let mut file =
            dir_ops::open_file_write(root, "index.md").map_err(|error| error.to_string())?;
        use std::io::Write;
        file.write_all(next.as_bytes())
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// 读一个归档文件（`memory_read`）。
    pub fn read(
        &self,
        topic: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<String, String> {
        let root = self.memory_root().map_err(|error| error.to_string())?;
        let name = if topic.ends_with(".md") {
            topic.to_string()
        } else {
            format!("{}.md", Self::file_name(topic))
        };
        let file = dir_ops::open_file_read(&root, &name).map_err(|error| error.to_string())?;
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

    /// 列全部话题文件（名字）。
    pub fn list(&self) -> Result<Vec<String>, String> {
        let root = self.memory_root().map_err(|error| error.to_string())?;
        let entries = dir_ops::list_dir(&root).map_err(|error| error.to_string())?;
        Ok(entries
            .into_iter()
            .filter(|entry| entry.kind == dir_ops::EntryKind::File && entry.name.ends_with(".md"))
            .map(|entry| entry.name)
            .collect())
    }

    /// 在归档里按关键词检索（标题与正文的子串匹配），返回命中片段。
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<String>, String> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let root = self.memory_root().map_err(|error| error.to_string())?;
        let entries = dir_ops::list_dir(&root).map_err(|error| error.to_string())?;
        let mut hits = Vec::new();
        for entry in entries {
            if entry.kind != dir_ops::EntryKind::File || !entry.name.ends_with(".md") {
                continue;
            }
            if entry.name == "index.md" {
                continue;
            }
            let Ok(file) = dir_ops::open_file_read(&root, &entry.name) else {
                continue;
            };
            use std::io::Read;
            let mut text = String::new();
            let mut reader = std::io::BufReader::new(file);
            if reader.read_to_string(&mut text).is_err() {
                continue;
            }
            if !text.to_lowercase().contains(&needle) {
                continue;
            }
            // 取第一段命中行及前后各一行作为片段。
            let lines: Vec<&str> = text.lines().collect();
            let index = lines
                .iter()
                .position(|line| line.to_lowercase().contains(&needle))
                .unwrap_or(0);
            let start = index.saturating_sub(1);
            let end = (index + 2).min(lines.len());
            hits.push(format!(
                "{}: {}",
                entry.name,
                lines[start..end].join(" ").trim()
            ));
            if hits.len() >= limit.max(1) {
                break;
            }
        }
        Ok(hits)
    }
}

/// 宿主共享的归档句柄。
pub type SharedMemory = Arc<Memory>;
