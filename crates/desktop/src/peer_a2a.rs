//! 对端 HTTPS 端口的 A2A 门控与远程目录。
//!
//! 对端监听器只挂两个路由：`PeerManager::peer_router()`（配对与发现）与
//! `infer::gated_agents_router`（`/agents...`）。绝不挂 `/cards`、`/infer`、
//! `/api/*`、`/khala`、`/skill`、`/boxes`、`/api/mcp`。
//!
//! 对端每次请求都按已认证的 `peer_id` 重查 ACL，算出受限工具策略与一个只属于
//! `(peer_id, context_id)` 的 scope token；对端永远拿不到宿主 `host_token` /
//! `infer_token` 或本地全权 `/api/mcp`。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::peer::PeerManager;
use crate::policy::PolicyValue;
use crate::scope::ScopeSnapshot;
use crate::state::HostState;

/// 门控中间件写在请求扩展里的已解析对端上下文。
#[derive(Debug, Clone)]
pub struct PeerRequestContext {
    /// 认证过的对端 peer_id。
    pub peer_id: String,
    /// 本次请求的 A2A 会话 id。
    pub context_id: String,
    /// 目标卡片 id（`/agents/<id>/...` 里的那段，拿不到时为空）。
    pub card_id: Option<String>,
    /// 会话标题（首条任务文本前 24 字）。
    pub title: String,
    /// 是否是发消息类请求（只有这类请求才建对端会话）。
    pub is_send: bool,
}

/// 对端 HTTPS 的 A2A 门控。
pub struct PeerAccessGate {
    state: Arc<HostState>,
    peer: PeerManager,
}

impl PeerAccessGate {
    pub fn new(state: Arc<HostState>, peer: PeerManager) -> Self {
        Self { state, peer }
    }
}

/// 把 ACL 的 `allowed_cards` 展开成具体卡片 id 集合（与 `shared=true` 取交集）。
async fn allowed_card_set(state: &HostState, acl_cards: &[String]) -> BTreeSet<String> {
    let Some(registry) = state.infer_registry.get() else {
        return BTreeSet::new();
    };
    let all_wildcard = acl_cards.iter().any(|item| item == "*");
    let mut allowed = BTreeSet::new();
    for spec in registry.list().await {
        if !spec.shared {
            continue;
        }
        if all_wildcard || acl_cards.iter().any(|item| item == &spec.id) {
            allowed.insert(spec.id);
        }
    }
    allowed
}

impl PeerAccessGate {
    /// 从已认证的对端与请求上下文拿到（或建）对端会话与 scope。
    async fn resolve_context(
        &self,
        peer_id: String,
        context: PeerRequestContext,
    ) -> Option<(PeerRequestContext, ScopeSnapshot)> {
        let acl = self.peer.acl_snapshot(&peer_id).await.ok()??;
        if !context.is_send {
            // 卡片发现类请求不建会话，但也要给一个合法 principal 与允许卡集。
            let discovery = ScopeSnapshot {
                scope_id: String::new(),
                token: String::new(),
                kind: crate::scope::ScopeKind::PeerSession {
                    conversation_id: String::new(),
                    peer_id: peer_id.clone(),
                    context_id: context.context_id.clone(),
                },
                conversation_id: String::new(),
                is_local_conversation: false,
                card_admin: false,
                tool_policy_map: acl.tool_policy.clone(),
                session_allowed: Default::default(),
                allow_delegate: false,
                default_sandbox: "default".to_string(),
                sandbox_allow: None,
            };
            return Some((context, discovery));
        }
        let tool_policy: BTreeMap<String, PolicyValue> = acl.tool_policy.clone();
        let fallback_sb = format!("peer-{}", &peer_id[..peer_id.len().min(12)]);
        let sb_name = if acl.sandbox.trim().is_empty() {
            fallback_sb
        } else {
            acl.sandbox.clone()
        };
        let sb_name = if sb_name == "default" {
            format!("peer-{}", &peer_id[..peer_id.len().min(12)])
        } else {
            sb_name
        };
        let record = self.state.conversations.find_or_create_peer(
            &peer_id,
            self.peer_name_of(&peer_id).await.as_deref(),
            &context.context_id,
            &format!("local:{}", context.card_id.as_deref().unwrap_or("iris")),
            &context.title,
        );
        let policy = crate::scope::PeerScopePolicy {
            tool_policy_map: tool_policy.clone(),
            sandbox_allow: Some(vec![sb_name.clone()]),
            default_sandbox: sb_name.clone(),
            allow_delegate: acl.allow_delegate,
        };
        let scope =
            self.state
                .ensure_peer_scope(&record.id, &peer_id, &context.context_id, policy.clone());
        let _ = self.state.apply_peer_policy(&peer_id, policy);
        // 每次请求按最新 ACL 同步任务上限。
        if let Some(registry) = self.state.infer_registry.get() {
            registry.set_principal_task_limit(&acl.principal, acl.max_running_tasks as usize);
        }
        Some((context, scope))
    }

