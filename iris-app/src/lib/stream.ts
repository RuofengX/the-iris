// 把 /api/chat 的 SSE 事件应用到界面消息上。
// 只用纯函数：part 按事件到达顺序排列，同类连续片段合并。

import type {
  Approval,
  Decision,
  MessagePart,
  ToolPart,
  ToolState,
  UiMessage,
} from "@/lib/types"

export type ToolEvent = {
  id: string
  name?: string
  input?: unknown
  state: ToolState
  output?: unknown
  errorText?: string
  approval?: Approval
}

export type ApprovalEvent = {
  id: string
  tool?: string
  input?: unknown
}

/** reasoning / text 追加 delta，同类型相邻则合并。 */
export function appendDelta(
  parts: MessagePart[],
  type: "text" | "reasoning",
  delta: string
): MessagePart[] {
  if (delta.length === 0) {
    return parts
  }
  const last = parts.at(-1)
  if (last && last.type === type) {
    return [...parts.slice(0, -1), { ...last, text: last.text + delta }]
  }
  return [...parts, { type, text: delta }]
}

/** 按工具调用 id 新建或更新 tool part。 */
export function applyToolEvent(
  parts: MessagePart[],
  event: ToolEvent
): MessagePart[] {
  const index = parts.findIndex(
    (part) => part.type === "tool" && part.id === event.id
  )
  if (index === -1) {
    const part: ToolPart = {
      type: "tool",
      id: event.id,
      name: event.name ?? event.id,
      input: event.input ?? null,
      state: event.state,
    }
    if (event.output !== undefined) part.output = event.output
    if (event.errorText !== undefined) part.errorText = event.errorText
    if (event.approval) part.approval = event.approval
    return [...parts, part]
  }

  const normalizedEvent = event.state === "output-error" && event.errorText === "用户拒绝"
    ? { ...event, state: "output-denied" as const, errorText: "已拒绝" }
    : event
  const current = parts[index] as ToolPart
  const updated: ToolPart = {
    ...current,
    name: normalizedEvent.name ?? current.name,
    input: normalizedEvent.input !== undefined ? normalizedEvent.input : current.input,
    state: normalizedEvent.state,
    output: normalizedEvent.output !== undefined ? normalizedEvent.output : current.output,
    errorText:
      normalizedEvent.errorText !== undefined ? normalizedEvent.errorText : current.errorText,
    approval: normalizedEvent.approval
      ? { ...current.approval, ...normalizedEvent.approval }
      : current.approval,
  }
  return [...parts.slice(0, index), updated, ...parts.slice(index + 1)]
}

/**
 * approval 事件只用于展示审批卡片：
 * tool 事件已带 approval 时不重复处理；否则按工具名找到对应 part 补上审批 id。
 */
export function applyApprovalEvent(
  parts: MessagePart[],
  event: ApprovalEvent
): MessagePart[] {
  const byApproval = parts.findIndex(
    (part) => part.type === "tool" && part.approval?.id === event.id
  );
  const index =
    byApproval !== -1
      ? byApproval
      : findLastToolIndex(parts, (part) => part.name === event.tool);
  if (index === -1) {
    return parts
  }
  const current = parts[index] as ToolPart
  if (current.approval?.id === event.id) {
    return parts
  }
  const updated: ToolPart = {
    ...current,
    state: "approval-requested",
    approval: { id: event.id },
  }
  return [...parts.slice(0, index), updated, ...parts.slice(index + 1)]
}

function findLastToolIndex(
  parts: MessagePart[],
  predicate: (part: ToolPart) => boolean
): number {
  for (let i = parts.length - 1; i >= 0; i -= 1) {
    const part = parts[i]
    if (part.type === "tool" && !part.approval && predicate(part)) {
      return i
    }
  }
  return -1
}

/** 记下审批结果；后续 tool 事件会更新 state。 */
export function setApprovalDecision(
  parts: MessagePart[],
  approvalId: string,
  decision: Decision
): MessagePart[] {
  const index = parts.findIndex(
    (part) => part.type === "tool" && part.approval?.id === approvalId
  )
  if (index === -1) {
    return parts
  }
  const current = parts[index] as ToolPart
  // 本地立即切到对应执行/拒绝态（不等下一帧闪烁），后端随后补发的 input-available / output-denied 会再对齐。
  const updated: ToolPart =
    decision === "deny"
      ? { ...current, state: "output-denied", errorText: "已拒绝", approval: { id: approvalId, decision } }
      : { ...current, state: "input-available", approval: { id: approvalId, decision } }
  return [...parts.slice(0, index), updated, ...parts.slice(index + 1)]
}

