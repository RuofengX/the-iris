//! 会话窗口抽象：无头宿主与 Tauri 桌面壳共用的窗口管理接口。
//!
//! 路由层只依赖 [`WindowManager`] trait，不碰任何 Tauri 类型：无头模式没有注入
//! 实现时按契约返回 501，测试用内存替身验证路由与 label 幂等。
//!
//! 窗口身份就是底层会话身份 [``SessionRef``]（`agent_ref` + `context_id`）：
//! 同一条会话最多一个专属副窗口，label 由（`agent_ref`, `context_id`）稳定摘要得出。

use std::sync::Arc;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 副窗口 label 前缀。
const SESSION_WINDOW_PREFIX: &str = "win-s_";
/// 主窗口 label。
pub const MAIN_WINDOW_LABEL: &str = "main";
/// 副窗口默认尺寸（逻辑像素）。
pub const SESSION_WINDOW_SIZE: (f64, f64) = (920.0, 760.0);
/// 副窗口最小尺寸（逻辑像素）。
pub const SESSION_WINDOW_MIN_SIZE: (f64, f64) = (600.0, 460.0);
/// `context_id` 上限（与主体校验同量级）。
const MAX_CONTEXT_ID_BYTES: usize = 128;

/// 底层会话身份：主会话、子会话、独立会话统一用这一对标识。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRef {
    /// 规范化后的 `local:<card_id>` 或 `peer:<peer_id>/<card_id>`。
    pub agent_ref: String,
    /// 底层上下文 id（`infer` 的 `contextId`）。
    pub context_id: String,
}

impl SessionRef {
    /// 校验并构造会话身份：`agent_ref` 非空、`context_id` 非空且合法。
    pub fn new(agent_ref: &str, context_id: &str) -> Result<Self, String> {
        let agent_ref = normalize_agent_ref(agent_ref)?;
        let context_id = validate_context_id(context_id)?;
        Ok(Self {
            agent_ref,
            context_id,
        })
    }

    /// 该会话的窗口 label：`win-s_<sha256 前 12 hex>`。
    pub fn label(&self) -> String {
        window_label(&self.agent_ref, &self.context_id)
    }

    /// 窗口标题：目标名 + 上下文短 id。
    pub fn title(&self) -> String {
        let short: String = self.context_id.chars().take(8).collect();
        if short.is_empty() {
            self.agent_ref.clone()
        } else {
            format!("{} · {}", self.agent_ref, short)
        }
    }
}

/// 打开窗口的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenOutcome {
    /// 窗口 label（幂等：同一条会话总是同一个）。
    pub label: String,
    /// 是否新建了窗口（`false` 表示只是把已有窗口提上前台）。
    pub created: bool,
}

/// 当前打开的会话窗口信息（`GET /api/windows` 与 `GET /api/workspace` 用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    /// 窗口 label。
    pub label: String,
    /// 该窗口显示的会话目标。
    pub agent_ref: String,
    /// 该窗口显示的底层上下文 id。
    pub context_id: String,
}

/// 给某个窗口的「打开某条会话」指令（聚焦已存在窗口时记进内存表）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowDirective {
    /// 目标窗口 label。
    pub label: String,
    /// 要打开的会话目标。
    pub agent_ref: String,
    /// 要打开的底层上下文 id。
    pub context_id: String,
    /// 单调递增序号（前端据此判断新指令）。
    pub seq: u64,
}

/// 窗口管理器：所有窗口操作都通过它，路由层不依赖 Tauri。
#[async_trait::async_trait]
pub trait WindowManager: Send + Sync {
    /// 打开或聚焦一条会话的专属窗口（幂等：已存在时只聚焦）。
    async fn open_or_focus(&self, target: &SessionRef) -> Result<OpenOutcome, String>;

    /// 聚焦已有窗口；`label == "main"` 且窗口不在时重建主窗口（可带要打开的会话）。
    /// 目标窗口既不存在也不能重建时返回 `Err`。
    async fn focus(&self, label: &str, open: Option<&SessionRef>) -> Result<(), String>;

    /// 关闭一个窗口，返回它原本是否存在。
    async fn close(&self, label: &str) -> Result<bool, String>;

    /// 当前打开的会话窗口列表（不含主窗口）。
    async fn list(&self) -> Vec<WindowInfo>;

    /// 某个 label 的窗口当前是否打开（`main_open` 用）。
    async fn is_open(&self, label: &str) -> bool;
}

/// 窗口管理器的共享槽：宿主先起、Tauri `setup` 之后再注入（见 `main.rs`）。
pub type WindowManagerSlot = Arc<OnceLock<Arc<dyn WindowManager>>>;

/// 建一个已经填好实例的槽（测试或嵌入场景直接注入用）。
pub fn manager_slot(manager: Arc<dyn WindowManager>) -> WindowManagerSlot {
    let slot = Arc::new(OnceLock::new());
    let _ = slot.set(manager);
    slot
}

