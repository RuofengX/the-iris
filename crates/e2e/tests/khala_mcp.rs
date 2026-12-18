//! 场景二：infer（进程内 mock 模型）经 UDS 上的真实 khala MCP 读端点调用读工具。
//!
//! 起真实 khala 应用（`App::from_config`，三库在临时目录）并建一张图，再把它
//! 的读端点（`daemon::serve_mcp` + `Handler::new(app, Surface::Read)`）挂在
//! 临时套接字上；A2A 请求 metadata 的 `iris.mcp` 指向该套接字，断言 `list_graphs`
//! 真的经 UDS MCP 调用并返回真实图 id。

use std::sync::Arc;

use a2a::TaskState;
use e2e::{
    AbortOnDrop, RunningInfer, TempDir, agent, ask_over_uds, mcp_metadata, mock_model,
    tool_results, turn,
};
use rig_core::test_utils::MockStreamEvent;
use serde_json::json;

#[tokio::test]
async fn infer_经_uds_mcp_调用_khala_的读工具并拿到真实图_id() {
    let dir = TempDir::new("khala");
    let socket = dir.path().join("khala.sock");
    let config = khala::config::KhalaConfig {
        socket: socket.display().to_string(),
        db_dir: dir.path().join("db").display().to_string(),
        node_socket_dir: dir.path().join("node-sockets").display().to_string(),
        socket_dir: String::new(),
        // 写端点凭据：测试不启用（空 = 向前兼容的不鉴权）。
        write_token_file: String::new(),
        a2a: khala::config::A2aConfig::default(),
        http: khala::config::HttpConfig::default(),
        retries: 0,
    };
    let app = Arc::new(
        khala::daemon::App::from_config(config)
            .await
            .expect("打开 khala 应用失败"),
    );
    app.create_graph(
        "跨服务端到端测试目标",
        "能列出图",
        "http://localhost/agents/test",
        "",
        "",
    )
    .await
    .expect("建图失败");
    let graph_ids = app.graph_ids();
    assert_eq!(graph_ids.len(), 1, "应只有刚建的一张图");
    let graph_id = graph_ids[0].clone();

    let listener = core::daemon::bind_unix_with(
        &socket,
        core::daemon::SocketOptions {
            mode: 0o660,
            group: None,
        },
    )
    .await
    .expect("绑定 khala 套接字失败");
    let handler = khala::daemon::Handler::new(Arc::clone(&app), khala::daemon::Surface::Read);
    let _khala = AbortOnDrop::spawn(async move {
        let _ = khala::daemon::serve_mcp(listener, handler).await;
    });

    let (model, mock) = mock_model([
        turn([MockStreamEvent::tool_call(
            "call_khala",
            "list_graphs",
            json!({}),
        )]),
        turn([MockStreamEvent::text("图已列出")]),
    ]);
    let infer = RunningInfer::start(dir.path(), model, vec![agent("test")], vec![]).await;

    let reply = ask_over_uds(
        &infer.socket,
        "test",
        "列出所有图",
        None,
        Some(mcp_metadata("khala", &socket)),
    )
    .await;
    assert_eq!(reply.state, Some(TaskState::Completed));
    assert_eq!(reply.text(), "图已列出");

    let requests = mock.requests();
    assert_eq!(
        requests.len(),
        2,
        "应有两轮模型调用（工具调用 + 收结果作答）"
    );
    let results = tool_results(&requests[1]);
    assert_eq!(results.len(), 1, "第二轮应收到一条工具结果");
    let (name, text, is_error) = &results[0];
    assert_eq!(name, "list_graphs");
    assert!(!*is_error, "读工具不应失败：{text}");
    assert!(
        text.contains(&graph_id),
        "工具结果应包含 khala 库里的真实图 id：{text}"
    );

    app.shutdown_all().await;
}
