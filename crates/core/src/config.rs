//! 配置：只走环境变量。
//!
//! 每个 crate 是独立进程，各自定义配置结构、各自解析自己的 `IRIS_<CRATE>__*`
//! 环境变量（见 `docs/design/config.md`）。本模块不放跨 crate 的「大而全」配置，
//! 只留各 crate 共用的东西：
//! - 模型提供方结构（[`Provider`]）与模型构造（[`resolve_model`] /
//!   [`build_model`]）；
//! - 环境变量解析的辅助（[`from_env`] / [`env_json`]）与 [`expand_home`]；
//! - 凭据解析（[`read_credential_spec`] / [`env_non_empty`] /
//!   [`resolve_credential`]）；
//! - 套接字目录的解析（[`socket_path`]）。
//!
//! 没有配置文件、没有 `--config`、不读内核命令行，也不生成默认配置。没设的
//! 环境变量用结构体里的默认值，不认识的变量忽略；列表与映射这类结构化值用
//! 一个装 JSON 文本的环境变量（[`env_json`]）。
//!
//! 模型密钥不写入配置或日志：[`Provider::api_key`] 支持 `api_key_file`、
//! `IRIS_API_KEY_FILE`、`$CREDENTIALS_DIRECTORY/iris-infer-api-key` 与
//! `api_key_env` 指名的环境变量。

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use figment::Figment;
use figment::providers::Env;
use rig_core::DynModel;
use rig_core::operation::Completion;
use rig_core::providers::openai::OpenAIConfig;
use rig_core::providers::openai::wire::Route;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

/// systemd 凭证目录里的默认密钥文件名。
pub const DEFAULT_CREDENTIAL_NAME: &str = "iris-infer-api-key";

/// 配置解析失败。
#[derive(Debug, Error)]
pub enum ConfigError {
    /// 环境变量读不出来：类型不符等。
    ///
    /// 装成字符串，避免把 figment 的大结构体塞进每个返回值。
    #[error("配置不合法: {0}")]
    Figment(String),

    /// 装结构化值的环境变量不是合法 JSON。
    #[error("环境变量 {name} 不是合法 JSON: {source}")]
    Json {
        /// 环境变量名。
        name: String,
        /// 解析错误。
        #[source]
        source: serde_json::Error,
    },
}

/// 按 crate 的环境变量前缀读配置。
///
/// `prefix` 形如 `IRIS_INFER__`；键名是配置字段路径的大写、层级用 `__` 分隔，
/// 标量与子表交给 figment 解析，没设的键用 `T` 自己的默认值，不认识的变量
/// 忽略。`json_keys` 是装 JSON 文本的键（前缀后的名字，大小写不敏感），不交给
/// figment，由调用方用 [`env_json`] 单独读。
pub fn from_env<T: DeserializeOwned>(prefix: &str, json_keys: &[&str]) -> Result<T, ConfigError> {
    Figment::new()
        .merge(Env::prefixed(prefix).ignore(json_keys).split("__"))
        .extract()
        .map_err(|error| ConfigError::Figment(error.to_string()))
}

/// 读一个装 JSON 文本的环境变量（例如 `IRIS_INFER__AGENTS`）。
///
/// 没设或只有空白时返回 `None`，调用方用默认值；设了但不是合法 JSON 时报错。
pub fn env_json<T: DeserializeOwned>(name: &str) -> Result<Option<T>, ConfigError> {
    let raw = match std::env::var(name) {
        Ok(raw) if !raw.trim().is_empty() => raw,
        _ => return Ok(None),
    };
    serde_json::from_str(raw.trim())
        .map(Some)
        .map_err(|source| ConfigError::Json {
            name: name.to_string(),
            source,
        })
}

/// 模型提供方。按 OpenAI 兼容协议连接。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Provider {
    /// 模型名。
    pub model: String,
    /// 接口地址。留空用官方地址。
    pub base_url: Option<String>,
    /// 从哪个环境变量读密钥。
    pub api_key_env: String,
    /// 密钥文件路径或凭证名。留空时按 [`Provider::api_key`] 的顺序查找。
    ///
    /// 带路径分隔符时作为文件路径（支持 `~`）；裸名字在
    /// `$CREDENTIALS_DIRECTORY` 下查找。
    pub api_key_file: Option<String>,
    /// 单次请求的连接与无响应等待上限，秒。默认 0，不设上限。
    ///
    /// 只有调用方显式配了非零值才接在模型请求的 HTTP 客户端上（见
    /// [`build_model`]）：连接不超过这么久，两次收到数据之间也不超过这么久。
    /// 不用总时长上限，否则还在持续输出的流式回复会被从中截断。
    ///
    /// `0` 与不设置同义，都表示不设上限；解析后统一由
    /// [`Provider::request_timeout`] 归一化成 `None`。
    pub timeout_secs: u64,
}

impl Default for Provider {
    fn default() -> Self {
        Self {
            model: String::new(),
            base_url: None,
            api_key_env: "OPENAI_API_KEY".to_string(),
            api_key_file: None,
            timeout_secs: 0,
        }
    }
}

