#![cfg(unix)]
//! 场景一：infer（进程内 mock 模型）经 UDS 上的真实 skill MCP 服务调用工具。
//!
//! 起真实 skill 读端点（`skill::daemon::serve_unix`，套接字在临时目录），再起
//! infer 本机 UDS 入口；A2A 请求 metadata 的 `iris.mcp` 指向 skill 套接字，
//! mock 模型第一轮要求调 `skills_list`，第二轮收到工具结果后才作答。

use std::sync::Arc;

use a2a::TaskState;
use e2e::{
    AbortOnDrop, RunningInfer, TempDir, agent, ask_over_uds, mcp_metadata, mock_model,
    tool_results, turn,
};
use rig_core::test_utils::MockStreamEvent;
use serde_json::json;
use skill::daemon::SkillHandler;
use skill::tools::ToolSurface;
use skill::{Library, config as skill_config};

#[tokio::test]
async fn infer_经_uds_mcp_调用_skill_的工具并把结果交回模型() {
    let dir = TempDir::new("skill");
    let root = dir.path().join("skills");
    let skill_dir = root.join("demo-skill");
    std::fs::create_dir_all(&skill_dir).expect("建技能目录失败");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo-skill\ndescription: 跨服务端到端测试技能\n---\n# demo-skill\n",
    )
    .expect("写 SKILL.md 失败");

    // 真实的 skill 服务：读端点挂在临时套接字上。
    let socket = dir.path().join("skill.sock");
    let library = Arc::new(
        Library::open(skill_config::Config {
            socket: socket.clone(),
            socket_dir: String::new(),
            db: dir.path().join("skill.db"),
            include_nested: false,
            cache_ttl_ms: 5_000,
            page_size: 50,
            read_only: false,
            dangerous: false,
            roots: vec![skill_config::Root {
                alias: "test".to_string(),
                path: root,
                writable: true,
                include_hidden: false,
            }],
        })
        .await
        .expect("打开技能库失败"),
    );
    library.scan_all().await.expect("扫描技能根失败");
    let listener = core::daemon::bind_unix_with(
        &socket,
        core::daemon::SocketOptions {
            mode: 0o660,
            group: None,
        },
    )
    .await
    .expect("绑定 skill 套接字失败");
    let handler = SkillHandler::with_surface(Arc::clone(&library), ToolSurface::Read);
    let _skill = AbortOnDrop::spawn(async move {
        let _ = skill::daemon::serve_unix(listener, handler).await;
    });

    // mock 模型：第一轮发工具调用，第二轮收到结果后作答。
    let (model, mock) = mock_model([
        turn([MockStreamEvent::tool_call(
            "call_skill",
            "skills_list",
            json!({}),
        )]),
        turn([MockStreamEvent::text("已列出技能")]),
    ]);
    let infer = RunningInfer::start(dir.path(), model, vec![agent("test")], vec![]).await;

    let reply = ask_over_uds(
        &infer.socket,
        "test",
        "看看有哪些技能",
        None,
        Some(mcp_metadata("skill", &socket)),
    )
    .await;
    assert_eq!(reply.state, Some(TaskState::Completed));
    assert_eq!(reply.text(), "已列出技能");

    let requests = mock.requests();
    assert_eq!(
        requests.len(),
        2,
        "应有两轮模型调用（工具调用 + 收结果作答）"
    );
    let results = tool_results(&requests[1]);
    assert_eq!(results.len(), 1, "第二轮应收到一条工具结果");
    let (name, text, is_error) = &results[0];
    assert_eq!(name, "skills_list");
    assert!(!*is_error, "工具调用不应失败：{text}");
    assert!(
        text.contains("demo-skill"),
        "工具结果应来自真实 skill 库：{text}"
    );
}