    async fn peer_name_of(&self, peer_id: &str) -> Option<String> {
        let record = self.peer.peer_record(peer_id).await.ok()??;
        Some(record.name)
    }
}

// `&Request<Body>` 不是 Sync（body 是 `dyn HttpBody + Send`），捕获进 async 块就会
// 让 future 不满足 Send；所以手写 desugar 后的签名，先在同步阶段把要用的东西
// 拷出来再进 async。
impl infer::AgentAccessGate for PeerAccessGate {
    fn decide<'life0, 'life1, 'async_trait>(
        &'life0 self,
        request: &'life1 Request<Body>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<infer::GateDecision>> + Send + 'async_trait>,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let extracted = self.extract_request(request);
        Box::pin(async move {
            match extracted {
                Some((peer_id, context)) => self.decide_owned(peer_id, context).await,
                None => None,
            }
        })
    }
}

impl PeerAccessGate {
    /// 同步从请求里拷出对端认证结果与门控上下文（不持请求引用）。
    fn extract_request(&self, request: &Request<Body>) -> Option<(String, PeerRequestContext)> {
        let peer_id = self.peer.authenticate_peer(request.headers())?;
        let context = request.extensions().get::<PeerRequestContext>()?.clone();
        Some((peer_id, context))
    }

    /// `decide` 的异步实现（只拿已拷贝的对端与上下文，不持请求引用）。
    async fn decide_owned(
        &self,
        peer_id: String,
        context: PeerRequestContext,
    ) -> Option<infer::GateDecision> {
        let (context, scope) = self.resolve_context(peer_id, context).await?;
        let acl = self.peer.acl_snapshot(&context.peer_id).await.ok()??;
        let allowed = allowed_card_set(&self.state, &acl.allowed_cards).await;
        if allowed.is_empty() {
            return None;
        }
        let principal = infer::Principal::new(acl.principal.clone()).ok()?;
        let injection = if scope.token.is_empty() {
            infer::McpInjection::Deny
        } else {
            infer::McpInjection::ReplaceWith(vec![core::McpConfig {
                name: "peer-host".to_string(),
                url: Some(format!("{}/api/mcp", self.state.base_url)),
                authorization: Some(format!("Bearer {}", scope.token)),
                ..core::McpConfig::default()
            }])
        };
        Some(infer::GateDecision {
            principal,
            allowed_cards: Some(allowed),
            mcp_injection: injection,
            allow_parent_task_id: false,
            scope_allow_delegate: acl.allow_delegate && !scope.token.is_empty(),
        })
    }
}

/// 远程智能体目录：给 infer 的 `agent_list` / `delegate` 提供已配对对端的卡片。
pub struct PeerDirectory {
    peer: PeerManager,
    /// 各对端已验证卡片列表缓存：`peer_id -> (base_url, 卡片) `。
    cache: std::sync::Mutex<BTreeMap<String, Vec<CachedPeerCard>>>,
}

/// 缓存的远端卡条目。
#[derive(Debug, Clone)]
pub struct CachedPeerCard {
    /// 卡片 id。
    pub card_id: String,
    /// 卡片名。
    pub name: String,
    /// 卡片描述。
    pub description: String,
    /// 已验证的对端基址。
    pub base_url: String,
}

