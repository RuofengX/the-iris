//! `SKILL.md` 的 frontmatter 宽松解析与写回。
//!
//! 读取时尽量宽容：YAML 解析失败、缺字段、类型不符合规范都只记诊断，
//! 仍然用目录名和空描述把技能服务出去；原始 frontmatter 文本会被保留，
//! 写回时可以尽量维持原有风格。

use rmcp::model::{Skill, SkillFrontmatter, SkillResources};
use serde_json::{Map, Value};

use crate::model::Diagnostic;

/// frontmatter 切分结果。
#[derive(Debug, Clone, Copy)]
pub struct SplitFrontmatter<'a> {
    /// `---` 之间的原始文本（不含分隔行）。
    pub raw: Option<&'a str>,
    /// 分隔行之后的 Markdown 正文。
    pub body: &'a str,
    /// 是否找到了结束的 `---`。无 frontmatter 时为 `false`。
    pub closed: bool,
}

fn is_delimiter(line: &str) -> bool {
    line.trim_end_matches(['\n', '\r']).trim_end() == "---"
}

/// 把 `SKILL.md` 文本切成 frontmatter 与正文。
///
/// 开头没有 `---` 时 `raw` 为 `None`，正文为原文；找到 `---` 时正文是
/// 关闭分隔行之后的全部内容。
pub fn split_frontmatter(text: &str) -> SplitFrontmatter<'_> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return SplitFrontmatter {
            raw: None,
            body: text,
            closed: false,
        };
    };
    if !is_delimiter(first) {
        return SplitFrontmatter {
            raw: None,
            body: text,
            closed: false,
        };
    }
    let raw_start = first.len();
    let mut offset = raw_start;
    for line in lines {
        if is_delimiter(line) {
            let raw_end = offset;
            let body_start = offset + line.len();
            return SplitFrontmatter {
                raw: Some(&text[raw_start..raw_end]),
                body: &text[body_start..],
                closed: true,
            };
        }
        offset += line.len();
    }
    SplitFrontmatter {
        raw: Some(&text[raw_start..]),
        body: "",
        closed: false,
    }
}

/// 解析后的技能元数据。
#[derive(Debug, Clone)]
pub struct ParsedSkillMd {
    /// 实际对外提供、可用于 URI 的名字。
    pub name: String,
    /// 描述；缺失时为空串。
    pub description: String,
    /// 供 MCP `SkillFrontmatter` 使用的结构（已做名字规范化）。
    pub frontmatter: SkillFrontmatter,
    /// 原始 frontmatter 内部文本（不含分隔行）。
    pub raw_frontmatter: Option<String>,
    /// `disable-model-invocation` 等字段为真时为 `true`，默认从列表隐藏。
    pub disabled: bool,
    /// 解析与规范诊断。
    pub diagnostics: Vec<Diagnostic>,
}

/// 宽松解析 `SKILL.md`。
///
pub fn parse_skill_md(bytes: &[u8], dir_name: &str) -> ParsedSkillMd {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => {
            let lossy = String::from_utf8_lossy(bytes).into_owned();
            let mut parsed = parse_text(&lossy, dir_name);
            parsed.diagnostics.insert(
                0,
                Diagnostic::warning(
                    "skill_md_not_utf8",
                    "SKILL.md 不是合法 UTF-8，已按有损文本解析",
                )
                .with_path("SKILL.md"),
            );
            return parsed;
        }
    };
    parse_text(&text, dir_name)
}

