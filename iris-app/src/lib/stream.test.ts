import assert from "node:assert/strict"
import test from "node:test"
import {
  applyToolEvent,
  normalizeRestoredMessages,
  provisionalTitle,
  setApprovalDecision,
  settleStreamingParts,
} from "./stream.ts"
import type { MessagePart, ToolPart, UiMessage } from "./types.ts"

function tool(id: string, state: ToolPart["state"], extra: Partial<ToolPart> = {}): ToolPart {
  return { type: "tool", id, name: "local_shell", input: { command: "ls" }, state, ...extra }
}

test("重载恢复：运行中工具收为已中断，但仍在后端等待的审批保留原态可继续处理", () => {
  const msgs: UiMessage[] = [{
    id: "m1",
    role: "assistant",
    streaming: true,
    parts: [
      tool("t1", "input-available"),
      tool("t2", "approval-requested", { approval: { id: "a1" } }),
      tool("t3", "output-available", { output: "ok" }),
    ],
  }]
  const out = normalizeRestoredMessages(msgs)
  assert.equal(out[0].streaming, false)
  const p = out[0].parts as ToolPart[]
  assert.equal(p[0].state, "output-error")
  assert.equal(p[0].errorText, "已中断")
  assert.equal(p[1].state, "approval-requested")
  assert.equal(p[2].state, "output-available")
})

test("对端会话实时快照（live）：后端正在执行与待审批的工具状态原样保留", () => {
  const msgs: UiMessage[] = [{
    id: "m1",
    role: "assistant",
    parts: [
      tool("t1", "input-available"),
      tool("t2", "approval-requested", { approval: { id: "a2" } }),
    ],
  }]
  const out = normalizeRestoredMessages(msgs, { live: true })
  const p = out[0].parts as ToolPart[]
  assert.equal(p[0].state, "input-available")
  assert.equal(p[1].state, "approval-requested")
})

test("流提前结束与取消：区分已中断与已取消，拒绝残留运行态", () => {
  const parts: MessagePart[] = [tool("t1", "input-streaming")]
  const ended = settleStreamingParts(parts, false) as ToolPart[]
  const aborted = settleStreamingParts(parts, true) as ToolPart[]
  assert.equal(ended[0].errorText, "已中断")
  assert.equal(aborted[0].errorText, "已取消")
  assert.notEqual(ended[0].state, "output-available")
})

test("审批决定：允许立即转执行态、拒绝转 output-denied，后续后端 tool 事件继续对齐", () => {
  const parts: MessagePart[] = [tool("t1", "approval-requested", { approval: { id: "a1" } })]
  const allow = setApprovalDecision(parts, "a1", "once") as ToolPart[]
  assert.equal(allow[0].state, "input-available")
  assert.equal(allow[0].approval?.decision, "once")

  const deny = setApprovalDecision(parts, "a1", "deny") as ToolPart[]
  assert.equal(deny[0].state, "output-denied")
  assert.equal(deny[0].errorText, "已拒绝")

  const afterBackend = applyToolEvent(deny, { id: "t1", state: "output-denied", errorText: "用户拒绝" }) as ToolPart[]
  assert.equal(afterBackend[0].state, "output-denied")
  const legacy = applyToolEvent([tool("t1", "input-available")], { id: "t1", state: "output-error", errorText: "用户拒绝" }) as ToolPart[]
  assert.equal(legacy[0].state, "output-denied")
  assert.equal(legacy[0].errorText, "已拒绝")
})

test("即时临时标题：跳过代码围栏行、去装饰并限长", () => {
  assert.equal(provisionalTitle("# 帮我写一个测试\n第二行"), "帮我写一个测试")
  assert.equal(provisionalTitle("```json\n{"), "{")
  assert.equal(provisionalTitle("   "), "新对话")
  assert.equal(Array.from(provisionalTitle("字".repeat(40))).length, 20)
})
