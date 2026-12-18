//! 本机原生后端：infer / boxes / khala 都是本机原生进程，由应用自己拉起并连接。
//!
//! 三个服务与 irisOS 上跑的是同一套二进制，配置也只用同一套 `IRIS_*` 环境变量；
//! 差别在于桌面端把它们当普通子进程起在本机上（不在 WSL 里跑），并通过**回环
//! TCP + Bearer 凭据**连接。引擎接线的差别全部落在 boxes 的 `IRIS_BOXES__ENGINE_*`
//! 上（套接字或命令行，例如 `wsl -d iris-app -u iris podman`）。
//!
//! 状态目录（`<数据目录>/backend/`）：
//! - `logs/<服务>.log`：子进程 stdout/stderr（只追加）；
//! - `run/<服务>.pid`：进程 pid，下次启动时按它停掉残留进程；
//! - `*.token` 与 `provider.key`：只属主可读的凭据文件（`Debug` 不打印内容）；
//! - `state.json`：当前端口与配置指纹，指纹没变且端口都在就能直接复用，不重启。
//! - `workspaces/`、`khala/`、`khala-nodes/` 与三个内部套接字：服务自己的数据。

use std::io::Read as _;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::connection::{Connection, Endpoint};
use crate::settings::{BoxesEngine, Settings};

/// 后端三个服务的名字（也就是二进制文件名）。
const SERVICES: [&str; 3] = ["infer", "boxes", "khala"];
/// 等接口就绪的上限。
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// 停后端时等端口释放的上限。
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// 本机原生后端控制器。
#[derive(Clone, Debug)]
pub struct NativeBackend {
    data_dir: PathBuf,
}

impl NativeBackend {
    /// 用应用数据目录构造（后端状态在它下面的 `backend/`）。
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    /// 完整启动流程：写凭据 → 写环境 → 拉起三个服务（配置没变且已在跑则复用）
    /// → 等端口就绪 → 返回连接信息。
    ///
    /// `api_key` 为 `None` 时保留状态目录里已有的密钥文件。
    pub fn ensure_ready(
        &self,
        settings: &Settings,
        api_key: Option<&str>,
    ) -> Result<Connection, String> {
        validate_settings(settings)?;
        let layout = Layout::new(&self.data_dir);
        layout.prepare()?;
        if let Some(key) = api_key.map(str::trim).filter(|key| !key.is_empty()) {
            write_secret(&layout.provider_key, key)?;
        }
        let tokens = Tokens::ensure(&layout)?;
        let fingerprint = fingerprint(settings, &layout)?;
        // 配置没变、三个服务都还在：直接复用，不重启（重启会断掉正在跑的推理）。
        if let Some(state) = read_state(&layout)
            && state.fingerprint == fingerprint
            && ports_ready(&state.ports)
        {
            return Ok(connection_for(&state.ports, &tokens, settings));
        }
        self.stop()?;
        let binaries = Binaries::resolve()?;
        let ports = Ports::allocate()?;
        start_all(&layout, &binaries, settings, &ports)?;
        wait_ready(&layout, &ports)?;
        write_state(&layout, &PersistedState { fingerprint, ports })?;
        Ok(connection_for(&ports, &tokens, settings))
    }

    /// 停掉 pid 文件里记录的后端进程，并等端口释放。
    pub fn stop(&self) -> Result<(), String> {
        let layout = Layout::new(&self.data_dir);
        let mut errors = Vec::new();
        for service in SERVICES {
            let pid_file = layout.run.join(format!("{service}.pid"));
            if let Some(pid) = read_pid(&pid_file)
                && let Err(error) = kill_pid(pid)
            {
                errors.push(format!("停止 {service}（pid {pid}）失败：{error}"));
            }
            let _ = std::fs::remove_file(&pid_file);
        }
        if let Some(state) = read_state(&layout) {
            let deadline = Instant::now() + STOP_TIMEOUT;
            while ports_ready(&state.ports) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let _ = std::fs::remove_file(&layout.state);
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("；"))
        }
    }

    /// 后端状态目录（测试与关于页用）。
    pub fn root(&self) -> PathBuf {
        Layout::new(&self.data_dir).root
    }
}

