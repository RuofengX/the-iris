//! 宿主共享状态：配置、会话、待审批、归档、本机工具与各模块端点。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::config::{AppConfig, load, save};
use crate::local_tools::LocalTools;
use crate::memory::Memory;
use crate::policy::PolicyValue;
use crate::session::{PendingApprovals, SessionFile, load as load_session, save as save_session};

/// 一条推给前端的 SSE 事件。
#[derive(Debug, Clone)]
pub struct TurnEvent {
    /// 事件名（`reasoning` / `text` / `tool` / `done` / `error`）。
    pub event: String,
    /// 事件负载。
    pub data: Value,
}

/// 宿主共享状态。
pub struct HostState {
    /// 数据目录。
    pub dir: PathBuf,
    /// 应用配置（`config.json`）。
    config: Mutex<AppConfig>,
    /// 会话文件（`session.json`）。
    session: Mutex<SessionFile>,
    /// 待审批项。
    pub pending: PendingApprovals,
    /// 上下文归档。
    pub memory: Arc<Memory>,
    /// 本机工具。
    pub local: LocalTools,
    /// 本机工作目录。
    pub workspace_root: PathBuf,
    /// 当前回合的 SSE 发送端（单会话，同一时刻只有一轮）。
    turn: Mutex<Option<UnboundedSender<TurnEvent>>>,
    /// 当前回合的取消令牌。
    turn_cancel: Mutex<Option<core::Cancel>>,
    /// 回合代次：每次新回合开始或清空会话时递增，防止旧回合晚到结果覆盖新会话。
    turn_epoch: std::sync::atomic::AtomicU64,
    /// 当前回合正在构造的助手消息（文本、思考与工具片段都在这里累积）。
    turn_assistant: Mutex<Option<crate::session::ChatMessage>>,
    /// 本轮会话级「始终允许」的工具集合（重启失效）。
    session_allowed: Mutex<Vec<String>>,
    /// 工具调用序号。
    next_call: AtomicU64,
    /// 审批序号。
    next_approval: AtomicU64,
    /// 后端运行状态。
    running: AtomicBool,
    /// 后端错误。
    runtime_error: Mutex<Option<String>>,
    /// 对外地址（`http://127.0.0.1:<port>`）。
    pub base_url: String,
    /// 各模块 Bearer 凭据（只在内存）。
    pub infer_token: String,
    /// 宿主聚合 MCP 端点的凭据。
    pub host_token: String,
    /// skill 端点凭据。
    pub skill_token: String,
    /// khala 读端点凭据。
    pub khala_read_token: String,
    /// khala 写端点凭据。
    pub khala_write_token: String,
    /// boxes 端点凭据。
    pub boxes_token: String,
    /// boxes 沙箱服务（沙箱管理用）。
    pub boxes_service: Arc<boxes::service::Service>,
    /// 上游 MCP 工具缓存：服务器名 → 工具定义（rmcp 原始定义）。
    pub upstream_defs: Mutex<BTreeMap<String, Vec<UpstreamTool>>>,
    /// 宿主聚合 MCP 端点的 service（只建一次，会话留在它的 `LocalSessionManager` 里）。
    pub host_mcp: std::sync::OnceLock<Arc<HostMcpService>>,
}

/// 宿主聚合 MCP 端点的 service 类型。
pub type HostMcpService = rmcp::transport::streamable_http_server::StreamableHttpService<
    crate::agent_mcp::HostHandler,
    rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
>;

/// 从上游 MCP 取回的一条工具定义。
#[derive(Debug, Clone)]
pub struct UpstreamTool {
    /// 上游服务器名（`skill` / `khala-read` / `khala-write` / `boxes`）。
    pub server: String,
    /// 工具在模型侧的名字（对 sandbox 工具就是原名）。
    pub name: String,
    /// 工具描述。
    pub description: String,
    /// 输入 schema。
    pub schema: Value,
}

