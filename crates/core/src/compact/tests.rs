use super::*;
use crate::infer::Inference;
use rig_core::completion::message::{
    AssistantContent, ToolCall, ToolFunction, ToolName, ToolResultContent, UserContent,
};
use rig_core::completion::{Message, Usage};
use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
use serde_json::{Value, json};
use std::sync::Arc;

fn tool_call(id: &str, name: &str, args: Value) -> Message {
    Message::Assistant(rig_core::completion::AssistantMessage::new(vec![
        AssistantContent::ToolCall(ToolCall::from_wire(
            id,
            ToolFunction::new(ToolName::new(name).unwrap(), args),
        )),
    ]))
}

fn tool_result(call_id: &str, name: &str, text: &str) -> Message {
    let call = ToolCall::from_wire(
        call_id,
        ToolFunction::new(ToolName::new(name).unwrap(), json!({})),
    );
    Message::tool_results(vec![call.result(vec![ToolResultContent::text(text)])])
}

fn big_text(seed: &str, chars: usize) -> String {
    let unit = format!(
        "{seed}：已完成关键决策，文件 src/module_a.rs 的 process 函数已更新，根因是空指针未校验。 "
    );
    let mut s = String::new();
    while s.chars().count() < chars {
        s.push_str(&unit);
    }
    s
}

fn extract_json(msg: &Message) -> Value {
    let Message::User { content } = msg else {
        panic!("expected user tool result")
    };
    for c in content {
        if let UserContent::ToolResult(tr) = c {
            return serde_json::from_str(&tool_result_text(&tr.content))
                .expect("工具输出应为合法 JSON");
        }
    }
    panic!("no tool result");
}

#[tokio::test]
async fn 原子单元不拆多工具调用与结果配对() {
    let messages = vec![
        Message::system("规则"),
        Message::user("开始任务A"),
        Message::Assistant(rig_core::completion::AssistantMessage::new(vec![
            AssistantContent::text("我并行查两个文件"),
            AssistantContent::ToolCall(ToolCall::from_wire(
                "c1",
                ToolFunction::new(ToolName::new("shell").unwrap(), json!({"cmd":"ls"})),
            )),
            AssistantContent::ToolCall(ToolCall::from_wire(
                "c2",
                ToolFunction::new(ToolName::new("shell").unwrap(), json!({"cmd":"pwd"})),
            )),
        ])),
        tool_result("c1", "shell", "a.rs"),
        tool_result("c2", "shell", "/work"),
        Message::user("开始任务B"),
        Message::assistant("好的"),
    ];
    let units = split_units(&messages);
    // [system], [userA], [assistant+2 tool results], [userB], [assistant] => 5 个单元
    assert_eq!(units.len(), 5);
    assert_eq!((units[2].start, units[2].end), (2, 4));
    // 保护尾部 4 个非 system 单元时，任务A那一轮恰好被尾部保护（5 个非 system? 非 system 共 4 个）
    let protected = protected_units(&units, &messages, 4);
    assert!(
        protected[2],
        "keep_recent_turns=4 保护全部 4 个非 system 单元"
    );
    let protected1 = protected_units(&units, &messages, 1);
    assert!(!protected1[2], "keep_recent_turns=1 时较早的回合不保护");
}

#[tokio::test]
async fn 保护区保护尾部与最新用户消息和压缩回合() {
    let mut messages = vec![Message::system("sys"), Message::user("初始目标")];
    for i in 0..4 {
        messages.push(tool_call(&format!("t{i}"), "shell", json!({"i": i})));
        messages.push(tool_result(
            &format!("t{i}"),
            "shell",
            &big_text("日志", 500),
        ));
        messages.push(Message::assistant(format!("第 {i} 轮阶段完成")));
        messages.push(Message::user(format!("下一个子目标 {i}")));
    }
    let units = split_units(&messages);
    let protected = protected_units(&units, &messages, 2);
    // 最后一条 user_text 必须受保护
    let last_user = messages.iter().enumerate().rfind(|(_, m)| matches!(m, Message::User { content } if !content.iter().any(|c| matches!(c, UserContent::ToolResult(_))))).map(|(i, _)| i).unwrap();
    assert!(
        protected
            .iter()
            .enumerate()
            .any(|(ui, p)| *p && units[ui].start <= last_user && units[ui].end >= last_user)
    );
}

