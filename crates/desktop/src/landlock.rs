//! 本机 `local_shell` 的 Landlock 限制：子进程只能写本机工作目录与 `/tmp`。
//!
//! 数据目录里的 `config.json`、`memory/`、`provider.key`、infer 库不在可写范围，
//! 所以终端里的命令改不了策略与密钥（不变量 6）。内核不支持 Landlock 时调用方
//! 应拒绝执行，不静默降级。

use std::path::Path;

/// 构建并应用 Landlock 规则；返回 `Err` 表示内核不支持或规则失败。
///
/// 在 `Command::pre_exec` 里调用（子进程、单线程）。
pub fn restrict(write_roots: &[&Path]) -> Result<(), String> {
    use landlock::{
        ABI, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, RulesetCreatedAttr,
        path_beneath_rules,
    };

    let abi = ABI::V5;
    let ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(abi))
        .map_err(|error| format!("Landlock 创建规则集失败: {error}"))?;

    let created = ruleset
        .create()
        .map_err(|error| format!("Landlock 创建失败: {error}"))?;
    let mut created = created
        .add_rules(path_beneath_rules(
            [Path::new("/")],
            AccessFs::from_read(abi),
        ))
        .map_err(|error| format!("Landlock 只读规则失败: {error}"))?;
    for path in write_roots {
        if path.exists() {
            created = created
                .add_rules(path_beneath_rules([path], AccessFs::from_all(abi)))
                .map_err(|error| format!("Landlock 可写规则失败（{}）: {error}", path.display()))?;
        }
    }
    // `/dev/null` 之类设备总是放行写（否则 shell 重定向与 bash 启动脚本会报错）。
    for dev in [
        Path::new("/dev/null"),
        Path::new("/dev/zero"),
        Path::new("/dev/tty"),
    ] {
        if dev.exists() {
            created = created
                .add_rules(path_beneath_rules([dev], AccessFs::from_all(abi)))
                .map_err(|error| format!("Landlock 设备规则失败（{}）: {error}", dev.display()))?;
        }
    }
    let status = created
        .restrict_self()
        .map_err(|error| format!("Landlock restrict_self 失败: {error}"))?;
    match status.ruleset {
        landlock::RulesetStatus::FullyEnforced | landlock::RulesetStatus::PartiallyEnforced => {
            Ok(())
        }
        other => Err(format!("Landlock 未生效：{other:?}")),
    }
}
