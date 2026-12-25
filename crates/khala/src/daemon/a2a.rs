//! khala 作为 A2A 客户端的节点派发器：一次节点尝试 = 一个 A2A task。
//!
//! # 复用什么
//!
//! 协议类型来自官方 `a2a-lf`，客户端与传输来自 `a2a-client-lf`；流式/轮询两条
//! 路径、事件累积、取消守护与 `CancelTask` 全部用 `core::a2a::call`。本模块只
//! 补 khala 需要的三件事：
//!
//! - 把 `khala.*` metadata 带进消息与请求；
//! - 把 `core::a2a::Reply` 的终态映射成 [`DispatchOutcome`]；
//! - 从远端终态 metadata 的 `iris.usage` 读回用量。
//!
//! # 传输按平台分
//!
//! - Unix：只走 `IRIS_KHALA__A2A__SOCKET` 指向的本机 UDS，不做鉴权（
//!   `resolve_card_over_socket` / `client_from_card_over_socket`）。
//! - 非 Unix（Windows）：没有 UDS，走 `IRIS_KHALA__A2A__BASE_URL` 指向的 infer
//!   回环 HTTP 入口（带 `IRIS_KHALA__A2A__TOKEN` 的 Bearer 凭据）；`card_url` 里的
//!   host 按既有约定忽略，只取卡片路径拼到 `base_url` 上。
//!
//! 用量：khala 从终态 status update、Task 快照与 artifact 的 metadata 读
//! `iris.usage`（rig `Usage` 的 JSON）；其中 infer 写在终态 status update 与答案
//! artifact 的 metadata 里，普通任务快照没有这个键。缺键或解析失败就当作用量
//! 未上报（默认值），不把一次成功调用变成失败。

use std::collections::HashMap;
use std::sync::Arc;

use ::a2a::{AgentCard, Message, Part, Role as A2aRole, StreamResponse, Task, TaskState};
use a2a_client::{A2AClient, Transport};
#[cfg(unix)]
use core::a2a::{client_from_card_over_socket, resolve_card_over_socket};
#[cfg(not(unix))]
use core::a2a::{client_from_card, resolve_card};
use core::a2a::{Call, CallError, Reply};
use core::protocol::{META_MCP, META_USAGE};
use rig_core::completion::Usage;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::config::A2aConfig;
use crate::graph::{DispatchOutcome, NodeTask};

/// A2A 节点派发器。
#[derive(Clone)]
pub struct A2aDispatcher {
    inner: Arc<Inner>,
}

struct Inner {
    config: A2aConfig,
    cards: Mutex<HashMap<String, AgentCard>>,
}