fn parse_text(text: &str, dir_name: &str) -> ParsedSkillMd {
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let split = split_frontmatter(text);
    let raw_frontmatter = split.raw.map(str::to_string);
    let mut fields: Map<String, Value> = Map::new();

    match split.raw {
        Some(raw) => {
            if !split.closed {
                diagnostics.push(
                    Diagnostic::error(
                        "unclosed_frontmatter",
                        "SKILL.md 的 frontmatter 缺少结束的 ---",
                    )
                    .with_path("SKILL.md"),
                );
            }
            match yaml_serde::from_str::<Value>(raw) {
                Ok(Value::Object(map)) => fields = map,
                Ok(Value::Null) => {}
                Ok(_) => diagnostics.push(
                    Diagnostic::error(
                        "frontmatter_not_mapping",
                        "SKILL.md 的 frontmatter 不是 YAML 映射",
                    )
                    .with_path("SKILL.md"),
                ),
                Err(error) => diagnostics.push(
                    Diagnostic::error(
                        "invalid_frontmatter",
                        format!("SKILL.md 的 frontmatter 不是合法 YAML: {error}"),
                    )
                    .with_path("SKILL.md"),
                ),
            }
        }
        None => {
            diagnostics.push(
                Diagnostic::error(
                    "missing_frontmatter",
                    "SKILL.md 缺少开头的 --- frontmatter 块",
                )
                .with_path("SKILL.md"),
            );
        }
    }

    // name：宽容处理，不合规时规范化为 URI 可用的形式。
    let raw_name = fields
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let name = match raw_name {
        Some(raw) if is_valid_skill_name(raw) => raw.to_string(),
        Some(raw) => {
            let normalized = normalize_skill_name(raw);
            diagnostics.push(
                Diagnostic::warning(
                    "invalid_name",
                    format!("技能名 {raw:?} 不符合规范，已按 {normalized:?} 提供"),
                )
                .with_path("SKILL.md"),
            );
            normalized
        }
        None => {
            let fallback = normalize_skill_name(dir_name);
            diagnostics.push(
                Diagnostic::warning(
                    "missing_name",
                    format!("frontmatter 缺少 name，使用目录名 {fallback:?}"),
                )
                .with_path("SKILL.md"),
            );
            fallback
        }
    };
    if name != dir_name {
        diagnostics.push(
            Diagnostic::warning(
                "name_mismatch",
                format!("技能名 {name:?} 与目录名 {dir_name:?} 不一致"),
            )
            .with_path("SKILL.md"),
        );
    }

    // description：缺失或类型不对时只记诊断。
    let description = match fields.get("description") {
        Some(Value::String(text)) => text.clone(),
        Some(_) => {
            diagnostics.push(
                Diagnostic::warning(
                    "invalid_description",
                    "frontmatter 的 description 不是字符串",
                )
                .with_path("SKILL.md"),
            );
            String::new()
        }
        None => {
            diagnostics.push(
                Diagnostic::warning(
                    "missing_description",
                    "frontmatter 缺少 description",
                )
                .with_path("SKILL.md"),
            );
            String::new()
        }
    };
    if description.chars().count() > 1024 {
        diagnostics.push(
            Diagnostic::warning(
                "description_too_long",
                format!(
                    "description 有 {} 个字符，超过规范建议的 1024 字符上限",
                    description.chars().count()
                ),
            )
            .with_path("SKILL.md"),
        );
    }

    if let Some(value) = fields.get("allowed-tools")
        && !value.is_string()
    {
        diagnostics.push(
            Diagnostic::warning(
                "allowed_tools_not_string",
                "allowed-tools 应为字符串，当前按宽松方式保留原值",
            )
            .with_path("SKILL.md"),
        );
    }
    if let Some(value) = fields.get("compatibility") {
        match value {
            Value::String(text) => {
                if text.chars().count() > 500 {
                    diagnostics.push(
                        Diagnostic::warning(
                            "compatibility_too_long",
                            "compatibility 超过规范建议的 500 字符上限",
                        )
                        .with_path("SKILL.md"),
                    );
                }
            }
            _ => diagnostics.push(
                Diagnostic::warning(
                    "compatibility_not_string",
                    "compatibility 应为字符串，当前按宽松方式保留原值",
                )
                .with_path("SKILL.md"),
            ),
        }
    }
    if let Some(value) = fields.get("metadata") {
        match value {
            Value::Object(map) => {
                let non_string: Vec<&str> = map
                    .iter()
                    .filter(|(_, value)| !value.is_string())
                    .map(|(key, _)| key.as_str())
                    .collect();
                if !non_string.is_empty() {
                    diagnostics.push(
                        Diagnostic::warning(
                            "metadata_non_string_values",
                            format!(
                                "metadata 的这些键不是字符串值（宽松保留）：{}",
                                non_string.join(", ")
                            ),
                        )
                        .with_path("SKILL.md"),
                    );
                }
            }
            _ => diagnostics.push(
                Diagnostic::warning(
                    "metadata_not_mapping",
                    "metadata 应为映射",
                )
                .with_path("SKILL.md"),
            ),
        }
    }

    let disabled = ["disable-model-invocation", "disable_model_invocation"]
        .iter()
        .any(|key| fields.get(*key).is_some_and(is_truthy));

    let mut frontmatter = SkillFrontmatter::new(name.clone(), description.clone());
    for (key, value) in &fields {
        if key != "name" && key != "description" {
            frontmatter = frontmatter.with_field(key.clone(), value.clone());
        }
    }

    ParsedSkillMd {
        name,
        description,
        frontmatter,
        raw_frontmatter,
        disabled,
        diagnostics,
    }
}

