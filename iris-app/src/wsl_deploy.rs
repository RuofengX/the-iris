//! WSL2 一键部署向导：在全新的 Windows 10+ 上联网部署
//! WSL2 + AlmaLinux 10 + podman + 沙箱容器。
//!
//! 流程：检查/启用 WSL2 → 下载官方 AlmaLinux 10 WSL 镜像（校验 SHA-256）→ 解压成
//! rootfs tar 并 `wsl --import` → 在 AlmaLinux 里装 podman 与依赖 → 上传 Iris 后端
//! 套件并创建 `iris` 用户 → 联网拉取 AlmaLinux 沙箱镜像并保存归档 → 配置并启动
//! boxes（`iris-stack up-boxes`）。随后由 worker 创建初始沙箱容器（步骤 8）。
//!
//! 所有外部命令都经 [`CommandRunner`] 注入，便于在非 Windows 环境测试；镜像与
//! 后端套件可缓存到数据目录 `wsl/` 下，重复部署不重新下载。

use std::io::{BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use crate::backend::{BACKEND_BUNDLE_NAME, CommandRunner, STACK_PATH, WslBackend};
use crate::settings::WslDeployConfig;

/// 向导步骤标题（下标与进度事件的 `step` 一致）。
///
/// 最后一步由 worker 在部署结束后用 boxes 管理接口创建初始沙箱容器。
pub const STEPS: [&str; 9] = [
    "检查 WSL2",
    "启用 WSL2（必要时）",
    "下载并校验 AlmaLinux 10 镜像",
    "解压并导入发行版",
    "安装 podman 与依赖",
    "部署 Iris 后端套件",
    "准备 AlmaLinux 沙箱镜像",
    "配置并启动 boxes",
    "创建初始沙箱容器",
];

/// 沙箱镜像（AlmaLinux 10 minimal）。
pub const SANDBOX_IMAGE: &str = "docker.io/library/almalinux:10-minimal";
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
pub struct DeployOutcome {
    /// 部署到的 WSL 发行版名。
    pub distro: String,
    /// 初始沙箱租户 id。
    pub tenant: String,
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

/// 找到后端套件（`iris-wsl-backend.tar.gz`）的字节与来源描述。
///
/// 优先级：环境变量 `IRIS_APP_BACKEND_BUNDLE` → 数据目录缓存 → 随应用分发的位置
/// （exe 同目录、share/、当前目录）→ 用户填写的 URL 或本地路径（联网下载并缓存）。
async fn resolve_backend_bundle(
    data_dir: &Path,
    url_or_path: &str,
) -> Result<(Vec<u8>, String), String> {
    let cached = data_dir.join("wsl").join(BACKEND_BUNDLE_NAME);
    let mut local_candidates: Vec<PathBuf> = Vec::new();
    if let Some(path) = std::env::var_os("IRIS_APP_BACKEND_BUNDLE") {
        local_candidates.push(PathBuf::from(path));
    }
    local_candidates.push(cached.clone());
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        local_candidates.push(dir.join(BACKEND_BUNDLE_NAME));
        local_candidates.push(dir.join("share").join(BACKEND_BUNDLE_NAME));
    }
    if let Ok(dir) = std::env::current_dir() {
        local_candidates.push(dir.join(BACKEND_BUNDLE_NAME));
        local_candidates.push(dir.join("iris-app").join("dist").join(BACKEND_BUNDLE_NAME));
    }
    let trimmed = url_or_path.trim();
    if !trimmed.is_empty() && !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        local_candidates.insert(0, PathBuf::from(trimmed));
    }
    for candidate in &local_candidates {
        if candidate.is_file() {
            let bytes = std::fs::read(candidate)
                .map_err(|error| format!("读后端套件 {} 失败：{error}", candidate.display()))?;
            if !bytes.is_empty() {
                return Ok((bytes, format!("本地套件 {}", candidate.display())));
            }
        }
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let http = http_client(1800)?;
        let response = http
            .get(trimmed)
            .send()
            .await
            .map_err(|error| format!("下载后端套件失败：{error}（地址 {trimmed}）"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!(
                "下载后端套件失败：{status}（{trimmed}）。可在向导里换成本地 iris-wsl-backend.tar.gz 路径，或先把套件放到应用同目录"
            ));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|error| format!("读取后端套件下载内容失败：{error}"))?
            .to_vec();
        let cache = cached.clone();
        let copy = bytes.clone();
        let _ = blocking(move || {
            if let Some(parent) = cache.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&cache, &copy);
            Ok(())
        })
        .await;
        if bytes.is_empty() {
            return Err("下载到的后端套件是空的".to_string());
        }
        return Ok((bytes, format!("联网下载 {trimmed}")));
    }
    Err(format!(
        "找不到后端套件 {BACKEND_BUNDLE_NAME}：请把它放到应用同目录，或在向导里填写下载地址/本地路径（当前：{}）",
        if trimmed.is_empty() { "空" } else { trimmed }
    ))
}

