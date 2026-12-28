import assert from "node:assert/strict"
import test from "node:test"
import {
  buildTurnSegments,
  consolidateTurnParts,
  arrangeTurnBlocks,
  stripMessageRefTags,
  isConsolidatedProcessLive,
  joinTextFragments,
  hasPendingApprovalIn,
  isReasoningTempOpen,
  isSegmentLive,
  rejoinSplitFencedCode,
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

test("未闭合代码围栏被工具调用截断时，把闭合围栏前的代码残片拼回原代码块，后续正文不被吞进代码框", () => {
  const head = "```json\n{\n  \"id\": \"tweet-writer\",\n  \"default"
  const tail = '": false }\n```\n\n如果你说的“卡片”是推文样式 UI，卡片已经直接渲染在对话里了 👆\n\n（另外可以用 `card_create` 建出来。）'
  const parts: MessagePart[] = [
    { type: "text", text: head },
    { ...tool("call_6", "output-available"), name: "render_ui" },
    { type: "text", text: tail },
  ]
  const fixed = rejoinSplitFencedCode(parts)
  assert.equal(fixed.length, 3)
  assert.equal(fixed[0].type, "text")
  assert.equal(fixed[0].type === "text" && fixed[0].text, head + '": false }\n```\n')
  assert.equal(fixed[1].type, "tool")
  assert.equal(fixed[2].type, "text")
  assert.equal(
    fixed[2].type === "text" && fixed[2].text.startsWith("如果你说的“卡片”"),
    true
  )
  assert.equal(fixed[2].type === "text" && fixed[2].text.includes("```"), false)
})

test("代码围栏拼合：仅闭合残片无后续正文时不留空 text；无闭合围栏时保持原样交给 Streamdown 自动闭合", () => {
  const onlyFence: MessagePart[] = [
    { type: "text", text: "```json\n{\"a\":" },
    { ...tool("c1", "output-available"), name: "render_ui" },
    { type: "text", text: "1\n```\n" },
  ]
  const fixedOnlyFence = rejoinSplitFencedCode(onlyFence)
  assert.equal(fixedOnlyFence.length, 2)
  assert.equal(fixedOnlyFence[0].type === "text" && fixedOnlyFence[0].text, '```json\n{"a":1\n```\n')

  const noClose: MessagePart[] = [
    { type: "text", text: "```json\n{" },
    { ...tool("c2", "output-available"), name: "shell" },
    { type: "text", text: "这是工具后的正常说明" },
  ]
  const fixedNoClose = rejoinSplitFencedCode(noClose)
  assert.equal(fixedNoClose[2].type === "text" && fixedNoClose[2].text, "这是工具后的正常说明")

  const normalClosed: MessagePart[] = [
    { type: "text", text: "```ts\nconst a = 1\n```" },
    { ...tool("c3", "output-available"), name: "shell" },
    { type: "text", text: "\n\n```bash\necho hi\n```\n收尾" },
  ]
  const fixedNormal = rejoinSplitFencedCode(normalClosed)
  assert.deepEqual(fixedNormal, normalClosed)
})

test("工具打断的连续文本无缝拼接且过程块集中在正文上方", () => {
  assert.equal(joinTextFragments("免费图片网站", "试试。"), "免费图片网站试试。")
  assert.equal(joinTextFragments("有结果", "了，我看看"), "有结果了，我看看")
  assert.equal(joinTextFragments("hello", "world"), "hello world")
  assert.equal(joinTextFragments("说明如下", "```json"), "说明如下\n\n```json")

  const parts = [
    { type: "text", text: "我改用其他免费图片网站" },
    { type: "tool", id: "t1", name: "browser_goto", state: "output-available", input: {} },
    { type: "text", text: "试试。有结果" },
    { type: "tool", id: "t2", name: "browser_read", state: "output-available", input: {} },
    { type: "text", text: "了，我看看具体文件。" },
  ] as never[]
  const blocks = consolidateTurnParts(parts)
  assert.equal(blocks.length, 2)
  assert.equal(blocks[0].kind, "process")
  assert.equal(blocks[1].kind, "text")
  assert.equal(blocks[1].kind === "text" ? blocks[1].text : "", "我改用其他免费图片网站试试。有结果了，我看看具体文件。")

  const liveTail = [...parts, { type: "tool", id: "t3", name: "shell", state: "input-available", input: {} }] as never[]
  assert.equal(isConsolidatedProcessLive(parts[1] as never, liveTail, true), true)
  assert.equal(isConsolidatedProcessLive(parts[1] as never, parts, true), false)
})

test("arrangeTurnBlocks：完整句在前工具在后；半句跨工具拼接；剥除 [m000009] 标签", () => {
  // 案例 B：完整句后接委派工具再接第二段话，顺序应为 话1 -> 工具块 -> 话2，且无 [m000009]
  const caseB = arrangeTurnBlocks([
    { type: "text", text: "我现在就试一下：把任务委派给自己，看看能否正常走通。" },
    { type: "tool", id: "d1", name: "delegate", state: "output-available", input: {} },
    { type: "text", text: "[m000009] 这次自委派成功了。" },
  ] as never[])
  assert.equal(caseB.length, 3)
  assert.equal(caseB[0].kind, "text")
  assert.equal(caseB[0].kind === "text" ? caseB[0].text : "", "我现在就试一下：把任务委派给自己，看看能否正常走通。")
  assert.equal(caseB[1].kind, "process")
  assert.equal(caseB[2].kind, "text")
  assert.equal(caseB[2].kind === "text" ? caseB[2].text : "", "这次自委派成功了。")

  // 案例 A：半句被工具截断后无缝拼回整句，工具块放在完整句之后
  const caseA = arrangeTurnBlocks([
    { type: "text", text: "改用免费图片网站" },
    { type: "tool", id: "t1", name: "browser_goto", state: "output-available", input: {} },
    { type: "text", text: "试试，有结果" },
    { type: "tool", id: "t2", name: "browser_read", state: "output-available", input: {} },
    { type: "text", text: "了。" },
  ] as never[])
  assert.equal(caseA.length, 2)
  assert.equal(caseA[0].kind, "text")
  assert.equal(caseA[0].kind === "text" ? caseA[0].text : "", "改用免费图片网站试试，有结果了。")
  assert.equal(caseA[1].kind, "process")
  assert.equal(stripMessageRefTags("[m000009] 开头"), "开头")
})
