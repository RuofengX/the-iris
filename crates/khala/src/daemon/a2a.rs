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
//! 用量：khala 从终态 status update、Task 快照与 artifact 的 metadata 读
//! `iris.usage`（rig `Usage` 的 JSON）；其中 infer 写在终态 status update 与答案
//! artifact 的 metadata 里，普通任务快照没有这个键。缺键或解析失败就当作用量
//! 未上报（默认值），不把一次成功调用变成失败。

use std::collections::HashMap;
use std::sync::Arc;

use ::a2a::{AgentCard, Message, Part, Role as A2aRole, StreamResponse, Task, TaskState};
use a2a_client::agent_card::AgentCardResolver;
use a2a_client::{A2AClient, Transport};
use core::a2a::{
    Call, CallError, Reply, client_from_card, client_from_card_over_socket,
    resolve_card_over_socket,
};
use rig_core::completion::Usage;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::config::A2aConfig;
use crate::graph::{DispatchOutcome, NodeTask};

/// 远端终态 metadata 里的累计用量键（rig `Usage` 的 JSON）。
const METADATA_USAGE: &str = "iris.usage";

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
            self.inner.config.card_url.trim().to_string()
        } else {
            task.agent.card_url.trim().to_string()
        };
        if card_url.is_empty() {
            return Err(
                "没有配置 A2A 卡片地址（khala.a2a.card_url 或 Agent.card_url）".to_string(),
            );
        }
        let card = self.card_for(&card_url).await?;
        let socket = self.inner.config.socket_path();
        let connected = match socket {
            Some(socket) => client_from_card_over_socket(&card, &socket).await,
            None => {
                let token = self.inner.config.bearer();
                client_from_card(&card, token.as_deref()).await
            }
        };
        let client: Arc<A2AClient<Box<dyn Transport>>> =
            Arc::new(connected.map_err(|error| format!("建立 A2A 客户端失败：{error}"))?);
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
            Err(error) => DispatchOutcome::Failed {
                note: error.to_string(),
                usage,
            },
        })
    }

    async fn card_for(&self, url: &str) -> Result<AgentCard, String> {
        if let Some(card) = self.inner.cards.lock().await.get(url).cloned() {
            return Ok(card);
        }
        let base = url.trim_end_matches('/');
        let base = base
            .strip_suffix("/.well-known/agent-card.json")
            .unwrap_or(base);
        let resolved = match self.inner.config.socket_path() {
            Some(socket) => resolve_card_over_socket(base, &socket).await,
            None => AgentCardResolver::new(None).resolve(base).await,
        };
        let card = resolved.map_err(|error| format!("获取 AgentCard 失败（{url}）：{error}"))?;
        self.inner
            .cards
            .lock()
            .await
            .insert(url.to_string(), card.clone());
        Ok(card)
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
/// contextId）。`iris.mcp` 的 `command` 是 `khala node-mcp --socket <path>`
/// 的程序名 `khala`，与 infer 默认的 `task_mcp_commands`
/// （`khala` / `/usr/bin/khala`）白名单一致。
fn khala_metadata(task: &NodeTask) -> HashMap<String, Value> {
    let mut metadata = khala_lineage_metadata(task);
    if !task.endpoint.is_null() {
        metadata.insert("khala.node_mcp".to_string(), task.endpoint.clone());
        metadata.insert(
            "khala.graph_token".to_string(),
            serde_json::json!(task.token),
        );
        if let Some(command) = task.endpoint.get("command").and_then(Value::as_array) {
            let mut parts: Vec<String> = command
                .iter()
                .filter_map(|part| part.as_str())
                .map(str::to_string)
                .collect();
            if !parts.is_empty() {
                let program = parts.remove(0);
                metadata.insert(
                    "iris.mcp".to_string(),
                    serde_json::json!([{
                        "name": "khala-node",
                        "command": program,
                        "args": parts,
                        "prefix_tools": false,
                    }]),
                );
            }
        }
    }
    metadata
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
                state_name(&state),
                text.trim()
            ),
            usage,
        },
    }
}

/// 从 metadata 里读远端上报的累计用量 [`METADATA_USAGE`]。
///
/// 缺键或解析失败都返回 `None`，调用方当作用量未上报处理。
fn usage_from(metadata: Option<&HashMap<String, Value>>) -> Option<Usage> {
    let value = metadata?.get(METADATA_USAGE)?;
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

/// 任务状态名，用上游的 `Serialize` 得到 `TASK_STATE_*`。
fn state_name(state: &TaskState) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "TASK_STATE_UNSPECIFIED".to_string())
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
            endpoint: json!({
                "transport": "unix",
                "socket": "/tmp/node.sock",
                "token": "token-1",
                "tools": ["submit", "fail", "cancel"],
                "command": ["khala", "node-mcp", "--socket", "/tmp/node.sock"],
            }),
            token: "token-1".to_string(),
        }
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
    fn iris_mcp_命令与_infer_白名单一致() {
        let task = sample_task();
        let metadata = khala_metadata(&task);
        let servers = metadata["iris.mcp"].as_array().expect("iris.mcp 数组");
        let server = &servers[0];
        assert_eq!(server["command"], "khala");
        assert_eq!(
            server["args"],
            json!(["node-mcp", "--socket", "/tmp/node.sock"])
        );
        // infer 默认 task_mcp_commands 白名单。
        let command = server["command"].as_str().unwrap();
        assert!(matches!(command, "khala" | "/usr/bin/khala"));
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
            METADATA_USAGE.to_string(),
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
        let bad = HashMap::from([(METADATA_USAGE.to_string(), json!({"input_tokens": "十"}))]);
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