fn is_truthy(value: &Value) -> bool {
    matches!(value, Value::Bool(true))
        || matches!(value, Value::String(text) if text.eq_ignore_ascii_case("true"))
}

/// 是否符合 Agent Skills 的名称规则。
///
/// 直接复用 rmcp 的 `Skill::validate`，避免与上游（以及客户端）的规则分歧；
/// 上游规则包含 NFKC 规范化与 Unicode 类别检查。
pub fn is_valid_skill_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let uri = format!(
        "skill://x/{}/SKILL.md",
        crate::uri::encode_segment(name)
    );
    let skill = Skill::new(
        uri,
        SkillFrontmatter::new(name, "x"),
        SkillResources::Dynamic,
    );
    skill.validate().is_ok()
}

/// 把任意文本规范化为可用的技能名。
///
/// 先做宽松规范化（保留 Unicode 小写字母/数字/连字符）；如果结果仍不符合
/// 上游规范，再退回到纯 ASCII 字母数字与连字符。
pub fn normalize_skill_name(raw: &str) -> String {
    let candidate = normalize_candidate(raw);
    if is_valid_skill_name(&candidate) {
        return candidate;
    }
    let ascii = ascii_candidate(raw);
    if is_valid_skill_name(&ascii) {
        ascii
    } else {
        "skill".to_string()
    }
}

fn normalize_candidate(raw: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_dash = false;
    'outer: for ch in raw.trim().chars() {
        if ch.is_alphanumeric() && !ch.is_uppercase() {
            if pending_dash && !out.is_empty() {
                out.push('-');
                count += 1;
                if count >= 64 {
                    break;
                }
            }
            pending_dash = false;
            out.push(ch);
            count += 1;
            if count >= 64 {
                break;
            }
        } else if ch.is_uppercase() {
            for lower in ch.to_lowercase() {
                if lower.is_alphanumeric() {
                    if pending_dash && !out.is_empty() {
                        out.push('-');
                        count += 1;
                        if count >= 64 {
                            break 'outer;
                        }
                    }
                    pending_dash = false;
                    out.push(lower);
                    count += 1;
                    if count >= 64 {
                        break 'outer;
                    }
                }
            }
        } else if matches!(ch, '-' | '_' | '.' | ' ' | '/' | '\\') && !out.is_empty() {
            pending_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "skill".to_string()
    } else {
        out
    }
}

fn ascii_candidate(raw: &str) -> String {
    let mut out = String::new();
    let mut pending_dash = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(lower);
        } else if !out.is_empty() {
            pending_dash = true;
        }
    }
    let out = out.trim_matches('-').to_string();
    let mut truncated: String = out.chars().take(64).collect();
    while truncated.ends_with('-') {
        truncated.pop();
    }
    if truncated.is_empty() {
        "skill".to_string()
    } else {
        truncated
    }
}

/// 把一个键值对序列化成 YAML 片段（以换行结尾）。
pub fn yaml_entry(key: &str, value: &Value) -> Result<String, String> {
    let mut map = Map::new();
    map.insert(key.to_string(), value.clone());
    let mut text = yaml_serde::to_string(&Value::Object(map)).map_err(|error| error.to_string())?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}

/// 生成 frontmatter 内部文本（不含 `---` 分隔行），name 与 description 在前。
pub fn render_skill_frontmatter(
    name: &str,
    description: &str,
    extras: &Map<String, Value>,
) -> Result<String, String> {
    let mut out = String::new();
    out.push_str(&yaml_entry("name", &Value::String(name.to_string()))?);
    out.push_str(&yaml_entry(
        "description",
        &Value::String(description.to_string()),
    )?);
    let mut keys: Vec<&String> = extras.keys().collect();
    keys.sort();
    for key in keys {
        if key == "name" || key == "description" {
            continue;
        }
        out.push_str(&yaml_entry(key, &extras[key])?);
    }
    Ok(out)
}

/// 生成完整的 `SKILL.md` 文本。
pub fn render_skill_md(
    name: &str,
    description: &str,
    extras: &Map<String, Value>,
    body: &str,
) -> Result<String, String> {
    let mut out = String::from("---\n");
    out.push_str(&render_skill_frontmatter(name, description, extras)?);
    out.push_str("---\n");
    out.push_str(body);
    Ok(out)
}