#[tokio::test]
async fn 折叠只改视图不改原文且重放幂等与分层合并() {
    let long_a = big_text("任务甲第零段独有标记AAA", 2600);
    let mut messages = vec![
        Message::system("你是测试助手"),
        Message::user("任务一：修复编译错误"),
    ];
    for i in 0..5 {
        messages.push(tool_call(
            &format!("a{i}"),
            "shell",
            json!({"cmd": format!("cargo check {i}")}),
        ));
        let body = if i == 0 {
            long_a.clone()
        } else {
            big_text(&format!("任务甲第{i}段普通日志"), 2600)
        };
        messages.push(tool_result(&format!("a{i}"), "shell", &body));
        messages.push(Message::assistant(format!("任务一第 {i} 步结论已完成")));
    }
    messages.push(Message::user("任务二：编写文档"));
    messages.push(Message::assistant("任务二正在写文档"));

    let config = CompactConfig {
        min_range_chars: 500,
        ..Default::default()
    };
    // 用 compress 工具直接压缩（通过 run 模拟 ToolContext scope）
    let raw = Arc::new(Context::from_messages(messages.clone()).await);
    let tools = compact_tools(config.clone());
    assert_eq!(tools.len(), 4);

    // 直接调用 compress 工具验证建块与 JSON 格式
    let mut tc = rig_core::tool::ToolContext::new().with_scope(raw.clone());
    let end_ref = message_ref(messages.len() - 3); // 覆盖到任务二 user 之前的回合
    let out = tools[0].run_with(&mut tc, json!({"ranges": [{"start_ref": "m000002", "end_ref": end_ref, "topic": "修编译错误", "summary": "任务一已完成：src/module_a.rs 空指针校验已补上，cargo check 全部通过，测试无回归。"}]})).await.expect("compress 工具不报错");
    let text = out.as_text().expect("文本输出");
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["ok"], json!(true), "compress 失败: {parsed}");
    assert_eq!(parsed["blocks"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["blocks"][0]["tier"], json!(1));

    // 把 assistant 工具调用与结果追加进原始 Context 模拟落盘日志
    let mut full_msgs = messages.clone();
    full_msgs.push(tool_call("compress_1", "compress", json!({"ranges": [{"start_ref": "m000002", "end_ref": end_ref, "topic": "修编译错误", "summary": "任务一已完成：src/module_a.rs 空指针校验已补上，cargo check 全部通过，测试无回归。"}]})));
    full_msgs.push(tool_result("compress_1", "compress", text));
    let full_ctx = Context::from_messages(full_msgs.clone()).await;

    let st1 = derive_state(full_ctx.messages());
    assert_eq!(st1.blocks.len(), 1);
    assert!(st1.blocks[0].active);
    assert_eq!(st1.next_block_id, 2);
    let st2 = derive_state(full_ctx.messages());
    assert_eq!(st1, st2, "重放幂等");

    let view = render_view(&full_ctx, &config);
    let joined: String = view
        .iter()
        .map(message_plain_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("上下文折叠块 b1"));
    assert!(joined.contains("任务一已完成"));
    assert!(
        joined.contains("[m000001]"),
        "首条 user 带标签前缀: {joined}"
    );
    assert!(
        !joined.contains(&long_a[..80]),
        "被折叠日志原文不应在视图里"
    );
    // 原始上下文原文仍在
    assert!(full_ctx.messages().iter().any(|m| {
        message_plain_text(m).contains(long_a.chars().take(20).collect::<String>().as_str())
    }));
    assert_eq!(
        full_ctx.len(),
        full_msgs.len(),
        "render_view 不修改原始 context"
    );

    // decompress 只读
    let mut tc2 = rig_core::tool::ToolContext::new().with_scope(Arc::new(full_ctx.clone()));
    let dec_out = tools[1]
        .run_with(&mut tc2, json!({"block_id": "b1", "full": true}))
        .await
        .unwrap();
    let dec_json: Value = serde_json::from_str(dec_out.as_text().unwrap()).unwrap();
    assert_eq!(dec_json["truncated"], json!(false));
    assert!(
        dec_json["text"]
            .as_str()
            .unwrap()
            .contains("任务甲第零段独有标记AAA")
    );
    assert_eq!(
        derive_state(full_ctx.messages()),
        st1,
        "decompress 不修改账本"
    );

    // search 搜只出现在原文中的词
    let needle = "熔岩密钥代号甲七";
    let mut with_needle = messages.clone();
    with_needle[3] = tool_result("a0", "shell", &format!("{long_a} {needle}"));
    // 重跑一次包含 needle 的折叠
    let raw2 = Arc::new(Context::from_messages(with_needle.clone()).await);
    let mut tc3 = rig_core::tool::ToolContext::new().with_scope(raw2);
    let out3 = tools[0].run_with(&mut tc3, json!({"ranges": [{"start_ref": "m000002", "end_ref": end_ref, "summary": "已完成编译修复，所有检查通过，关键路径与决策均已记录，无遗留错误。"}]})).await.unwrap();
    let mut replay_msgs = with_needle;
    replay_msgs.push(tool_call("compress_9", "compress", json!({})));
    replay_msgs.push(tool_result(
        "compress_9",
        "compress",
        out3.as_text().unwrap(),
    ));
    let ctx3 = Context::from_messages(replay_msgs).await;
    let mut tc4 = rig_core::tool::ToolContext::new().with_scope(Arc::new(ctx3.clone()));
    let s_out = tools[2]
        .run_with(&mut tc4, json!({"query": needle}))
        .await
        .unwrap();
    let s_json: Value = serde_json::from_str(s_out.as_text().unwrap()).unwrap();
    assert!(
        !s_json["results"].as_array().unwrap().is_empty(),
        "应搜到被折叠原文中的词: {s_json}"
    );

    let (blk, slice) = compact_block_messages(&ctx3, "b1").expect("块存在");
    assert_eq!(blk.block_id, "b1");
    assert_eq!(slice.len(), blk.covered_indices.len());
}

