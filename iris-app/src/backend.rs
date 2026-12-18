//! 单进程后端：infer / boxes / khala 都作为库跑在 iris-app 自己的 tokio 运行时里。
//!
//! 只有一个进程、一个可执行文件。启动时在数据目录 `<数据目录>/backend/` 下准备数据库与
//! 沙盒工作目录，申请四个回环端口，生成进程内的 Bearer 凭据，然后把三个服务分别
//! 挂到这些端口上：
//!
//! - infer 通过 `InferServer::run_on` 在本机 Unix 域套接字（khala 的 A2A 要用）与回环
//!   TCP 上提供 A2A 与卡片管理，并把 boxes 的 MCP 配置直接注入到推理请求；
//! - boxes 通过 `boxes::embed::serve_tcp_embedded` 只开回环 TCP，用容器引擎（由设置里
//!   的一个字段决定：命令或引擎地址）管理每租户的容器；
//! - khala 通过 `khala::daemon::serve_embedded` 开读/写两个回环端口，节点作用域端点
//!   仍走它自己的 Unix 域套接字（进程内部通路）。
//!
//! 退出时通过 `shutdown` 通知三个服务收尾（停容器、关图会话、删本机套接字）。凭据只在
//! 进程内存里，不落盘；模型密钥写进 0600 的 `provider.key`（API key 只写不读）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use core::config::Provider;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::connection::{Connection, Endpoint};
use crate::settings::{ContainerEngine, Settings};

/// 默认沙盒租户（沙箱面板里的初始沙箱）。
pub const DEFAULT_TENANT: &str = "iris";
/// 等三个服务接口就绪的上限。
const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// 停服务时等它们收尾的上限。
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// 一个服务启动时的错误槽：后台任务把首个错误写进去，主线程据此报错。
type ErrorSlot = Arc<Mutex<Option<String>>>;

/// 已经在本进程里跑起来的三个服务。
pub struct Started {
    /// 客户端连回环端口要用的地址与凭据。
    pub connection: Connection,
    /// 启动告警（例如容器引擎不可用，但 infer / khala 照跑）。
    pub warnings: Vec<String>,
    shutdown: Vec<oneshot::Sender<()>>,
    tasks: Vec<JoinHandle<()>>,
}

impl Started {
    /// 通知三个服务收尾并等它们结束（最多等 `STOP_TIMEOUT`）。
    pub async fn stop(self) {
        for sender in self.shutdown {
            let _ = sender.send(());
        }
        let join = async {
            for task in self.tasks {
                let _ = task.await;
            }
        };
        let _ = tokio::time::timeout(STOP_TIMEOUT, join).await;
    }
}

