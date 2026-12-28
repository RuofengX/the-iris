//! CDP 胶水：chromiumoxide 底层 `execute` 的原始命令、Chrome 启动参数与进程发现、
//! URL 白名单、按键映射与页面 JS 片段。
//!
//! 全部 CDP 传输与连接复用 `chromiumoxide`；这里不自己写 WebSocket 协议。

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;

use chromiumoxide::types::{Method, MethodId};
use chromiumoxide::{Browser, Command, Page};

/// 一条原始 CDP 调用：`method` 决定标识，`params` 直接序列化成命令载荷。
pub(crate) struct RawCall {
    pub method: String,
    pub params: Value,
}

impl RawCall {
    pub fn new(method: &str, params: Value) -> Self {
        Self {
            method: method.to_string(),
            params,
        }
    }
}

impl Serialize for RawCall {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.params.serialize(serializer)
    }
}

impl Method for RawCall {
    fn identifier(&self) -> MethodId {
        self.method.clone().into()
    }
}

impl Command for RawCall {
    type Response = Value;
}

/// 向浏览器（无 session）发原始 CDP 命令。
pub(crate) async fn browser_call(
    browser: &Browser,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    if method.is_empty() {
        return Err("CDP method 不能为空".into());
    }
    browser
        .execute(RawCall::new(method, params))
        .await
        .map(|response| response.result)
        .map_err(|error| format!("{method} 失败：{error}"))
}

/// 向页面（附带该 tab 的 CDP session）发原始 CDP 命令。
pub(crate) async fn page_call(page: &Page, method: &str, params: Value) -> Result<Value, String> {
    page.execute(RawCall::new(method, params))
        .await
        .map(|response| response.result)
        .map_err(|error| format!("{method} 失败：{error}"))
}

/// URL 白名单：只放行 `http://`、`https://`、`about:blank`；裸域名输入自动补全 scheme 后再校验。
pub fn validate_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("url 不能为空".into());
    }
    if trimmed == "about:blank" {
        return Ok(trimmed.to_string());
    }
    // 用户手动在地址栏输入裸域名（如 example.com）或 host:port（如 localhost:3000）时自动补全 scheme：
    // 本机名或 IP 默认 http://，公网域名默认 https://；显式带协议前缀（javascript: / file:// 等）不补全，仍走白名单拒绝。
    let candidate = if trimmed.contains("://") || has_non_port_scheme(trimmed) {
        trimmed.to_string()
    } else {
        let host_part = trimmed.split(['/', '?', '#']).next().unwrap_or("");
        let host_only = if let Some(rest) = host_part.strip_prefix('[') {
            rest.split_once(']')
                .map(|(h, _)| h.to_string())
                .unwrap_or_default()
        } else {
            host_part.split(':').next().unwrap_or("").to_string()
        };
        let is_local_or_ip = host_only.eq_ignore_ascii_case("localhost")
            || host_only.parse::<std::net::IpAddr>().is_ok();
        if is_local_or_ip {
            format!("http://{trimmed}")
        } else {
            format!("https://{trimmed}")
        }
    };
    let parsed = url::Url::parse(&candidate).map_err(|error| format!("URL 不合法：{error}"))?;
    match parsed.scheme() {
        "http" | "https" => {
            if parsed.host_str().is_none() {
                return Err(format!("URL 缺主机：{trimmed}"));
            }
            Ok(parsed.to_string())
        }
        other => Err(format!(
            "只允许 http / https / about:blank，拒绝 {other}: 链接（{trimmed}）"
        )),
    }
}

fn has_non_port_scheme(s: &str) -> bool {
    if let Some(idx) = s.find(':') {
        let after = &s[idx + 1..];
        if !after.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            return true;
        }
    }
    false
}

/// 把 url 归一化为 origin（用于密码库精确匹配）。
pub fn origin_of(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

/// 页面 JS：采集正文与可交互元素（password 字段不返回值）。
pub(crate) const READ_JS: &str = r#"(() => {
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    const s = getComputedStyle(el);
    return s.visibility !== 'hidden' && s.display !== 'none';
  };
  const selector = 'a,button,input,textarea,select,[role=button],[role=link],summary';
  const elements = [];
  let index = 0;
  for (const el of Array.from(document.querySelectorAll(selector))) {
    if (!visible(el)) continue;
    index += 1;
    const ref = 'e' + index;
    el.setAttribute('data-iris-ref', ref);
    const tag = el.tagName.toLowerCase();
    let label = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ').slice(0, 120);
    const item = { ref, tag, text: label };
    const role = el.getAttribute('role');
    if (role) item.role = role;
    if (tag === 'input') item.input_type = (el.type || 'text').toLowerCase();
    if (tag === 'input' || tag === 'textarea' || tag === 'select') {
      if ((el.type || '').toLowerCase() === 'password') {
        item.input_type = 'password';
      } else {
        item.value = String(el.value ?? '').slice(0, 200);
      }
    }
    elements.push(item);
  }
  const text = document.body && document.body.innerText ? document.body.innerText : '';
  return JSON.stringify({ url: location.href, title: document.title, text, elements });
})()"#;