#[tokio::test]
async fn 保护阈值与短摘要返回失败但不中断() {
    let cfg = CompactConfig {
        min_range_chars: 5000,
        ..Default::default()
    };
    let ctx = Context::from_messages([
        Message::system("sys"),
        Message::user("任务A"),
        tool_call("x1", "shell", json!({})),
        tool_result("x1", "shell", "短输出"),
        Message::assistant("做完了"),
        Message::user("任务B"),
        Message::assistant("在做"),
        Message::user("任务C"),
    ])
    .await;
    let raw = Arc::new(ctx);
    let tools = compact_tools(cfg);
    let mut tc = rig_core::tool::ToolContext::new().with_scope(raw);
    // 摘要过短
    let r1 = tools[0]
        .run_with(
            &mut tc,
            json!({"ranges": [{"start_ref": "m000002", "end_ref": "m000004", "summary": "太短"}]}),
        )
        .await
        .unwrap();
    assert_eq!(
        extract_json(&tool_result("t", "compress", r1.as_text().unwrap()))["ok"],
        json!(false)
    );
    // 区间太小
    let r2 = tools[0].run_with(&mut tc, json!({"ranges": [{"start_ref": "m000002", "end_ref": "m000004", "summary": "这是一个长度足够的摘要，包含决策与文件路径 src/a.rs 和根因说明。"}]})).await.unwrap();
    let j2: Value = serde_json::from_str(r2.as_text().unwrap()).unwrap();
    assert_eq!(j2["ok"], json!(false));
}