/// 在调用方的 tokio 运行时里启动三个服务，返回回环地址与凭据。
///
/// `api_key` 为 `None` 时保留数据目录里已有的 `provider.key`。
/// boxes 连不上容器引擎时只记一条告警，infer 与 khala 照常启动（用户还能用对话与图谱）。
pub async fn start(
    settings: &Settings,
    api_key: Option<&str>,
    data_dir: &Path,
) -> Result<Started, String> {
    let layout = Layout::new(data_dir);
    layout.prepare()?;
    write_provider_key(&layout, api_key)?;

    let tokens = Tokens::random()?;
    let infer_tcp = bind_loopback("infer").await?;
    let boxes_tcp = bind_loopback("boxes").await?;
    let khala_read_tcp = bind_loopback("khala 读端点").await?;
    let khala_write_tcp = bind_loopback("khala 写端点").await?;
    let infer_port = local_port(&infer_tcp)?;
    let boxes_port = local_port(&boxes_tcp)?;
    let khala_read_port = local_port(&khala_read_tcp)?;
    let khala_write_port = local_port(&khala_write_tcp)?;

    let connection = Connection {
        infer_url: format!("http://127.0.0.1:{infer_port}"),
        infer_token: Some(tokens.infer.clone()),
        khala_read: Some(Endpoint {
            url: format!("http://127.0.0.1:{khala_read_port}/mcp"),
            token: Some(tokens.khala_read.clone()),
        }),
        khala_write: Some(Endpoint {
            url: format!("http://127.0.0.1:{khala_write_port}/mcp"),
            token: Some(tokens.khala_write.clone()),
        }),
        boxes: Some(Endpoint {
            url: format!("http://127.0.0.1:{boxes_port}/tenants/{DEFAULT_TENANT}/mcp"),
            token: Some(tokens.boxes.clone()),
        }),
        boxes_tenant: DEFAULT_TENANT.to_string(),
    };

    let mut shutdowns = Vec::new();
    let mut tasks = Vec::new();

    // 1. boxes：只开回环 TCP，用设置里的容器引擎。连不上引擎只告警，不拦其它服务。
    let boxes_error: ErrorSlot = Arc::new(Mutex::new(None));
    {
        let config = boxes_config(settings, &layout)?;
        let options = boxes::embed::EmbeddedOptions {
            token: tokens.boxes.clone(),
            tenants: boxes::embed::HttpTenants::new(Vec::<String>::new(), true),
        };
        let (tx, rx) = oneshot::channel::<()>();
        shutdowns.push(tx);
        let slot = Arc::clone(&boxes_error);
        tasks.push(tokio::spawn(async move {
            let result = boxes::embed::serve_tcp_embedded(config, boxes_tcp, options, async move {
                let _ = rx.await;
            })
            .await;
            if let Err(error) = result {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(format!("沙盒没有启动：{error}"));
            }
        }));
    }

    // 2. khala：读/写两个回环端口；A2A 连 infer 的本机套接字。
    let khala_error: ErrorSlot = Arc::new(Mutex::new(None));
    {
        let config = khala_config(&layout)?;
        let serve = khala::daemon::EmbeddedServe {
            read: khala_read_tcp,
            write: khala_write_tcp,
            read_token: tokens.khala_read.clone(),
            write_token: tokens.khala_write.clone(),
        };
        let (tx, rx) = oneshot::channel::<()>();
        shutdowns.push(tx);
        let slot = Arc::clone(&khala_error);
        tasks.push(tokio::spawn(async move {
            let result = khala::daemon::serve_embedded(config, serve, async move {
                let _ = rx.await;
            })
            .await;
            if let Err(error) = result {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(format!("图谱服务启动失败：{error}"));
            }
        }));
    }

    // 3. infer：本机套接字（khala 的 A2A 要用）+ 回环 TCP（桌面端与卡片自调用）。
    let infer_error: ErrorSlot = Arc::new(Mutex::new(None));
    {
        let boxes_mcp = core::McpConfig {
            name: "boxes".to_string(),
            url: connection
                .boxes
                .as_ref()
                .map(|endpoint| endpoint.url.clone()),
            authorization: connection
                .boxes
                .as_ref()
                .and_then(|endpoint| endpoint.authorization()),
            ..core::McpConfig::default()
        };
        let config = infer_config(settings, &layout, infer_port, &tokens, boxes_mcp)?;
        let (tx, rx) = oneshot::channel::<()>();
        shutdowns.push(tx);
        let slot = Arc::clone(&infer_error);
        tasks.push(tokio::spawn(async move {
            let result = async {
                let server = infer::server::build(&config)
                    .await
                    .map_err(|error| format!("推理服务启动失败：{error}"))?;
                server
                    .run_on(infer_tcp, async move {
                        let _ = rx.await;
                    })
                    .await
                    .map_err(|error| format!("推理服务运行出错：{error}"))
            }
            .await;
            if let Err(error) = result {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(error);
            }
        }));
    }

    let warnings = wait_ready(
        &layout,
        &connection,
        &boxes_error,
        &khala_error,
        &infer_error,
    )
    .await?;
    Ok(Started {
        connection,
        warnings,
        shutdown: shutdowns,
        tasks,
    })
}

