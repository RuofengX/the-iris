// `delegate` 委派卡的宽容解析与侧栏子代理列表提取：纯函数，方便 `node --test` 单测。
//
// 后端 `delegate` 工具卡的 `output` 可能是：
// - A2A 成功回复 JSON 对象：`{ agent_ref, context_id, task_id, state, reply, files, ... }`
// - 上述对象的 JSON 字符串（ToolResultContent 文本化）
// - infer 事件发来的精简摘要 `{ agent_ref, context_id, task_id, state }`
// - 包了一层数组/内容块：`[{ type: "text", text: "{...}" }, { type: "json", value: {...} }]`
// 全部宽容解析，字段缺失不报错。

import type { MessagePart, ToolPart } from "./types.ts"

export const DEFAULT_DELEGATE_AGENT_REF = "local:iris"

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

function nonEmptyString(value: unknown): string | undefined {
  if (typeof value !== "string") return undefined
  const trimmed = value.trim()
  return trimmed.length > 0 ? trimmed : undefined
}

function tryParseJson(raw: string): unknown {
  const text = raw.trim()
  if (!text.startsWith("{") && !text.startsWith("[") && !text.startsWith('"')) {
    return undefined
  }
  try {
    return JSON.parse(text)
  } catch {
    return undefined
  }
}

/** 把一个可能是对象、JSON 字符串、数组或嵌套结构的 output 展平成候选对象列表。 */
function collectCandidates(value: unknown, depth = 0): Record<string, unknown>[] {
  if (depth > 4 || value === null || value === undefined) return []
  if (typeof value === "string") {
    const parsed = tryParseJson(value)
    return parsed === undefined ? [] : collectCandidates(parsed, depth + 1)
  }
  if (Array.isArray(value)) {
    return value.flatMap((item) => collectCandidates(item, depth + 1))
  }
  if (!isRecord(value)) return []
  const out: Record<string, unknown>[] = [value]
  // 常见包装：`{ output: {...} }`、`{ value: {...} }`、`{ content: [...] }`、`{ result: {...} }`、
  // 以及工具结果内容块 `{ type: "text", text: "{...}" }`。
  for (const key of ["output", "value", "result", "content", "data", "summary", "text"]) {
    if (key in value && typeof value[key] !== "undefined") {
      out.push(...collectCandidates(value[key], depth + 1))
    }
  }
  return out
}

export type DelegateOutput = {
  contextId?: string
  taskId?: string
  agentRef?: string
}

/** 宽容解析 `delegate` 工具卡的 output，提取子会话身份。 */
export function parseDelegateOutput(output: unknown): DelegateOutput {
  const candidates = collectCandidates(output)
  let contextId: string | undefined
  let taskId: string | undefined
  let agentRef: string | undefined
  for (const obj of candidates) {
    contextId ??= nonEmptyString(obj.context_id) ?? nonEmptyString(obj.contextId)
    taskId ??= nonEmptyString(obj.task_id) ?? nonEmptyString(obj.taskId)
    agentRef ??= nonEmptyString(obj.agent_ref) ?? nonEmptyString(obj.agentRef)
  }
  const out: DelegateOutput = {}
  if (contextId) out.contextId = contextId
  if (taskId) out.taskId = taskId
  if (agentRef) out.agentRef = agentRef
  return out
}

/**
 * 把 `delegate` 的 target 规范化为 `local:<card_id>` / `peer:<peer_id>/<card_id>`。
 * - `peer:...` 原样，`local:...` 原样；
 * - 裸卡 id → `local:<id>`；
 * - 缺失/空白 → `local:iris`（与后端默认一致）。
 */
export function normalizeAgentRef(target: unknown): string {
  const raw = nonEmptyString(target)
  if (!raw) return DEFAULT_DELEGATE_AGENT_REF
  if (raw.startsWith("local:") || raw.startsWith("peer:")) return raw
  return `local:${raw}`
}

/**
 * 从 `delegate` 工具卡的 `input` 与 `output` 解析子会话身份：
 * `output` 里的 `agent_ref` 优先，其次 `input.target`（规范为带前缀形式）。
 */
export function resolveDelegateTarget(part: Pick<ToolPart, "input" | "output">): {
  agentRef: string
  contextId?: string
  taskId?: string
} {
  const input = isRecord(part.input) ? part.input : undefined
  const parsed = parseDelegateOutput(part.output)
  const agentRef = normalizeAgentRef(parsed.agentRef ?? input?.target)
  return {
    agentRef,
    contextId: parsed.contextId ?? nonEmptyString(input?.context_id) ?? nonEmptyString(input?.contextId),
    taskId: parsed.taskId ?? nonEmptyString(input?.task_id) ?? nonEmptyString(input?.taskId),
  }
}

export type SubagentState = "starting" | "running" | "approval" | "done" | "error" | "denied"

export type SubagentRef = {
  /** 规范化后的目标智能体引用。 */
  agentRef: string
  /** 子会话底层上下文 id；尚未建立时为 null（启动中）。 */
  contextId: string | null
  /** 委派时给目标的一句话摘要（来自 input.message）。 */
  summary: string
  state: SubagentState
  /** 对应的工具调用 id，用于启动中项与工具卡对齐。 */
  toolCallId: string
}

function subagentState(part: ToolPart): SubagentState {
  if (part.state === "approval-requested" && !part.approval?.decision) return "approval"
  if (part.state === "approval-requested") return "running"
  if (part.state === "output-available") return "done"
  if (part.state === "output-denied") return "denied"
  if (part.state === "output-error") return "error"
  return "running"
}