impl Provider {
    /// 生效的请求超时；`timeout_secs` 为 `0` 表示不设上限，归一化成 `None`。
    pub fn request_timeout(&self) -> Option<Duration> {
        (self.timeout_secs > 0).then(|| Duration::from_secs(self.timeout_secs))
    }

    /// 生效的密钥。
    ///
    /// 优先级从高到低，空内容或读不到的文件自动跳过：
    /// 1. 本配置的 `api_key_file`（带路径分隔符按路径读并展开 `~`，裸名字在
    ///    `$CREDENTIALS_DIRECTORY` 下找）；
    /// 2. 环境变量 `IRIS_API_KEY_FILE` 指名的文件（同样规则）；
    /// 3. `$CREDENTIALS_DIRECTORY/iris-infer-api-key`（systemd 凭证约定名）；
    /// 4. `api_key_env` 指名的环境变量。
    ///
    /// 文件优先于环境变量：systemd 凭证只对服务进程可读，适合长期部署；环境变量
    /// 保留给开发与旧调用方。密钥不进日志。
    pub fn api_key(&self) -> Option<String> {
        self.api_key_file
            .as_deref()
            .and_then(read_key_spec)
            .or_else(|| {
                std::env::var("IRIS_API_KEY_FILE")
                    .ok()
                    .as_deref()
                    .and_then(read_key_spec)
            })
            .or_else(read_default_credential)
            .or_else(|| env_non_empty(&self.api_key_env))
    }
}

/// 按文件规格读密钥或 token：带路径分隔符的当路径（支持 `~`），裸名字在
/// `$CREDENTIALS_DIRECTORY` 下查找。空内容与读不到的文件返回 `None`。
pub fn read_credential_spec(spec: &str) -> Option<String> {
    read_key_spec(spec)
}

/// 读环境变量里非空白的值；没设、变量名为空或只有空白返回 `None`。
pub fn env_non_empty(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    std::env::var(name).ok().and_then(non_empty)
}

/// 生效的凭据：`file` 的规格优先（[`read_credential_spec`]），其次环境变量
/// `env`（[`env_non_empty`]）。
///
/// 两处都可以传 `None` 或空串表示没配置；空内容自动跳过，都为空返回 `None`。
pub fn resolve_credential(file: Option<&str>, env: Option<&str>) -> Option<String> {
    file.and_then(read_credential_spec)
        .or_else(|| env.and_then(env_non_empty))
}

/// 按文件规格读密钥：带路径分隔符的当路径，裸名字在凭证目录下找。
fn read_key_spec(spec: &str) -> Option<String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    let path = if spec.contains('/') || spec.contains('\\') {
        expand_home(spec)
    } else {
        let dir = std::env::var_os("CREDENTIALS_DIRECTORY")?;
        if dir.is_empty() {
            return None;
        }
        PathBuf::from(dir).join(spec)
    };
    read_key_file(&path)
}

/// 读 systemd credentials 目录里的默认密钥文件。
fn read_default_credential() -> Option<String> {
    let dir = std::env::var_os("CREDENTIALS_DIRECTORY")?;
    if dir.is_empty() {
        return None;
    }
    read_key_file(&PathBuf::from(dir).join(DEFAULT_CREDENTIAL_NAME))
}

fn read_key_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    non_empty(text)
}

fn non_empty(text: String) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// 解析后的模型引用：选中的 provider 配置加模型名。
#[derive(Debug, Clone)]
pub struct ResolvedModel {
    /// 命名的 provider；用默认 provider 时为 None。
    pub provider: Option<String>,
    /// 选中的 provider 配置。
    pub config: Provider,
    /// 模型名。
    pub model: String,
}

impl ResolvedModel {
    /// provider 在配置里的位置，用于报错与日志。
    pub fn provider_label(&self) -> String {
        match &self.provider {
            Some(name) => format!("providers.{name}"),
            None => "provider".to_string(),
        }
    }
}

/// 模型引用解析或构造失败。
#[derive(Debug, Error)]
pub enum ModelError {
    /// 引用的命名 provider 不存在。
    #[error("未知的模型提供方 `{name}`。可用的 provider: {available}")]
    UnknownProvider {
        /// 引用里的 provider 名。
        name: String,
        /// 已配置的命名 provider。
        available: String,
    },

    /// 模型名为空。
    #[error("模型引用缺少模型名。请写 `模型名` 或 `provider/模型名`，或在环境变量里设置 model。")]
    MissingModel,

    /// 密钥环境变量、文件与 systemd 凭证都没找到。
    #[error(
        "缺少密钥。请配置 {provider} 的 api_key_file、IRIS_API_KEY_FILE 或 $CREDENTIALS_DIRECTORY/{credential} 凭证，或设置环境变量 {env}。"
    )]
    MissingKey {
        /// 选中的 provider 在配置里的位置。
        provider: String,
        /// 密钥环境变量名。
        env: String,
        /// 默认 systemd 凭证名。
        credential: String,
    },
}