/// 等三个服务就绪：infer 和 khala 必须起来（起不来直接报错）；boxes 起不来只记告警。
async fn wait_ready(
    layout: &Layout,
    connection: &Connection,
    boxes_error: &ErrorSlot,
    khala_error: &ErrorSlot,
    infer_error: &ErrorSlot,
) -> Result<Vec<String>, String> {
    let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
    let infer_url = connection.infer_url.clone();
    let khala_read = connection
        .khala_read
        .as_ref()
        .map(|endpoint| endpoint.url.clone())
        .unwrap_or_default();
    let boxes_url = connection
        .boxes
        .as_ref()
        .map(|endpoint| endpoint.url.clone())
        .unwrap_or_default();
    loop {
        let infer_ok = tcp_open(&infer_url).await;
        let khala_ok = !khala_read.is_empty() && tcp_open(&khala_read).await;
        let boxes_ok = !boxes_url.is_empty() && tcp_open(&boxes_url).await;
        if let Some(error) = infer_error.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Err(error);
        }
        if let Some(error) = khala_error.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Err(error);
        }
        if infer_ok && khala_ok {
            let mut warnings = Vec::new();
            if !boxes_ok
                && let Some(error) = boxes_error.lock().unwrap_or_else(|e| e.into_inner()).take()
            {
                warnings.push(error);
            }
            return Ok(warnings);
        }
        if tokio::time::Instant::now() >= deadline {
            let mut detail = String::new();
            if !infer_ok {
                detail.push_str("推理服务");
            }
            if !khala_ok {
                if !detail.is_empty() {
                    detail.push('、');
                }
                detail.push_str("图谱服务");
            }
            return Err(format!(
                "等待{detail}就绪超时（{} 秒）；数据目录：{}",
                READY_TIMEOUT.as_secs(),
                layout.root.display()
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// 申请一个回环空闲端口；`label` 只用于报错文案。
async fn bind_loopback(label: &str) -> Result<TcpListener, String> {
    TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| format!("申请 {label} 端口失败：{error}"))
}

fn local_port(listener: &TcpListener) -> Result<u16, String> {
    listener
        .local_addr()
        .map(|addr| addr.port())
        .map_err(|error| format!("读取监听端口失败：{error}"))
}

/// 该地址的端口是否已经在监听。
async fn tcp_open(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let Some(port) = parsed.port_or_known_default() else {
        return false;
    };
    matches!(
        tokio::time::timeout(
            Duration::from_millis(300),
            tokio::net::TcpStream::connect((host, port)),
        )
        .await,
        Ok(Ok(_))
    )
}

/// 后端数据目录里的各路径。
struct Layout {
    root: PathBuf,
    workspaces: PathBuf,
    khala: PathBuf,
    khala_nodes: PathBuf,
    infer_socket: PathBuf,
    provider_key: PathBuf,
}

impl Layout {
    fn new(data_dir: &Path) -> Self {
        let root = data_dir.join("backend");
        let inner = |name: &str| root.join(name);
        Self {
            workspaces: inner("workspaces"),
            khala: inner("khala"),
            khala_nodes: inner("khala-nodes"),
            infer_socket: inner("infer.sock"),
            provider_key: inner("provider.key"),
            root,
        }
    }

    fn prepare(&self) -> Result<(), String> {
        for dir in [&self.root, &self.workspaces, &self.khala, &self.khala_nodes] {
            std::fs::create_dir_all(dir)
                .map_err(|error| format!("创建数据目录 {} 失败：{error}", dir.display()))?;
        }
        Ok(())
    }
}

/// 进程内的 Bearer 凭据（随机生成，只在内存里）。
struct Tokens {
    infer: String,
    boxes: String,
    khala_read: String,
    khala_write: String,
}

impl Tokens {
    fn random() -> Result<Self, String> {
        Ok(Self {
            infer: random_token()?,
            boxes: random_token()?,
            khala_read: random_token()?,
            khala_write: random_token()?,
        })
    }
}

fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| format!("生成随机凭据失败：{error}"))?;
    Ok(hex::encode(bytes))
}

