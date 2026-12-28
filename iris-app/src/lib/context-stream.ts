// 统一底层会话视图的纯状态归约：把 `/api/contexts/{id}/events` 的 SSE 事件折成一个
// 可直接渲染的会话状态。与 React 无关，方便 `node --test` 直接单测。
//
// 规则（contracts/session-workspace-impl.md 第 3.2 节）：
// - `snapshot`：全量替换消息列表并重设 `lastSeq`。若后端标记 `running` 且列表末尾是
//   未完成的 assistant 消息，则把它摘出来作为本地流式 `live` 消息，后续增量继续叠在它
//   上面，避免与列表末尾重复渲染。
// - 非 `snapshot` 事件：`seq <= lastSeq` 一律忽略（防重）；否则更新 `lastSeq` 后把
//   `text` / `reasoning` / `tool` / `approval` / `error` 用现有 `applyChatEvent` 叠到
//   `live` 上。
// - `done`：把 `live` 并回消息列表并清空，`running` 置 false。

import { applyChatEvent, setApprovalDecision } from "./stream.ts"
import type { ContextCompact, Decision, UiMessage } from "./types.ts"

export const LIVE_ASSISTANT_ID = "context-live-assistant"

export type ContextStreamState = {
  /** 已确定的消息列表（不含正在流式输出的 live 消息）。 */
  messages: UiMessage[]
  /** 当前流式中的 assistant（渲染时排在 messages 之后）。 */
  live: UiMessage | null
  /** 已处理的最大 seq；非 snapshot 事件 seq <= lastSeq 时忽略。 */
  lastSeq: number
  running: boolean
  compact: ContextCompact | null
  /** SSE `title` 事件带来的会话标题（没有则为 null）。 */
  title: string | null
  /** SSE `error` 事件带来的错误提示。 */
  error: string | null
}

export const EMPTY_CONTEXT_STREAM: ContextStreamState = {
  messages: [],
  live: null,
  lastSeq: 0,
  running: false,
  compact: null,
  title: null,
  error: null,
}