impl PeerDirectory {
    pub fn new(peer: PeerManager) -> Arc<Self> {
        Arc::new(Self {
            peer,
            cache: std::sync::Mutex::new(BTreeMap::new()),
        })
    }

    /// 刷新一个对端的卡片缓存（2 秒超时，不阻塞长期）。
    pub async fn refresh_peer(&self, peer_id: &str) {
        let Ok(client) = self.peer.peer_client(peer_id).await else {
            return;
        };
        let Some(base_url) = self.peer.base_url(peer_id).await else {
            return;
        };
        let base_url = base_url.trim_end_matches('/').to_string();
        let url = format!("{base_url}/agents");
        let request = client.get(&url).timeout(std::time::Duration::from_secs(2));
        let Ok(Some(token)) = self.peer.outbound_token(peer_id).await else {
            return;
        };
        let response = match request.bearer_auth(token).send().await {
            Ok(response) if response.status().is_success() => response,
            _ => return,
        };
        let Ok(value) = response.json::<Value>().await else {
            return;
        };
        let mut cards = Vec::new();
        for item in value.as_array().into_iter().flatten() {
            let card_id = card_id_from_interfaces(item);
            let Some(card_id) = card_id else {
                continue;
            };
            cards.push(CachedPeerCard {
                card_id,
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                description: item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                base_url: base_url.clone(),
            });
        }
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(peer_id.to_string(), cards);
        }
    }

    /// 刷新全部已配对对端（清理已解绑对端的残留条目）。
    pub async fn refresh_all(&self) {
        let Ok(peers) = self.peer.list_paired_peers().await else {
            return;
        };
        let valid_ids: std::collections::BTreeSet<String> = peers
            .iter()
            .map(|record| record.peer_id.clone())
            .collect();
        for record in &peers {
            self.refresh_peer(&record.peer_id).await;
        }
        if let Ok(mut cache) = self.cache.lock() {
            cache.retain(|peer_id, _| valid_ids.contains(peer_id));
        }
    }

    /// 启动后台目录刷新：立即刷一次，随后订阅配对变更事件并每 60 秒周期同步。
    pub fn spawn_cache_refresher(self: &Arc<Self>, shutdown: core::Cancel) {
        let this = Arc::clone(self);
        let mut events = this.peer.subscribe_events();
        tokio::spawn(async move {
            this.refresh_all().await;
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    event = events.recv() => {
                        match event {
                            Ok(payload) if payload.contains("peers_changed") => this.refresh_all().await,
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => this.refresh_all().await,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    _ = ticker.tick() => this.refresh_all().await,
                }
            }
        });
    }
}