/// 后端状态目录里的各路径。
struct Layout {
    root: PathBuf,
    logs: PathBuf,
    run: PathBuf,
    workspaces: PathBuf,
    khala: PathBuf,
    khala_nodes: PathBuf,
    infer_socket: PathBuf,
    boxes_socket: PathBuf,
    khala_socket: PathBuf,
    provider_key: PathBuf,
    infer_token: PathBuf,
    boxes_token: PathBuf,
    khala_read_token: PathBuf,
    khala_write_token: PathBuf,
    state: PathBuf,
}

impl Layout {
    fn new(data_dir: &Path) -> Self {
        let root = data_dir.join("backend");
        let root = root.clone();
        let inner = |name: &str| root.join(name);
        Self {
            logs: inner("logs"),
            run: inner("run"),
            workspaces: inner("workspaces"),
            khala: inner("khala"),
            khala_nodes: inner("khala-nodes"),
            infer_socket: inner("infer.sock"),
            boxes_socket: inner("boxes.sock"),
            khala_socket: inner("khala.sock"),
            provider_key: inner("provider.key"),
            infer_token: inner("infer.token"),
            boxes_token: inner("boxes.token"),
            khala_read_token: inner("khala-read.token"),
            khala_write_token: inner("khala-write.token"),
            state: inner("state.json"),
            root,
        }
    }

    fn prepare(&self) -> Result<(), String> {
        for dir in [
            &self.root,
            &self.logs,
            &self.run,
            &self.workspaces,
            &self.khala,
            &self.khala_nodes,
        ] {
            std::fs::create_dir_all(dir)
                .map_err(|error| format!("创建后端目录 {} 失败：{error}", dir.display()))?;
        }
        Ok(())
    }
}

/// 三个服务的回环端口。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Ports {
    infer: u16,
    boxes: u16,
    khala_read: u16,
    khala_write: u16,
}

impl Ports {
    fn allocate() -> Result<Self, String> {
        // 四个监听器同时持有再一起释放：先释放再申请时，系统会把刚空出来的
        // 端口再发给下一个，四个服务就会撞端口。
        let mut listeners = Vec::with_capacity(4);
        for _ in 0..4 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")
                .map_err(|error| format!("申请本机可用端口失败：{error}"))?;
            listeners.push(listener);
        }
        let mut ports = Vec::with_capacity(4);
        for listener in &listeners {
            ports.push(
                listener
                    .local_addr()
                    .map_err(|error| format!("读取本机可用端口失败：{error}"))?
                    .port(),
            );
        }
        drop(listeners);
        Ok(Self {
            infer: ports[0],
            boxes: ports[1],
            khala_read: ports[2],
            khala_write: ports[3],
        })
    }
}

/// 上一次成功启动的端口与配置指纹。
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedState {
    fingerprint: String,
    ports: Ports,
}

/// 四个入口的 Bearer 凭据。
struct Tokens {
    infer: String,
    boxes: String,
    khala_read: String,
    khala_write: String,
}

impl Tokens {
    fn ensure(layout: &Layout) -> Result<Self, String> {
        Ok(Self {
            infer: ensure_token(&layout.infer_token)?,
            boxes: ensure_token(&layout.boxes_token)?,
            khala_read: ensure_token(&layout.khala_read_token)?,
            khala_write: ensure_token(&layout.khala_write_token)?,
        })
    }
}

/// 三个原生后端的二进制位置。
struct Binaries {
    infer: PathBuf,
    boxes: PathBuf,
    khala: PathBuf,
}

impl Binaries {
    fn resolve() -> Result<Self, String> {
        Ok(Self {
            infer: resolve_binary("infer")?,
            boxes: resolve_binary("boxes")?,
            khala: resolve_binary("khala")?,
        })
    }
}

/// 按顺序查找后端二进制：`IRIS_APP_BIN_DIR` → 与可执行文件同目录 → `PATH`。
fn resolve_binary(name: &str) -> Result<PathBuf, String> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let mut searched = Vec::new();
    if let Some(dir) = std::env::var_os("IRIS_APP_BIN_DIR").filter(|dir| !dir.is_empty()) {
        let candidate = PathBuf::from(&dir).join(&file);
        if candidate.is_file() {
            return Ok(candidate);
        }
        searched.push(candidate.display().to_string());
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join(&file);
        if candidate.is_file() {
            return Ok(candidate);
        }
        searched.push(candidate.display().to_string());
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(&file);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(format!(
        "找不到原生后端程序 {file}：把 infer / boxes / khala 与 iris-app 放在同一目录、放到 PATH 里，或用 IRIS_APP_BIN_DIR 指定目录（已查找：{}）",
        if searched.is_empty() {
            "PATH".to_string()
        } else {
            searched.join("、")
        }
    ))
}

