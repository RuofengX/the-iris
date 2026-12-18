//! WSL2 工具：在新系统里联网部署 WSL2 + AlmaLinux 10 + podman。
//!
//! 这是与 boxes 无关的独立小工具：它不配置 boxes、不创建沙箱容器，也不改动任何
//! 后端设置；只把一条能跑 rootless podman 的 AlmaLinux 发行版准备好。装好后把
//! boxes 的引擎命令行填成 `wsl -d <发行版> -u iris podman`（部署结束时会把这条
//! 命令作为结果给出来）。
//!
//! 流程：检查/启用 WSL2 → 下载官方 AlmaLinux 10 WSL 镜像（校验 SHA-256）→
//! 解压成 rootfs tar 并 `wsl --import` → 安装 podman 与依赖 → 创建 `iris` 用户
//! 与 subuid/subgid（rootless podman 需要）→ 验证 podman。
//!
//! 所有外部命令都经 [`CommandRunner`] 注入，便于在非 Windows 环境用假 runner
//! 单测；镜像可缓存到数据目录 `wsl/` 下，重复部署不重新下载。

use std::io::{BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use crate::command::CommandRunner;
use crate::settings::WslDeployConfig;
use crate::wsl::Wsl;

/// 向导步骤标题（下标与进度事件的 `step` 一致）。
pub const STEPS: [&str; 7] = [
    "检查 WSL2",
    "启用 WSL2（必要时）",
    "下载并校验 AlmaLinux 10 镜像",
    "解压并导入发行版",
    "安装 podman 与依赖",
    "准备 iris 用户（rootless podman）",
    "验证 podman 可用",
];

/// 发行版里跑 rootless podman 的用户。
pub const DISTRO_USER: &str = "iris";
const RELEASES_API: &str = "https://api.github.com/repos/AlmaLinux/wsl-images/releases?per_page=10";

/// 一步的进度状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepStatus {
    /// 进行中。
    Running,
    /// 完成。
    Ok,
    /// 失败。
    Failed,
}

/// 一条进度消息。
#[derive(Clone, Debug)]
pub struct Progress {
    /// 步骤下标（对应 [`STEPS`]）。
    pub step: usize,
    /// 状态。
    pub status: StepStatus,
    /// 说明文字。
    pub message: String,
}

/// 部署成功的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeployOutcome {
    /// 部署到的 WSL 发行版名。
    pub distro: String,
    /// 发行版里装好的 podman 版本文本（可能为空）。
    pub podman_version: String,
    /// 可以填进 boxes 引擎命令行的命令。
    pub boxes_cli: String,
}

impl DeployOutcome {
    /// 某条发行版里 rootless podman 的命令行（`wsl -d <发行版> -u iris podman`）。
    pub fn cli_for(distro: &str) -> String {
        format!("wsl -d {distro} -u {DISTRO_USER} podman")
    }
}

/// 读取并解析最新 AlmaLinux 10 x64 WSL 镜像资产（URL + 校验文件 URL）。
async fn latest_alma_asset() -> Result<(String, String, String), String> {
    let http = http_client(60)?;
    let response = http
        .get(RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| format!("查询 AlmaLinux WSL 镜像发布失败：{error}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| format!("读取 AlmaLinux 发布列表失败：{error}"))?;
    if !status.is_success() {
        return Err(format!(
            "查询 AlmaLinux WSL 镜像发布返回 {status}：{}",
            tail(&text, 300)
        ));
    }
    let releases: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("解析 AlmaLinux 发布列表失败：{error}"))?;
    let list = releases
        .as_array()
        .ok_or_else(|| "AlmaLinux 发布列表不是数组".to_string())?;
    for release in list {
        let tag = release["tag_name"].as_str().unwrap_or("");
        if !tag.starts_with("v10.") {
            continue;
        }
        let assets = release["assets"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut found: Option<(String, String)> = None;
        for asset in assets {
            let name = asset["name"].as_str().unwrap_or("");
            let url = asset["browser_download_url"].as_str().unwrap_or("");
            if name.starts_with("AlmaLinux-10") && name.contains("_x64_") && name.ends_with(".wsl")
            {
                found = Some((name.to_string(), url.to_string()));
                break;
            }
        }
        let Some((name, url)) = found else {
            continue;
        };
        let checksum_name = format!("{name}.sha256sum");
        let checksum_url = assets
            .iter()
            .find(|asset| asset["name"].as_str() == Some(checksum_name.as_str()))
            .and_then(|asset| asset["browser_download_url"].as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("发布 {tag} 缺少 {checksum_name}，无法校验镜像"))?;
        return Ok((url, checksum_url, name));
    }
    Err("没找到 AlmaLinux 10 x64 的 WSL 镜像发布".to_string())
}

fn http_client(timeout_secs: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .user_agent("iris-app")
        .build()
        .map_err(|error| format!("创建 HTTP 客户端失败：{error}"))
}

async fn blocking<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|error| format!("部署线程失败：{error}"))?
}

