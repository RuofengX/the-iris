import assert from "node:assert/strict"
import test from "node:test"
import {
  buildTurnSegments,
  hasPendingApprovalIn,
  isReasoningTempOpen,
  isSegmentLive,
  summarizeProcessSegment,
  segmentRenderBlocks,
  shouldExpandProcessSegment,
} from "./process-segments.ts"
import type { MessagePart, ToolPart } from "./types.ts"
import type { ProcessItem } from "./process-segments.ts"

function tool(id: string, state: ToolPart["state"], approval?: ToolPart["approval"]): ToolPart {
  return { type: "tool", id, name: "shell", input: { command: "ls" }, state, ...(approval ? { approval } : {}) }
}

test("连续思考与工具合并为一个过程分段，text 正文成为分段边界", () => {
  const parts: MessagePart[] = [
    { type: "reasoning", text: "想" },
    tool("t1", "input-available"),
    tool("t2", "output-available"),
    { type: "text", text: "正文一" },
    tool("t3", "output-available"),
    { type: "text", text: "正文二" },
  ]
  const segs = buildTurnSegments(parts)
  assert.equal(segs.length, 4)
  assert.equal(segs[0].kind, "process")
  assert.equal(segs[0].kind === "process" && segs[0].items.length, 3)
  assert.equal(segs[1].kind, "text")
  assert.equal(segs[2].kind, "process")
  assert.equal(segs[3].kind, "text")
  // 只有流式中的末尾过程分段是 live；text 后面前面的分段全部立刻非 live。
  assert.equal(isSegmentLive(segs[0], segs, true), false)
  assert.equal(isSegmentLive(segs[2], segs, true), false)
  const trailingOnly = buildTurnSegments(parts.slice(0, 5))
  assert.equal(isSegmentLive(trailingOnly[2], trailingOnly, true), true)
  // 新正文追加到末尾：原过程分段立即退出临时展现（自动折叠）。
  const withText = [...parts, { type: "text", text: "结论" } as MessagePart]
  const segs2 = buildTurnSegments(withText)
  assert.equal(segs2.at(-1)?.kind, "text")
  assert.equal(isSegmentLive(segs2[2], segs2, true), false)
  // 回合结束/中断：所有分段都不再 live。
  assert.equal(isSegmentLive(segs[2], segs, false), false)
})

test("思考仅在活跃分段最后一个片段时临时展开；审批未决强制展开分段", () => {
  assert.equal(isReasoningTempOpen({ segmentLive: true, isLastInSegment: true }), true)
  assert.equal(isReasoningTempOpen({ segmentLive: true, isLastInSegment: false }), false)
  assert.equal(isReasoningTempOpen({ segmentLive: false, isLastInSegment: true }), false)

  const pending = [tool("t1", "approval-requested", { id: "a1" })]
  assert.equal(hasPendingApprovalIn(pending), true)
  assert.equal(shouldExpandProcessSegment({ live: false, manualOpen: false, hasApproval: true }), true)
  // 已决定或已执行后不再强制。
  const decided = [tool("t1", "input-available", { id: "a1", decision: "once" })]
  assert.equal(hasPendingApprovalIn(decided), false)
  assert.equal(shouldExpandProcessSegment({ live: false, manualOpen: false, hasApproval: false }), false)
  assert.equal(shouldExpandProcessSegment({ live: false, manualOpen: true, hasApproval: false }), true)
})

test("过程摘要精简为调用次数与思考次数", () => {
  const items: ProcessItem[] = []
  for (let i = 0; i < 3; i++) items.push({ ...tool("c" + i, "output-available"), name: "shell" })
  for (let i = 0; i < 6; i++) items.push({ ...tool("r" + i, "output-available"), name: "fs_read" })
  for (let i = 0; i < 3; i++) items.push({ type: "reasoning", text: "t" + i })
  assert.equal(summarizeProcessSegment(items), "调用了 9 次工具，思考了 3 次")

  assert.equal(summarizeProcessSegment([tool("t1", "output-available")]), "调用了 1 次工具")
  assert.equal(summarizeProcessSegment([{ type: "reasoning", text: "a" }, { type: "reasoning", text: "b" }]), "思考了 2 次")
})

test("连续工具合并成横向平铺块，思考保持独立行并保留原下标", () => {
  const items: ProcessItem[] = [
    { type: "reasoning", text: "r1" },
    { ...tool("t1", "output-available"), name: "shell" },
    { ...tool("t2", "output-available"), name: "shell" },
    { type: "reasoning", text: "r2" },
    { ...tool("t3", "output-available"), name: "fs_read" },
    { ...tool("t4", "input-available"), name: "shell" },
  ]
  const blocks = segmentRenderBlocks(items)
  assert.equal(blocks.length, 4)
  assert.equal(blocks[0].kind, "reasoning")
  assert.equal(blocks[0].kind === "reasoning" ? blocks[0].itemIndex : -1, 0)
  assert.equal(blocks[1].kind === "tools" && blocks[1].tools.length, 2)
  assert.equal(blocks[2].kind === "reasoning" && blocks[2].itemIndex, 3)
  assert.equal(blocks[3].kind === "tools" && blocks[3].tools.length, 2)
})
