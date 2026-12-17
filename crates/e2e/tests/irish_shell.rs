//! 场景四：infer（进程内 mock 模型）经 UDS 上的真实 irish 本机 shell MCP 调工具。
//!
//! 用 irish 的公开 API 建 brush shell，再用 `HostMcp::start` 起本机 shell MCP
//! （随机专用目录 + 随机套接字）；A2A 请求 metadata 的 `iris.mcp` 指向该套接字，
//! 断言 `shell` 工具真的执行了命令并把输出回给模型。

use std::sync::Arc;

use a2a::TaskState;
use e2e::{
    RunningInfer, TempDir, agent, ask_over_uds, mcp_metadata, mock_model, tool_results, turn,
};
use rig_core::test_utils::MockStreamEvent;
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn infer_经_uds_mcp_调用_irish_本机_shell_工具() {
    let dir = TempDir::new("irish");
    let socket_dir = dir.path().join("sockets");
    std::fs::create_dir_all(&socket_dir).expect("建套接字目录失败");

    // 真实的 irish 本机 shell MCP：当前 shell 实例 + 终端行写入器。
    let shell = irish::shell::build(
        irish::shell::Settings::new(false, "irish-e2e", Vec::new()),
        false,
    )
    .await
    .expect("建 brush shell 失败");
    let shell = Arc::new(tokio::sync::Mutex::new(shell));
    let host = irish::config::Host {
        socket_dir: socket_dir.display().to_string(),
    };
    let line = irish::stream::LineWriter::with_sink(|_| {});
    let mcp = irish::host_mcp::HostMcp::start(shell, &host, line)
        .await
        .expect("启动 irish 本机 shell MCP 失败");
    assert!(mcp.note().is_none(), "临时目录下不该退回私有目录");
    let socket = mcp.socket_path().to_path_buf();

    let (model, mock) = mock_model([
        turn([MockStreamEvent::tool_call(
            "call_shell",
            "shell",
            json!({"command": "echo iris-e2e-ok"}),
        )]),
        turn([MockStreamEvent::text("命令跑完了")]),
    ]);
    let infer = RunningInfer::start(dir.path(), model, vec![agent("test")], vec![]).await;

    let reply = ask_over_uds(
        &infer.socket,
        "test",
        "在本机跑个命令",
        None,
        Some(mcp_metadata("irish", &socket)),
    )
    .await;
    assert_eq!(reply.state, Some(TaskState::Completed));
    assert_eq!(reply.text(), "命令跑完了");

    let requests = mock.requests();
    assert_eq!(
        requests.len(),
        2,
        "应有两轮模型调用（工具调用 + 收结果作答）"
    );
    let results = tool_results(&requests[1]);
    assert_eq!(results.len(), 1, "第二轮应收到一条工具结果");
    let (name, text, is_error) = &results[0];
    assert_eq!(name, "shell");
    assert!(!*is_error, "shell 工具不应失败：{text}");
    assert!(text.contains("iris-e2e-ok"), "命令输出应回给模型：{text}");

    // 关掉本机 MCP：drop 时删掉套接字与本次专用目录。
    let launch_dir = socket.parent().expect("套接字应在专用目录里").to_path_buf();
    drop(mcp);
    assert!(!socket.exists(), "drop 时应删除套接字");
    assert!(!launch_dir.exists(), "drop 时应删除本次启动的专用目录");
}
