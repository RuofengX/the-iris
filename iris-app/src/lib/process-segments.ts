// 过程分段（Process Segment）模型：纯函数，方便 Node 直接单测。
// 规则：
// - 只有模型直接输出的 text 片段永久直接展示，不折叠。
// - 连续的 reasoning / tool 片段合并为一个过程分段。
// - 只有当前流式消息末尾的那个过程分段处于「临时展现」展开态；它一旦被后面的 text 片段接续
//   （模型开始直接输出），或流式结束/取消，就立刻进入偏好折叠状态（A→B）。
// - 分段内部：思考只在它是活跃分段最后一个片段（即正在流式思考）时临时展开；工具只在 running 时展开。
// - 偏好折叠允许用户手动展开；唯一例外是分段内存在未决定的审批，必须强制保持展开。

import type { MessagePart, ReasoningPart, TextPart, ToolPart } from "./types.ts"

type FenceMarker = { char: "`" | "~"; len: number }

function isFenceCloseLine(line: string, fence: FenceMarker): boolean {
  const m = line.match(/^ {0,3}(`+|~+)[ \t\r]*$/)
  return Boolean(m && m[1][0] === fence.char && m[1].length >= fence.len)
}

function fenceOpenOnLine(line: string): FenceMarker | null {
  const m = line.match(/^ {0,3}(`{3,}|~{3,})/)
  if (!m) return null
  const run = m[1]
  const char = run[0] as "`" | "~"
  // CommonMark：反引号围栏的信息串里不能再出现反引号，避免把行内代码当成开围栏。
  if (char === "`" && line.slice(line.indexOf(run) + run.length).includes("`")) return null
  return { char, len: run.length }
}

/** 扫描一段 Markdown 末尾是否仍处于未闭合的代码围栏内。 */
function openFenceAtEnd(text: string): FenceMarker | null {
  let open: FenceMarker | null = null
  for (const line of text.split("\n")) {
    if (open) {
      if (isFenceCloseLine(line, open)) open = null
    } else {
      open = fenceOpenOnLine(line)
    }
  }
  return open
}

/** 找到 text 中闭合指定围栏的位置：返回拼回原块的 head 与围栏后的剩余正文 rest。 */
function splitAtClosingFence(text: string, fence: FenceMarker): { head: string; rest: string } | null {
  const lines = text.split("\n")
  for (let i = 0; i < lines.length; i += 1) {
    if (isFenceCloseLine(lines[i], fence)) {
      const head = lines.slice(0, i + 1).join("\n") + (i < lines.length - 1 ? "\n" : "")
      const rest = lines.slice(i + 1).join("\n").replace(/^(?:[ \t]*\n)+/, "")
      return { head, rest }
    }
  }
  return null
}

/**
 * 修复「代码块被工具调用拦腰截断」后的 Markdown 崩裂：
 * 模型在正文里写 ```json 写到一半就去调工具（如 render_ui），工具返回后接着输出 `"default` 的残尾与闭合 ```。
 * 若把工具前后的 text 分别交给 Streamdown 解析：前半段被强制闭合，后半段开头的闭合围栏反而变成新开围栏，
 * 把后面的中文说明整段吞进带行号的代码框里。
 *
 * 这里把「后续 text 开头到闭合围栏之间的代码残片」直接拼回前面未闭合的代码块，
 * 让代码块在工具/卡片之前完整闭合，后续正文以干净 Markdown 另起一段。
 */
export function rejoinSplitFencedCode(parts: MessagePart[]): MessagePart[] {
  const result: MessagePart[] = parts.map((part) => (part.type === "text" ? { ...part } : part))
  let openIdx: number | null = null

  for (let i = 0; i < result.length; i += 1) {
    const part = result[i]
    if (part.type !== "text") continue

    if (openIdx !== null) {
      const openPart = result[openIdx]
      const openFence = openPart.type === "text" ? openFenceAtEnd(openPart.text) : null
      if (openFence && openPart.type === "text") {
        const found = splitAtClosingFence(part.text, openFence)
        if (found) {
          openPart.text += found.head
          if (found.rest.trim()) {
            part.text = found.rest
            openIdx = openFenceAtEnd(part.text) ? i : null
          } else {
            part.text = ""
            openIdx = null
          }
          continue
        }
      }
      openIdx = openFenceAtEnd(part.text) ? i : null
      continue
    }

    if (openFenceAtEnd(part.text)) openIdx = i
  }

  return result.filter((part) => !(part.type === "text" && part.text.length === 0))
}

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