/// 从卡片的 `supportedInterfaces` 里取卡片 id（`.../agents/<id>/jsonrpc`）。
fn card_id_from_interfaces(card: &Value) -> Option<String> {
    let list = card
        .get("supportedInterfaces")
        .or_else(|| card.get("supported_interfaces"))?
        .as_array()?;
    for interface in list {
        let url = interface
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some((_, rest)) = url.split_once("/agents/") else {
            continue;
        };
        let id = rest.split('/').next().unwrap_or_default();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    None
}

#[async_trait]
impl infer::RemoteAgentDirectory for PeerDirectory {
    async fn list_remote(
        &self,
        principal: &str,
        query: Option<&str>,
    ) -> Vec<infer::RemoteAgentEntry> {
        // 对端主体未经同意不得经本机中继到其他对端（防跳板）。
        if let Some(peer_id) = principal.strip_prefix("peer:") {
            let relay = self
                .peer
                .acl_snapshot(peer_id)
                .await
                .ok()
                .flatten()
                .is_some_and(|acl| acl.allow_peer_relay);
            if !relay {
                return Vec::new();
            }
        }
        let cached: BTreeMap<String, Vec<CachedPeerCard>> = self
            .cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let needle = query.map(|text| text.to_lowercase());
        let mut out = Vec::new();
        for (peer_id, cards) in cached {
            for card in cards {
                if let Some(needle) = &needle
                    && !card.name.to_lowercase().contains(needle)
                    && !card.card_id.to_lowercase().contains(needle)
                    && !card.description.to_lowercase().contains(needle)
                {
                    continue;
                }
                out.push(infer::RemoteAgentEntry {
                    agent_ref: format!("peer:{peer_id}/{}", card.card_id),
                    name: card.name,
                    description: card.description,
                    peer_id: Some(peer_id.clone()),
                    online: true,
                });
            }
        }
        out
    }

    async fn resolve_remote_connection(
        &self,
        agent_ref: &str,
        principal: &str,
    ) -> Option<infer::RemoteAgentConnection> {
        // 只接受规范 `peer:<peer_id>/<card_id>`，拒绝裸地址或任意 URL。
        let rest = agent_ref.strip_prefix("peer:")?;
        let (peer_id, card_id) = rest.split_once('/')?;
        if peer_id.is_empty()
            || card_id.is_empty()
            || card_id.contains('/')
            || card_id.contains(':')
        {
            return None;
        }
        if let Some(asker) = principal.strip_prefix("peer:") {
            let relay = self
                .peer
                .acl_snapshot(asker)
                .await
                .ok()
                .flatten()
                .is_some_and(|acl| acl.allow_peer_relay);
            if !relay {
                return None;
            }
        }
        let Some(client) = self.peer.peer_client(peer_id).await.ok() else {
            eprintln!("远端目录：构造对端客户端失败 {peer_id}");
            return None;
        };
        let Some(base_url) = self.peer.base_url(peer_id).await else {
            eprintln!("远端目录：对端地址缺失 {peer_id}");
            return None;
        };
        let base_url = base_url.trim_end_matches('/').to_string();
        let Some(token) = self.peer.outbound_token(peer_id).await.ok().flatten() else {
            eprintln!("远端目录：缺少出站令牌 {peer_id}");
            return None;
        };
        // 对端卡片的 `.well-known/agent-card.json` 受 Bearer 鉴权保护；
        // `core::a2a::resolve_card_with_client` 内部解析器不带请求头，必须在这里显式带 token 拉取。
        let card_url = format!("{base_url}/agents/{card_id}/.well-known/agent-card.json");
        let card_response = match client
            .get(&card_url)
            .bearer_auth(&token)
            .timeout(std::time::Duration::from_secs(8))
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                eprintln!("远端目录：拉取对端卡片失败 {peer_id}/{card_id}: {error}");
                return None;
            }
        };
        if !card_response.status().is_success() {
            eprintln!(
                "远端目录：对端卡片返回非 200 {peer_id}/{card_id}: HTTP {}",
                card_response.status()
            );
            return None;
        }
        let card: ::a2a::AgentCard = match card_response.json().await {
            Ok(card) => card,
            Err(error) => {
                eprintln!("远端目录：解析对端卡片失败 {peer_id}/{card_id}: {error}");
                return None;
            }
        };
        // 接口 origin 强制重写为已验证 base_url。
        let card = crate::turn::rewrite_card_origin_public(&card, &base_url, card_id);
        Some(infer::RemoteAgentConnection {
            card,
            bearer: Some(token),
            client,
            base_url,
        })
    }
}

/// 从 `/agents/<id>/...` 路径里取目标卡片 id。
fn card_id_from_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/agents/")?;
    let id = rest.split('/').next()?;
    if id.is_empty() || id.starts_with('.') {
        None
    } else {
        Some(id.to_string())
    }
}

