//! 沙箱名字校验（用于 profile 名与 URL 路径段）。

/// 沙箱名最大长度。
pub const MAX_TENANT_LEN: usize = 64;

/// 沙箱名规则：非空、不超过 64 字符，首字符 ASCII 字母或数字，其余字母数字或 `_`/`-`。
pub fn validate_tenant(tenant: &str) -> Result<(), String> {
    if tenant.is_empty() {
        return Err("沙箱名不能为空".to_string());
    }
    if tenant.chars().count() > MAX_TENANT_LEN {
        return Err(format!("沙箱名过长：最多 {MAX_TENANT_LEN} 个字符"));
    }
    let mut chars = tenant.chars();
    let first = chars.next().unwrap_or_default();
    if !first.is_ascii_alphanumeric() {
        return Err("沙箱名必须以 ASCII 字母或数字开头".to_string());
    }
    if let Some(bad) = chars.find(|c| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '-')) {
        return Err(format!(
            "沙箱名只能含字母、数字、下划线和连字符（含非法字符 `{bad}`）"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 沙箱名规则() {
        assert!(validate_tenant("default").is_ok());
        assert!(validate_tenant("peer-0123456789ab").is_ok());
        for bad in ["", ".", "..", "a/b", "a b", "a.b", "-lead", "中文"] {
            assert!(validate_tenant(bad).is_err(), "应拒绝 {bad}");
        }
    }
}