/// 规范化 `agent_ref`：裸卡 id 补 `local:`，空串或空卡 id 拒绝。
pub fn normalize_agent_ref(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("agent_ref 必填".to_string());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("agent_ref 不能包含控制字符".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("local:") {
        if rest.trim().is_empty() {
            return Err("agent_ref 缺少本地卡片 id".to_string());
        }
        return Ok(format!("local:{}", rest.trim()));
    }
    if let Some(rest) = trimmed.strip_prefix("peer:") {
        let peer_id = rest.split('/').next().unwrap_or("").trim();
        if peer_id.is_empty() {
            return Err("agent_ref 缺少对端标识".to_string());
        }
        return Ok(format!("peer:{}", rest.trim()));
    }
    Ok(format!("local:{}", trimmed))
}

/// 校验 `context_id`：非空、不含控制字符、长度不超过 128。
pub fn validate_context_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("context_id 不能为空".to_string());
    }
    if trimmed.len() > MAX_CONTEXT_ID_BYTES {
        return Err(format!("context_id 长度不能超过 {MAX_CONTEXT_ID_BYTES}"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("context_id 不能包含控制字符".to_string());
    }
    Ok(trimmed.to_string())
}

/// 会话窗口 label：`win-s_` + `sha256("{agent_ref}!{context_id}")` 前 12 位 hex。
pub fn window_label(agent_ref: &str, context_id: &str) -> String {
    let digest = Sha256::digest(format!("{agent_ref}!{context_id}").as_bytes());
    let hex = hex::encode(digest);
    format!("{SESSION_WINDOW_PREFIX}{}", &hex[..12])
}

/// 副窗口 URL：`{base}/?window_role=conversation&window_label=...&agent_ref=...&context_id=...`。
pub fn conversation_window_url(base_url: &str, label: &str, target: &SessionRef) -> String {
    let mut url = url::Url::parse(base_url)
        .unwrap_or_else(|_| url::Url::parse("http://127.0.0.1").expect("固定 URL 合法"));
    url.set_path("/");
    url.set_query(None);
    url.query_pairs_mut()
        .append_pair("window_role", "conversation")
        .append_pair("window_label", label)
        .append_pair("agent_ref", &target.agent_ref)
        .append_pair("context_id", &target.context_id);
    url.to_string()
}

/// 从窗口 URL 反解会话身份（`list()` 用；不是会话窗口时返回 `None`）。
pub fn session_ref_from_url(url: &url::Url) -> Option<WindowInfo> {
    let mut label = None;
    let mut agent_ref = None;
    let mut context_id = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "window_label" => label = Some(value.to_string()),
            "agent_ref" => agent_ref = Some(value.to_string()),
            "context_id" => context_id = Some(value.to_string()),
            _ => {}
        }
    }
    match (label, agent_ref, context_id) {
        (Some(label), Some(agent_ref), Some(context_id)) if !context_id.is_empty() => {
            Some(WindowInfo {
                label,
                agent_ref,
                context_id,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 会话引用规范化与校验() {
        let s = SessionRef::new("iris", "ctx-1").unwrap();
        assert_eq!(s.agent_ref, "local:iris");
        assert_eq!(s.context_id, "ctx-1");
        assert_eq!(
            SessionRef::new("local:iris", "ctx-1").unwrap(),
            SessionRef::new("iris", "ctx-1").unwrap()
        );
        assert!(SessionRef::new("", "ctx").is_err());
        assert!(SessionRef::new("peer:abc/card", "ctx").is_ok());
        assert!(SessionRef::new("peer:/card", "ctx").is_err());
        assert!(SessionRef::new("iris", "").is_err());
        assert!(SessionRef::new("iris", &"x".repeat(129)).is_err());
        assert!(SessionRef::new("iris", "ctx\n1").is_err());
        assert!(SessionRef::new("iris", &"x".repeat(128)).is_ok());
    }

    #[test]
    fn 窗口_label_由会话身份稳定摘要() {
        let label = window_label("local:iris", "ctx-1");
        assert!(label.starts_with("win-s_"));
        assert_eq!(label.len(), "win-s_".len() + 12);
        assert_eq!(label, window_label("local:iris", "ctx-1"));
        assert_ne!(label, window_label("local:iris", "ctx-2"));
        assert_ne!(label, window_label("local:other", "ctx-1"));
    }

    #[test]
    fn 窗口_url_参数可反解() {
        let target = SessionRef::new("local:iris", "ctx/a b").unwrap();
        let label = target.label();
        let url = conversation_window_url("http://127.0.0.1:5000", &label, &target);
        let parsed = url::Url::parse(&url).unwrap();
        let pairs: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            pairs.get("window_role").map(String::as_str),
            Some("conversation")
        );
        assert_eq!(
            pairs.get("window_label").map(String::as_str),
            Some(label.as_str())
        );
        assert_eq!(
            pairs.get("agent_ref").map(String::as_str),
            Some("local:iris")
        );
        assert_eq!(pairs.get("context_id").map(String::as_str), Some("ctx/a b"));
        let info = session_ref_from_url(&parsed).expect("能反解出会话窗口信息");
        assert_eq!(info.label, label);
        assert_eq!(info.context_id, "ctx/a b");
        assert!(session_ref_from_url(&url::Url::parse("http://x/").unwrap()).is_none());
    }
}