fn tail(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_string();
    }
    let skip = trimmed.chars().count() - max;
    trimmed.chars().skip(skip).collect()
}

/// 验证并保存下载的 AlmaLinux `.wsl` 镜像（先写临时文件再重命名）。
fn verify_and_store_wsl(bytes: &[u8], checksum_text: &str, target: &Path) -> Result<(), String> {
    let expected = checksum_text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("校验文件格式不正确（应包含 SHA-256 十六进制摘要）".to_string());
    }
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        return Err(format!(
            "AlmaLinux 镜像校验失败：期望 {expected}，实际 {actual}"
        ));
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建缓存目录 {} 失败：{error}", parent.display()))?;
    }
    let tmp = target.with_extension("wsl.tmp");
    let mut file = std::fs::File::create(&tmp)
        .map_err(|error| format!("写镜像缓存 {} 失败：{error}", tmp.display()))?;
    file.write_all(bytes)
        .map_err(|error| format!("写镜像缓存 {} 失败：{error}", tmp.display()))?;
    file.flush()
        .map_err(|error| format!("写镜像缓存 {} 失败：{error}", tmp.display()))?;
    drop(file);
    std::fs::rename(&tmp, target)
        .map_err(|error| format!("保存镜像缓存 {} 失败：{error}", target.display()))?;
    Ok(())
}

/// 把 gzip 压缩的 `.wsl` 解成 rootfs tar（先写临时文件再重命名）。
fn decompress_wsl(wsl: &Path, tar: &Path) -> Result<(), String> {
    if tar.is_file() {
        return Ok(());
    }
    let input = std::fs::File::open(wsl)
        .map_err(|error| format!("打开 {} 失败：{error}", wsl.display()))?;
    let mut decoder = GzDecoder::new(BufReader::new(input));
    let tmp = tar.with_extension("tar.tmp");
    let mut output = std::fs::File::create(&tmp)
        .map_err(|error| format!("创建 {} 失败：{error}", tmp.display()))?;
    std::io::copy(&mut decoder, &mut output)
        .map_err(|error| format!("解压 AlmaLinux 镜像失败：{error}"))?;
    output
        .flush()
        .map_err(|error| format!("写 {} 失败：{error}", tmp.display()))?;
    drop(output);
    std::fs::rename(&tmp, tar).map_err(|error| format!("保存 {} 失败：{error}", tar.display()))?;
    Ok(())
}