impl A2aDispatcher {
    /// 用 A2A 配置建派发器。
    pub fn new(config: A2aConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                cards: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// 派发一次节点尝试；失败变成 `DispatchOutcome::Failed`，不 panic。
    pub async fn dispatch(&self, task: NodeTask) -> DispatchOutcome {
        self.try_dispatch(task)
            .await
            .unwrap_or_else(|note| DispatchOutcome::Failed {
                note,
                usage: Usage::default(),
            })
    }

    async fn try_dispatch(&self, task: NodeTask) -> Result<DispatchOutcome, String> {
        let card_url = if task.agent.card_url.trim().is_empty() {
            "http://localhost".to_string()
        } else {
            task.agent.card_url.trim().to_string()
        };
        let card = self.card_for(&card_url).await?;
        let client: Arc<A2AClient<Box<dyn Transport>>> = Arc::new(self.client_for(&card).await?);
        let mut message = Message::new(A2aRole::User, vec![Part::text(task.input.clone())]);
        // A2A contextId 只使用本次尝试的随机会话 id（持久化在图节点里），
        // 不携带图 id，避免拿到会话 id 就能反推出可写图凭据。
        message.context_id = Some(attempt_context_id(&task));
        // 消息上的 metadata 只放非敏感节点尝试信息；凭据与节点 MCP 只走在请求
        // metadata，不会进 Task.history。
        message.metadata = Some(khala_lineage_metadata(&task));
        let request = Call::new(message)
            .streaming(card.capabilities.streaming == Some(true))
            .metadata(Some(khala_metadata(&task)))
            .cancel(task.cancel.clone());
        let mut usage = Usage::default();
        let reply = core::a2a::call(&client, request, |event| {
            if let Some(reported) = event_usage(event) {
                usage = reported;
            }
        })
        .await;
        Ok(match reply {
            Ok(reply) => reply_outcome(reply, usage),
            Err(CallError::Cancelled) => DispatchOutcome::Cancelled { usage },
            Err(error @ CallError::CancelUnconfirmed(_)) => DispatchOutcome::CancelUnconfirmed {
                note: error.to_string(),
                usage,
            },
            Err(error) => DispatchOutcome::Failed {
                note: error.to_string(),
                usage,
            },
        })
    }

    /// 按卡片建 A2A 客户端：Unix 走本机 UDS，非 Unix 走回环 HTTP（带 Bearer 凭据）。
    async fn client_for(&self, card: &AgentCard) -> Result<A2AClient<Box<dyn Transport>>, String> {
        #[cfg(unix)]
        {
            let socket = self.inner.config.socket_path();
            client_from_card_over_socket(card, &socket)
                .await
                .map_err(|error| format!("建立 A2A 客户端失败：{error}"))
        }
        #[cfg(not(unix))]
        {
            let bearer = self.inner.config.bearer();
            client_from_card(card, bearer.as_deref())
                .await
                .map_err(|error| format!("建立 A2A 客户端失败：{error}"))
        }
    }

    async fn card_for(&self, url: &str) -> Result<AgentCard, String> {
        if let Some(card) = self.inner.cards.lock().await.get(url).cloned() {
            return Ok(card);
        }
        let base = url.trim_end_matches('/');
        let base = base
            .strip_suffix("/.well-known/agent-card.json")
            .unwrap_or(base);
        #[cfg(unix)]
        let card = {
            let socket = self.inner.config.socket_path();
            resolve_card_over_socket(base, &socket)
                .await
                .map_err(|error| format!("获取 AgentCard 失败（{url}）：{error}"))?
        };
        #[cfg(not(unix))]
        let card = {
            let base = self.remote_card_base(base)?;
            let bearer = self.inner.config.bearer();
            resolve_card(&base, bearer.as_deref())
                .await
                .map_err(|error| format!("获取 AgentCard 失败（{base}）：{error}"))?
        };
        self.inner
            .cards
            .lock()
            .await
            .insert(url.to_string(), card.clone());
        Ok(card)
    }

    /// 非 Unix：把图里存的卡片引用拼成 infer 回环 HTTP 入口上的卡片基址。
    ///
    /// `card_url` 是卡片路径（host 按既有约定忽略），例如 `/agents/planner` 或
    /// `http://localhost/agents/test`；空或 `/` 指根卡片。`base_url` 是 infer 入口
    /// 基址（例如 `http://127.0.0.1:4720/infer`）。
    #[cfg(not(unix))]
    fn remote_card_base(&self, card_url: &str) -> Result<String, String> {
        let base_url = self.inner.config.base_url().ok_or_else(|| {
            "非 Unix 下必须配置 A2A 回环 HTTP 基址（IRIS_KHALA__A2A__BASE_URL，例如 http://127.0.0.1:4720/infer）".to_string()
        })?;
        let path = card_url_path(card_url);
        let path = path.trim_start_matches('/').trim_end_matches('/');
        let root = base_url.trim_end_matches('/');
        Ok(if path.is_empty() {
            root.to_string()
        } else {
            format!("{root}/{path}")
        })
    }
}

/// 取卡片引用的路径部分：带 scheme 时只要 path，不带时原样，空串表示根卡片。
#[cfg(not(unix))]
fn card_url_path(card_url: &str) -> &str {
    let card_url = card_url.trim();
    let Some((_, rest)) = card_url.split_once("://") else {
        return card_url;
    };
    match rest.find('/') {
        Some(index) => &rest[index..],
        None => "",
    }
}

/// 本次尝试的 A2A contextId：优先用图节点持久化的随机会话 id，
/// 缺失时现场生成随机值；两者都不含图 id。
fn attempt_context_id(task: &NodeTask) -> String {
    if task.node.attempt_session.is_empty() {
        crate::util::random_hex(16)
    } else {
        task.node.attempt_session.clone()
    }
}

/// 请求 metadata 里的节点尝试信息与 `iris.mcp` 节点作用域 MCP 描述。
///
/// 图 id 是写 capability，不写进 A2A metadata（也不写进消息 metadata 与
/// contextId）。`iris.mcp` 指向本次尝试自己的 Streamable HTTP MCP 端点：Unix 走
/// 随机 Unix 套接字（路径即凭据），非 Unix 走回环 TCP（Bearer 凭据），都不启动
/// stdio 子进程。
fn khala_metadata(task: &NodeTask) -> HashMap<String, Value> {
    let mut metadata = khala_lineage_metadata(task);
    if !task.endpoint.is_null() {
        metadata.insert("khala.node_mcp".to_string(), task.endpoint.clone());
        metadata.insert(
            "khala.graph_token".to_string(),
            serde_json::json!(task.token),
        );
        if let Some(server) = node_mcp_server(&task.endpoint) {
            metadata.insert(META_MCP.to_string(), serde_json::json!([server]));
        }
    }
    metadata
}

/// 把节点 MCP 端点描述转成 `iris.mcp` 里的一个 `McpConfig`（JSON）。
///
/// Unix：端点带 `socket`，URL 的 host 被 UDS 忽略，固定 `http://localhost/mcp`。
/// 非 Unix：端点带 `url` 与 `authorization`，直接 HTTP 连回环端口，不带 `socket`。
#[cfg(unix)]
fn node_mcp_server(endpoint: &Value) -> Option<Value> {
    let socket = endpoint.get("socket").and_then(Value::as_str)?;
    Some(serde_json::json!({
        "name": "khala-node",
        "transport": "http",
        "url": "http://localhost/mcp",
        "socket": socket,
    }))
}

/// 非 Unix 的节点 MCP 条目：`url` + `authorization`（Bearer 凭据），不带 `socket`。
#[cfg(not(unix))]
fn node_mcp_server(endpoint: &Value) -> Option<Value> {
    let url = endpoint.get("url").and_then(Value::as_str)?;
    let authorization = endpoint.get("authorization").and_then(Value::as_str)?;
    Some(serde_json::json!({
        "name": "khala-node",
        "transport": "http",
        "url": url,
        "authorization": authorization,
    }))
}

/// 非敏感谱系：节点、尝试、智能体与角色。可放进消息 metadata；不含图 id。
fn khala_lineage_metadata(task: &NodeTask) -> HashMap<String, Value> {
    let mut metadata = HashMap::new();
    metadata.insert("khala.node_id".to_string(), serde_json::json!(task.node.id));
    metadata.insert("khala.attempt".to_string(), serde_json::json!(task.attempt));
    metadata.insert(
        "khala.agent_id".to_string(),
        serde_json::json!(task.agent.id),
    );
    metadata.insert(
        "khala.role".to_string(),
        serde_json::json!(task.agent.role.as_str()),
    );
    metadata
}

/// 把一次回答映射成派发结果。
fn reply_outcome(reply: Reply, usage: Usage) -> DispatchOutcome {
    let text = reply.text();
    match reply.state {
        Some(TaskState::Completed) | None => DispatchOutcome::Done {
            result: text,
            usage,
        },
        Some(TaskState::Canceled) => DispatchOutcome::Cancelled { usage },
        Some(state) => DispatchOutcome::Failed {
            note: format!(
                "A2A 任务未完成：state={}，{}",
                core::a2a::state_name(&state),
                text.trim()
            ),
            usage,
        },
    }
}

/// 从 metadata 里读远端上报的累计用量 [`META_USAGE`]。
///
/// 缺键或解析失败都返回 `None`，调用方当作用量未上报处理。
fn usage_from(metadata: Option<&HashMap<String, Value>>) -> Option<Usage> {
    let value = metadata?.get(META_USAGE)?;
    serde_json::from_value(value.clone()).ok()
}

/// 从一条任务快照里读用量：先看任务 metadata，再看各 artifact 的 metadata。
fn task_usage(task: &Task) -> Option<Usage> {
    usage_from(task.metadata.as_ref()).or_else(|| {
        task.artifacts.as_ref().and_then(|artifacts| {
            artifacts
                .iter()
                .find_map(|artifact| usage_from(artifact.metadata.as_ref()))
        })
    })
}

/// 从一条流式事件或轮询到的任务里读用量。
fn event_usage(event: &StreamResponse) -> Option<Usage> {
    match event {
        StreamResponse::Task(task) => task_usage(task),
        StreamResponse::Message(message) => usage_from(message.metadata.as_ref()),
        StreamResponse::StatusUpdate(update) => usage_from(update.metadata.as_ref()),
        StreamResponse::ArtifactUpdate(update) => usage_from(update.artifact.metadata.as_ref()),
    }
}

#[cfg(test)]
mod tests {
    use core::infer::Cancel;
    use rig_core::completion::Usage;
    use serde_json::json;

