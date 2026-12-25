//! boxes：the-iris 的薄沙箱连接器（纯库，供宿主内嵌使用）。
//!
//! 不管理容器生命周期。每个命名沙箱只需要一条进入目标环境的命令行 `command`
//! （本机 `bash`/`powershell`/`fish`、远端 `ssh ...`、容器 `podman exec -i ...`、
//! `docker exec -i ...`、WSL `wsl -d ...`、Cua `cua sb exec ...` 等），Boxes 把它
//! 映射成 `shell`、7 个 `fs_*` 与 `fs_push`/`fs_pull` 二进制复制工具。
//! 可选高级项：`cwd`（目标工作目录覆盖）、`copy`（自定义二进制复制命令模板）。

pub mod channel;
pub mod config;
pub mod copy;
pub mod daemon;
pub mod fs_tools;
pub mod mcp;
pub mod probe;
pub mod service;
pub mod shell;
pub mod tenant;
pub mod upstream;
