//! 上下文折叠端到端集成测试：模型真实发起 `compress` 工具调用，经 `infer` 推理循环落库后，
//! 原始 `SessionStore` 日志不丢一字，且能从工具结果确定性重放出折叠账本与折叠视图。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use a2a_client::{A2AClient, A2AClientFactory, Transport};
use core::SessionStore;
use core::compact::{self, CompactConfig};
use core::protocol::META_TOOL_EVENT;
use infer::cards::RegistryOptions;
use infer::config::InferAgent;
use infer::{Registry, Shared};
use rig_core::DynModel;
use rig_core::completion::Message;
use rig_core::completion::Usage;
use rig_core::completion::message::{AssistantContent, ToolResultContent, UserContent};
use rig_core::operation::Completion;
use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const TOKEN: &str = "compact-e2e-token";
static NEXT: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let index = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or_default();
    let dir = PathBuf::from("/tmp").join(format!(
        "iris-infer-compact-{}-{nanos}-{index}-{label}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

fn msg_text(m: &Message) -> String {
    match m {
        Message::User { content } => content
            .iter()
            .map(|c| match c {
                UserContent::Text(t) => t.text.clone(),
                UserContent::ToolResult(tr) => tr
                    .content
                    .iter()
                    .map(|tc| match tc {
                        ToolResultContent::Text(t) => t.text.clone(),
                        _ => String::new(),
                    })
                    .collect::<String>(),
                _ => String::new(),
            })
            .collect(),
        Message::Assistant(a) => a
            .content
            .iter()
            .map(|c| match c {
                AssistantContent::Text(t) => t.text.clone(),
                _ => String::new(),
            })
            .collect(),
        _ => String::new(),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

fn turn(events: impl IntoIterator<Item = MockStreamEvent>) -> Vec<MockStreamEvent> {
    let mut events: Vec<MockStreamEvent> = events.into_iter().collect();
    events.push(MockStreamEvent::final_response(Usage::default()));
    events
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 模型调用_compress_后原文保留且账本可重放() {
    let dir = temp_dir("compress-e2e");
    let socket = dir.join("infer.sock");
    let db_path = dir.join("infer.db");

    // 1. 预置一条 24 条消息的会话历史（12 轮 user + assistant，每条 400 字模拟长输出）。
    let context_id = "ctx-compact-e2e-1";
    let token_digest = Sha256::digest(TOKEN.as_bytes());
    let principal = format!("token:{}", hex_encode(&token_digest[..8]));
    let session_key = infer::session_key(&principal, "iris", context_id);
    let store = SessionStore::open(&db_path).await.expect("打开会话库");
    let mut seed_ctx = core::Context::new();
    for round in 0..12 {
        seed_ctx
            .push(rig_core::completion::Message::user(format!(
                "第{round}轮问题：请分析第{round}号模块的部署日志 {}",
                "日志详情".repeat(80)
            )))
            .await;
        seed_ctx
            .push(rig_core::completion::Message::assistant(format!(
                "第{round}轮回答：模块{round} 的检查结论是运行正常 {}",
                "分析细节".repeat(80)
            )))
            .await;
    }
    store
        .save(&session_key, &seed_ctx)
        .await
        .expect("预置会话历史");

    // 2. 模型两轮：第一轮调 compress 折叠 m000002..m000009，第二轮输出最终答复。
    let turns = vec![
        turn([MockStreamEvent::tool_call(
            "call-compress-1",
            "compress",
            json!({
                "ranges": [{
                    "start_ref": "m000002",
                    "end_ref": "m000009",
                    "summary": "第1到4轮模块检查摘要：各模块部署日志均已核对完毕且全部运行正常，无异常报错。",
                    "topic": "模块检查"
                }]
            }),
        )]),
        turn([MockStreamEvent::text("折叠完成，后续工作继续")]),
    ];
    let model: DynModel<Completion> = MockCompletionModel::from_stream_turns(turns).into();
    let store_for_shared = SessionStore::open(&db_path).await.expect("打开共享会话库");
    let shared = Arc::new(Shared::new(store_for_shared, Some(256)));
    let seed = vec![InferAgent {
        id: "iris".to_string(),
        name: "Iris".to_string(),
        description: "折叠测试卡".to_string(),
        default: true,
        ..InferAgent::default()
    }];
    let registry = Registry::open(RegistryOptions {
        store_path: dir.join("cards.db"),
        seed,
        base: "http://localhost".to_string(),
        socket: socket.clone(),
        tools: Vec::<rig_core::tool::DynamicTool>::new(),
        model: Arc::new(move |_reference: &str| Ok(model.clone())),
        shared: Arc::clone(&shared),
        provider_key_file: dir.join("provider.key"),
        runtime_provider: Arc::new(std::sync::RwLock::new(None)),
    })
    .await
    .expect("打开卡片注册表");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定端口");
    let addr = listener.local_addr().expect("端口地址");
    let base = format!("http://{addr}");
    let router = infer::external_router(
        Arc::clone(&registry),
        Arc::new(infer::ExternalAuth::new(TOKEN, None)),
    );
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // 3. 通过真实 A2A 流式调用触发该会话下一轮推理。
    let mut card = core::a2a::resolve_card(&format!("{base}/agents/iris"), Some(TOKEN))
        .await
        .expect("拉取卡片");
    for iface in &mut card.supported_interfaces {
        iface.url = iface.url.replacen("http://localhost", &base, 1);
    }
    let client: Arc<A2AClient<Box<dyn Transport>>> = Arc::new(
        A2AClientFactory::builder()
            .with_interceptor(Arc::new(a2a_client::auth::AuthInterceptor::bearer(
                TOKEN.to_string(),
            )))
            .build()
            .create_from_card(&card)
            .await
            .expect("构造 A2A 客户端"),
    );
    let mut message =
        a2a::Message::new(a2a::Role::User, vec![a2a::Part::text("接着刚才的检查继续")]);
    message.context_id = Some(context_id.to_string());
    let mut events: Vec<a2a::StreamResponse> = Vec::new();
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        core::a2a::call(
            &client,
            core::a2a::Call::new(message).streaming(true).metadata(None),
            |event| events.push(event.clone()),
        ),
    )
    .await
    .expect("推理超时")
    .expect("A2A 推理成功");
    server_task.abort();

    assert_eq!(reply.text(), "折叠完成，后续工作继续");

    // 4. 工具事件上抛了 compress，且 output 里带新块 id（宿主卡片据此画折叠卡）。
    let tool_events: Vec<Value> = events
        .iter()
        .filter_map(|event| match event {
            a2a::StreamResponse::StatusUpdate(update) => update
                .metadata
                .as_ref()
                .and_then(|m| m.get(META_TOOL_EVENT))
                .cloned(),
            _ => None,
        })
        .collect();
    let compress_events: Vec<&Value> = tool_events
        .iter()
        .filter(|e| e["name"] == json!("compress"))
        .collect();
    assert!(
        !compress_events.is_empty(),
        "应上抛 compress 工具事件: {tool_events:?}"
    );
    assert!(
        compress_events
            .iter()
            .any(|e| e["output"]["ok"] == json!(true)),
        "compress 应执行成功: {compress_events:?}"
    );

    // 5. 底层原始会话日志未被折叠删除：预置的原文一字不少，末尾追加工具调用与工具结果。
    let stored = store.load(&session_key).await.expect("读回原始会话");
    assert!(stored.len() >= seed_ctx.len(), "原始消息数量只增不减");
    let stored_text: String = stored.messages().iter().map(msg_text).collect();
    assert!(
        stored_text.contains("第0轮问题"),
        "早期原始内容仍完整保留在 store"
    );
    assert!(
        stored_text.contains("第11轮回答"),
        "近期原始内容仍完整保留在 store"
    );

    // 6. 从原始消息重放派生折叠账本，并渲染出不含被折原文的模型视图。
    let cfg = CompactConfig::default();
    let state = compact::derive_state(stored.messages());
    assert_eq!(state.blocks.len(), 1, "重放出一个折叠块: {state:?}");
    assert_eq!(
        state.blocks[0].summary,
        "第1到4轮模块检查摘要：各模块部署日志均已核对完毕且全部运行正常，无异常报错。"
    );
    let view = compact::render_view(&stored, &cfg);
    let view_text: String = view.iter().map(msg_text).collect();
    assert!(
        view_text.contains(
            "第1到4轮模块检查摘要：各模块部署日志均已核对完毕且全部运行正常，无异常报错。"
        ),
        "折叠视图含摘要"
    );
    assert!(
        !view_text.contains(&format!(
            "第2轮问题：请分析第2号模块的部署日志 {}",
            "日志详情".repeat(80)
        )),
        "被折叠区间的原文不再进入模型视图"
    );
}
