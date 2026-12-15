//! 租户标识校验与容器命名。
//!
//! 租户 id 会进入容器名、容器标签、宿主工作目录名与日志，只允许安全字符，
//! 避免路径穿越、标签注入或命令参数注入。

use std::fmt;

/// 租户 id 最大长度。
pub const MAX_TENANT_LEN: usize = 48;
/// 容器名前缀。
pub const CONTAINER_PREFIX: &str = "agentbox-";

/// 标识容器由 agentbox 管理的标签键。
pub const LABEL_MANAGED: &str = "iris.agentbox.managed";
/// 标识租户的标签键。
pub const LABEL_TENANT: &str = "iris.agentbox.tenant";
/// 标识容器规格指纹的标签键。
pub const LABEL_SPEC: &str = "iris.agentbox.spec";
/// 管理标签的值。
pub const MANAGED_VALUE: &str = "true";

/// 已校验的租户 id。
///
/// 只能通过 [`TenantId::parse`] 构造，构造成功即满足安全字符约束。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TenantId(String);

impl TenantId {
    /// 校验并构造租户 id。
    pub fn parse(value: &str) -> Result<Self, String> {
        validate_tenant(value)?;
        Ok(Self(value.to_string()))
    }

    /// 原始租户 id。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TenantId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// 校验租户 id。
///
/// 规则：非空、不超过 [`MAX_TENANT_LEN`]；首字符是 ASCII 字母或数字；其余
/// 只允许 ASCII 字母、数字、下划线和连字符。不允许 `.`、`/`、空白或 `..`，
/// 因此可直接用作单个路径分量、容器名后缀和标签值。
pub fn validate_tenant(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err("租户 id 不能为空".to_string());
    }
    if value.len() > MAX_TENANT_LEN {
        return Err(format!(
            "租户 id 过长（最多 {MAX_TENANT_LEN} 个 ASCII 字符）"
        ));
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return Err("租户 id 不能为空".to_string());
    };
    if !first.is_ascii_alphanumeric() {
        return Err(
            "租户 id 必须以 ASCII 字母或数字开头，只能包含字母、数字、下划线和连字符".to_string(),
        );
    }
    if let Some(bad) = chars.find(|c| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '-')) {
        return Err(format!(
            "租户 id 含非法字符 `{bad}`：只允许 ASCII 字母、数字、下划线和连字符"
        ));
    }
    Ok(())
}

/// 租户对应的容器名。
pub fn container_name(tenant: &str) -> String {
    format!("{CONTAINER_PREFIX}{tenant}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 合法租户_id_被接受() {
        for value in ["a", "alice", "tenant_1-ab", "A0", "User-42"] {
            assert!(validate_tenant(value).is_ok(), "应接受 {value}");
            let id = TenantId::parse(value).unwrap();
            assert_eq!(id.as_str(), value);
        }
        let max = "a".repeat(MAX_TENANT_LEN);
        assert!(validate_tenant(&max).is_ok());
    }

    #[test]
    fn 非法租户_id_被拒绝() {
        let bad = [
            "",
            "..",
            "../alice",
            "alice/bob",
            "alice\\bob",
            "alice bob",
            "alice:bob",
            "-alice",
            "_alice",
            ".alice",
            "alice.",
            "阿里",
            "a$b",
            "a\nb",
            "a\0b",
        ];
        for value in bad {
            assert!(validate_tenant(value).is_err(), "应拒绝 {value:?}");
        }
        let too_long = "a".repeat(MAX_TENANT_LEN + 1);
        assert!(validate_tenant(&too_long).is_err());
    }

    #[test]
    fn 容器名带固定前缀() {
        assert_eq!(container_name("alice"), "agentbox-alice");
    }
}