/// 执行一键部署（步骤 0..7；步骤 8 由 worker 用 boxes 管理接口创建初始沙箱）。
pub async fn deploy(
    runner: Arc<dyn CommandRunner>,
    data_dir: PathBuf,
    tenant: String,
    config: WslDeployConfig,
    mut progress: impl FnMut(Progress) + Send,
) -> Result<DeployOutcome, String> {
    let distro = config.distro.trim().to_string();
    let tenant = if tenant.trim().is_empty() {
        "iris".to_string()
    } else {
        tenant.trim().to_string()
    };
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
    let backend = WslBackend::new(
        Arc::clone(&runner),
        distro.clone(),
        tenant.clone(),
        install_dir,
        None,
    );

    // 步骤 0：检查 WSL2。
    progress(Progress {
        step: 0,
        status: StepStatus::Running,
        message: "检查 wsl.exe 与 WSL2 状态…".to_string(),
    });
    let status = {
        let backend = backend.clone();
        blocking(move || backend.wsl_status()).await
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
            let backend = backend.clone();
            blocking(move || backend.install_wsl()).await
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
        let backend = backend.clone();
        let tar_file = tar_file.clone();
        blocking(move || {
            if backend.distro_exists().unwrap_or(false) {
                return Ok(true);
            }
            backend.import_rootfs(&tar_file)?;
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
        let backend = backend.clone();
        blocking(move || {
            let output = backend.run_in_distro(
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

    // 步骤 5：部署后端套件并创建 iris 用户。
    progress(Progress {
        step: 5,
        status: StepStatus::Running,
        message: "准备后端套件并上传到发行版…".to_string(),
    });
    let (bundle, source) = resolve_backend_bundle(&data_dir, &config.backend_bundle_url)
        .await
        .inspect_err(|error| {
            progress(Progress {
                step: 5,
                status: StepStatus::Failed,
                message: error.clone(),
            });
        })?;
    let upload = {
        let backend = backend.clone();
        let source = source.clone();
        blocking(move || {
            let script = format!(
                concat!(
                    "set -e\n",
                    "id -u iris >/dev/null 2>&1 || useradd --create-home --uid 1000 --shell /bin/bash iris\n",
                    "grep -q '^iris:' /etc/subuid 2>/dev/null || echo 'iris:100000:65536' >> /etc/subuid\n",
                    "grep -q '^iris:' /etc/subgid 2>/dev/null || echo 'iris:100000:65536' >> /etc/subgid\n",
                    "tar -xzf - -C /\n",
                    "chmod 0755 {} /usr/libexec/iris/infer /usr/libexec/iris/boxes /usr/libexec/iris/khala\n",
                ),
                STACK_PATH
            );
            let output = backend.run_in_distro_bytes("root", &script, &bundle)?;
            if output.status != 0 {
                return Err(format!(
                    "上传后端套件失败（{source}）：{}",
                    tail(&output.summary(), 600)
                ));
            }
            Ok(())
        })
        .await
    };
    upload.inspect_err(|error| {
        progress(Progress {
            step: 5,
            status: StepStatus::Failed,
            message: error.clone(),
        });
    })?;
    progress(Progress {
        step: 5,
        status: StepStatus::Ok,
        message: format!("已部署后端套件（{source}）并准备 iris 用户"),
    });

    // 步骤 6：联网拉取 AlmaLinux 沙箱镜像并保存归档。
    progress(Progress {
        step: 6,
        status: StepStatus::Running,
        message: format!("在 AlmaLinux 里联网拉取沙箱镜像 {SANDBOX_IMAGE}…"),
    });
    let sandbox_image = {
        let backend = backend.clone();
        blocking(move || {
            let script = format!(
                concat!(
                    "set -e\n",
                    "mkdir -p \"$HOME/.local/share/iris\" \"$HOME/.run\"\n",
                    "chmod 700 \"$HOME/.run\"\n",
                    "export XDG_RUNTIME_DIR=\"$HOME/.run\" STORAGE_DRIVER=vfs\n",
                    "if [ -s \"$HOME/.local/share/iris/sandbox-image.tar\" ]; then\n",
                    "  echo 复用已有沙箱镜像归档\n",
                    "else\n",
                    "  podman pull {image}\n",
                    "  podman save --format docker-archive -o \"$HOME/.local/share/iris/sandbox-image.tar\" {image}\n",
                    "fi\n",
                ),
                image = SANDBOX_IMAGE,
            );
            let output = backend.run_in_distro("iris", &script)?;
            if output.status != 0 {
                return Err(format!(
                    "拉取沙箱镜像失败：{}",
                    tail(&output.summary(), 600)
                ));
            }
            let install = backend.run_in_distro(
                "root",
                "set -e; install -d -m 0755 /usr/share/iris/boxes; install -m 0644 /home/iris/.local/share/iris/sandbox-image.tar /usr/share/iris/boxes/sandbox-image.tar",
            )?;
            if install.status != 0 {
                return Err(format!(
                    "安装沙箱镜像归档失败：{}",
                    tail(&install.summary(), 600)
                ));
            }
            Ok(())
        })
        .await
    };
    sandbox_image.inspect_err(|error| {
        progress(Progress {
            step: 6,
            status: StepStatus::Failed,
            message: error.clone(),
        });
    })?;
    progress(Progress {
        step: 6,
        status: StepStatus::Ok,
        message: format!("沙箱镜像归档就绪：{SANDBOX_IMAGE}"),
    });

    // 步骤 7：配置并启动 boxes。
    progress(Progress {
        step: 7,
        status: StepStatus::Running,
        message: "配置并启动 boxes（rootless podman）…".to_string(),
    });
    let payload = serde_json::json!({
        "provider": { "model": "", "base_url": "" },
        "tenant": tenant,
        "boxes": {
            "engine": "podman",
            "endpoint": "",
            "image": SANDBOX_IMAGE,
        },
    })
    .to_string();
    let started = {
        let backend = backend.clone();
        let payload = payload.clone();
        blocking(move || {
            let configure = backend.run_in_distro_bytes(
                "iris",
                &format!("set -e; {STACK_PATH} configure"),
                payload.as_bytes(),
            )?;
            if configure.status != 0 {
                return Err(format!(
                    "写入后端配置失败：{}",
                    tail(&configure.summary(), 600)
                ));
            }
            let up = backend.run_in_distro("iris", &format!("set -e; {STACK_PATH} up-boxes"))?;
            if up.status != 0 {
                return Err(format!("启动 boxes 失败：{}", tail(&up.summary(), 600)));
            }
            Ok(())
        })
        .await
    };
    started.inspect_err(|error| {
        progress(Progress {
            step: 7,
            status: StepStatus::Failed,
            message: error.clone(),
        });
    })?;
    progress(Progress {
        step: 7,
        status: StepStatus::Ok,
        message: "boxes 已启动（podman + AlmaLinux 沙箱镜像）".to_string(),
    });

    Ok(DeployOutcome { distro, tenant })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeRunner {
        calls: Mutex<Vec<Vec<String>>>,
        bump: Mutex<usize>,
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &self,
            _program: &str,
            args: &[String],
            _stdin: Option<&str>,
        ) -> Result<crate::backend::CommandOutput, String> {
            let mut calls = self.calls.lock().unwrap();
            calls.push(args.to_vec());
            let mut bump = self.bump.lock().unwrap();
            *bump += 1;
            if args.iter().any(|arg| arg == "--status") {
                return Ok(crate::backend::CommandOutput {
                    status: 0,
                    stdout: "Default Distribution: AlmaLinux-10\n".to_string(),
                    stderr: String::new(),
                });
            }
            if args.iter().any(|arg| arg == "-l") {
                return Ok(crate::backend::CommandOutput {
                    status: 0,
                    stdout: "Ubuntu\n".to_string(), // 不含 iris-app：走导入
                    stderr: String::new(),
                });
            }
            Ok(crate::backend::CommandOutput {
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

    #[tokio::test]
    async fn 部署在缓存齐全时走完八步并调用_wsl() {
        let dir = temp_dir("deploy");
        let wsl_dir = dir.join("wsl");
        std::fs::create_dir_all(&wsl_dir).unwrap();
        // 缓存 Alma 镜像与 tar，跳过联网下载。
        std::fs::write(wsl_dir.join("almalinux-10-x64.wsl"), b"fake-wsl").unwrap();
        std::fs::write(wsl_dir.join("almalinux-10-x64.tar"), b"fake-tar").unwrap();
        // 本地后端套件放在缓存路径。
        std::fs::write(wsl_dir.join(BACKEND_BUNDLE_NAME), b"fake-bundle").unwrap();

        let runner = Arc::new(FakeRunner {
            calls: Mutex::new(Vec::new()),
            bump: Mutex::new(0),
        });
        let mut events: Vec<Progress> = Vec::new();
        let outcome = deploy(
            runner.clone(),
            dir.clone(),
            "iris".to_string(),
            WslDeployConfig {
                distro: "iris-app".to_string(),
                backend_bundle_url: String::new(),
            },
            |progress| events.push(progress),
        )
        .await
        .expect("缓存齐全时应部署成功");
        assert_eq!(outcome.distro, "iris-app");
        assert_eq!(outcome.tenant, "iris");

        // 每一步都有 Ok；需要实际执行的步骤（0、2..7）都有 Running。步骤 1
        // 在 WSL2 已就绪时只标记“无需启用”。
        for step in 0..8 {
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
                .any(|args| args.iter().any(|arg| arg.contains("podman pull")))
        );
        assert!(
            calls
                .iter()
                .any(|args| args.iter().any(|arg| arg.contains("up-boxes")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