impl HostState {
    /// 新建共享状态。
    pub fn new(
        dir: PathBuf,
        base_url: String,
        tokens: Tokens,
        boxes_service: Arc<boxes::service::Service>,
    ) -> Arc<Self> {
        let config = load(&dir);
        let workspace_root = if config.workspace_root.trim().is_empty() {
            dir.join("workspace")
        } else {
            core::config::expand_home(&config.workspace_root)
        };
        let session = load_session(&dir);
        Arc::new(Self {
            dir: dir.clone(),
            config: Mutex::new(config),
            session: Mutex::new(session),
            pending: PendingApprovals::default(),
            memory: Arc::new(Memory::new(dir.clone())),
            local: LocalTools::new(workspace_root.clone()),
            workspace_root,
            turn: Mutex::new(None),
            turn_cancel: Mutex::new(None),
            turn_epoch: std::sync::atomic::AtomicU64::new(0),
            turn_assistant: Mutex::new(None),
            session_allowed: Mutex::new(Vec::new()),
            next_call: AtomicU64::new(1),
            next_approval: AtomicU64::new(1),
            running: AtomicBool::new(true),
            runtime_error: Mutex::new(None),
            base_url,
            infer_token: tokens.infer,
            host_token: tokens.host,
            skill_token: tokens.skill,
            khala_read_token: tokens.khala_read,
            khala_write_token: tokens.khala_write,
            boxes_token: tokens.boxes,
            boxes_service,
            upstream_defs: Mutex::new(BTreeMap::new()),
            host_mcp: std::sync::OnceLock::new(),
        })
    }