export function emptyLiveAssistant(): UiMessage {
  return {
    id: LIVE_ASSISTANT_ID,
    role: "assistant",
    parts: [],
    streaming: true,
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

function asMessages(value: unknown): UiMessage[] {
  if (!Array.isArray(value)) return []
  return value
    .filter(isRecord)
    .filter((m) => typeof m.id === "string" && (m.role === "user" || m.role === "assistant"))
    .map((m) => ({
      ...(m as unknown as UiMessage),
      streaming: false,
    }))
}

function isPartialAssistant(message: UiMessage | undefined): message is UiMessage {
  if (!message) return false
  if (message.role !== "assistant") return false
  // 后端快照里未完成的 assistant 通常没有正文，但可能已带工具/思考片段；
  // 只要回合仍在跑，末尾的 assistant 就是当前正在流式的那一条。
  return true
}

function num(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null
}

function str(value: unknown): string | undefined {
  return typeof value === "string" && value.length > 0 ? value : undefined
}

/** 把单个 SSE 事件应用到会话状态。纯函数，不修改入参。 */
export function applyContextStreamEvent(
  state: ContextStreamState,
  eventName: string,
  payload: unknown
): ContextStreamState {
  if (eventName === "snapshot") {
    return applySnapshot(state, payload)
  }
  if (!isRecord(payload)) {
    return state
  }
  const seq = num(payload.seq)
  // seq 防重：旧序号或重复序号直接忽略。
  if (seq !== null && seq <= state.lastSeq) {
    return state
  }
  const lastSeq = seq !== null ? seq : state.lastSeq

  if (eventName === "steer") {
    // 中途插话：已流出的半截 live 落成历史段落，插入用户插话；后续新模型流进入新的 live。
    const text = str(payload.text)?.trim()
    if (!text) return state
    const hasDup = state.messages.at(-1)?.role === "user"
      && (state.messages.at(-1)?.parts ?? []).some((pt) => pt.type === "text" && pt.text === text)
    const settled = state.live && state.live.parts.length > 0
      ? { ...state, messages: [...state.messages, { ...state.live, streaming: false }], live: null }
      : { ...state, live: null }
    const userMsg: UiMessage = { id: `steer-${seq ?? Date.now()}`, role: "user", parts: [{ type: "text", text }] }
    return {
      ...settled,
      lastSeq,
      messages: hasDup ? settled.messages : [...settled.messages, userMsg],
      running: true,
    }
  }

  if (eventName === "done") {
    // 后端失败回合按 error → snapshot（清瞬时错误）→ done（带 error 字段）发出，在 done 落定持久错误。
    const doneError = str(payload.error) ?? state.error
    return finishLive({ ...state, lastSeq, running: false, error: doneError })
  }

  if (eventName === "title") {
    const title = str(payload.title)
    return title ? { ...state, lastSeq, title } : { ...state, lastSeq }
  }

  if (eventName === "text" || eventName === "reasoning" || eventName === "tool" || eventName === "approval" || eventName === "error") {
    const base = state.live ?? emptyLiveAssistant()
    const next = applyChatEvent(base, eventName, payload)
    const streaming = next.error ? next.streaming : true
    const live: UiMessage = { ...next, streaming }
    return {
      ...state,
      lastSeq,
      running: true,
      live,
      error: eventName === "error" ? str(payload.message) ?? "未知错误" : state.error,
    }
  }

  return { ...state, lastSeq }
}

function applySnapshot(state: ContextStreamState, payload: unknown): ContextStreamState {
  if (!isRecord(payload)) return state
  const messages = asMessages(payload.messages)
  const running = payload.running === true
  let live: UiMessage | null = null
  // 回合仍在跑且快照末尾是未完成的 assistant：摘出来作为 live，避免后续增量与列表末尾双拼。
  if (running && isPartialAssistant(messages.at(-1))) {
    const tail = messages[messages.length - 1]
    live = { ...tail, id: LIVE_ASSISTANT_ID, streaming: true }
    messages.pop()
  }
  const seq = num(payload.seq)
  const compact = isRecord(payload.compact) ? (payload.compact as unknown as ContextCompact) : state.compact
  return {
    messages,
    live,
    lastSeq: seq ?? 0,
    running,
    compact,
    title: state.title,
    error: null,
  }
}

function finishLive(state: ContextStreamState): ContextStreamState {
  const live = state.live
  if (!live) {
    return { ...state, running: false, error: state.error }
  }
  const settled: UiMessage = { ...live, streaming: false }
  // 空流式占位不落成空气泡。
  if (settled.parts.length === 0 && !settled.error) {
    return { ...state, live: null, running: false }
  }
  return {
    ...state,
    messages: [...state.messages, settled],
    live: null,
    running: false,
  }
}

/** 渲染用消息列表：已确定消息 + 流式中的 live 消息。 */
export function mergedMessages(state: ContextStreamState): UiMessage[] {
  return state.live ? [...state.messages, state.live] : state.messages
}

/** 本地乐观追加一条用户消息（发送接口返回后立即上屏；下一次 snapshot 会全量对齐）。 */
export function appendLocalUserMessage(
  state: ContextStreamState,
  text: string,
  id: string
): ContextStreamState {
  const trimmed = text.trim()
  if (!trimmed) return state
  // 先把可能还挂着的流式 live 落回列表，保证新消息排在它后面而不是插到前面。
  const settled = state.live ? finishLive(state) : state
  const message: UiMessage = {
    id,
    role: "user",
    parts: [{ type: "text", text: trimmed }],
  }
  return {
    ...settled,
    messages: [...settled.messages, message],
    running: true,
    error: null,
  }
}

/** 本地更新某条审批决定（只改 part，不改消息序列）。 */
export function patchMessageParts(
  state: ContextStreamState,
  messageId: string,
  fn: (parts: UiMessage["parts"]) => UiMessage["parts"]
): ContextStreamState {
  let changed = false
  const messages = state.messages.map((message) => {
    if (message.id !== messageId) return message
    changed = true
    return { ...message, parts: fn(message.parts) }
  })
  const live = state.live && state.live.id === messageId
    ? { ...state.live, parts: fn(state.live.parts) }
    : state.live
  if (live !== state.live) changed = true
  return changed ? { ...state, messages, live } : state
}

/** 本地记下审批结果（所有消息与 live 里带同一审批 id 的 tool part 都同步更新）。 */
export function patchApprovalDecision(
  state: ContextStreamState,
  approvalId: string,
  decision: Decision
): ContextStreamState {
  const messages = state.messages.map((message) => ({
    ...message,
    parts: setApprovalDecision(message.parts, approvalId, decision),
  }))
  const live = state.live
    ? { ...state.live, parts: setApprovalDecision(state.live.parts, approvalId, decision) }
    : null
  return { ...state, messages, live }
}

/** 统计当前仍待决定的审批数（用于顶栏/侧栏红点）。 */
export function countPendingApprovals(state: ContextStreamState): number {
  return mergedMessages(state).reduce((sum, message) => {
    return (
      sum +
      message.parts.filter(
        (part) =>
          part.type === "tool" &&
          part.state === "approval-requested" &&
          !part.approval?.decision
      ).length
    )
  }, 0)
}
