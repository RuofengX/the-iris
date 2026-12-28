import assert from "node:assert/strict"
import test from "node:test"
import {
  EMPTY_CONTEXT_STREAM,
  applyContextStreamEvent,
  appendLocalUserMessage,
  countPendingApprovals,
  mergedMessages,
  type ContextStreamState,
} from "./context-stream.ts"

function snapshot(messages: unknown[], extra: Record<string, unknown> = {}, seq = 1) {
  return {
    agent_ref: "local:iris",
    context_id: "ctx-1",
    messages,
    running: false,
    pending_approvals: 0,
    seq,
    ...extra,
  }
}

function textEvent(delta: string, seq: number) {
  return { delta, seq, context_id: "ctx-1" }
}

test("snapshot 全量替换消息列表并更新 seq；随后的旧 seq 事件被忽略", () => {
  let state: ContextStreamState = EMPTY_CONTEXT_STREAM
  state = applyContextStreamEvent(
    state,
    "snapshot",
    snapshot([
      { id: "u1", role: "user", parts: [{ type: "text", text: "你好" }] },
      { id: "a1", role: "assistant", parts: [{ type: "text", text: "你好呀" }] },
    ], {}, 7)
  )
  assert.equal(state.lastSeq, 7)
  assert.equal(state.messages.length, 2)

  // seq <= lastSeq 的非 snapshot 事件一律忽略。
  const ignored = applyContextStreamEvent(state, "text", textEvent("重复", 7))
  assert.equal(ignored, state)
  const older = applyContextStreamEvent(state, "text", textEvent("更旧", 3))
  assert.equal(older, state)
})

test("text / tool 事件累加到流式 live，下一次 snapshot 对齐后不重字", () => {
  let state = applyContextStreamEvent(
    EMPTY_CONTEXT_STREAM,
    "snapshot",
    snapshot(
      [{ id: "u1", role: "user", parts: [{ type: "text", text: "帮我看一下" }] }],
      { running: true, seq: 10 }
    )
  )
  // snapshot running 且末尾是 user（不是未完成的 assistant）→ 不摘出 live。
  assert.equal(state.live, null)
  assert.equal(state.running, true)

  state = applyContextStreamEvent(state, "text", textEvent("好的", 11))
  state = applyContextStreamEvent(state, "text", textEvent("，我来看看", 12))
  state = applyContextStreamEvent(
    state,
    "tool",
    { id: "call-1", name: "local_shell", state: "input-available", input: { command: "ls" }, seq: 13 }
  )
  assert.equal(state.live?.parts.length, 2)
  assert.deepEqual(state.live?.parts[0], { type: "text", text: "好的，我来看看" })
  assert.equal((state.live?.parts[1] as { id: string }).id, "call-1")
  // 渲染列表：已确定消息 + live，live 不会插到前面。
  const rendered = mergedMessages(state)
  assert.equal(rendered.length, 2)
  assert.equal(rendered[1].role, "assistant")

  // 下一次 snapshot（回合结束）已包含最终 assistant，全量替换后不再有 live，无双拼。
  state = applyContextStreamEvent(
    state,
    "snapshot",
    snapshot(
      [
        { id: "u1", role: "user", parts: [{ type: "text", text: "帮我看一下" }] },
        {
          id: "a1",
          role: "assistant",
          parts: [
            { type: "text", text: "好的，我来看看" },
            { type: "tool", id: "call-1", name: "local_shell", input: { command: "ls" }, state: "output-available", output: "ok" },
          ],
        },
      ],
      { running: false, seq: 14 }
    )
  )
  assert.equal(state.live, null)
  assert.equal(mergedMessages(state).length, 2)
  assert.equal(state.lastSeq, 14)
})

test("snapshot running 且末尾是未完成的 assistant 时摘出为 live，后续增量继续叠在它上面", () => {
  let state = applyContextStreamEvent(
    EMPTY_CONTEXT_STREAM,
    "snapshot",
    snapshot(
      [
        { id: "u1", role: "user", parts: [{ type: "text", text: "你好" }] },
        { id: "a1", role: "assistant", parts: [{ type: "text", text: "先说" }] },
      ],
      { running: true, seq: 20 }
    )
  )
  assert.equal(state.messages.length, 1)
  assert.equal(state.live?.parts[0]?.type === "text" ? state.live.parts[0].text : "", "先说")

  state = applyContextStreamEvent(state, "text", textEvent("一半", 21))
  const rendered = mergedMessages(state)
  assert.equal(rendered.length, 2)
  assert.equal(
    state.live?.parts[0]?.type === "text" ? state.live.parts[0].text : "",
    "先说一半"
  )
})