/// 解析模型引用。
///
/// - `provider/model`：用命名的 provider 配置。按第一个 `/` 切开，模型名自身
///   可以再带 `/`。
/// - `model`：用默认 provider，模型名取引用本身。
/// - 空串：用默认 provider 的 `model`。
/// - `provider/`：用该 provider 自己的 `model`。
/// - `/model`：provider 名为空，按默认 provider 处理。
pub fn resolve_model(
    provider: &Provider,
    providers: &BTreeMap<String, Provider>,
    model: &str,
) -> Result<ResolvedModel, ModelError> {
    let spec = model.trim();
    let (provider_name, model_name) = match spec.split_once('/') {
        Some((name, rest)) if !name.trim().is_empty() => (Some(name.trim()), rest.trim()),
        Some((_, rest)) => (None, rest.trim()),
        None => (None, spec),
    };

    let (provider, config) = match provider_name {
        Some(name) => match providers.get(name) {
            Some(config) => (Some(name.to_string()), config.clone()),
            None => return Err(unknown_provider(providers, name)),
        },
        None => (None, provider.clone()),
    };

    let name = if model_name.is_empty() {
        config.model.trim().to_string()
    } else {
        model_name.to_string()
    };
    if name.is_empty() {
        return Err(ModelError::MissingModel);
    }

    Ok(ResolvedModel {
        provider,
        config,
        model: name,
    })
}

/// 按模型引用构造 rig 的模型客户端。
///
/// 所有 provider 都按 OpenAI 兼容协议连接（只开 `/chat/completions` 的网关
/// 才能用）。只构造客户端，不发网络请求；密钥按所选 provider 的
/// [`Provider::api_key`] 读。
/// `provider.timeout_secs` 接在 HTTP 客户端上：连接与无响应等待都不超过它。
/// 0 表示不限；建不出带超时的客户端时也沿用 rig 的共享客户端。
pub fn build_model(
    provider: &Provider,
    providers: &BTreeMap<String, Provider>,
    model: &str,
) -> Result<DynModel<Completion>, ModelError> {
    let resolved = resolve_model(provider, providers, model)?;
    let key = resolved
        .config
        .api_key()
        .ok_or_else(|| ModelError::MissingKey {
            provider: resolved.provider_label(),
            env: resolved.config.api_key_env.clone(),
            credential: DEFAULT_CREDENTIAL_NAME.to_string(),
        })?;

    // 本项目连的都是 OpenAI 兼容网关（DeepSeek、自建网关等），走
    // `/chat/completions`。rig 的 OpenAI 方言默认走 `/responses`，
    // 那些网关没有那个端点，会 404。
    let mut openai = OpenAIConfig::new(key).with_route(Route::Chat);
    if let Some(base_url) = resolved.config.base_url.as_deref() {
        let base_url = base_url.trim();
        if !base_url.is_empty() {
            openai = openai.with_base_url(base_url.to_string());
        }
    }
    // 超时只卡连接与两次数据之间的间隔，不设总时长：推理走流式，
    // 还在持续出块的回答不该被截断。
    let client = match resolved.config.request_timeout().and_then(timed_http) {
        Some(http) => openai.connect(http),
        // 0 表示不限；系统 CA 证书加载不了时也退回 rig 的共享客户端：
        // 共享客户端会退回内置根证书，宁可没有超时，也不要连不上模型。
        None => openai.client(),
    };
    let model: DynModel<Completion> = client.completion(resolved.model).erase();
    Ok(model)
}

fn unknown_provider(providers: &BTreeMap<String, Provider>, name: &str) -> ModelError {
    let available = if providers.is_empty() {
        "无（只有默认 provider）".to_string()
    } else {
        providers.keys().cloned().collect::<Vec<_>>().join("、")
    };
    ModelError::UnknownProvider {
        name: name.to_string(),
        available,
    }
}

/// 带超时的 HTTP 客户端：连接与两次收到数据之间的等待都不超过 `timeout`。
///
/// `timeout` 为 0 表示不限，返回 `None`；也返回 `None` 表示客户端建不出来
/// （例如宿主没有可用的系统 CA 证书），调用方该退回 rig 的共享客户端。
/// 建不出来时往 stderr 写一行，不静默吞掉原因。
fn timed_http(timeout: Duration) -> Option<rig_reqwest::ReqwestClient> {
    if timeout.is_zero() {
        return None;
    }
    let client = match rig_reqwest::reqwest::Client::builder()
        .connect_timeout(timeout)
        .read_timeout(timeout)
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            eprintln!("构造带超时的模型 HTTP 客户端失败，退回 rig 共享客户端：{error}");
            return None;
        }
    };
    Some(rig_reqwest::ReqwestClient::from(client))
}

/// 展开开头的 `~`：`~` 与 `~/` 换成家目录，`~用户` 写法与拿不到家目录时原样返回。
///
/// 展开交给 `shellexpand::tilde`，不自己拆字符串。
pub fn expand_home(path: &str) -> PathBuf {
    PathBuf::from(shellexpand::tilde(path).into_owned())
}