/// 执行 WSL2 + AlmaLinux + podman 部署。
pub async fn deploy(
    runner: Arc<dyn CommandRunner>,
    data_dir: PathBuf,
    config: WslDeployConfig,
    mut progress: impl FnMut(Progress) + Send,
) -> Result<DeployOutcome, String> {
    let distro = config.distro.trim().to_string();
    if distro.is_empty() {
        return Err("部署目标发行版名不能为空".to_string());
    }
    if distro
        .chars()
        .any(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    {
        return Err("WSL 发行版名只能包含字母、数字、连字符与下划线".to_string());
    }
    let wsl_dir = data_dir.join("wsl");
    let install_dir = wsl_dir.join(&distro);
    let wsl = Wsl::new(Arc::clone(&runner), distro.clone(), install_dir);

    // 步骤 0：检查 WSL2。
    progress(Progress {
        step: 0,
        status: StepStatus::Running,
        message: "检查 wsl.exe 与 WSL2 状态…".to_string(),
    });
    let status = {
        let wsl = wsl.clone();
        blocking(move || wsl.wsl_status()).await
    };
    let wsl_ready = match &status {
        Ok(text) => {
            let message = if text.is_empty() {
                "WSL2 已启用".to_string()
            } else {
                format!("WSL2 已启用：{}", text.lines().next().unwrap_or(""))
            };
            progress(Progress {
                step: 0,
                status: StepStatus::Ok,
                message,
            });
            true
        }
        Err(error) => {
            progress(Progress {
                step: 0,
                status: StepStatus::Ok,
                message: format!("尚未启用 WSL2：{}", tail(error, 200)),
            });
            false
        }
    };

    // 步骤 1：必要时启用 WSL2。
    if wsl_ready {
        progress(Progress {
            step: 1,
            status: StepStatus::Ok,
            message: "无需启用".to_string(),
        });
    } else {
        progress(Progress {
            step: 1,
            status: StepStatus::Running,
            message: "尝试启用 WSL2（需要管理员权限）…".to_string(),
        });
        let input = {
            let wsl = wsl.clone();
            blocking(move || wsl.install_wsl()).await
        };
        match input {
            Ok(output) if output.status == 0 => {
                let message =
                    "已启用 WSL2。请重启 Windows；重启后回到这里再点一次「开始部署」。".to_string();
                progress(Progress {
                    step: 1,
                    status: StepStatus::Ok,
                    message: message.clone(),
                });
                return Err(message);
            }
            Ok(output) => {
                let message = format!(
                    "自动启用 WSL2 失败：{}。请以管理员身份打开 PowerShell 运行 wsl --install --no-distribution，重启电脑后回来再点「开始部署」。",
                    tail(&output.summary(), 400)
                );
                progress(Progress {
                    step: 1,
                    status: StepStatus::Failed,
                    message: message.clone(),
                });
                return Err(message);
            }
            Err(error) => {
                let message = format!(
                    "无法运行 wsl.exe：{error}。请以管理员身份打开 PowerShell 运行 wsl --install --no-distribution，重启电脑后回来再点「开始部署」。"
                );
                progress(Progress {
                    step: 1,
                    status: StepStatus::Failed,
                    message: message.clone(),
                });
                return Err(message);
            }
        }
    }

    // 步骤 2：联网下载并校验 AlmaLinux 10 WSL 镜像。
    let wsl_file = wsl_dir.join("almalinux-10-x64.wsl");
    let tar_file = wsl_dir.join("almalinux-10-x64.tar");
    progress(Progress {
        step: 2,
        status: StepStatus::Running,
        message: "检查 AlmaLinux 10 WSL 镜像缓存…".to_string(),
    });
    if wsl_file.is_file() {
        progress(Progress {
            step: 2,
            status: StepStatus::Ok,
            message: format!("使用已缓存镜像 {}", wsl_file.display()),
        });
    } else {
        let (url, checksum_url, name) = latest_alma_asset().await.inspect_err(|error| {
            progress(Progress {
                step: 2,
                status: StepStatus::Failed,
                message: error.clone(),
            });
        })?;
        progress(Progress {
            step: 2,
            status: StepStatus::Running,
            message: format!("下载 {name} 并校验 SHA-256…"),
        });
        let http = http_client(1800)?;
        let bytes = http
            .get(&url)
            .send()
            .await
            .map_err(|error| format!("下载 {name} 失败：{error}"))?
            .error_for_status()
            .map_err(|error| format!("下载 {name} 失败：{error}"))?
            .bytes()
            .await
            .map_err(|error| format!("读取 {name} 失败：{error}"))?
            .to_vec();
        let checksum_text = http
            .get(&checksum_url)
            .send()
            .await
            .map_err(|error| format!("下载 {name}.sha256sum 失败：{error}"))?
            .error_for_status()
            .map_err(|error| format!("下载 {name}.sha256sum 失败：{error}"))?
            .text()
            .await
            .map_err(|error| format!("读取校验文件失败：{error}"))?;
        let target = wsl_file.clone();
        blocking(move || verify_and_store_wsl(&bytes, &checksum_text, &target))
            .await
            .inspect_err(|error| {
                progress(Progress {
                    step: 2,
                    status: StepStatus::Failed,
                    message: error.clone(),
                });
            })?;
        progress(Progress {
            step: 2,
            status: StepStatus::Ok,
            message: format!("已下载并校验 {name}"),
        });
    }

    // 步骤 3：解压并导入发行版。
    progress(Progress {
        step: 3,
        status: StepStatus::Running,
        message: "解压 AlmaLinux rootfs 并导入 WSL 发行版…".to_string(),
    });
    let decompress = {
        let wsl_file = wsl_file.clone();
        let tar_file = tar_file.clone();
        blocking(move || decompress_wsl(&wsl_file, &tar_file)).await
    };
    decompress.inspect_err(|error| {
        progress(Progress {
            step: 3,
            status: StepStatus::Failed,
            message: error.clone(),
        });
    })?;
    let import = {
        let wsl = wsl.clone();
        let tar_file = tar_file.clone();
        blocking(move || {
            if wsl.distro_exists().unwrap_or(false) {
                return Ok(true);
            }
            wsl.import_rootfs(&tar_file)?;
            Ok(false)
        })
        .await
    };
    let reused = import.inspect_err(|error| {
        progress(Progress {
            step: 3,
            status: StepStatus::Failed,
            message: error.clone(),
        });
    })?;
    progress(Progress {
        step: 3,
        status: StepStatus::Ok,
        message: if reused {
            format!("发行版 {distro} 已存在，跳过导入")
        } else {
            format!("已导入发行版 {distro}")
        },
    });

    // 步骤 4：安装 podman 与基础依赖（联网）。
    progress(Progress {
        step: 4,
        status: StepStatus::Running,
        message: "在 AlmaLinux 里联网安装 podman 与依赖（dnf）…".to_string(),
    });
    let install = {
        let wsl = wsl.clone();
        blocking(move || {
            let output = wsl.run_in_distro(
                "root",
                "dnf install -y --setopt=install_weak_deps=0 podman diffutils && podman --version",
            )?;
            if output.status != 0 {
                return Err(format!(
                    "安装 podman 失败：{}",
                    tail(&output.summary(), 600)
                ));
            }
            Ok(output.stdout.trim().to_string())
        })
        .await
    };
    let version = install.inspect_err(|error| {
        progress(Progress {
            step: 4,
            status: StepStatus::Failed,
            message: error.clone(),
        });
    })?;
    progress(Progress {
        step: 4,
        status: StepStatus::Ok,
        message: if version.is_empty() {
            "podman 已安装".to_string()
        } else {
            format!("podman 已安装：{}", version.lines().last().unwrap_or(""))
        },
    });

    // 步骤 5：创建 iris 用户与 subuid/subgid（rootless podman 需要）。
    progress(Progress {
        step: 5,
        status: StepStatus::Running,
        message: format!("创建 {DISTRO_USER} 用户并配置 rootless podman 需要的 subuid/subgid…"),
    });
    let prepare = {
        let wsl = wsl.clone();
        blocking(move || {
            let script = format!(
                concat!(
                    "set -e\n",
                    "id -u {user} >/dev/null 2>&1 || useradd --create-home --uid 1000 --shell /bin/bash {user}\n",
                    "grep -q '^{user}:' /etc/subuid 2>/dev/null || echo '{user}:100000:65536' >> /etc/subuid\n",
                    "grep -q '^{user}:' /etc/subgid 2>/dev/null || echo '{user}:100000:65536' >> /etc/subgid\n",
                    "id -u {user}\n",
                ),
                user = DISTRO_USER
            );
            let output = wsl.run_in_distro("root", &script)?;
            if output.status != 0 {
                return Err(format!(
                    "准备 {DISTRO_USER} 用户失败：{}",
                    tail(&output.summary(), 600)
                ));
            }
            Ok(())
        })
        .await
    };
    prepare.inspect_err(|error| {
        progress(Progress {
            step: 5,
            status: StepStatus::Failed,
            message: error.clone(),
        });
    })?;
    progress(Progress {
        step: 5,
        status: StepStatus::Ok,
        message: format!("用户 {DISTRO_USER} 与 subuid/subgid 已就绪"),
    });

    // 步骤 6：以 iris 身份验证 podman。
    progress(Progress {
        step: 6,
        status: StepStatus::Running,
        message: format!("以 {DISTRO_USER} 身份验证 podman…"),
    });
    let verify = {
        let wsl = wsl.clone();
        blocking(move || {
            let output = wsl.run_in_distro(DISTRO_USER, "podman --version")?;
            if output.status != 0 {
                return Err(format!(
                    "验证 podman 失败：{}",
                    tail(&output.summary(), 600)
                ));
            }
            Ok(output.stdout.trim().to_string())
        })
        .await
    };
    let podman_version = verify.inspect_err(|error| {
        progress(Progress {
            step: 6,
            status: StepStatus::Failed,
            message: error.clone(),
        });
    })?;
    progress(Progress {
        step: 6,
        status: StepStatus::Ok,
        message: if podman_version.is_empty() {
            "podman 可用".to_string()
        } else {
            format!(
                "podman 可用：{}",
                podman_version.lines().last().unwrap_or("")
            )
        },
    });

    Ok(DeployOutcome {
        boxes_cli: DeployOutcome::cli_for(&distro),
        distro,
        podman_version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::command::CommandOutput;

    struct FakeRunner {
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &self,
            _program: &str,
            args: &[String],
            _stdin: Option<&str>,
        ) -> Result<CommandOutput, String> {
            self.calls.lock().unwrap().push(args.to_vec());
            if args.iter().any(|arg| arg == "--status") {
                return Ok(CommandOutput {
                    status: 0,
                    stdout: "Default Distribution: AlmaLinux-10\n".to_string(),
                    stderr: String::new(),
                });
            }
            if args.iter().any(|arg| arg == "-l") {
                return Ok(CommandOutput {
                    status: 0,
                    stdout: "Ubuntu\n".to_string(), // 不含 iris-app：走导入
                    stderr: String::new(),
                });
            }
            Ok(CommandOutput {
                status: 0,
                stdout: if args.iter().any(|arg| arg.contains("podman --version")) {
                    "podman version 6.1.4\n".to_string()
                } else {
                    String::new()
                },
                stderr: String::new(),
            })
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "iris-app-deploy-{}-{label}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn 镜像校验与解压工具() {
        let dir = temp_dir("checksum");
        let data = b"hello almalinux";
        let mut hasher = Sha256::new();
        hasher.update(data);
        let digest = format!("{:x}", hasher.finalize());
        let target = dir.join("img.wsl");
        verify_and_store_wsl(data, &format!("{digest}  img.wsl\n"), &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);
        let error = verify_and_store_wsl(data, &format!("{}  img.wsl\n", "0".repeat(64)), &target)
            .expect_err("校验不匹配应报错");
        assert!(error.contains("校验失败"), "实际: {error}");

        // gzip 解压
        use flate2::Compression;
        use flate2::write::GzEncoder;
        let wsl = dir.join("a.wsl");
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"rootfs-tar-bytes").unwrap();
        std::fs::write(&wsl, encoder.finish().unwrap()).unwrap();
        let tar = dir.join("a.tar");
        decompress_wsl(&wsl, &tar).unwrap();
        assert_eq!(std::fs::read(&tar).unwrap(), b"rootfs-tar-bytes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 引擎命令行按发行版生成() {
        assert_eq!(
            DeployOutcome::cli_for("iris-app"),
            "wsl -d iris-app -u iris podman"
        );
    }

    #[tokio::test]
    async fn 部署在缓存齐全时走完七步并调用_wsl() {
        let dir = temp_dir("deploy");
        let wsl_dir = dir.join("wsl");
        std::fs::create_dir_all(&wsl_dir).unwrap();
        // 缓存 Alma 镜像与 tar，跳过联网下载。
        std::fs::write(wsl_dir.join("almalinux-10-x64.wsl"), b"fake-wsl").unwrap();
        std::fs::write(wsl_dir.join("almalinux-10-x64.tar"), b"fake-tar").unwrap();

        let runner = Arc::new(FakeRunner {
            calls: Mutex::new(Vec::new()),
        });
        let mut events: Vec<Progress> = Vec::new();
        let outcome = deploy(
            runner.clone(),
            dir.clone(),
            WslDeployConfig {
                distro: "iris-app".to_string(),
            },
            |progress| events.push(progress),
        )
        .await
        .expect("缓存齐全时应部署成功");
        assert_eq!(outcome.distro, "iris-app");
        assert_eq!(outcome.boxes_cli, "wsl -d iris-app -u iris podman");
        assert!(outcome.podman_version.contains("6.1.4"));

        // 每一步都有 Ok；需要实际执行的步骤都有 Running（步骤 1 在 WSL2 已就绪时
        // 只标记“无需启用”）。
        for step in 0..STEPS.len() {
            if step != 1 {
                assert!(
                    events
                        .iter()
                        .any(|event| event.step == step && event.status == StepStatus::Running),
                    "步骤 {step} 缺 Running"
                );
            }
            assert!(
                events
                    .iter()
                    .any(|event| event.step == step && event.status == StepStatus::Ok),
                "步骤 {step} 缺 Ok；事件：{events:?}"
            );
        }
        let calls = runner.calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .any(|args| args.iter().any(|arg| arg == "--import"))
        );
        assert!(
            calls
                .iter()
                .any(|args| args.iter().any(|arg| arg.contains("dnf install")))
        );
        assert!(
            calls
                .iter()
                .any(|args| args.iter().any(|arg| arg.contains("useradd")))
        );
        // 与 boxes 无关：不应再出现 boxes 的配置或启动命令。
        assert!(
            !calls
                .iter()
                .any(|args| args.iter().any(|arg| arg.contains("iris-stack"))),
            "WSL 工具不应启动 boxes"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