/// 从请求体里读（或生成）`contextId`，并取首条消息文本作标题。
///
/// 返回 `(context_id, title, 重写后的 body)`（不需要改 body 时为 `None`）。
fn extract_context(body: &[u8]) -> (Option<String>, String, Option<Vec<u8>>) {
    let Ok(mut value) = serde_json::from_slice::<Value>(body) else {
        return (None, String::new(), None);
    };
    let title = extract_title(&value);
    let existing = value
        .get("params")
        .and_then(|params| params.get("message"))
        .and_then(|message| message.get("contextId"))
        .or_else(|| {
            value
                .get("message")
                .and_then(|message| message.get("contextId"))
        })
        .or_else(|| value.get("contextId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    if let Some(context_id) = existing {
        return (Some(context_id), title, None);
    }
    // 为空：生成随机 hex 并写回 body。
    let fresh = crate::scope::random_hex(16);
    let target = if value.get("method").is_some() {
        value
            .get_mut("params")
            .and_then(|params| params.get_mut("message"))
            .and_then(|message| message.as_object_mut())
    } else if value.get("message").is_some() {
        value
            .get_mut("message")
            .and_then(|message| message.as_object_mut())
    } else {
        value.as_object_mut()
    };
    if let Some(object) = target {
        object.insert("contextId".to_string(), Value::String(fresh.clone()));
    }
    let rewritten = serde_json::to_vec(&value).ok();
    (Some(fresh), title, rewritten)
}

/// 取首条消息的文本（作对端会话标题）。
fn extract_title(value: &Value) -> String {
    let Some(message) = value
        .get("params")
        .and_then(|params| params.get("message"))
        .or_else(|| value.get("message"))
    else {
        return String::new();
    };
    let Some(parts) = message.get("parts").and_then(Value::as_array) else {
        return String::new();
    };
    let mut text = String::new();
    for part in parts {
        if let Some(chunk) = part.get("text").and_then(Value::as_str) {
            text.push_str(chunk);
        }
    }
    text.chars().take(24).collect()
}

/// 最外层中间件：认证对端、确保 `contextId` 存在并写回 body，并把上下文
/// 放进请求扩展供 `PeerAccessGate::decide` 读取。
///
/// 不通过认证的请求直接 401（配对路由不经过这里，见 `build_peer_router`）。
async fn peer_context_middleware(
    State(gate): State<Arc<PeerAccessGate>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    if !path.starts_with("/agents") && path != "/.well-known/agent-card.json" {
        // 对端端口只有 `/agents...` 与根卡片；其余路径一律 404
        // （否则会落到门控 router 的 fallback 并返回 401，语义不清）。
        return (StatusCode::NOT_FOUND, "没有这个端点").into_response();
    }
    let Some(peer_id) = gate.peer.authenticate_peer(request.headers()) else {
        return (StatusCode::UNAUTHORIZED, "需要对端 Bearer 凭据").into_response();
    };
    let card_id = card_id_from_path(&path);
    let is_send = path.ends_with("/jsonrpc")
        || path.ends_with("/rest")
        || path.ends_with("/message:send")
        || path.ends_with("/message:stream");
    if request.method() == axum::http::Method::POST {
        let (parts, body) = request.into_parts();
        let Ok(bytes) = axum::body::to_bytes(body, 4 * 1024 * 1024).await else {
            return (StatusCode::PAYLOAD_TOO_LARGE, "请求体过大").into_response();
        };
        let (context_id, title, rewritten) = extract_context(&bytes);
        let body = match rewritten {
            Some(bytes) => Body::from(bytes),
            None => Body::from(bytes),
        };
        let context_id = context_id.unwrap_or_else(|| format!("discovery-{peer_id}"));
        let mut request = Request::from_parts(parts, body);
        request.extensions_mut().insert(PeerRequestContext {
            peer_id,
            context_id,
            card_id,
            title,
            is_send,
        });
        return next.run(request).await;
    }
    let context = PeerRequestContext {
        peer_id: peer_id.clone(),
        context_id: format!("discovery-{peer_id}"),
        card_id,
        title: String::new(),
        is_send: false,
    };
    let mut request = request;
    request.extensions_mut().insert(context);
    next.run(request).await
}

/// 组装对端 HTTPS 端口路由：只挂配对/发现路由与门控 A2A 路由。
pub fn build_peer_router(state: Arc<HostState>, peer: PeerManager) -> Router {
    let gate = Arc::new(PeerAccessGate::new(Arc::clone(&state), peer.clone()));
    let registry = state.infer_registry.get().cloned();
    let mut router = peer.peer_router();
    if let Some(registry) = registry {
        let gated = infer::gated_agents_router(registry, gate.clone(), peer.public_base());
        router = router.merge(gated.layer(middleware::from_fn_with_state(
            gate.clone(),
            peer_context_middleware,
        )));
    }
    router
}