    use super::*;
    use crate::graph::{Agent, Node, NodeStatus, Role};

    fn sample_task() -> NodeTask {
        NodeTask {
            graph_id: "SECRET_GRAPH_ID_0123456789ABCDEF".to_string(),
            node: Node {
                id: "n1".to_string(),
                title: String::new(),
                agent: "w".to_string(),
                payload: String::new(),
                needs: Vec::new(),
                context: Vec::new(),
                status: NodeStatus::Running,
                result: None,
                note: None,
                attempt: 2,
                attempt_session: "random-context-123".to_string(),
                usage: Usage::default(),
            },
            agent: Agent {
                id: "w".to_string(),
                role: Role::Worker,
                card_url: String::new(),
            },
            attempt: 2,
            input: "做任务".to_string(),
            cancel: Cancel::new(),
            endpoint: sample_endpoint(),
            token: "token-1".to_string(),
        }
    }

    /// 与 `attempts` 模块里平台各自的 `AttemptGrant::endpoint` 形状一致。
    #[cfg(unix)]
    fn sample_endpoint() -> Value {
        json!({
            "transport": "http",
            "url": "http://localhost/mcp",
            "socket": "/tmp/node.sock",
            "token": "token-1",
            "tools": ["submit", "fail", "cancel"],
        })
    }