/// `api_key` 非空时写进 0600 的 `provider.key`；为空则保留已有文件。
fn write_provider_key(layout: &Layout, api_key: Option<&str>) -> Result<(), String> {
    let Some(key) = api_key.map(str::trim).filter(|key| !key.is_empty()) else {
        return Ok(());
    };
    std::fs::write(&layout.provider_key, format!("{key}\n")).map_err(|error| {
        format!(
            "写入密钥文件 {} 失败：{error}",
            layout.provider_key.display()
        )
    })?;
    restrict(&layout.provider_key);
    Ok(())
}

/// 尽量收紧到仅属主可读；Windows 没有 POSIX 权限位，按系统默认 ACL 创建。
fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// infer 配置：模型、数据库、本机套接字、回环端口与内存 token。
fn infer_config(
    settings: &Settings,
    layout: &Layout,
    port: u16,
    tokens: &Tokens,
    boxes_mcp: core::McpConfig,
) -> Result<infer::config::Config, String> {
    let model = settings.provider.model.trim();
    if model.is_empty() {
        return Err("请先在设置里填模型名".to_string());
    }
    let mut config = infer::config::Config {
        provider: Provider {
            model: model.to_string(),
            base_url: {
                let raw = settings.provider.base_url.trim();
                (!raw.is_empty()).then(|| raw.to_string())
            },
            ..Provider::default()
        },
        providers: Default::default(),
        socket: layout.infer_socket.display().to_string(),
        db: layout.root.join("infer.db").display().to_string(),
        cards_db: layout.root.join("cards.db").display().to_string(),
        tasks_db: layout.root.join("tasks.db").display().to_string(),
        agents: vec![infer::config::InferAgent {
            id: "iris".to_string(),
            name: "Iris".to_string(),
            description: "Iris 默认桌面智能体".to_string(),
            version: "1.0".to_string(),
            model: String::new(),
            system_prompt: String::new(),
            temperature: None,
            allow_self: false,
            default: true,
            mcp: Vec::new(),
        }],
        default_mcp: Vec::new(),
        http: infer::config::HttpConfig {
            listen: format!("127.0.0.1:{port}"),
            public_url: format!("http://127.0.0.1:{port}"),
            ..infer::config::HttpConfig::default()
        },
    };
    if layout.provider_key.is_file() {
        config.provider.api_key_file = Some(layout.provider_key.display().to_string());
    }
    Ok(config.into_embedded(infer::EmbeddedConfig {
        token: tokens.infer.clone(),
        boxes_mcp: Some(boxes_mcp),
    }))
}

/// boxes 配置：容器引擎、工作目录、镜像拉取开关。
fn boxes_config(settings: &Settings, layout: &Layout) -> Result<boxes::config::Config, String> {
    let engine: &ContainerEngine = &settings.engine;
    let mut config = boxes::config::Config {
        workspace_root: layout.workspaces.display().to_string(),
        // 桌面端没有预置镜像归档，缺镜像时按需拉取。
        allow_image_pull: true,
        ..boxes::config::Config::default()
    };
    if engine.looks_like_address() {
        config.engine_endpoint = engine.value.trim().to_string();
    } else if let Some(command) = engine.command() {
        config.engine_cli = command.to_string();
    } else {
        // 留空：自动探测。先试 docker，再试 podman（`engine` 保持 auto）。
        config.engine_cli = pick_available_engine()?;
    }
    Ok(config)
}

/// 留空时挑一个本机有的引擎命令：优先 docker，其次 podman。
fn pick_available_engine() -> Result<String, String> {
    for candidate in ["docker", "podman"] {
        if std::process::Command::new(candidate)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
        {
            return Ok(candidate.to_string());
        }
    }
    // 都没找到也给出一个名字：boxes 会报清楚「连不上容器引擎 docker」，
    // 提示用户在设置里填引擎命令或引擎地址。
    Ok("docker".to_string())
}

