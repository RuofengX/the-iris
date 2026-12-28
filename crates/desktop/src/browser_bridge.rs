//! 浏览器模块与宿主会话作用域/审批账本的桥接（主线程总装接线用）。
//!
//! - `BrowserScopeResolver`：把 Bearer `scope_token` 或界面 `conversation_id` 解析成
//!   浏览器模块的 `BrowserScopeInfo`（含按该 scope 实时策略取值的 `policy_for`）。
//! - `BrowserApprover`：把浏览器模块里 `ask` 工具的审批请求桥接到宿主统一的
//!   会话内审批卡（`HostState::request_browser_approval`），结果回到浏览器工具。

use std::sync::Arc;

use serde_json::Value;

use crate::browser::{BrowserApprover, BrowserScopeInfo, BrowserScopeResolver};
use crate::policy::PolicyValue;
use crate::state::HostState;

/// 宿主作用域 → 浏览器作用域桥接器（可同时当 resolver 与 approver 使用）。
pub struct BrowserBridge {
    state: Arc<HostState>,
}

impl BrowserBridge {
    pub fn new(state: Arc<HostState>) -> Self {
        Self { state }
    }

    fn info_from(
        &self,
        scope_id: String,
        token: String,
        is_local_conversation: bool,
    ) -> BrowserScopeInfo {
        let registry = Arc::clone(&self.state.scope_registry);
        BrowserScopeInfo {
            scope_id,
            is_local_conversation,
            policy_for: Arc::new(move |tool: &str| {
                registry
                    .policy_for_token(&token, tool)
                    .unwrap_or(PolicyValue::Off)
            }),
        }
    }
}

impl BrowserScopeResolver for BrowserBridge {
    fn resolve(&self, token: &str) -> Option<BrowserScopeInfo> {
        let snap = self.state.scope_registry.lookup_token(token)?;
        Some(self.info_from(snap.scope_id, token.to_string(), snap.is_local_conversation))
    }

    fn resolve_conversation(&self, conversation_id: &str) -> Option<BrowserScopeInfo> {
        if let Some(snap) = self
            .state
            .scope_registry
            .lookup_conversation(conversation_id)
            && snap.is_local_conversation
        {
            return Some(self.info_from(snap.scope_id, snap.token, true));
        }
        // 新建会话还没跑过一轮对话时，打开浏览器面板前补建本地 scope。
        if self.state.conversations.get(conversation_id).is_some() {
            let snap = self.state.ensure_local_scope(conversation_id);
            return Some(self.info_from(snap.scope_id, snap.token, true));
        }
        // 副窗口（子会话/统一上下文视图）传的是底层 context_id：为其建立独立上下文 scope，
        // 使每个会话窗口拥有自己的浏览器实例与作用域（策略仍按默认本机策略集，不升权）。
        if !conversation_id.is_empty()
            && conversation_id.len() <= 128
            && !conversation_id.chars().any(char::is_control)
        {
            let snap = self.state.ensure_context_scope(conversation_id);
            return Some(self.info_from(snap.scope_id, snap.token, true));
        }
        None
    }
}

impl BrowserApprover for BrowserBridge {
    fn ask<'a>(
        &'a self,
        scope_id: &'a str,
        tool: &'a str,
        input: &'a Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            self.state
                .request_browser_approval(scope_id, tool, input)
                .await
        })
    }

    fn ask_with_id<'a>(
        &'a self,
        scope_id: &'a str,
        call_id: &'a str,
        tool: &'a str,
        input: &'a Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = (bool, bool)> + Send + 'a>> {
        Box::pin(async move {
            let approved = self
                .state
                .request_browser_approval_with_id(scope_id, Some(call_id), tool, input)
                .await;
            (approved, true)
        })
    }
}