    /// 读一份配置快照。
    pub fn config_snapshot(&self) -> AppConfig {
        self.config
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 保存配置。
    pub fn save_config(&self, config: AppConfig) -> Result<(), String> {
        save(&self.dir, &config).map_err(|error| format!("写配置失败: {error}"))?;
        *self
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = config;
        Ok(())
    }

    /// 会话快照。
    pub fn session_snapshot(&self) -> SessionFile {
        self.session
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 写会话并落盘。
    pub fn save_session(&self, session: SessionFile) -> Result<(), String> {
        save_session(&self.dir, &session).map_err(|error| format!("写会话失败: {error}"))?;
        *self
            .session
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = session;
        Ok(())
    }

    /// 设置当前回合的 SSE 发送端与取消令牌。
    pub fn begin_turn(&self, sender: UnboundedSender<TurnEvent>, cancel: core::Cancel) {
        self.turn_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.turn.lock().unwrap_or_else(|error| error.into_inner()) = Some(sender);
        *self
            .turn_cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(cancel);
    }

    /// 取当前回合的发送端。
    pub fn turn_sender(&self) -> Option<UnboundedSender<TurnEvent>> {
        self.turn
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 结束当前回合。
    pub fn end_turn(&self) {
        *self.turn.lock().unwrap_or_else(|error| error.into_inner()) = None;
        *self
            .turn_cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    /// 取当前回合的取消令牌。
    pub fn turn_cancel(&self) -> Option<core::Cancel> {
        self.turn_cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 推一条事件给前端。
    pub fn emit(&self, event: &str, data: Value) {
        if let Some(sender) = self.turn_sender() {
            let send_result = sender.send(TurnEvent {
                event: event.to_string(),
                data,
            });
            // 前端关页/刷新导致 SSE 通道关闭：立刻取消后台回合并拒绝所有挂起审批，
            // 不让模型在无人接收结果的情况下继续空跑。
            if send_result.is_err() && event != "done" && event != "error" {
                if let Some(cancel) = self.turn_cancel() {
                    cancel.cancel();
        }
                self.pending.deny_all();
            }
        }
    }

    /// 当前回合代次。
    pub fn current_turn_epoch(&self) -> u64 {
        self.turn_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 清空会话/取消时使旧回合失效并清掉句柄（不动已持久化文件）。
    pub fn invalidate_turn(&self) {
        self.turn_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.end_turn();
        *self
            .turn_assistant
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    /// 开始一条新的助手消息。
    pub fn begin_assistant(&self, id: String) {
        *self
            .turn_assistant
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(crate::session::ChatMessage {
            id,
            role: "assistant".to_string(),
            parts: Vec::new(),
        });
    }

    /// 取当前助手消息的快照。
    pub fn assistant_snapshot(&self) -> Option<crate::session::ChatMessage> {
        self.turn_assistant
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 往当前助手消息追加一段文本（同类型相邻合并）。
    pub fn push_text(&self, kind: &str, delta: &str) {
        let mut guard = self
            .turn_assistant
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(message) = guard.as_mut() else {
            return;
        };
        match (kind, message.parts.last_mut()) {
            ("text", Some(crate::session::MessagePart::Text { text })) => text.push_str(delta),
            ("reasoning", Some(crate::session::MessagePart::Reasoning { text })) => {
                text.push_str(delta)
            }
            ("text", _) => message.parts.push(crate::session::MessagePart::Text {
                text: delta.to_string(),
            }),
            ("reasoning", _) => message.parts.push(crate::session::MessagePart::Reasoning {
                    text: delta.to_string(),
                }),
            _ => {}
        }
    }

    /// 覆盖当前助手消息里的文本 / 思考整段（服务端 Replace 更新）。
    pub fn replace_text(&self, kind: &str, text: String) {
        let mut guard = self
            .turn_assistant
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(message) = guard.as_mut() else {
            return;
        };
        match kind {
            "text" => {
                if let Some(crate::session::MessagePart::Text { text: slot }) =
                    message.parts.last_mut()
                {
                    *slot = text;
                } else {
                    message
                        .parts
                        .push(crate::session::MessagePart::Text { text });
                }
            }
            "reasoning" => {
                if let Some(crate::session::MessagePart::Reasoning { text: slot }) =
                    message.parts.last_mut()
                {
                    *slot = text;
                } else {
                    message
                        .parts
                        .push(crate::session::MessagePart::Reasoning { text });
                }
            }
            _ => {}
        }
    }

    /// 按工具调用 id 新建或更新一个工具片段。
    pub fn upsert_tool(&self, id: &str, update: ToolUpdate) {
        let mut guard = self
            .turn_assistant
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(message) = guard.as_mut() else {
            return;
        };
        if let Some(crate::session::MessagePart::Tool {
            name,
            input,
            state,
            output,
            error_text,
            approval,
            ..
        }) = message.parts.iter_mut().find(|part| {
            matches!(part, crate::session::MessagePart::Tool { id: existing, .. } if existing == id)
        }) {
            if let Some(next) = update.name {
                *name = next;
            }
            if let Some(next) = update.input {
                *input = next;
            }
            if let Some(next) = update.state {
                *state = next;
            }
            if let Some(next) = update.output {
                *output = Some(next);
            }
            if let Some(next) = update.error_text {
                *error_text = Some(next);
            }
            if let Some(next) = update.approval {
                *approval = Some(next);
            }
            return;
        }
        message.parts.push(crate::session::MessagePart::Tool {
            id: id.to_string(),
            name: update.name.unwrap_or_else(|| id.to_string()),
            input: update.input.unwrap_or(Value::Null),
            state: update
                .state
                .unwrap_or(crate::session::ToolState::InputAvailable),
            output: update.output,
            error_text: update.error_text,
            approval: update.approval,
        });
    }

    /// 结束当前助手消息：返回整条消息并清空缓冲。
    pub fn take_assistant(&self) -> Option<crate::session::ChatMessage> {
        self.turn_assistant
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    /// 下一个工具调用 id。
    pub fn next_call_id(&self) -> String {
        format!("call_{}", self.next_call.fetch_add(1, Ordering::Relaxed))
    }

    /// 下一个审批 id。
    pub fn next_approval_id(&self) -> String {
        format!("ap_{}", self.next_approval.fetch_add(1, Ordering::Relaxed))
    }

    /// 当前工具是否在本会话被「始终允许」。
    pub fn is_session_allowed(&self, tool: &str) -> bool {
        self.session_allowed
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .any(|name| name == tool)
    }

    /// 记下会话级「始终允许」。
    pub fn allow_session(&self, tool: &str) {
        let mut list = self
            .session_allowed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !list.iter().any(|name| name == tool) {
            list.push(tool.to_string());
        }
    }

    /// 设置后端运行状态。
    pub fn set_runtime(&self, running: bool, error: Option<String>) {
        self.running.store(running, Ordering::Relaxed);
        *self
            .runtime_error
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = error;
    }

    /// 后端运行状态。
    pub fn runtime(&self) -> (bool, Option<String>) {
        (
            self.running.load(Ordering::Relaxed),
            self.runtime_error
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone(),
        )
    }

    /// 当前策略值（查 `config.policy`）。
    pub fn policy_for(&self, tool: &str) -> PolicyValue {
        self.config_snapshot().policy.value_for(tool)
    }
}

/// 工具片段的一次更新（只给有值的字段）。
#[derive(Debug, Clone, Default)]
pub struct ToolUpdate {
    pub name: Option<String>,
    pub input: Option<Value>,
    pub state: Option<crate::session::ToolState>,
    pub output: Option<Value>,
    pub error_text: Option<String>,
    pub approval: Option<crate::session::Approval>,
}

/// 各模块的内存 Bearer 凭据。
#[derive(Debug, Clone)]
pub struct Tokens {
    pub infer: String,
    pub host: String,
    pub skill: String,
    pub khala_read: String,
    pub khala_write: String,
    pub boxes: String,
}
