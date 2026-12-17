//! 租户标识校验、访问授权与容器命名。
//!
//! 租户 id 会进入容器名、容器标签、宿主工作目录名与日志，只允许安全字符，
//! 避免路径穿越、标签注入或命令参数注入。
//!
//! 租户既是命名空间，也是授权边界：URL 路径里的租户 id 只是请求，能不能用要看
//! 连接方的 Unix peer credentials（`SO_PEERCRED` 里的 uid）是否在允许范围内。

use std::collections::HashMap;
use std::fmt;

use crate::config::TenantConfig;

/// 容器名前缀。
pub const CONTAINER_PREFIX: &str = "boxes-";

/// 租户 id 的长度上限。
///
/// 这是输入校验，不是推理限制：租户 id 会进入宿主目录名、容器名、标签、会话表
/// 与路由表，限制长度避免这些结构被超长名字无限撑大。
pub const MAX_TENANT_LEN: usize = 64;

/// 标识容器由 boxes 管理的标签键。
pub const LABEL_MANAGED: &str = "iris.boxes.managed";
/// 标识租户的标签键。
pub const LABEL_TENANT: &str = "iris.boxes.tenant";
/// 标识容器规格指纹的标签键。
pub const LABEL_SPEC: &str = "iris.boxes.spec";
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
/// 规则：非空；长度不超过 [`MAX_TENANT_LEN`] 个字符；首字符是 ASCII 字母或数字；
/// 其余只允许 ASCII 字母、数字、下划线和连字符。不允许 `.`、`/`、空白或 `..`，
/// 因此可直接用作单个路径分量、容器名后缀和标签值。
///
/// 长度上限是输入校验（防止宿主目录、容器名与路由表无限增长），不是推理限制。
pub fn validate_tenant(value: &str) -> Result<(), String> {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return Err("租户 id 不能为空".to_string());
    };
    if value.chars().count() > MAX_TENANT_LEN {
        return Err(format!(
            "租户 id 过长：最多 {MAX_TENANT_LEN} 个字符，当前 {} 个",
            value.chars().count()
        ));
    }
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

/// 租户访问控制：按连接方 uid 与配置的允许列表判定能不能访问某个租户。
///
/// 规则：
/// - `[tenants.<id>] uids = [...]` 非空时完全按列表校验；
/// - 未列出或 `uids` 为空的租户只允许守护进程自身的 uid（即运行
///   `boxes serve` 的用户）。
///
/// 所以每个用户默认只能访问自己的租户；跨 UID 接入（如系统服务 infer 连某用户
/// 的 boxes）必须在配置里显式列出对方的 uid。空列表不是「谁都能进」。
#[derive(Debug, Clone)]
pub struct TenantAccess {
    /// 守护进程自身的 uid。
    owner_uid: u32,
    /// 配置里的允许列表：租户 id 到允许的 uid 列表。
    allowed: HashMap<String, Vec<u32>>,
}

impl TenantAccess {
    /// 用守护进程自身 uid 与配置的租户授权表建访问控制。
    pub fn new(owner_uid: u32, tenants: &HashMap<String, TenantConfig>) -> Self {
        let allowed = tenants
            .iter()
            .map(|(tenant, config)| (tenant.clone(), config.uids.clone()))
            .collect();
        Self { owner_uid, allowed }
    }

    /// 守护进程自身的 uid。
    pub fn owner_uid(&self) -> u32 {
        self.owner_uid
    }

    /// `uid` 能不能访问 `tenant`。
    pub fn allows(&self, tenant: &str, uid: u32) -> bool {
        match self.allowed.get(tenant) {
            Some(uids) if !uids.is_empty() => uids.contains(&uid),
            _ => uid == self.owner_uid,
        }
    }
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
    }

    #[test]
    fn 租户_id_长度上限是_64_字符() {
        let ok = format!("a{}", "b".repeat(MAX_TENANT_LEN - 1));
        assert_eq!(ok.len(), MAX_TENANT_LEN);
        assert!(validate_tenant(&ok).is_ok(), "64 字符应接受");

        let too_long = format!("a{}", "b".repeat(MAX_TENANT_LEN));
        assert_eq!(too_long.len(), MAX_TENANT_LEN + 1);
        let error = validate_tenant(&too_long).unwrap_err();
        assert!(error.contains("过长"), "实际: {error}");
        assert!(TenantId::parse(&too_long).is_err());
    }

    #[test]
    fn 容器名带固定前缀() {
        assert_eq!(container_name("alice"), "boxes-alice");
    }

    #[test]
    fn 默认只允许守护进程自身_uid() {
        let access = TenantAccess::new(1000, &HashMap::new());
        assert_eq!(access.owner_uid(), 1000);
        assert!(access.allows("alice", 1000));
        assert!(!access.allows("alice", 1001));
    }

    #[test]
    fn 配置了允许列表就按列表校验() {
        let tenants = HashMap::from([
            (
                "alice".to_string(),
                TenantConfig {
                    uids: vec![1001, 1002],
                },
            ),
            ("bob".to_string(), TenantConfig { uids: Vec::new() }),
        ]);
        let access = TenantAccess::new(1000, &tenants);
        // 列表替代默认规则，不隐含守护进程自身 uid。
        assert!(access.allows("alice", 1001));
        assert!(access.allows("alice", 1002));
        assert!(!access.allows("alice", 1000));
        // 空列表不放开：仍只允许守护进程自身 uid。
        assert!(access.allows("bob", 1000));
        assert!(!access.allows("bob", 1001));
        // 未配置的租户同默认规则。
        assert!(access.allows("carol", 1000));
        assert!(!access.allows("carol", 1001));
    }
}
