//! 测试共用工具：临时目录、环境变量锁、测试配置。

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::config::Config;

/// 环境变量是进程级状态，相关测试必须串行。
pub static ENV_LOCK: Mutex<()> = Mutex::new(());

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// 每个测试独立的临时目录，结束时删除。
pub struct TempDir(pub PathBuf);

impl TempDir {
    /// 新建临时目录。
    pub fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "the-iris-agentbox-{}-{label}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录失败");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 测试用配置：工作目录与套接字都在临时目录下。
pub fn test_config(dir: &TempDir) -> Config {
    Config {
        workspace_root: dir.0.join("workspaces").to_string_lossy().into_owned(),
        socket_path: dir.0.join("agentbox.sock").to_string_lossy().into_owned(),
        podman_socket: "unix:///run/user/0/podman/podman.sock".to_string(),
        ..Config::default()
    }
}