/// 页面 JS 函数：按 CSS 选择器定位元素、滚入视口，返回中心坐标与是否 password。
/// `evaluate_arg` 会把选择器 JSON 字符串接在末尾作为实参。
pub(crate) const REF_RECT_JS: &str = r#"((sel) => {
  const el = document.querySelector(sel);
  if (!el) return JSON.stringify({ found: false });
  el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
  const r = el.getBoundingClientRect();
  return JSON.stringify({
    found: true,
    x: r.left + r.width / 2,
    y: r.top + r.height / 2,
    password: (el.type || '').toLowerCase() === 'password',
  });
})"#;

/// 页面 JS 函数：按 CSS 选择器聚焦元素。
pub(crate) const REF_FOCUS_JS: &str = r#"((sel) => {
  const el = document.querySelector(sel);
  if (!el) return JSON.stringify({ found: false });
  el.focus();
  return JSON.stringify({ found: true });
})"#;

/// Chrome 启动参数（由宿主固定拼接，模型改不了）。
pub fn chrome_args(profile_dir: &Path, headless: bool, url: &str) -> Vec<String> {
    let mut args = vec![
        "--remote-debugging-port=0".to_string(),
        "--remote-debugging-address=127.0.0.1".to_string(),
        format!("--user-data-dir={}", profile_dir.display()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-dev-shm-usage".to_string(),
        "--password-store=basic".to_string(),
        "--disable-backgrounding-occluded-windows".to_string(),
        "--disable-renderer-backgrounding".to_string(),
        "--disable-background-timer-throttling".to_string(),
    ];
    // 容器（podman / docker）里 Chrome 自带 SUID sandbox 无法工作，会导致启动即退出与 DevToolsActivePort 超时；
    // 自动检测容器环境或显式 IRIS_BROWSER_NO_SANDBOX 开关时追加 --no-sandbox，原生宿主机保持默认沙箱。
    let in_container = std::path::Path::new("/run/.containerenv").exists()
        || std::path::Path::new("/.dockerenv").exists();
    let env_no_sandbox = std::env::var("IRIS_BROWSER_NO_SANDBOX")
        .map(|v| v != "0" && !v.trim().is_empty())
        .unwrap_or(false);
    if in_container || env_no_sandbox {
        args.push("--no-sandbox".to_string());
    }
    if headless {
        args.push("--headless=new".to_string());
        args.push("--window-size=1280,800".to_string());
    }
    args.push(url.to_string());
    args
}

/// 可执行文件解析顺序：显式配置 → `PATH` 中的常见 Chromium 名 → 平台绝对路径。
pub fn resolve_executable(configured: Option<&str>) -> Result<PathBuf, String> {
    if let Some(raw) = configured.map(str::trim).filter(|value| !value.is_empty()) {
        let path = PathBuf::from(raw);
        if path.is_absolute() && is_executable(&path) {
            return Ok(path);
        }
        return Err(format!(
            "browser.executable 必须是存在的可执行文件绝对路径：{raw}"
        ));
    }
    let names = [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "chrome",
    ];
    if let Some(path) = find_in_path(&names) {
        return Ok(path);
    }
    let mut candidates: Vec<PathBuf> = vec![
        "/usr/bin/chromium".into(),
        "/usr/bin/chromium-browser".into(),
        "/usr/bin/google-chrome".into(),
        "/snap/bin/chromium".into(),
        "/Applications/Chromium.app/Contents/MacOS/Chromium".into(),
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into(),
    ];
    if let Ok(program_files) = std::env::var("PROGRAMFILES") {
        candidates.push(PathBuf::from(program_files).join("Google/Chrome/Application/chrome.exe"));
    }
    for candidate in candidates {
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }
    Err(
        "找不到 Chromium / Chrome：请在设置里指定 browser.executable，或安装 Chromium 并确保它在 PATH 中"
            .into(),
    )
}

fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// 轮询 `<profile_dir>/DevToolsActivePort` 拿到回环 CDP 端口；最多等 `timeout`。
pub async fn wait_devtools_port(profile_dir: &Path, timeout: Duration) -> Result<u16, String> {
    let file = profile_dir.join("DevToolsActivePort");
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(text) = tokio::fs::read_to_string(&file).await
            && let Some(port) = text
                .lines()
                .next()
                .and_then(|line| line.trim().parse::<u16>().ok())
        {
            return Ok(port);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("等待 Chrome 的 DevToolsActivePort 超时（15 秒）".into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// 读 `http://127.0.0.1:<port>/json/version` 拿 `webSocketDebuggerUrl`。
pub async fn fetch_ws_url(port: u16) -> Result<String, String> {
    #[derive(serde::Deserialize)]
    struct Version {
        #[serde(rename = "webSocketDebuggerUrl")]
        ws_url: String,
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("创 HTTP 客户端失败：{error}"))?;
    let url = format!("http://127.0.0.1:{port}/json/version");
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|error| format!("读 DevTools 版本端点失败：{error}"))?;
    if !response.status().is_success() {
        return Err(format!("DevTools 版本端点返回 {}", response.status()));
    }
    let version: Version = response
        .json()
        .await
        .map_err(|error| format!("解析 DevTools 版本端点失败：{error}"))?;
    if version.ws_url.is_empty() {
        return Err("DevTools 版本端点没有返回 webSocketDebuggerUrl".into());
    }
    Ok(version.ws_url)
}

/// 启动 Chrome 子进程（不带 `--no-sandbox`），返回子进程句柄。
pub fn spawn_chrome(
    executable: &Path,
    profile_dir: &Path,
    headless: bool,
    url: &str,
) -> Result<tokio::process::Child, String> {
    use std::process::Stdio;
    // Chrome ProcessSingleton 依赖 TMPDIR 存在且可写来创建单实例 socket 目录；
    // 从临时终端/脚本启动宿主时 TMPDIR 可能已被清理，这里为每个实例预建专属 tmp 目录并显式注入。
    // 注意必须用短路径：Chrome ProcessSingleton 在 TMPDIR 下建 Unix socket，完整路径受 sun_path（108B）限制。
    let tmp_dir = if cfg!(unix) {
        std::path::PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let mut command = core::process::silent_tokio_command(executable);
    command.args(chrome_args(profile_dir, headless, url));
    command.env("TMPDIR", &tmp_dir);
    command.stdout(Stdio::null());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| format!("启动 Chrome 失败：{error}"))?;
    // 把 stderr 排空，防止管道写满阻塞 Chrome。
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(stderr).lines();
            let mut lines = 0usize;
            while let Ok(Some(line)) = reader.next_line().await {
                if lines < 30 && !line.trim().is_empty() {
                    eprintln!("[chrome] {line}");
                }
                lines += 1;
            }
        });
    }
    Ok(child)
}