    #[cfg(not(unix))]
    fn sample_endpoint() -> Value {
        json!({
            "transport": "http",
            "url": "http://127.0.0.1:4723/mcp",
            "authorization": "Bearer token-1",
            "token": "token-1",
            "tools": ["submit", "fail", "cancel"],
        })
    }

    #[test]
    fn a2a_请求不带图_id_且_context_id_为随机会话_id() {
        let task = sample_task();
        assert_eq!(attempt_context_id(&task), "random-context-123");
        let metadata = khala_metadata(&task);
        let text = serde_json::to_string(&metadata).unwrap();
        assert!(
            !text.contains("SECRET_GRAPH_ID"),
            "metadata 不得含图 id：{text}"
        );
        assert_eq!(metadata["khala.node_id"], "n1");
        assert_eq!(metadata["khala.attempt"], 2);
        let lineage = khala_lineage_metadata(&task);
        let lineage_text = serde_json::to_string(&lineage).unwrap();
        assert!(!lineage_text.contains("SECRET_GRAPH_ID"));
        assert!(!lineage_text.contains("graph_id"));
    }

    #[test]
    #[cfg(unix)]
    fn iris_mcp_指向节点作用域_http_uds_端点() {
        let task = sample_task();
        let metadata = khala_metadata(&task);
        let servers = metadata["iris.mcp"].as_array().expect("iris.mcp 数组");
        let server = &servers[0];
        assert_eq!(server["name"], "khala-node");
        assert_eq!(server["transport"], "http");
        assert_eq!(server["url"], "http://localhost/mcp");
        assert_eq!(server["socket"], "/tmp/node.sock");
        assert!(server.get("command").is_none());
        assert!(server.get("args").is_none());
        assert!(server.get("env").is_none());
        assert_eq!(metadata["khala.node_mcp"]["transport"], "http");
    }

    #[test]
    #[cfg(not(unix))]
    fn iris_mcp_指向节点作用域_http_回环_端点() {
        let task = sample_task();
        let metadata = khala_metadata(&task);
        let servers = metadata["iris.mcp"].as_array().expect("iris.mcp 数组");
        let server = &servers[0];
        assert_eq!(server["name"], "khala-node");
        assert_eq!(server["transport"], "http");
        assert_eq!(server["url"], "http://127.0.0.1:4723/mcp");
        assert_eq!(server["authorization"], "Bearer token-1");
        assert!(server.get("socket").is_none(), "非 Unix 不带 socket");
        assert!(server.get("command").is_none());
        assert!(server.get("args").is_none());
        assert!(server.get("env").is_none());
    }

