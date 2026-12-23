// 过程分段（Process Segment）模型：纯函数，方便 Node 直接单测。
// 规则：
// - 只有模型直接输出的 text 片段永久直接展示，不折叠。
// - 连续的 reasoning / tool 片段合并为一个过程分段。
// - 只有当前流式消息末尾的那个过程分段处于「临时展现」展开态；它一旦被后面的 text 片段接续
//   （模型开始直接输出），或流式结束/取消，就立刻进入偏好折叠状态（A→B）。
// - 分段内部：思考只在它是活跃分段最后一个片段（即正在流式思考）时临时展开；工具只在 running 时展开。
// - 偏好折叠允许用户手动展开；唯一例外是分段内存在未决定的审批，必须强制保持展开。

import type { MessagePart, ReasoningPart, TextPart, ToolPart } from "./types.ts"

export type ProcessItem = ReasoningPart | ToolPart

export type TurnSegment =
  | { kind: "text"; key: string; part: TextPart; index: number }
  | { kind: "process"; key: string; items: ProcessItem[]; startIndex: number }

export function buildTurnSegments(parts: MessagePart[]): TurnSegment[] {
  const segments: TurnSegment[] = []
  for (let i = 0; i < parts.length; i += 1) {
    const part = parts[i]
    if (part.type === "text") {
      segments.push({ kind: "text", key: `text-${i}`, part, index: i })
      continue
    }
    if (part.type !== "reasoning" && part.type !== "tool") continue
    const last = segments.at(-1)
    if (last && last.kind === "process") {
      last.items.push(part)
    } else {
      segments.push({ kind: "process", key: `proc-${i}`, items: [part], startIndex: i })
    }
  }
  return segments
}

/** 只有流式进行中的消息、且位于消息末尾的过程分段才是活跃（临时展现）分段。 */
export function isSegmentLive(seg: TurnSegment, all: TurnSegment[], messageStreaming: boolean): boolean {
  if (!messageStreaming || seg.kind !== "process") return false
  const last = all.at(-1)
  return Boolean(last && last.kind === "process" && last.key === seg.key)
}

export function hasPendingApprovalIn(items: ProcessItem[]): boolean {
  return items.some(
    (item) =>
      item.type === "tool" &&
      item.state === "approval-requested" &&
      !item.approval?.decision
  )
}

/** 分段展开判定：审批未决强制展开；其余偏好折叠、可被手动覆盖、live 切换时重置回自动态（由组件同步）。 */
export function shouldExpandProcessSegment(opts: {
  live: boolean
  manualOpen: boolean
  hasApproval: boolean
}): boolean {
  if (opts.hasApproval) return true
  return opts.manualOpen
}

/** 分段内思考项临时展开条件：当前分段正在临时展现、且该思考是最后一个片段（正在流式输出）。 */
export function isReasoningTempOpen(opts: { segmentLive: boolean; isLastInSegment: boolean }): boolean {
  return opts.segmentLive && opts.isLastInSegment
}

/**
 * 精简过程摘要：只汇总工具调用总次数与思考次数。
 * 例：「调用了 4 次工具，思考了 2 次」；只有一种时只显示那一种。
 */
export function summarizeProcessSegment(items: ProcessItem[]): string {
  let tools = 0, thoughts = 0
  for (const item of items) {
    if (item.type === "reasoning") thoughts += 1
    else tools += 1
  }
  const parts: string[] = []
  if (tools > 0) parts.push(`调用了 ${tools} 次工具`)
  if (thoughts > 0) parts.push(`思考了 ${thoughts} 次`)
  return parts.length > 0 ? parts.join("，") : "过程记录"
}

export type SegmentBlock =
  | { kind: "reasoning"; item: ReasoningPart; itemIndex: number }
  | { kind: "tools"; tools: ToolPart[] }

/**
 * 把过程分段拆成渲染块：思考独立成块（保持整行下拉），相邻连续的工具合并成一个横向平铺块。
 * itemIndex 保留原 items 下标，用于判断思考是否为最后片段（临时展现规则不变）。
 */
export function segmentRenderBlocks(items: ProcessItem[]): SegmentBlock[] {
  const blocks: SegmentBlock[] = []
  items.forEach((item, itemIndex) => {
    if (item.type === "reasoning") {
      blocks.push({ kind: "reasoning", item, itemIndex })
      return
    }
    const last = blocks.at(-1)
    if (last && last.kind === "tools") {
      last.tools.push(item)
    } else {
      blocks.push({ kind: "tools", tools: [item] })
    }
  })
  return blocks
}