test("done 把 live 并回消息列表并清空，running 置 false；空 live 不落成空气泡", () => {
  let state = applyContextStreamEvent(
    EMPTY_CONTEXT_STREAM,
    "snapshot",
    snapshot([{ id: "u1", role: "user", parts: [{ type: "text", text: "嗨" }] }], { running: true, seq: 1 })
  )
  state = applyContextStreamEvent(state, "text", textEvent("收到", 2))
  state = applyContextStreamEvent(state, "done", { seq: 3, context_id: "ctx-1" })
  assert.equal(state.running, false)
  assert.equal(state.live, null)
  assert.equal(state.messages.length, 2)
  assert.equal(state.messages[1].streaming, false)

  // 没有任何内容的流式回合 done：不添加空气泡。
  let empty = applyContextStreamEvent(
    EMPTY_CONTEXT_STREAM,
    "snapshot",
    snapshot([], { running: true, seq: 1 })
  )
  empty = applyContextStreamEvent(empty, "done", { seq: 2 })
  assert.equal(empty.messages.length, 0)
  assert.equal(empty.running, false)
})

test("审批事件累加 tool part 并计算待审批数；本地审批决定可更新对应 part", () => {
  let state = applyContextStreamEvent(
    EMPTY_CONTEXT_STREAM,
    "snapshot",
    snapshot([], { running: true, seq: 1 })
  )
  state = applyContextStreamEvent(
    state,
    "tool",
    { id: "call-1", name: "local_shell", state: "approval-requested", input: { command: "rm -rf /tmp/x" }, seq: 2 }
  )
  state = applyContextStreamEvent(state, "approval", { id: "appr-1", tool: "local_shell", seq: 3 })
  assert.equal(countPendingApprovals(state), 1)
  const toolPart = state.live?.parts.find((p) => p.type === "tool")
  assert.equal(toolPart?.type === "tool" ? toolPart.approval?.id : undefined, "appr-1")
})

test("本地乐观用户消息排到列表末尾并标记 running；空文本不处理", () => {
  let state = applyContextStreamEvent(
    EMPTY_CONTEXT_STREAM,
    "snapshot",
    snapshot([], { running: true, seq: 1 })
  )
  state = applyContextStreamEvent(state, "text", textEvent("先回", 2))
  const next = appendLocalUserMessage(state, "新问题", "u-local")
  // 先前的 live 已落回列表，新用户消息在其后。
  assert.equal(next.messages.at(-1)?.id, "u-local")
  assert.equal(next.live, null)
  assert.equal(next.running, true)
  assert.equal(appendLocalUserMessage(next, "   ", "u-empty"), next)
})

test("title 与 error 事件各自更新标题与错误提示", () => {
  let state: ContextStreamState = { ...EMPTY_CONTEXT_STREAM, lastSeq: 1 }
  state = applyContextStreamEvent(state, "title", { title: "修登录接口", seq: 2 })
  assert.equal(state.title, "修登录接口")
  state = applyContextStreamEvent(state, "error", { message: "该会话正在回复中", seq: 3 })
  assert.equal(state.error, "该会话正在回复中")
  // snapshot 会清掉旧错误（全量对齐瞬时态）。
  state = applyContextStreamEvent(state, "snapshot", snapshot([], { seq: 4 }))
  assert.equal(state.error, null)
})

test("失败回合 error → snapshot → done(error) 后错误提示落定，下一次发送清空", () => {
  let state: ContextStreamState = { ...EMPTY_CONTEXT_STREAM, lastSeq: 1 }
  state = applyContextStreamEvent(state, "error", { message: "会话忙", seq: 2 })
  state = applyContextStreamEvent(state, "snapshot", snapshot([], { seq: 3 }))
  assert.equal(state.error, null)
  state = applyContextStreamEvent(state, "done", { context_id: "ctx-1", error: "会话忙", seq: 4 })
  assert.equal(state.error, "会话忙")
  state = appendLocalUserMessage(state, "重试一下", "m1")
  assert.equal(state.error, null)
})