fn top_level_key(line: &str) -> Option<String> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    let first = trimmed.chars().next()?;
    if first.is_whitespace() || first == '#' || first == '-' {
        return None;
    }
    let colon = trimmed.find(':')?;
    let key = trimmed[..colon].trim();
    if key.is_empty() {
        return None;
    }
    Some(
        key.trim_matches(|ch| ch == '"' || ch == '\'')
            .to_string(),
    )
}

/// 基于原始 frontmatter 文本应用顶层字段补丁。
///
/// 未在 `patch` 中的顶层键保持原样（含注释与排版）；被修改的键会重新
/// 序列化；值为 `null` 表示删除该键。修改后必须是合法 YAML 映射。
pub fn patch_frontmatter_text(
    raw: &str,
    patch: &Map<String, Value>,
) -> Result<String, String> {
    let mut header = String::new();
    let mut blocks: Vec<(String, String)> = Vec::new();
    let mut current: Option<(String, String)> = None;
    for line in raw.split_inclusive('\n') {
        if let Some(key) = top_level_key(line) {
            if let Some((key, block)) = current.take() {
                blocks.push((key, block));
            }
            current = Some((key, line.to_string()));
        } else if let Some((_, block)) = current.as_mut() {
            block.push_str(line);
        } else {
            header.push_str(line);
        }
    }
    if let Some((key, block)) = current.take() {
        blocks.push((key, block));
    }

    let mut keys: Vec<&String> = patch.keys().collect();
    keys.sort();
    for key in keys {
        let value = &patch[key];
        if value.is_null() {
            blocks.retain(|(block_key, _)| block_key != key);
            continue;
        }
        let new_block = yaml_entry(key, value)?;
        let mut replaced = false;
        for (block_key, block) in blocks.iter_mut() {
            if block_key == key {
                *block = new_block.clone();
                replaced = true;
                break;
            }
        }
        if !replaced {
            blocks.push((key.clone(), new_block));
        }
    }

    let mut out = header;
    for (_, block) in blocks {
        out.push_str(&block);
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    match yaml_serde::from_str::<Value>(&out) {
        Ok(Value::Object(_)) | Ok(Value::Null) => Ok(out),
        Ok(_) => Err("frontmatter 修改后不是映射".into()),
        Err(error) => Err(format!("frontmatter 修改后不是合法 YAML: {error}")),
    }
}

/// 写工具用：写入前严格检查 `SKILL.md` 的基本结构。
///
/// 要求 frontmatter 存在且是合法映射，`name` 合法且等于现有技能名，
/// `description` 为字符串。
pub fn validate_written_skill(
    bytes: &[u8],
    dir_name: &str,
    expected_name: &str,
) -> Result<ParsedSkillMd, String> {
    let parsed = parse_skill_md(bytes, dir_name);
    for diagnostic in &parsed.diagnostics {
        if matches!(
            diagnostic.code.as_str(),
            "skill_md_not_utf8"
                | "missing_frontmatter"
                | "unclosed_frontmatter"
                | "frontmatter_not_mapping"
                | "invalid_frontmatter"
                | "missing_name"
                | "invalid_name"
                | "missing_description"
                | "invalid_description"
        ) {
            return Err(format!("{}: {}", diagnostic.code, diagnostic.message));
        }
    }
    if parsed.name != expected_name {
        return Err(format!(
            "技能名 {:?} 与现有技能名 {:?} 不一致（不支持通过写入改名）",
            parsed.name, expected_name
        ));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 宽松解析真实风格_frontmatter() {
        let long = "x".repeat(1100);
        let text = format!(
            "---\nname: demo\ndescription: {long}\nallowed-tools:\n  - Read\ncompatibility:\n  - linux\nmetadata:\n  version: 4.8.1\n  triggers: [a, b]\nextra-field: 1\ndisable-model-invocation: false\n---\n# Body\n"
        );
        let parsed = parse_skill_md(text.as_bytes(), "demo");
        assert_eq!(parsed.name, "demo");
        assert_eq!(parsed.description, long);
        assert!(parsed.raw_frontmatter.is_some());
        assert!(!parsed.disabled);
        let codes: Vec<&str> = parsed
            .diagnostics
            .iter()
            .map(|d| d.code.as_str())
            .collect();
        assert!(codes.contains(&"description_too_long"));
        assert!(codes.contains(&"allowed_tools_not_string"));
        assert!(codes.contains(&"compatibility_not_string"));
        assert!(codes.contains(&"metadata_non_string_values"));
        assert_eq!(
            parsed.frontmatter.extra.get("extra-field"),
            Some(&Value::from(1))
        );
    }

    #[test]
    fn disable_model_invocation_会隐藏技能() {
        let parsed = parse_skill_md(
            b"---\nname: hidden\ndescription: x\ndisable-model-invocation: true\n---\n",
            "hidden",
        );
        assert!(parsed.disabled);
        let parsed = parse_skill_md(
            b"---\nname: shown\ndescription: x\ndisable-model-invocation: false\n---\n",
            "shown",
        );
        assert!(!parsed.disabled);
    }

    #[test]
    fn 坏_yaml_只记诊断并用目录名提供() {
        let parsed = parse_skill_md(b"---\nname: [oops\n---\nbody", "fallback-dir");
        assert_eq!(parsed.name, "fallback-dir");
        assert_eq!(parsed.description, "");
        assert!(parsed.raw_frontmatter.is_some());
        let codes: Vec<&str> = parsed.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"invalid_frontmatter"), "{codes:?}");
        assert!(codes.contains(&"missing_name"), "{codes:?}");
    }

    #[test]
    fn 无_frontmatter_也能解析出正文切分() {
        let parsed = parse_skill_md(b"# Just markdown\n", "plain");
        assert_eq!(parsed.name, "plain");
        assert!(parsed.raw_frontmatter.is_none());
        let split = split_frontmatter("# Just markdown\n");
        assert_eq!(split.body, "# Just markdown\n");
        assert!(parsed
            .diagnostics
            .iter()
            .any(|d| d.code == "missing_frontmatter"));
    }

    #[test]
    fn 名字规范化与校验() {
        assert!(is_valid_skill_name("humanizer-zh"));
        assert!(is_valid_skill_name("技能"));
        assert!(!is_valid_skill_name("Bad_Name"));
        assert!(!is_valid_skill_name("-bad"));
        assert!(!is_valid_skill_name("a--b"));
        assert_eq!(normalize_skill_name("My Skill_Name"), "my-skill-name");
        assert_eq!(normalize_skill_name("---"), "skill");
        assert!(normalize_skill_name(&"a".repeat(100)).chars().count() <= 64);
    }

    #[test]
    fn 写回补丁保留未修改的原始行与注释() {
        let raw = "# 注释\nname: demo\ndescription: |\n  多行描述\nallowed-tools: Read\nversion: 1\n";
        let mut patch = Map::new();
        patch.insert("version".into(), Value::from(2));
        patch.insert("license".into(), Value::from("MIT"));
        let patched = patch_frontmatter_text(raw, &patch).unwrap();
        assert!(patched.contains("# 注释\n"));
        assert!(patched.contains("description: |\n  多行描述\n"));
        assert!(patched.contains("version: 2\n"));
        assert!(patched.contains("license: MIT\n"));
        assert!(!patched.contains("version: 1"));
        let parsed = parse_skill_md(format!("---\n{patched}---\nbody").as_bytes(), "demo");
        assert!(
            parsed
                .diagnostics
                .iter()
                .all(|d| d.severity != crate::model::Severity::Error),
            "{:?}",
            parsed.diagnostics
        );
    }

    #[test]
    fn 生成_yaml_能正确转义冒号空格与多行描述() {
        let desc = "用途: 描述\n第二行";
        let mut extras = Map::new();
        extras.insert("allowed-tools".into(), serde_json::json!(["Read", "Write"]));
        let text = render_skill_md("demo", desc, &extras, "body").unwrap();
        let parsed = parse_skill_md(text.as_bytes(), "demo");
        assert_eq!(parsed.description, desc, "{text}");
        assert_eq!(
            parsed.frontmatter.extra.get("allowed-tools"),
            Some(&serde_json::json!(["Read", "Write"]))
        );
    }

    #[test]
    fn 生成并校验可写_skill_md() {
        let mut extras = Map::new();
        extras.insert("license".into(), Value::from("MIT"));
        let text = render_skill_md("demo", "描述", &extras, "# 标题\n").unwrap();
        let parsed = validate_written_skill(text.as_bytes(), "demo", "demo").unwrap();
        assert_eq!(parsed.name, "demo");
        assert_eq!(parsed.description, "描述");
        assert!(text.contains("name: demo"));
        assert!(text.contains("license: MIT"));
        assert!(validate_written_skill(text.as_bytes(), "demo", "other").is_err());
    }
}