/// 校验设置：租户与 boxes 引擎接线在启动前就要合法，报错要告诉用户填什么。
fn validate_settings(settings: &Settings) -> Result<(), String> {
    validate_tenant(settings.tenant.trim())?;
    match &settings.boxes {
        BoxesEngine::Socket { endpoint } => {
            let endpoint = endpoint.trim();
            if endpoint.is_empty() {
                return Err(
                    "boxes 引擎套接字不能为空（例如 unix:///var/run/docker.sock 或 npipe:////./pipe/docker_engine）"
                        .to_string(),
                );
            }
            if endpoint
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            {
                return Err("boxes 引擎套接字不能包含空白或控制字符".to_string());
            }
            if !(endpoint.starts_with("unix://")
                || endpoint.starts_with("npipe://")
                || endpoint.starts_with("ssh://")
                || endpoint.starts_with('/'))
            {
                return Err(
                    "boxes 引擎套接字必须是 unix://...、npipe://...、ssh://... 开头，或绝对路径"
                        .to_string(),
                );
            }
        }
        BoxesEngine::Cli { command } => {
            let command = command.trim();
            if command.is_empty() {
                return Err(
                    "boxes 引擎命令行不能为空（例如 podman、docker、wsl -d iris-app -u iris podman）"
                        .to_string(),
                );
            }
            if command.chars().any(|c| c.is_control()) {
                return Err("boxes 引擎命令行不能包含控制字符".to_string());
            }
        }
    }
    Ok(())
}

/// 租户 id：首字符 ASCII 字母或数字，其余只允许字母、数字、下划线、连字符
/// （与 boxes 的租户规则一致）。
fn validate_tenant(tenant: &str) -> Result<(), String> {
    let mut chars = tenant.chars();
    let Some(first) = chars.next() else {
        return Err("沙盒租户 id 不能为空（默认 iris）".to_string());
    };
    if !first.is_ascii_alphanumeric() {
        return Err(format!(
            "沙盒租户 id `{tenant}` 不合法：必须以字母或数字开头"
        ));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(format!(
            "沙盒租户 id `{tenant}` 不合法：只允许字母、数字、下划线和连字符"
        ));
    }
    Ok(())
}

/// 配置指纹：模型、boxes 引擎接线、租户与当前密钥文件内容。
fn fingerprint(settings: &Settings, layout: &Layout) -> Result<String, String> {
    let key_digest = match std::fs::read(&layout.provider_key) {
        Ok(bytes) => hex::encode(Sha256::digest(&bytes)),
        Err(_) => String::new(),
    };
    let engine = match &settings.boxes {
        BoxesEngine::Socket { endpoint } => format!("socket:{}", endpoint.trim()),
        BoxesEngine::Cli { command } => format!("cli:{}", command.trim()),
    };
    let material = format!(
        "{}|{}|{}|{}|{}",
        settings.provider.model.trim(),
        settings.provider.base_url.trim(),
        engine,
        settings.tenant.trim(),
        key_digest
    );
    Ok(hex::encode(Sha256::digest(material)))
}

/// 一个待启动的服务：名字、二进制与环境变量。
struct ServiceStart<'a> {
    name: &'a str,
    binary: &'a Path,
    envs: Vec<(String, String)>,
}

/// 拉起三个服务（infer → boxes → khala）。
fn start_all(
    layout: &Layout,
    binaries: &Binaries,
    settings: &Settings,
    ports: &Ports,
) -> Result<(), String> {
    let plan = [
        ServiceStart {
            name: "infer",
            binary: &binaries.infer,
            envs: infer_env(layout, settings, ports),
        },
        ServiceStart {
            name: "boxes",
            binary: &binaries.boxes,
            envs: boxes_env(layout, settings, ports),
        },
        ServiceStart {
            name: "khala",
            binary: &binaries.khala,
            envs: khala_env(layout, ports),
        },
    ];
    let mut started: Vec<&str> = Vec::new();
    for service in plan {
        if let Err(error) = spawn_service(service.name, service.binary, &service.envs, layout) {
            let mut message = error;
            if !started.is_empty() {
                message.push_str(&format!(
                    "（已启动的 {} 会在下次连接或「停止本机后端」时清理）",
                    started.join("、")
                ));
            }
            return Err(message);
        }
        started.push(service.name);
    }
    Ok(())
}