/// khala 配置：数据库、节点作用域套接字目录、A2A 指向 infer 的本机套接字。
fn khala_config(layout: &Layout) -> Result<khala::config::KhalaConfig, String> {
    let mut config = khala::config::KhalaConfig {
        socket: layout.root.join("khala.sock").display().to_string(),
        db_dir: layout.khala.display().to_string(),
        node_socket_dir: layout.khala_nodes.display().to_string(),
        ..khala::config::KhalaConfig::default()
    };
    config.a2a.socket = layout.infer_socket.display().to_string();
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 随机凭据长度固定且互不相同() {
        let tokens = Tokens::random().unwrap();
        let list = [
            &tokens.infer,
            &tokens.boxes,
            &tokens.khala_read,
            &tokens.khala_write,
        ];
        for token in list {
            assert_eq!(token.len(), 64);
            assert!(token.chars().all(|ch| ch.is_ascii_hexdigit()));
        }
        let unique: std::collections::HashSet<_> = list.iter().collect();
        assert_eq!(unique.len(), 4);
    }

    #[test]
    fn 数据目录准备会创建所有子目录() {
        let dir = std::env::temp_dir().join(format!("iris-app-layout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = Layout::new(&dir);
        layout.prepare().unwrap();
        for path in [
            &layout.root,
            &layout.workspaces,
            &layout.khala,
            &layout.khala_nodes,
        ] {
            assert!(path.is_dir(), "应创建 {}", path.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 写密钥只在给了非空密钥时覆盖() {
        let dir = std::env::temp_dir().join(format!("iris-app-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = Layout::new(&dir);
        layout.prepare().unwrap();
        write_provider_key(&layout, Some("sk-one")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&layout.provider_key)
                .unwrap()
                .trim(),
            "sk-one"
        );
        // 空字符串或 None：保留已有密钥。
        write_provider_key(&layout, None).unwrap();
        write_provider_key(&layout, Some("  ")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&layout.provider_key)
                .unwrap()
                .trim(),
            "sk-one"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 容器引擎按设置分到命令行或地址() {
        let dir = std::env::temp_dir().join(format!("iris-app-engine-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = Layout::new(&dir);
        layout.prepare().unwrap();

        let mut settings = Settings::default();
        settings.engine = ContainerEngine {
            value: "wsl -d iris-app -u iris podman".to_string(),
        };
        let config = boxes_config(&settings, &layout).unwrap();
        assert_eq!(config.engine_cli, "wsl -d iris-app -u iris podman");
        assert_eq!(config.engine_endpoint, "");

        settings.engine = ContainerEngine {
            value: "unix:///var/run/docker.sock".to_string(),
        };
        let config = boxes_config(&settings, &layout).unwrap();
        assert_eq!(config.engine_endpoint, "unix:///var/run/docker.sock");
        assert_eq!(config.engine_cli, "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 没有模型名时启动前就报错() {
        let dir = std::env::temp_dir().join(format!("iris-app-model-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = Layout::new(&dir);
        layout.prepare().unwrap();
        let tokens = Tokens::random().unwrap();
        let settings = Settings::default();
        let error = infer_config(
            &settings,
            &layout,
            4720,
            &tokens,
            core::McpConfig::default(),
        )
        .unwrap_err();
        assert!(error.contains("模型名"), "实际：{error}");

        let mut with_model = settings;
        with_model.provider.model = "deepseek-chat".to_string();
        let config = infer_config(
            &with_model,
            &layout,
            4720,
            &tokens,
            core::McpConfig::default(),
        )
        .unwrap();
        assert_eq!(config.provider.model, "deepseek-chat");
        assert_eq!(config.http.token, tokens.infer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn khala_的_a2a_与节点套接字指向本机数据目录() {
        let dir = std::env::temp_dir().join(format!("iris-app-khala-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = Layout::new(&dir);
        layout.prepare().unwrap();
        let config = khala_config(&layout).unwrap();
        assert_eq!(
            config.a2a.socket_path(),
            layout.infer_socket.as_path().to_path_buf()
        );
        assert_eq!(config.db_dir(), layout.khala.clone());
        assert_eq!(config.node_socket_dir(), layout.khala_nodes.clone());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