#[tokio::test]
async fn inference_with_compact_集成压缩且原始上下文不丢() {
    let long_log = big_text("第零段独有历史标记HIST0", 3000);
    let mut seed = vec![Message::system("基础提示"), Message::user("第一个任务目标")];
    for i in 0..4 {
        seed.push(tool_call(&format!("k{i}"), "shell", json!({"n": i})));
        let body = if i == 0 {
            long_log.clone()
        } else {
            big_text(&format!("普通后续日志段{i}"), 3000)
        };
        seed.push(tool_result(&format!("k{i}"), "shell", &body));
        seed.push(Message::assistant(format!("阶段 {i} 已收尾")));
    }
    seed.push(Message::user("第二个任务：继续整理文档"));
    let ctx = Context::from_messages(seed).await;
    let initial_len = ctx.len();
    let cfg = CompactConfig {
        min_range_chars: 400,
        model_context_limit: 2000,
        nudge_start_ratio: 0.3,
        nudge_growth_ratio: 0.1,
        ..Default::default()
    };

    let model = MockCompletionModel::from_stream_turns([
        vec![
            MockStreamEvent::tool_call(
                "cmp_1",
                "compress",
                json!({"ranges": [{"start_ref": "m000002", "end_ref": "m000012", "topic": "第一阶段", "summary": "第一阶段已完成，四个编译检查任务全部跑通，关键结论与日志摘要记录完毕。"}]}),
            ),
            MockStreamEvent::final_response(
                Usage::new()
                    .input_tokens(10)
                    .output_tokens(5)
                    .total_tokens(15),
            ),
        ],
        vec![
            MockStreamEvent::text("整理完成，第二个任务继续推进。"),
            MockStreamEvent::final_response(
                Usage::new()
                    .input_tokens(10)
                    .output_tokens(5)
                    .total_tokens(15),
            ),
        ],
    ]);

    let mut inf = Inference::new(model.clone(), ctx).with_compact(cfg);
    let run = inf.run().await.expect("推理成功");
    assert!(run.end.is_answer());
    let final_ctx = inf.into_context();
    assert_eq!(
        final_ctx.len(),
        initial_len + 3,
        "原始上下文完整保留压缩调用与结果并追加后续对话"
    );
    let original_all: String = final_ctx
        .messages()
        .iter()
        .map(message_plain_text)
        .collect::<Vec<_>>()
        .join("");
    assert!(
        original_all.contains(long_log.chars().take(40).collect::<String>().as_str()),
        "原始长日志没有被从 Context 删除"
    );

    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    // 第一次请求含 4 个折叠工具定义
    assert!(
        requests[0]
            .tools
            .iter()
            .any(|t| t.name.as_str() == "compress")
    );
    assert!(
        requests[0]
            .tools
            .iter()
            .any(|t| t.name.as_str() == "decompress")
    );
    assert!(
        requests[0]
            .tools
            .iter()
            .any(|t| t.name.as_str() == "search_context")
    );
    assert!(
        requests[0]
            .tools
            .iter()
            .any(|t| t.name.as_str() == "context_status")
    );
    // 第二次请求视图中旧日志被折叠摘要替代，且 system 有固定折叠规则，工具结果没有被加 [m 标签
    let req2_texts: Vec<String> = requests[1]
        .chat_history
        .iter()
        .map(|m| message_plain_text(m))
        .collect();
    let req2_all = req2_texts.join("\n");
    assert!(
        req2_all.contains("上下文折叠块 b1"),
        "第二次请求应有折叠摘要: {}",
        &req2_all[..req2_all.len().min(600)]
    );
    assert!(
        req2_all.contains("【上下文折叠规则】"),
        "头部 system 应含固定折叠规则"
    );
    assert!(
        !req2_all.contains(&long_log[..80]),
        "第二次请求视图不应再带原始长日志"
    );
}