/// 起一个服务子进程，日志追写到 `logs/<服务>.log`，pid 写进 `run/<服务>.pid`。
fn spawn_service(
    name: &str,
    binary: &Path,
    envs: &[(String, String)],
    layout: &Layout,
) -> Result<u32, String> {
    let log_path = layout.logs.join(format!("{name}.log"));
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| format!("打开日志 {} 失败：{error}", log_path.display()))?;
    let log_err = log
        .try_clone()
        .map_err(|error| format!("复制 {name} 日志句柄失败：{error}"))?;
    let mut command = Command::new(binary);
    command
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    command.envs(
        envs.iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    );
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW：不要在桌面应用后面闪黑窗。
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("启动 {name}（{}）失败：{error}", binary.display()))?;
    let pid = child.id();
    // 后台线程回收子进程，避免僵尸；应用退出后进程仍在，下次连接按 pid 文件接管或停掉。
    let _ = std::thread::Builder::new()
        .name(format!("iris-{name}"))
        .spawn(move || {
            let _ = child.wait();
        });
    write_pid(&layout.run.join(format!("{name}.pid")), pid)?;
    Ok(pid)
}

/// 等四个入口都能连上；有服务提前退出就报错并把日志尾巴带上。
fn wait_ready(layout: &Layout, ports: &Ports) -> Result<(), String> {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if ports_ready(ports) {
            return Ok(());
        }
        for service in SERVICES {
            if let Some(pid) = read_pid(&layout.run.join(format!("{service}.pid")))
                && !pid_alive(pid)
            {
                return Err(format!(
                    "后端服务 {service} 启动后立即退出。{}",
                    log_tail(&layout.logs.join(format!("{service}.log")), 800)
                ));
            }
        }
        if Instant::now() >= deadline {
            let tails = SERVICES
                .iter()
                .map(|service| log_tail(&layout.logs.join(format!("{service}.log")), 400))
                .collect::<Vec<_>>()
                .join("\n");
            return Err(format!(
                "等待后端就绪超时（{} 秒）。\n{tails}",
                READY_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 四个入口是否都在监听。
fn ports_ready(ports: &Ports) -> bool {
    [
        ports.infer,
        ports.boxes,
        ports.khala_read,
        ports.khala_write,
    ]
    .iter()
    .all(|&port| port_open(port))
}

fn port_open(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

/// infer 的环境变量（与 `irisos` / 旧 WSL stack 同一套 `IRIS_INFER__*`）。
fn infer_env(layout: &Layout, settings: &Settings, ports: &Ports) -> Vec<(String, String)> {
    let listen = format!("127.0.0.1:{}", ports.infer);
    let mut envs = vec![
        path_env("IRIS_INFER__SOCKET", &layout.infer_socket),
        path_env("IRIS_INFER__DB", &layout.root.join("infer.db")),
        path_env("IRIS_INFER__CARDS_DB", &layout.root.join("cards.db")),
        path_env("IRIS_INFER__TASKS_DB", &layout.root.join("tasks.db")),
        text_env("IRIS_INFER__HTTP__LISTEN", &listen),
        text_env("IRIS_INFER__HTTP__PUBLIC_URL", &format!("http://{listen}")),
        path_env("IRIS_INFER__HTTP__TOKEN_FILE", &layout.infer_token),
        path_env("IRIS_INFER__HTTP__BOXES__SOCKET", &layout.boxes_socket),
        text_env("IRIS_INFER__HTTP__BOXES__TENANT", settings.tenant.trim()),
        text_env(
            "IRIS_INFER__PROVIDER__MODEL",
            settings.provider.model.trim(),
        ),
        text_env(
            "IRIS_INFER__AGENTS",
            r#"[{"id":"iris","name":"Iris","description":"Iris 默认桌面智能体","version":"1.0","model":"","default":true}]"#,
        ),
    ];
    let base_url = settings.provider.base_url.trim();
    if !base_url.is_empty() {
        envs.push(text_env("IRIS_INFER__PROVIDER__BASE_URL", base_url));
    }
    if layout.provider_key.is_file() {
        envs.push(path_env(
            "IRIS_INFER__PROVIDER__API_KEY_FILE",
            &layout.provider_key,
        ));
    }
    envs
}

/// boxes 的环境变量；引擎接线按设置里的套接字或命令行下发。
fn boxes_env(layout: &Layout, settings: &Settings, ports: &Ports) -> Vec<(String, String)> {
    let mut envs = vec![
        path_env("IRIS_BOXES__SOCKET_PATH", &layout.boxes_socket),
        text_env("IRIS_BOXES__ENGINE", "auto"),
        path_env("IRIS_BOXES__WORKSPACE_ROOT", &layout.workspaces),
        // 桌面端没有预置镜像归档，缺镜像时让 boxes 按需拉取。
        text_env("IRIS_BOXES__ALLOW_IMAGE_PULL", "true"),
        text_env(
            "IRIS_BOXES__HTTP__LISTEN",
            &format!("127.0.0.1:{}", ports.boxes),
        ),
        text_env("IRIS_BOXES__HTTP__TENANT", settings.tenant.trim()),
        text_env("IRIS_BOXES__HTTP__ALLOW_ALL_TENANTS", "true"),
        path_env("IRIS_BOXES__HTTP__TOKEN_FILE", &layout.boxes_token),
    ];
    match &settings.boxes {
        BoxesEngine::Socket { endpoint } => {
            envs.push(text_env("IRIS_BOXES__ENGINE_ENDPOINT", endpoint.trim()));
        }
        BoxesEngine::Cli { command } => {
            envs.push(text_env("IRIS_BOXES__ENGINE_CLI", command.trim()));
        }
    }
    envs
}

/// khala 的环境变量。
fn khala_env(layout: &Layout, ports: &Ports) -> Vec<(String, String)> {
    vec![
        path_env("IRIS_KHALA__SOCKET", &layout.khala_socket),
        path_env("IRIS_KHALA__DB_DIR", &layout.khala),
        path_env("IRIS_KHALA__NODE_SOCKET_DIR", &layout.khala_nodes),
        path_env("IRIS_KHALA__A2A__SOCKET", &layout.infer_socket),
        text_env(
            "IRIS_KHALA__HTTP__LISTEN",
            &format!("127.0.0.1:{}", ports.khala_read),
        ),
        text_env(
            "IRIS_KHALA__HTTP__WRITE_LISTEN",
            &format!("127.0.0.1:{}", ports.khala_write),
        ),
        path_env(
            "IRIS_KHALA__HTTP__READ_TOKEN_FILE",
            &layout.khala_read_token,
        ),
        path_env("IRIS_KHALA__WRITE_TOKEN_FILE", &layout.khala_write_token),
    ]
}

fn text_env(key: &str, value: &str) -> (String, String) {
    (key.to_string(), value.to_string())
}

fn path_env(key: &str, path: &Path) -> (String, String) {
    (key.to_string(), path.display().to_string())
}

/// 按端口与凭据拼出连接信息。
fn connection_for(ports: &Ports, tokens: &Tokens, settings: &Settings) -> Connection {
    let tenant = settings.tenant.trim();
    let tenant = if tenant.is_empty() { "iris" } else { tenant };
    let endpoint = |url: String, token: &str| Endpoint {
        url,
        token: Some(token.to_string()),
    };
    Connection {
        infer_url: format!("http://127.0.0.1:{}", ports.infer),
        infer_token: Some(tokens.infer.clone()),
        khala_read: Some(endpoint(
            format!("http://127.0.0.1:{}/mcp", ports.khala_read),
            &tokens.khala_read,
        )),
        khala_write: Some(endpoint(
            format!("http://127.0.0.1:{}/mcp", ports.khala_write),
            &tokens.khala_write,
        )),
        boxes: Some(endpoint(
            format!("http://127.0.0.1:{}/tenants/{tenant}/mcp", ports.boxes),
            &tokens.boxes,
        )),
        boxes_tenant: tenant.to_string(),
    }
}

fn read_state(layout: &Layout) -> Option<PersistedState> {
    let text = std::fs::read_to_string(&layout.state).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_state(layout: &Layout, state: &PersistedState) -> Result<(), String> {
    let text = serde_json::to_string_pretty(state)
        .map_err(|error| format!("序列化后端状态失败：{error}"))?;
    std::fs::write(&layout.state, text)
        .map_err(|error| format!("写入后端状态 {} 失败：{error}", layout.state.display()))
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn write_pid(path: &Path, pid: u32) -> Result<(), String> {
    std::fs::write(path, format!("{pid}\n"))
        .map_err(|error| format!("写入 pid 文件 {} 失败：{error}", path.display()))
}

/// 读已有凭据，没有（或为空）就生成一个并落盘。
fn ensure_token(path: &Path) -> Result<String, String> {
    if let Ok(text) = std::fs::read_to_string(path) {
        let token = text.trim();
        if !token.is_empty() {
            restrict(path);
            return Ok(token.to_string());
        }
    }
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| format!("生成随机凭据失败：{error}"))?;
    let token = hex::encode(bytes);
    write_secret(path, &token)?;
    Ok(token)
}

/// 写密钥文件并收紧权限。
fn write_secret(path: &Path, text: &str) -> Result<(), String> {
    std::fs::write(path, format!("{}\n", text.trim()))
        .map_err(|error| format!("写入 {} 失败：{error}", path.display()))?;
    restrict(path);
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

/// 给用户看的日志尾巴（取最后 `max` 个字符）。
fn log_tail(path: &Path, max: usize) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return format!("（没有日志 {}）", path.display());
    };
    // 只读尾部一段：日志可能很大，不需要整份进内存。
    let mut text = String::new();
    let _ = file.read_to_string(&mut text);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return format!("（日志 {} 是空的）", path.display());
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let start = chars.len().saturating_sub(max);
    chars[start..].iter().collect()
}

/// 发 SIGTERM 停进程（Windows 用 `taskkill`）。
#[cfg(unix)]
fn kill_pid(pid: u32) -> Result<(), String> {
    use rustix::process::{Pid, Signal, kill_process};
    let Ok(raw) = i32::try_from(pid) else {
        return Err(format!("非法 pid：{pid}"));
    };
    let Some(pid) = Pid::from_raw(raw) else {
        return Err(format!("非法 pid：{pid}"));
    };
    match kill_process(pid, Signal::TERM) {
        Ok(()) => Ok(()),
        // 进程已经退出：停进程的目标已经达成。
        Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(errno) => Err(format!("发信号失败：{errno}")),
    }
}

#[cfg(windows)]
fn kill_pid(pid: u32) -> Result<(), String> {
    use std::os::windows::process::CommandExt as _;
    let mut command = Command::new("taskkill");
    command
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000);
    command
        .status()
        .map(|_| ())
        .map_err(|error| format!("运行 taskkill 失败：{error}"))
}

/// 进程是否还活着。
#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    use rustix::process::{Pid, test_kill_process};
    i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .map(|pid| test_kill_process(pid).is_ok())
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    // Windows 上没有免依赖的存活探测，交给就绪超时兜底。
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ProviderConfig;

    fn settings() -> Settings {
        Settings::default()
    }

    #[test]
    fn 租户_id_按_boxes_规则校验() {
        for good in ["iris", "team_1", "a-b", "9x"] {
            assert!(validate_tenant(good).is_ok(), "应接受 {good}");
        }
        for bad in ["", "-iris", ".hidden", "a b", "a/b", "租户"] {
            assert!(validate_tenant(bad).is_err(), "应拒绝 {bad}");
        }
    }

    #[test]
    fn 引擎接线不合法时启动前就报错() {
        let mut bad = settings();
        bad.boxes = BoxesEngine::Cli {
            command: " ".to_string(),
        };
        assert!(validate_settings(&bad).is_err());

        bad.boxes = BoxesEngine::Socket {
            endpoint: String::new(),
        };
        assert!(validate_settings(&bad).is_err());

        bad.boxes = BoxesEngine::Socket {
            endpoint: "tcp://127.0.0.1:2375".to_string(),
        };
        assert!(validate_settings(&bad).is_err(), "明文 tcp 套接字应拒绝");

        bad.boxes = BoxesEngine::Cli {
            command: "wsl -d iris-app -u iris podman".to_string(),
        };
        assert!(validate_settings(&bad).is_ok());

        bad.boxes = BoxesEngine::Socket {
            endpoint: "npipe:////./pipe/docker_engine".to_string(),
        };
        assert!(validate_settings(&bad).is_ok());
    }

    #[test]
    fn 环境变量按引擎接线选套接字或命令行() {
        let dir = std::env::temp_dir().join(format!("iris-app-backend-env-{}", std::process::id()));
        let layout = Layout::new(&dir);
        let ports = Ports {
            infer: 4720,
            boxes: 4723,
            khala_read: 4721,
            khala_write: 4722,
        };
        let mut value = settings();
        value.tenant = "team".to_string();
        value.boxes = BoxesEngine::Cli {
            command: "wsl -d iris-app -u iris podman".to_string(),
        };
        let envs = boxes_env(&layout, &value, &ports);
        let get = |key: &str| {
            envs.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            get("IRIS_BOXES__ENGINE_CLI").as_deref(),
            Some("wsl -d iris-app -u iris podman")
        );
        assert_eq!(get("IRIS_BOXES__ENGINE_ENDPOINT"), None);
        assert_eq!(get("IRIS_BOXES__HTTP__TENANT").as_deref(), Some("team"));
        assert_eq!(
            get("IRIS_BOXES__HTTP__LISTEN").as_deref(),
            Some("127.0.0.1:4723")
        );
        assert_eq!(
            get("IRIS_BOXES__HTTP__ALLOW_ALL_TENANTS").as_deref(),
            Some("true")
        );

        value.boxes = BoxesEngine::Socket {
            endpoint: "unix:///var/run/docker.sock".to_string(),
        };
        let envs = boxes_env(&layout, &value, &ports);
        let get = |key: &str| {
            envs.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            get("IRIS_BOXES__ENGINE_ENDPOINT").as_deref(),
            Some("unix:///var/run/docker.sock")
        );
        assert_eq!(get("IRIS_BOXES__ENGINE_CLI"), None);
    }

    #[test]
    fn 连接信息指向回环端口并带上凭据() {
        let ports = Ports {
            infer: 4720,
            boxes: 4723,
            khala_read: 4721,
            khala_write: 4722,
        };
        let tokens = Tokens {
            infer: "i".to_string(),
            boxes: "b".to_string(),
            khala_read: "r".to_string(),
            khala_write: "w".to_string(),
        };
        let connection = connection_for(&ports, &tokens, &settings());
        assert_eq!(connection.infer_url, "http://127.0.0.1:4720");
        assert_eq!(connection.infer_token.as_deref(), Some("i"));
        assert_eq!(
            connection.khala_read.as_ref().unwrap().url,
            "http://127.0.0.1:4721/mcp"
        );
        assert_eq!(
            connection.khala_write.as_ref().unwrap().token.as_deref(),
            Some("w")
        );
        assert_eq!(
            connection.boxes.as_ref().unwrap().url,
            "http://127.0.0.1:4723/tenants/iris/mcp"
        );
        assert_eq!(connection.boxes_tenant, "iris");
        assert_eq!(
            connection.boxes_base().as_deref(),
            Some("http://127.0.0.1:4723")
        );
        let debug = format!("{connection:?}");
        assert!(!debug.contains("\"i\""), "Debug 不应带出凭据：{debug}");
    }

    #[test]
    fn 配置指纹随引擎接线租户与密钥变化() {
        let dir = std::env::temp_dir().join(format!("iris-app-fp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = Layout::new(&dir);
        layout.prepare().unwrap();
        let base = fingerprint(&settings(), &layout).unwrap();
        assert_eq!(base, fingerprint(&settings(), &layout).unwrap());

        let mut changed = settings();
        changed.tenant = "team".to_string();
        assert_ne!(base, fingerprint(&changed, &layout).unwrap());

        let mut changed = settings();
        changed.boxes = BoxesEngine::Socket {
            endpoint: "unix:///var/run/docker.sock".to_string(),
        };
        assert_ne!(base, fingerprint(&changed, &layout).unwrap());

        // 换了密钥就要重启（infer 在启动时读密钥文件）。
        write_secret(&layout.provider_key, "sk-one").unwrap();
        let with_key = fingerprint(&settings(), &layout).unwrap();
        assert_ne!(base, with_key);
        write_secret(&layout.provider_key, "sk-two").unwrap();
        assert_ne!(with_key, fingerprint(&settings(), &layout).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 二进制按_bin_dir_查找并给出清楚报错() {
        let dir = std::env::temp_dir().join(format!("iris-app-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("boxes{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&file, b"").unwrap();
        // SAFETY: 测试进程内只在这里改 IRIS_APP_BIN_DIR，其它测试不读它。
        unsafe {
            std::env::set_var("IRIS_APP_BIN_DIR", &dir);
        }
        assert_eq!(resolve_binary("boxes").unwrap(), file);
        // SAFETY: 同上，清理环境变量。
        unsafe {
            std::env::remove_var("IRIS_APP_BIN_DIR");
        }
        let missing = resolve_binary("iris-app-不存在的二进制").unwrap_err();
        assert!(missing.contains("IRIS_APP_BIN_DIR"), "实际：{missing}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 写_凭据_文件不可被同组读取() {
        let dir = std::env::temp_dir().join(format!("iris-app-secret-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("infer.token");
        let token = ensure_token(&path).unwrap();
        assert_eq!(token.len(), 64);
        assert_eq!(ensure_token(&path).unwrap(), token, "已有凭据应复用");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "凭据文件应为 0600");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 关联_默认设置满足启动前校验() {
        let mut value = settings();
        value.provider = ProviderConfig {
            model: "gpt-4o-mini".to_string(),
            base_url: String::new(),
        };
        assert!(validate_settings(&value).is_ok());
    }

    #[test]
    fn 端口都是互不相同的空闲端口() {
        let ports = Ports::allocate().unwrap();
        let list = [
            ports.infer,
            ports.boxes,
            ports.khala_read,
            ports.khala_write,
        ];
        for (index, port) in list.iter().enumerate() {
            assert_ne!(*port, 0);
            for other in &list[index + 1..] {
                assert_ne!(port, other, "端口不应重复：{list:?}");
            }
            assert!(!port_open(*port), "刚申请的端口不应已被监听：{port}");
        }
    }

    #[test]
    fn 状态文件往返() {
        let dir = std::env::temp_dir().join(format!("iris-app-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = Layout::new(&dir);
        layout.prepare().unwrap();
        assert!(read_state(&layout).is_none());
        let state = PersistedState {
            fingerprint: "abc".to_string(),
            ports: Ports {
                infer: 1,
                boxes: 2,
                khala_read: 3,
                khala_write: 4,
            },
        };
        write_state(&layout, &state).unwrap();
        let loaded = read_state(&layout).unwrap();
        assert_eq!(loaded.fingerprint, "abc");
        assert_eq!(loaded.ports, state.ports);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn 停止按_pid_文件清理进程并删状态() {
        let dir = std::env::temp_dir().join(format!("iris-app-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = Layout::new(&dir);
        layout.prepare().unwrap();
        // 用 sh 在后台起一个 sleep 并立即退出：sleep 被 init 接管，和「上一次应用运行
        // 留下的残留进程」一样，不是本进程的子进程（不会因没 wait 而变僵尸）。
        let output = Command::new("sh")
            .args(["-c", "sleep 30 >/dev/null 2>&1 & echo $!"])
            .output()
            .expect("后台起 sleep");
        let pid: u32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .expect("读出 sleep 的 pid");
        write_pid(&layout.run.join("infer.pid"), pid).unwrap();
        assert!(pid_alive(pid));
        write_state(
            &layout,
            &PersistedState {
                fingerprint: "x".to_string(),
                ports: Ports {
                    infer: 1,
                    boxes: 2,
                    khala_read: 3,
                    khala_write: 4,
                },
            },
        )
        .unwrap();
        let backend = NativeBackend::new(dir.clone());
        backend.stop().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while pid_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!pid_alive(pid), "stop 后进程应已退出");
        assert!(!layout.run.join("infer.pid").exists());
        assert!(!layout.state.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn 服务提前退出时报错带日志尾巴() {
        let dir = std::env::temp_dir().join(format!("iris-app-exit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = Layout::new(&dir);
        layout.prepare().unwrap();
        std::fs::write(layout.logs.join("infer.log"), "启动失败：模型未配置\n").unwrap();
        // 一个已经退出的 pid：wait_ready 应立刻发现并报错，不用等满超时。
        let mut exited = Command::new("true").spawn().expect("启动 true");
        let pid = exited.id();
        let _ = exited.wait();
        write_pid(&layout.run.join("infer.pid"), pid).unwrap();
        let ports = Ports {
            infer: 1,
            boxes: 2,
            khala_read: 3,
            khala_write: 4,
        };
        let error = wait_ready(&layout, &ports).unwrap_err();
        assert!(error.contains("立即退出"), "实际：{error}");
        assert!(error.contains("模型未配置"), "应带日志尾巴：{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