/// 用 `modutil` 把 PKCS#11 模块注册进实例 NSS DB；没有 `modutil` 时静默跳过。
pub async fn register_pkcs11(profile_dir: &Path, modules: &[String]) {
    if modules.is_empty() {
        return;
    }
    let Ok(status) = core::process::silent_tokio_command("which")
        .arg("modutil")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
    else {
        return;
    };
    if !status.success() {
        return;
    }
    let dbdir = format!("sql:{}", profile_dir.join("nssdb").display());
    let _ = tokio::fs::create_dir_all(profile_dir.join("nssdb")).await;
    for module in modules {
        let path = PathBuf::from(module);
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("iris-pkcs11");
        let _ = core::process::silent_tokio_command("modutil")
            .args(["-add", name, "-libfile", module, "-dbdir", &dbdir, "-force"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
    }
}

/// 把一个 `about:blank`/URL 页面导航到目标，超时不算崩溃。
pub async fn navigate(page: &Page, url: &str, timeout: Duration) -> Result<(), String> {
    let call = page_call(page, "Page.navigate", json!({ "url": url }));
    match tokio::time::timeout(timeout, call).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(_) => Ok(()),
    }
}

/// 键盘组合到 CDP `Input.dispatchKeyEvent`。
///
/// `keys` 形如 `["ENTER"]`、`["CTRL", "A"]`；修饰键取位掩码（Alt=1 Ctrl=2 Meta=4 Shift=8）。
pub async fn press_keys(page: &Page, keys: &[String]) -> Result<(), String> {
    if keys.is_empty() {
        return Err("keys 不能为空".into());
    }
    let mut modifiers = 0i64;
    let mut main: Option<String> = None;
    for key in keys {
        let upper = key.trim().to_uppercase();
        match upper.as_str() {
            "CTRL" | "CONTROL" => modifiers |= 2,
            "SHIFT" => modifiers |= 8,
            "ALT" | "OPTION" => modifiers |= 1,
            "META" | "CMD" | "COMMAND" | "SUPER" | "WIN" => modifiers |= 4,
            _ => main = Some(key.trim().to_string()),
        }
    }
    let Some(key) = main.or_else(|| Some(keys.last().cloned().unwrap_or_default())) else {
        return Err("keys 里没有待按的键".into());
    };
    let definition = chromiumoxide::keys::get_key_definition(&key)
        .or_else(|| chromiumoxide::keys::get_key_definition(normalize_key_name(&key)))
        .ok_or_else(|| format!("不认识的按键：{key}"))?;
    let mut base = json!({
        "modifiers": modifiers,
        "key": definition.key,
        "code": definition.code,
        "windowsVirtualKeyCode": definition.key_code,
        "nativeVirtualKeyCode": definition.key_code,
    });
    if let Some(text) = definition.text {
        base["text"] = json!(text);
    } else if definition.key.chars().count() == 1 {
        base["text"] = json!(definition.key);
    }
    let down = if base.get("text").is_some() {
        "keyDown"
    } else {
        "rawKeyDown"
    };
    let mut down_params = base.clone();
    down_params["type"] = json!(down);
    page_call(page, "Input.dispatchKeyEvent", down_params).await?;
    let mut up_params = base;
    up_params["type"] = json!("keyUp");
    up_params
        .as_object_mut()
        .map(|object| object.remove("text"));
    page_call(page, "Input.dispatchKeyEvent", up_params).await?;
    Ok(())
}

fn normalize_key_name(key: &str) -> String {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// 鼠标点击（CDP `Input.dispatchMouseEvent` 按下 + 抬起）。
pub async fn click_at(page: &Page, x: f64, y: f64) -> Result<(), String> {
    page_call(
        page,
        "Input.dispatchMouseEvent",
        json!({"type": "mouseMoved", "x": x, "y": y}),
    )
    .await?;
    page_call(
        page,
        "Input.dispatchMouseEvent",
        json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1}),
    )
    .await?;
    page_call(
        page,
        "Input.dispatchMouseEvent",
        json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1}),
    )
    .await?;
    Ok(())
}

