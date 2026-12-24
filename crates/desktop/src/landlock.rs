//! 本机 `local_shell` 的 Landlock 限制：子进程只能写本机工作目录与 `/tmp`，
//! 也只能读白名单目录（系统目录 + `/proc`/`/dev`/`/tmp` + `PATH` + 工作目录）。
//!
//! 数据目录里的 `config.json`、`memory/`、`provider.key`、`peer/identity.seed`、
//! infer 库不在可读也不可写范围，所以终端里的命令改不了策略与密钥，也读不到
//! 这些秘密（不变量 6）。内核不支持 Landlock 时调用方应拒绍执行，不静默降级。

use std::path::{Path, PathBuf};

/// 固定只读系统目录（存在才加）。
const SYSTEM_READ_DIRS: &[&str] = &["/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/nix"];

/// 只读目录白名单：固定系统目录 + `/proc` + `/dev` + `/tmp` + `PATH` 各目录
/// + `write_roots`（工作目录与 `/tmp`）。
///
/// 绝不给整个 `<数据目录>` 或 `$HOME` 加读规则：Landlock 目录规则只对白名单子树
/// 生效，所以 `<数据目录>/workspace` 可读不会让兄弟目录 `<数据目录>/peer`、
/// `<数据目录>/infer/provider.key` 可读。
pub fn read_roots(write_roots: &[&Path]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for dir in SYSTEM_READ_DIRS {
        let path = Path::new(dir);
        if path.exists() {
            roots.push(path.to_path_buf());
        }
    }
    for dir in ["/proc", "/dev", "/tmp"] {
        let path = Path::new(dir);
        if path.exists() {
            roots.push(path.to_path_buf());
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for entry in path.split(':') {
            let trimmed = entry.trim();
            if !trimmed.is_empty() {
                let path = PathBuf::from(trimmed);
                if path.is_dir() {
                    roots.push(path);
                }
            }
        }
    }
    for root in write_roots {
        if root.exists() {
            roots.push(root.to_path_buf());
        }
    }
    roots
}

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
    let mut created = created;
    for root in read_roots(write_roots) {
        created = created
            .add_rules(path_beneath_rules(
                [root.as_path()],
                AccessFs::from_read(abi),
            ))
            .map_err(|error| format!("Landlock 只读规则失败（{}）: {error}", root.display()))?;
    }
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