/// 生效的 Unix 套接字路径：`directory` 非空时替换目录、保留 `base` 的文件名；
/// 两边都展开 `~`。`base` 是配置里的套接字路径，调用方先判断它非空。
///
/// `base` 没带文件名（例如配成 `/`）或以 `/` 结尾（配成了目录）时用 `fallback`
/// （各服务自己的文件名，如 `boxes.sock`），不拿一个通用名字猜。
pub fn socket_path(base: &str, directory: &str, fallback: &str) -> PathBuf {
    let base_text = base.trim();
    let base = expand_home(base_text);
    let directory = directory.trim();
    if directory.is_empty() {
        return base;
    }
    let file_name = if base_text.ends_with('/') {
        None
    } else {
        base.file_name().map(|name| name.to_os_string())
    }
    .unwrap_or_else(|| std::ffi::OsString::from(fallback));
    expand_home(directory).join(file_name)
}

/// 读取端点凭据失败。
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct TokenError(pub String);

/// 端点 Bearer 凭据：从 0600/0400 的普通文件读取，比较用常量时间。
///
/// `Debug` 不打印 token 内容，避免被日志带出去。khala 的写/读端点与 boxes
/// 的对外 HTTP 端点共用这一份校验规则（权限、普通文件、非空、无空白）。
#[derive(Clone)]
pub struct EndpointToken {
    token: Vec<u8>,
}

impl fmt::Debug for EndpointToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("EndpointToken(***)")
    }
}

impl EndpointToken {
    /// 从内存里的明文 token 构造端点凭据（不走文件）。
    ///
    /// 校验规则与 [`EndpointToken::load`] 一致：非空、无空白或控制字符。
    /// 给嵌入模式下由宿主自己生成 token 的场景使用（不落盘）。
    pub fn from_token(token: &str) -> Result<Self, TokenError> {
        let token = token.trim();
        if token.is_empty() {
            return Err(TokenError("端点凭据不能为空".to_string()));
        }
        if token
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(TokenError(
                "端点凭据含空白或控制字符，不能作为 Authorization Bearer token".to_string(),
            ));
        }
        Ok(Self {
            token: token.as_bytes().to_vec(),
        })
    }

    /// 从文件读取端点凭据并校验权限与内容。
    pub fn load(path: &Path) -> Result<Self, TokenError> {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|error| TokenError(format!("读凭据文件 {} 失败：{error}", path.display())))?;
        if !meta.file_type().is_file() {
            return Err(TokenError(format!(
                "凭据文件 {} 必须是普通文件（不能是符号链接、目录或套接字）",
                path.display()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode() & 0o777;
            // 只接受 0600/0400：不能有组/其他权限，也不能有执行位。
            if mode & !0o600 != 0 || mode & 0o400 == 0 {
                return Err(TokenError(format!(
                    "凭据文件 {} 权限 {mode:04o} 不安全：要求仅属主可读（0600 或 0400）",
                    path.display()
                )));
            }
        }
        let text = std::fs::read_to_string(path)
            .map_err(|error| TokenError(format!("读凭据文件 {} 失败：{error}", path.display())))?;
        let token = text.trim();
        if token.is_empty() {
            return Err(TokenError(format!("凭据文件 {} 是空的", path.display())));
        }
        if token
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(TokenError(format!(
                "凭据文件 {} 含空白或控制字符，不能作为 Authorization Bearer token",
                path.display()
            )));
        }
        Ok(Self {
            token: token.as_bytes().to_vec(),
        })
    }

    /// 候选 token 是否与配置的凭据一致（逐字节比较，不提前退出）。
    pub fn matches(&self, candidate: &str) -> bool {
        constant_time_eq(candidate.as_bytes(), &self.token)
    }

    /// `Authorization` 头的值是否携带与配置凭据一致的 Bearer token。
    pub fn matches_authorization(&self, header: Option<&str>) -> bool {
        header.is_some_and(|value| bearer_matches(Some(value), &self.token))
    }

    /// 作为客户端发往对端时的 `Authorization` 头值（`Bearer <token>`）。
    ///
    /// 给转发型进程（例如 boxes 代理上游 boxes 端点）使用；token 本身只能
    /// 经这个头送出，调用方不要把它写进日志或错误文本。
    pub fn authorization(&self) -> String {
        format!("Bearer {}", String::from_utf8_lossy(&self.token))
    }
}

/// `Authorization` 头的值是否携带与 `token` 一致的 Bearer 凭据。
pub fn bearer_matches(header: Option<&str>, token: &[u8]) -> bool {
    header
        .and_then(|value| value.split_once(' '))
        .is_some_and(|(scheme, credential)| {
            scheme.eq_ignore_ascii_case("bearer")
                && constant_time_eq(credential.trim().as_bytes(), token)
        })
}