function clipSummary(raw: unknown): string {
  const text = nonEmptyString(raw) ?? ""
  const oneLine = text.replace(/\s+/g, " ").trim()
  return Array.from(oneLine).slice(0, 80).join("")
}

/**
 * 从消息 parts 中提取 `delegate` 子代理列表：
 * - 按 `(agentRef, contextId)` 去重合并：同一子会话的多次续接委派只保留一项（
 *   保留首次出现时的摘要，状态取最新一次工具卡的状态）；
 * - 还没 `contextId` 的工具卡作为「启动中」项保留（以工具调用 id 区分，不互相合并）；
 * - 已拿到 contextId 后，旧的同目标启动中项被解析后的正式项取代。
 * 输入的 parts 可以来自多条消息（按消息顺序拼接），顺序无关。
 */
export function extractSubagentRefs(parts: MessagePart[]): SubagentRef[] {
  const toolParts = parts.filter(
    (part): part is ToolPart => part.type === "tool" && part.name === "delegate"
  )

  type Entry = SubagentRef & { order: number }
  const resolved = new Map<string, Entry>()
  const pending = new Map<string, Entry>()
  const resolvedAgents = new Set<string>()

  toolParts.forEach((part, order) => {
    const input = isRecord(part.input) ? part.input : undefined
    const parsed = parseDelegateOutput(part.output)
    const agentRef = normalizeAgentRef(parsed.agentRef ?? input?.target)
    const contextId = parsed.contextId ?? nonEmptyString(input?.context_id) ?? nonEmptyString(input?.contextId)
    const summary = clipSummary(input?.message)
    const state = subagentState(part)

    if (contextId) {
      resolvedAgents.add(agentRef)
      const key = `${agentRef}!${parsed.contextId}`
      const existing = resolved.get(key)
      if (existing) {
        if (!existing.summary) existing.summary = summary
        existing.state = state
        existing.toolCallId = part.id
      } else {
        resolved.set(key, {
          agentRef,
          contextId,
          summary,
          state,
          toolCallId: part.id,
          order,
        })
      }
      return
    }

    // 尚未拿到 contextId 的卡：以工具调用 id 去重，保留最新状态。
    const existingPending = pending.get(part.id)
    if (existingPending) {
      if (!existingPending.summary) existingPending.summary = summary
      existingPending.state = state
    } else {
      pending.set(part.id, {
        agentRef,
        contextId: null,
        summary,
        state,
        toolCallId: part.id,
        order,
      })
    }
  })

  // 同目标已解析出正式子会话后，启动中占位不再展示。
  const merged: Entry[] = [...resolved.values()]
  for (const entry of pending.values()) {
    if (!resolvedAgents.has(entry.agentRef)) merged.push(entry)
  }
  merged.sort((a, b) => a.order - b.order)
  return merged.map(({ order: _order, ...ref }) => ref)
}

/** 在消息 parts 里按工具调用 id 找到 delegate 工具卡，并解析它当前的子会话身份。 */
export function findDelegateContext(
  parts: MessagePart[],
  toolCallId: string
): {
  agentRef: string
  contextId: string | null
  failed: boolean
  errorText?: string
} | null {
  const part = parts.find(
    (item): item is ToolPart =>
      item.type === "tool" && item.name === "delegate" && item.id === toolCallId
  )
  if (!part) return null
  const resolved = resolveDelegateTarget(part)
  const failed = part.state === "output-error" || part.state === "output-denied"
  return {
    agentRef: resolved.agentRef,
    contextId: resolved.contextId ?? null,
    failed,
    errorText: part.errorText,
  }
}

export type DelegateWaitResult =
  | { ok: true; agentRef: string; contextId: string }
  | { ok: false; reason: "timeout" | "failed"; errorText?: string }

/**
 * 委派卡刚发出、子会话上下文尚未产生时点击「新窗口打开」的等待循环：
 * 每 `intervalMs`（默认 1s）拉一次最新 parts，最多 `maxAttempts`（默认 15）次；
 * - 拿到 context_id → `{ ok: true }`；
 * - 委派卡进入失败/拒绝态 → `{ ok: false, reason: "failed" }`（不卡死）；
 * - 超时 → `{ ok: false, reason: "timeout" }`。
 * `poll` / `sleep` 可注入，方便单测。
 */
export async function waitForDelegateContext(opts: {
  toolCallId: string
  poll: () => Promise<MessagePart[] | null>
  intervalMs?: number
  maxAttempts?: number
  sleep?: (ms: number) => Promise<void>
}): Promise<DelegateWaitResult> {
  const intervalMs = opts.intervalMs ?? 1000
  const maxAttempts = opts.maxAttempts ?? 15
  const sleep =
    opts.sleep ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)))
  for (let attempt = 0; attempt < maxAttempts; attempt += 1) {
    let parts: MessagePart[] | null = null
    try {
      parts = await opts.poll()
    } catch {
      parts = null
    }
    if (parts) {
      const found = findDelegateContext(parts, opts.toolCallId)
      if (found?.contextId) {
        return { ok: true, agentRef: found.agentRef, contextId: found.contextId }
      }
      if (found?.failed) {
        return { ok: false, reason: "failed", errorText: found.errorText }
      }
    }
    if (attempt < maxAttempts - 1) {
      await sleep(intervalMs)
    }
  }
  return { ok: false, reason: "timeout" }
}

/** 从消息列表里收集所有 parts（侧栏子代理提取用）。 */
export function collectMessageParts(messages: Array<{ parts: MessagePart[] }>): MessagePart[] {
  return messages.flatMap((message) => message.parts)
}
