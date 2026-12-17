//! 技能 URI 与相对路径工具。
//!
//! 命名规则：
//! - 技能 `SKILL.md`：`skill://<root-alias>/<父路径>/<name>/SKILL.md`；
//!   父路径为空时就是 `skill://<alias>/<name>/SKILL.md`。
//! - 支持文件：`base_uri/<相对路径>`，路径段按 RFC 3986 百分号编码。
//! - 最后一个路径段总是技能名，满足 SEP-2640 对技能名的要求。

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use rmcp::model::SKILL_MD;

use crate::model::ToolError;

/// 路径段里保持原样的非字母数字字符。
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// 编码单个 URI 路径段。
pub fn encode_segment(segment: &str) -> String {
    utf8_percent_encode(segment, PATH_SEGMENT).to_string()
}

/// 编码用 `/` 分隔的相对路径。
pub fn encode_rel_path(path: &str) -> String {
    path.split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

/// 解码 URI 里的相对路径；拒绝 `.`、`..`、空段与解码后含分隔符的段。
pub fn decode_rel_path(encoded: &str) -> Result<String, String> {
    if encoded.is_empty() {
        return Err("路径为空".into());
    }
    let mut parts = Vec::new();
    for part in encoded.split('/') {
        let decoded = percent_decode_str(part)
            .decode_utf8()
            .map_err(|error| format!("URI 路径不是合法 UTF-8: {error}"))?;
        if decoded.is_empty()
            || decoded == "."
            || decoded == ".."
            || decoded.contains('/')
            || decoded.contains('\\')
            || decoded.contains('\0')
        {
            return Err(format!("URI 包含非法的相对路径段 {part:?}"));
        }
        parts.push(decoded.into_owned());
    }
    Ok(parts.join("/"))
}

/// 生成技能的基础 URI（不带 `/SKILL.md`）。
///
/// 正常情况下最后一段是相对目录名（通常等于技能名）；目录名与技能名不一致时，
/// 在目录路径后追加技能名，保证最后一段仍等于技能名且按目录区分。
pub fn build_base_uri(alias: &str, dir_rel: &str, name: &str) -> String {
    let dir_parts: Vec<&str> = dir_rel.split('/').filter(|part| !part.is_empty()).collect();
    let mut parts: Vec<String> = Vec::new();
    if dir_parts.last().copied() == Some(name) {
        for part in &dir_parts[..dir_parts.len().saturating_sub(1)] {
            parts.push(encode_segment(part));
        }
    } else {
        for part in &dir_parts {
            parts.push(encode_segment(part));
        }
    }
    parts.push(encode_segment(name));
    format!("skill://{alias}/{}", parts.join("/"))
}

/// 技能 `SKILL.md` 的 URI。
pub fn skill_md_uri(base_uri: &str) -> String {
    format!("{base_uri}/{SKILL_MD}")
}

/// 技能内文件的 URI。
pub fn file_uri(base_uri: &str, rel_path: &str) -> String {
    format!("{base_uri}/{}", encode_rel_path(rel_path))
}

/// 校验客户端传来的相对文件路径。
///
/// 只允许 POSIX 风格的相对路径：非空、不以 `/` 或 `\\` 开头、不含 `\\` 与 NUL、
/// 没有空段、`.` 或 `..`。
pub fn validate_relative_path(path: &str) -> Result<String, ToolError> {
    if path.is_empty() {
        return Err(ToolError::new("invalid_path", "路径不能为空"));
    }
    if path.starts_with('/') || path.starts_with('\\') || path.contains('\\') || path.contains('\0')
    {
        return Err(ToolError::new(
            "invalid_path",
            format!("路径必须是相对技能目录的 POSIX 路径，不能是绝对路径：{path:?}"),
        ));
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(ToolError::new(
            "invalid_path",
            format!("路径不能以 Windows 盘符开头：{path:?}"),
        ));
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(ToolError::new(
                "invalid_path",
                format!("路径包含非法段 {part:?}：{path:?}"),
            ));
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

/// 校验目录相对路径；空串表示技能根目录。
pub fn validate_relative_dir(path: &str) -> Result<String, ToolError> {
    if path.is_empty() {
        Ok(String::new())
    } else {
        validate_relative_path(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 路径段编解码保留非保留字符并处理空格与中文() {
        assert_eq!(encode_segment("references"), "references");
        assert_eq!(encode_segment("a b.md"), "a%20b.md");
        assert_eq!(encode_segment("说明.md"), "%E8%AF%B4%E6%98%8E.md");
        let encoded = encode_rel_path("references/说明 1.md");
        assert_eq!(decode_rel_path(&encoded).unwrap(), "references/说明 1.md");
    }

    #[test]
    fn 解码拒绝穿越与空段() {
        assert!(decode_rel_path("../x").is_err());
        assert!(decode_rel_path("a/../b").is_err());
        assert!(decode_rel_path("a//b").is_err());
        assert!(decode_rel_path("a%2Fb").is_err());
        assert!(decode_rel_path("a/%2e%2e/b").is_err());
    }

    #[test]
    fn 基础_uri_命名规则() {
        assert_eq!(
            build_base_uri("agents", "archify", "archify"),
            "skill://agents/archify"
        );
        assert_eq!(
            build_base_uri("pi", "police-skills/sub", "sub"),
            "skill://pi/police-skills/sub"
        );
        assert_eq!(
            build_base_uri("agents", "foo", "bar"),
            "skill://agents/foo/bar"
        );
        assert_eq!(
            skill_md_uri("skill://agents/archify"),
            "skill://agents/archify/SKILL.md"
        );
        assert_eq!(
            file_uri("skill://agents/archify", "references/a b.md"),
            "skill://agents/archify/references/a%20b.md"
        );
    }

    #[test]
    fn 相对路径校验拒绝穿越与绝对路径() {
        assert_eq!(
            validate_relative_path("references/a.md").unwrap(),
            "references/a.md"
        );
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "a//b",
            "./a",
            "a/./b",
            "a\\b",
            "C:/x",
        ] {
            let error = validate_relative_path(bad).unwrap_err();
            assert_eq!(error.code, "invalid_path", "{bad:?}");
        }
    }
}