    #[test]
    fn 缺少持久化会话_id_时_回退为随机值() {
        let mut task = sample_task();
        task.node.attempt_session.clear();
        let context_id = attempt_context_id(&task);
        assert_eq!(context_id.len(), 32);
        assert!(context_id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(context_id, task.graph_id);
    }

    fn usage() -> Usage {
        Usage::new()
            .input_tokens(7)
            .output_tokens(3)
            .total_tokens(10)
    }

    fn usage_metadata(usage: &Usage) -> HashMap<String, Value> {
        HashMap::from([(
            META_USAGE.to_string(),
            serde_json::to_value(usage).expect("用量能序列化"),
        )])
    }

    fn status_update(state: TaskState, metadata: Option<HashMap<String, Value>>) -> StreamResponse {
        StreamResponse::StatusUpdate(::a2a::TaskStatusUpdateEvent {
            task_id: "t1".to_string(),
            context_id: "c1".to_string(),
            status: ::a2a::TaskStatus {
                state,
                message: None,
                timestamp: None,
            },
            metadata,
        })
    }

    fn artifact(metadata: Option<HashMap<String, Value>>) -> ::a2a::Artifact {
        ::a2a::Artifact {
            artifact_id: "response".to_string(),
            name: None,
            description: None,
            parts: vec![Part::text("答案")],
            metadata,
            extensions: None,
        }
    }

    fn task(metadata: Option<HashMap<String, Value>>, artifacts: Vec<::a2a::Artifact>) -> Task {
        Task {
            id: "t1".to_string(),
            context_id: "c1".to_string(),
            status: ::a2a::TaskStatus {
                state: TaskState::Completed,
                message: None,
                timestamp: None,
            },
            artifacts: Some(artifacts),
            history: None,
            metadata,
        }
    }

    #[test]
    fn 流式终态_status_update_的用量被解析() {
        let usage = usage();
        let event = status_update(TaskState::Completed, Some(usage_metadata(&usage)));
        assert_eq!(event_usage(&event), Some(usage));
    }

    #[test]
    fn 流式答案_artifact_的用量也被解析() {
        let usage = usage();
        let event = StreamResponse::ArtifactUpdate(::a2a::TaskArtifactUpdateEvent {
            task_id: "t1".to_string(),
            context_id: "c1".to_string(),
            artifact: artifact(Some(usage_metadata(&usage))),
            append: Some(false),
            last_chunk: Some(true),
            metadata: None,
        });
        assert_eq!(event_usage(&event), Some(usage));
    }

    #[test]
    fn 非流式任务优先从_metadata_读用量() {
        let from_task = usage();
        let from_artifact = Usage::new().input_tokens(99).total_tokens(99);
        let task = task(
            Some(usage_metadata(&from_task)),
            vec![artifact(Some(usage_metadata(&from_artifact)))],
        );
        assert_eq!(task_usage(&task), Some(from_task));
    }

    #[test]
    fn 非流式任务没有任务_metadata_时读_artifact_用量() {
        let usage = usage();
        let task = task(None, vec![artifact(Some(usage_metadata(&usage)))]);
        assert_eq!(task_usage(&task), Some(usage));
    }

    #[test]
    fn 缺失或非法的_iris_usage_按未上报处理() {
        assert_eq!(usage_from(None), None);
        let bad = HashMap::from([(META_USAGE.to_string(), json!({"input_tokens": "十"}))]);
        assert_eq!(usage_from(Some(&bad)), None);
    }

    #[test]
    fn 终态映射成派发结果() {
        let usage = usage();
        let completed = Reply {
            state: Some(TaskState::Completed),
            parts: vec![Part::text("答案")],
            ..Reply::default()
        };
        match reply_outcome(completed, usage) {
            DispatchOutcome::Done {
                result,
                usage: used,
            } => {
                assert_eq!(result, "答案");
                assert_eq!(used, usage);
            }
            other => panic!("应为 Done：{other:?}"),
        }
        let canceled = Reply {
            state: Some(TaskState::Canceled),
            ..Reply::default()
        };
        assert!(matches!(
            reply_outcome(canceled, usage),
            DispatchOutcome::Cancelled { .. }
        ));
        let failed = Reply {
            state: Some(TaskState::Failed),
            parts: vec![Part::text("出错了")],
            ..Reply::default()
        };
        match reply_outcome(failed, usage) {
            DispatchOutcome::Failed { note, .. } => {
                assert!(note.contains("TASK_STATE_FAILED"), "实际：{note}");
                assert!(note.contains("出错了"), "实际：{note}");
            }
            other => panic!("应为 Failed：{other:?}"),
        }
    }
}