/// 不提前退出的字节比较，避免用响应时间试探 token。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 环境变量是进程级状态，测试之间必须串行。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 每个测试独立的临时文件路径，含 pid 与递增序号，避免并发冲突。
    fn temp_file(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "the-iris-config-{label}-{}-{id}",
            std::process::id()
        ))
    }

    /// 用环境变量读取的样例配置结构。
    #[derive(Debug, Default, Deserialize)]
    #[serde(default)]
    struct Sample {
        provider: Provider,
        providers: BTreeMap<String, Provider>,
        flag: bool,
        count: u64,
    }

    #[test]
    fn 提供方默认值可用() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let provider = Provider::default();
        assert!(provider.model.is_empty());
        assert!(provider.base_url.is_none());
        assert_eq!(provider.api_key_env, "OPENAI_API_KEY");
        assert!(provider.api_key_file.is_none());
        assert_eq!(provider.timeout_secs, 0);
    }

    #[test]
    fn 环境变量可以覆盖标量并忽略未知变量() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_TEST__PROVIDER__MODEL", "b");
            std::env::set_var("IRIS_TEST__PROVIDER__TIMEOUT_SECS", "60");
            std::env::set_var("IRIS_TEST__COUNT", "7");
            std::env::set_var("IRIS_TEST__FLAG", "true");
            std::env::set_var("IRIS_TEST__NOPE", "1");
        }
        let sample: Sample = from_env("IRIS_TEST__", &[]).unwrap();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("IRIS_TEST__PROVIDER__MODEL");
            std::env::remove_var("IRIS_TEST__PROVIDER__TIMEOUT_SECS");
            std::env::remove_var("IRIS_TEST__COUNT");
            std::env::remove_var("IRIS_TEST__FLAG");
            std::env::remove_var("IRIS_TEST__NOPE");
        }

        assert_eq!(sample.provider.model, "b");
        // 环境变量是字符串，figment 按目标类型解析成数字与布尔。
        assert_eq!(sample.provider.timeout_secs, 60);
        assert_eq!(sample.count, 7);
        assert!(sample.flag);
        assert!(sample.providers.is_empty());
    }

    #[test]
    fn 环境变量可以读嵌套的_providers_表() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_TEST__PROVIDER__MODEL", "default-model");
            std::env::set_var("IRIS_TEST__PROVIDERS__FAST__MODEL", "fast-model");
            std::env::set_var("IRIS_TEST__PROVIDERS__FAST__BASE_URL", "https://fast/v1");
            std::env::set_var("IRIS_TEST__PROVIDERS__FAST__API_KEY_ENV", "FAST_KEY");
        }
        let sample: Sample = from_env("IRIS_TEST__", &[]).unwrap();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("IRIS_TEST__PROVIDER__MODEL");
            std::env::remove_var("IRIS_TEST__PROVIDERS__FAST__MODEL");
            std::env::remove_var("IRIS_TEST__PROVIDERS__FAST__BASE_URL");
            std::env::remove_var("IRIS_TEST__PROVIDERS__FAST__API_KEY_ENV");
        }

        assert_eq!(sample.provider.model, "default-model");
        assert_eq!(sample.providers["fast"].model, "fast-model");
        assert_eq!(sample.providers["fast"].api_key_env, "FAST_KEY");
        assert_eq!(
            sample.providers["fast"].base_url.as_deref(),
            Some("https://fast/v1")
        );
        assert!(sample.providers["fast"].api_key_file.is_none());
    }

    #[test]
    fn 装_json_的环境变量单独解析() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_TEST__JSON", r#"[{"model":"m","timeout_secs":5}]"#);
            std::env::set_var("IRIS_TEST__BAD_JSON", "{");
        }
        let parsed: Option<Vec<Provider>> = env_json("IRIS_TEST__JSON").unwrap();
        let bad = env_json::<Vec<Provider>>("IRIS_TEST__BAD_JSON");
        let missing: Option<Vec<Provider>> = env_json("IRIS_TEST__MISSING").unwrap();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("IRIS_TEST__JSON");
            std::env::remove_var("IRIS_TEST__BAD_JSON");
        }

        let parsed = parsed.expect("应解析出数组");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].model, "m");
        assert_eq!(parsed[0].timeout_secs, 5);
        assert!(missing.is_none());
        let error = bad.expect_err("非法 JSON 应报错");
        assert!(error.to_string().contains("IRIS_TEST__BAD_JSON"), "{error}");
    }

    #[test]
    fn 被忽略的键不交给_figment() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_TEST__COUNT", "9");
            std::env::set_var("IRIS_TEST__JSON", "not a number");
        }
        // JSON 键被忽略，不会因值不是数字而解析失败。
        let sample: Sample = from_env("IRIS_TEST__", &["JSON"]).unwrap();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("IRIS_TEST__COUNT");
            std::env::remove_var("IRIS_TEST__JSON");
        }
        assert_eq!(sample.count, 9);
    }

    #[test]
    fn 斜杠开头的模型引用用默认_provider() {
        let provider = Provider {
            model: "default-model".to_string(),
            ..Provider::default()
        };
        let resolved = resolve_model(&provider, &BTreeMap::new(), "/only-model").unwrap();
        assert!(resolved.provider.is_none());
        assert_eq!(resolved.model, "only-model");
    }

    #[test]
    fn 模型引用按前缀解析() {
        let provider = Provider {
            model: "base-model".to_string(),
            ..Provider::default()
        };
        let mut providers = BTreeMap::new();
        providers.insert(
            "fast".to_string(),
            Provider {
                model: "fast-default".to_string(),
                base_url: Some("https://fast.example.com/v1".to_string()),
                api_key_env: "FAST_KEY".to_string(),
                ..Provider::default()
            },
        );

        // 空引用用默认 provider 的 model。
        let empty = resolve_model(&provider, &providers, "").unwrap();
        assert_eq!(empty.provider, None);
        assert_eq!(empty.model, "base-model");
        assert_eq!(empty.provider_label(), "provider");

        // 不带前缀用默认 provider。
        let plain = resolve_model(&provider, &providers, "other-model").unwrap();
        assert_eq!(plain.provider, None);
        assert_eq!(plain.model, "other-model");
        assert_eq!(plain.config.model, "base-model");

        // provider/model 查命名字典。
        let named = resolve_model(&provider, &providers, "fast/fast-chat").unwrap();
        assert_eq!(named.provider.as_deref(), Some("fast"));
        assert_eq!(named.model, "fast-chat");
        assert_eq!(named.provider_label(), "providers.fast");
        assert_eq!(
            named.config.base_url.as_deref(),
            Some("https://fast.example.com/v1")
        );
        assert_eq!(named.config.api_key_env, "FAST_KEY");

        // 模型名自身可以带斜线。
        let nested = resolve_model(&provider, &providers, "fast/org/model").unwrap();
        assert_eq!(nested.provider.as_deref(), Some("fast"));
        assert_eq!(nested.model, "org/model");

        // provider/ 用该 provider 自己的 model。
        let fallback = resolve_model(&provider, &providers, "fast/").unwrap();
        assert_eq!(fallback.provider.as_deref(), Some("fast"));
        assert_eq!(fallback.model, "fast-default");

        // 未知 provider 报错并列出可用的。
        let error = resolve_model(&provider, &providers, "nope/x").unwrap_err();
        assert!(matches!(
            &error,
            ModelError::UnknownProvider { name, .. } if name == "nope"
        ));
        let message = error.to_string();
        assert!(message.contains("nope"), "实际: {message}");
        assert!(message.contains("fast"), "实际: {message}");
    }

    #[test]
    fn 缺模型名与缺密钥报明确错误() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let provider = Provider::default();
        let mut providers = BTreeMap::new();
        assert!(matches!(
            resolve_model(&provider, &providers, ""),
            Err(ModelError::MissingModel)
        ));

        let env = "IRIS_TEST_MISSING_PROVIDER_KEY";
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        let saved_credentials = std::env::var_os("CREDENTIALS_DIRECTORY");
        let saved_key_file = std::env::var_os("IRIS_API_KEY_FILE");
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var(env);
            std::env::remove_var("CREDENTIALS_DIRECTORY");
            std::env::remove_var("IRIS_API_KEY_FILE");
        }
        providers.insert(
            "fast".to_string(),
            Provider {
                model: "fast-default".to_string(),
                api_key_env: env.to_string(),
                ..Provider::default()
            },
        );

        let error = build_model(&provider, &providers, "fast/fast-chat").unwrap_err();
        match &error {
            ModelError::MissingKey {
                provider,
                env: name,
                ..
            } => {
                assert_eq!(provider, "providers.fast");
                assert_eq!(name, env);
            }
            other => panic!("应该是缺密钥: {other:?}"),
        }
        let message = error.to_string();
        assert!(message.contains(env), "实际: {message}");

        let error = build_model(&provider, &providers, "nope/x").unwrap_err();
        assert!(matches!(error, ModelError::UnknownProvider { .. }));

        // 密钥到位时只构造客户端，不发请求。
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var(env, "test-key");
        }
        let built = build_model(&provider, &providers, "fast/fast-chat");
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var(env);
            match saved_credentials {
                Some(value) => std::env::set_var("CREDENTIALS_DIRECTORY", value),
                None => std::env::remove_var("CREDENTIALS_DIRECTORY"),
            }
            match saved_key_file {
                Some(value) => std::env::set_var("IRIS_API_KEY_FILE", value),
                None => std::env::remove_var("IRIS_API_KEY_FILE"),
            }
        }
        if let Err(error) = built {
            panic!("构造失败: {error}");
        }
    }

    #[test]
    fn 超时零表示不设上限() {
        assert_eq!(Provider::default().timeout_secs, 0);
        assert_eq!(Provider::default().request_timeout(), None);
        let capped = Provider {
            timeout_secs: 5,
            ..Provider::default()
        };
        assert_eq!(capped.request_timeout(), Some(Duration::from_secs(5)));

        // 0 不建带超时的客户端（客户端构造失败时也返回 None，所以只断言零）。
        assert!(timed_http(Duration::from_secs(0)).is_none());
    }

    #[test]
    fn 家目录展开只处理当前用户与普通路径() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(expand_home("/tmp/a"), PathBuf::from("/tmp/a"));
        assert_eq!(expand_home("~other/a"), PathBuf::from("~other/a"));
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            assert_eq!(expand_home("~"), home);
            assert_eq!(expand_home("~/a"), home.join("a"));
        }
    }

    #[test]
    fn 密钥文件与凭证优先级() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let key_env = "IRIS_TEST_KEY_FILE_CHAIN";
        let saved_dir = std::env::var_os("CREDENTIALS_DIRECTORY");
        let saved_file = std::env::var_os("IRIS_API_KEY_FILE");
        let saved_key = std::env::var_os(key_env);

        let explicit = temp_file("key-explicit");
        let env_file = temp_file("key-env-file");
        std::fs::write(&explicit, "file-key\n").unwrap();
        std::fs::write(&env_file, "envfile-key\n").unwrap();
        let cred_dir = temp_file("cred-dir");
        std::fs::create_dir_all(&cred_dir).unwrap();
        std::fs::write(cred_dir.join(DEFAULT_CREDENTIAL_NAME), "cred-key\n").unwrap();

        let provider = Provider {
            api_key_env: key_env.to_string(),
            api_key_file: Some(explicit.display().to_string()),
            ..Provider::default()
        };
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var(key_env, "env-key");
            std::env::set_var("IRIS_API_KEY_FILE", &env_file);
            std::env::set_var("CREDENTIALS_DIRECTORY", &cred_dir);
        }
        assert_eq!(provider.api_key().as_deref(), Some("file-key"));

        let no_file = Provider {
            api_key_file: None,
            ..provider.clone()
        };
        assert_eq!(no_file.api_key().as_deref(), Some("envfile-key"));
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("IRIS_API_KEY_FILE");
        }
        assert_eq!(no_file.api_key().as_deref(), Some("cred-key"));

        let bare = Provider {
            api_key_file: Some(DEFAULT_CREDENTIAL_NAME.to_string()),
            ..provider.clone()
        };
        assert_eq!(bare.api_key().as_deref(), Some("cred-key"));

        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("CREDENTIALS_DIRECTORY");
        }
        assert_eq!(no_file.api_key().as_deref(), Some("env-key"));
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var(key_env);
        }
        assert_eq!(no_file.api_key(), None);

        // build_model 同样能用 file 凭据。
        let provider = Provider {
            model: "file-model".to_string(),
            api_key_file: Some(explicit.display().to_string()),
            api_key_env: "IRIS_TEST_KEY_ABSENT".to_string(),
            ..Provider::default()
        };
        assert!(build_model(&provider, &BTreeMap::new(), "file-model").is_ok());

        // 恢复环境。
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            match saved_dir {
                Some(value) => std::env::set_var("CREDENTIALS_DIRECTORY", value),
                None => std::env::remove_var("CREDENTIALS_DIRECTORY"),
            }
            match saved_file {
                Some(value) => std::env::set_var("IRIS_API_KEY_FILE", value),
                None => std::env::remove_var("IRIS_API_KEY_FILE"),
            }
            match saved_key {
                Some(value) => std::env::set_var(key_env, value),
                None => std::env::remove_var(key_env),
            }
        }
        let _ = std::fs::remove_file(&explicit);
        let _ = std::fs::remove_file(&env_file);
        let _ = std::fs::remove_dir_all(&cred_dir);
    }

    /// `provider.timeout_secs` 接在模型请求的 HTTP 客户端上：
    /// 端点接了连接却不回话时，推理应在 timeout_secs 内失败，而不是一直等。
    #[tokio::test]
    async fn timeout_secs_约束模型请求() {
        use rig_core::completion::Message;

        use crate::context::Context;
        use crate::infer::Inference;

        // 只接连接、从不回话的假端点。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let key_file = temp_file("timeout-key");
        std::fs::write(&key_file, "test-key\n").unwrap();
        let provider = Provider {
            model: "silent".to_string(),
            base_url: Some(format!("http://{addr}/v1")),
            api_key_file: Some(key_file.display().to_string()),
            api_key_env: "IRIS_TEST_KEY_ABSENT".to_string(),
            timeout_secs: 1,
        };
        let providers = BTreeMap::new();

        let model = build_model(&provider, &providers, "").unwrap();
        let mut inference =
            Inference::new(model, Context::from_messages([Message::user("你好")]).await);
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(10), inference.run()).await;
        assert!(result.is_ok(), "应在 timeout_secs 内失败，而不是一直等");
        assert!(result.unwrap().is_err(), "静默端点应报请求失败");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "应该很快失败，实际 {:?}",
            started.elapsed()
        );

        silent.abort();
        let _ = std::fs::remove_file(&key_file);
    }

    #[test]
    fn 套接字路径的目录覆盖() {
        assert_eq!(
            socket_path("/run/iris/infer.sock", "", "infer.sock"),
            PathBuf::from("/run/iris/infer.sock")
        );
        assert_eq!(
            socket_path("/run/iris/infer.sock", "/tmp/iris", "infer.sock"),
            PathBuf::from("/tmp/iris/infer.sock")
        );
        // base 没有文件名时用调用方给的文件名。
        assert_eq!(
            socket_path("/", "/tmp/iris", "boxes.sock"),
            PathBuf::from("/tmp/iris/boxes.sock")
        );
        // 两边都展开 ~。
        let home = std::env::var("HOME").unwrap_or_default();
        if !home.is_empty() {
            assert_eq!(
                socket_path("~/infer.sock", "~/run", "infer.sock"),
                PathBuf::from(&home).join("run/infer.sock")
            );
        }
    }

    #[test]
    fn 套接字路径的波浪号与尾部斜杠边界() {
        // 尾部斜杠的 base 是目录，用 fallback 文件名。
        assert_eq!(
            socket_path("/run/iris/", "/tmp/iris", "infer.sock"),
            PathBuf::from("/tmp/iris/infer.sock")
        );
        // 目录尾部斜杠由 join 归一化。
        assert_eq!(
            socket_path("/run/iris/infer.sock", "/tmp/iris/", "infer.sock"),
            PathBuf::from("/tmp/iris/infer.sock")
        );
        // 两侧空白裁掉。
        assert_eq!(
            socket_path("  /run/iris/infer.sock  ", " /tmp/iris ", "infer.sock"),
            PathBuf::from("/tmp/iris/infer.sock")
        );
        // 空 base 与空目录：得到空路径（调用方先判过 base 非空）。
        assert_eq!(socket_path("   ", "", "infer.sock"), PathBuf::from(""));

        let home = std::env::var("HOME").unwrap_or_default();
        if !home.is_empty() {
            // 只 base 带 ~，directory 为空时原样展开。
            assert_eq!(
                socket_path("~/infer.sock", "", "infer.sock"),
                PathBuf::from(&home).join("infer.sock")
            );
            // base 以 / 结尾时用 fallback；directory 的 ~ 也展开。
            assert_eq!(
                socket_path("~/run/", "~/sockets", "boxes.sock"),
                PathBuf::from(&home).join("sockets/boxes.sock")
            );
            // 空 base + 非空 directory 同样用 fallback。
            assert_eq!(
                socket_path("", "~/sockets", "boxes.sock"),
                PathBuf::from(&home).join("sockets/boxes.sock")
            );
        }
    }

    #[test]
    fn 装_json_的环境变量纯空白视为没设() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_TEST__JSON_SPACE", "  \t\n ");
            std::env::set_var("IRIS_TEST__JSON_EMPTY", "");
        }
        let space: Option<Vec<Provider>> = env_json("IRIS_TEST__JSON_SPACE").unwrap();
        let empty: Option<Vec<Provider>> = env_json("IRIS_TEST__JSON_EMPTY").unwrap();
        let missing: Option<Vec<Provider>> = env_json("IRIS_TEST__JSON_UNSET").unwrap();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("IRIS_TEST__JSON_SPACE");
            std::env::remove_var("IRIS_TEST__JSON_EMPTY");
        }
        assert!(space.is_none(), "纯空白应视为没设");
        assert!(empty.is_none(), "空串应视为没设");
        assert!(missing.is_none(), "没设也是 None");
    }

    #[test]
    fn 裸凭据名字依赖凭证目录并可缺失() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let saved_dir = std::env::var_os("CREDENTIALS_DIRECTORY");

        assert_eq!(read_credential_spec(""), None);
        assert_eq!(read_credential_spec("   "), None);

        // 裸名字在凭证目录缺失或为空时返回 None。
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("CREDENTIALS_DIRECTORY");
        }
        assert_eq!(read_credential_spec("bare-name"), None);
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("CREDENTIALS_DIRECTORY", "");
        }
        assert_eq!(
            read_credential_spec("bare-name"),
            None,
            "空凭证目录等同于没有"
        );

        // 目录存在时按名字找文件。
        let dir = temp_file("cred-spec-dir");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bare-name"), "  bare-key  \n").unwrap();
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("CREDENTIALS_DIRECTORY", &dir);
        }
        assert_eq!(
            read_credential_spec(" bare-name "),
            Some("bare-key".to_string())
        );
        assert_eq!(read_credential_spec("missing"), None, "目录里没有该名字");

        // 带路径分隔符按路径读，不查凭证目录。
        let path_file = temp_file("cred-spec-file");
        std::fs::write(&path_file, "path-key\n").unwrap();
        assert_eq!(
            read_credential_spec(&path_file.display().to_string()),
            Some("path-key".to_string())
        );

        // 恢复环境并清理。
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            match saved_dir {
                Some(value) => std::env::set_var("CREDENTIALS_DIRECTORY", value),
                None => std::env::remove_var("CREDENTIALS_DIRECTORY"),
            }
        }
        let _ = std::fs::remove_file(&path_file);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 环境变量与文件规格的凭据解析() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::set_var("IRIS_TEST_CREDENTIAL_ENV", "  token  ");
        }
        assert_eq!(env_non_empty("  "), None);
        assert_eq!(
            env_non_empty("IRIS_TEST_CREDENTIAL_ENV"),
            Some("token".to_string())
        );
        assert_eq!(
            resolve_credential(None, Some("IRIS_TEST_CREDENTIAL_ENV")),
            Some("token".to_string())
        );
        // 文件规格为空或读不到时退到环境变量。
        assert_eq!(
            resolve_credential(Some("  "), Some("IRIS_TEST_CREDENTIAL_ENV")),
            Some("token".to_string())
        );
        // SAFETY: 测试持 ENV_LOCK，只改本进程环境。
        unsafe {
            std::env::remove_var("IRIS_TEST_CREDENTIAL_ENV");
        }
    }
}