/// 用 `Input.insertText` 输入文本（中文可直接用，无需输入法）。
pub async fn insert_text(page: &Page, text: &str) -> Result<(), String> {
    page_call(page, "Input.insertText", json!({ "text": text }))
        .await
        .map(|_| ())
}

/// 在页面上下文里求一个 JS 表达式，拿回字符串结果。
pub(crate) async fn evaluate(page: &Page, expression: &str) -> Result<String, String> {
    let result = page
        .evaluate_expression(expression)
        .await
        .map_err(|error| format!("执行页面脚本失败：{error}"))?;
    result
        .into_value::<String>()
        .map_err(|error| format!("页面脚本返回不是字符串：{error}"))
}

/// 在页面上下文里求一个带一个参数的 JS 函数（形如 `((arg) => ...)()`）。
pub(crate) async fn evaluate_arg(page: &Page, function: &str, arg: &str) -> Result<String, String> {
    let expression = format!(
        "{function}({arg})",
        arg = serde_json::to_string(arg).unwrap_or_else(|_| "\"\"".into())
    );
    evaluate(page, &expression).await
}

#[cfg(test)]
mod chrome_args_tests {
    #[test]
    fn 容器环境自动追加_no_sandbox_参数() {
        let args = super::chrome_args(std::path::Path::new("/tmp/prof"), true, "about:blank");
        let in_container = std::path::Path::new("/run/.containerenv").exists()
            || std::path::Path::new("/.dockerenv").exists();
        assert_eq!(args.iter().any(|a| a == "--no-sandbox"), in_container);
    }

    #[test]
    fn 裸域名地址栏输入自动补全且危险协议仍拒绝() {
        assert_eq!(
            super::validate_url("example.com").unwrap(),
            "https://example.com/"
        );
        assert_eq!(
            super::validate_url("baidu.com/s?wd=1").unwrap(),
            "https://baidu.com/s?wd=1"
        );
        assert_eq!(
            super::validate_url("localhost:8080").unwrap(),
            "http://localhost:8080/"
        );
        assert_eq!(
            super::validate_url("127.0.0.1:3000/a").unwrap(),
            "http://127.0.0.1:3000/a"
        );
        assert_eq!(
            super::validate_url("https://example.com/x").unwrap(),
            "https://example.com/x"
        );
        assert!(super::validate_url("javascript:alert(1)").is_err());
        assert!(super::validate_url("file:///etc/passwd").is_err());
    }
}