const TOOL_STATES: ToolState[] = [
  "input-streaming",
  "input-available",
  "approval-requested",
  "approval-responded",
  "output-available",
  "output-error",
  "output-denied",
]

function isApproval(value: unknown): value is Approval {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as { id?: unknown }).id === "string"
  )
}

function str(value: unknown): string | undefined {
  return typeof value === "string" ? value : undefined
}

/** 把一条原始 SSE 事件应用到助手消息上。 */
export function applyChatEvent(
  message: UiMessage,
  event: string,
  payload: unknown
): UiMessage {
  if (typeof payload !== "object" || payload === null) {
    return message
  }
  const data = payload as Record<string, unknown>

  if (event === "reasoning" || event === "text") {
    const delta = str(data.delta) ?? ""
    return { ...message, parts: appendDelta(message.parts, event, delta) }
  }

  if (event === "tool") {
    const id = str(data.id)
    const state = TOOL_STATES.includes(data.state as ToolState)
      ? (data.state as ToolState)
      : undefined
    if (!id || !state) {
      return message
    }
    const toolEvent: ToolEvent = {
      id,
      state,
      name: str(data.name),
      input: data.input,
      output: data.output,
      errorText: str(data.errorText),
      approval: isApproval(data.approval) ? data.approval : undefined,
    }
    return { ...message, parts: applyToolEvent(message.parts, toolEvent) }
  }

  if (event === "approval") {
    const id = str(data.id)
    if (!id) {
      return message
    }
    const approvalEvent: ApprovalEvent = {
      id,
      tool: str(data.tool),
      input: data.input,
    }
    return { ...message, parts: applyApprovalEvent(message.parts, approvalEvent) }
  }

  if (event === "error") {
    return { ...message, error: str(data.message) ?? "未知错误" }
  }

  return message
}


/** 即时临时标题：与后端 `title::provisional_title` 同一规则，点发送时先乐观更新侧栏。 */
export function provisionalTitle(raw: string): string {
  const first = raw
    .split("\n")
    .map((l) => l.trim())
    .find((l) => l.length > 0 && !l.startsWith("```") && !l.startsWith("~~~")) ?? ""
  const cleaned = first
    .replace(/^[\s#*\-+`"'「『“]+/u, "")
    .replace(/[`"'”」』。．.,，!!！??？::\s]+$/u, "")
  const out = Array.from(cleaned).slice(0, 20).join("")
  return out || "新对话"
}

/** 流结束或被中止时，对尚未收尾的工具做诚实收尾：绝不把没收到的输出伪造成 output-available。 */export function settleStreamingParts(parts: MessagePart[], aborted: boolean): MessagePart[] {
  return parts.map((part) => {
    if (part.type !== "tool") return part
    if (isRunningPart(part) || part.state === "approval-requested") {
      return {
        ...part,
        state: "output-error",
        errorText: aborted ? "已取消" : "已中断",
      }
    }
    return part
  })
}

function isRunningPart(part: ToolPart): boolean {
  return part.state === "input-available" || part.state === "input-streaming"
}

/**
 * 恢复快照：
 * - 冷恢复（页面重载、打开本地历史会话）：本页 SSE 已断开，运行中工具收为已中断；
 *   但仍在后端挂起等待的 approval-requested 审批保留原态，用户刷新页面后仍能批准或拒绝。
 * - live=true（围观对端会话快照）：任务在后端继续跑，工具状态完全以后端为准，原样保留。
 */
export function normalizeRestoredMessages(
  messages: UiMessage[],
  opts?: { live?: boolean }
): UiMessage[] {
  return messages.map((message) => ({
    ...message,
    streaming: false,
    parts: opts?.live
      ? message.parts
      : message.parts.map((part) =>
          part.type === "tool" && part.state === "approval-requested"
            ? part
            : settleStreamingParts([part], false)[0]
        ),
  }))
}
