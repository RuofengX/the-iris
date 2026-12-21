// 与 Rust 宿主 /api/state 对齐的类型。

export type PolicyValue = "allow" | "ask" | "deny"

export type AppState = {
  configured: boolean
  model: string | null
  base_url: string | null
  has_key: boolean
  policy: {
    active: string
    sets: Record<string, Record<string, PolicyValue>>
  }
  tools: Record<string, boolean>
  groups: Record<string, string[]>
  prefs: { show_reasoning: boolean }
  runtime: { running: boolean; error?: string }
  session: { contextId: string | null; messages: ChatMessage[] }
}

export type ToolState =
  | "input-available"
  | "approval-requested"
  | "output-available"
  | "output-error"

export type Decision = "once" | "session" | "deny"

export type Approval = {
  id: string
  decision?: Decision
}

export type TextPart = { type: "text"; text: string }
export type ReasoningPart = { type: "reasoning"; text: string }
export type ToolPart = {
  type: "tool"
  id: string
  name: string
  input: unknown
  state: ToolState
  output?: unknown
  errorText?: string
  approval?: Approval
}

export type MessagePart = TextPart | ReasoningPart | ToolPart

export type ChatMessage = {
  id: string
  role: "user" | "assistant"
  parts: MessagePart[]
}

/** 界面独有字段：流式中的消息不落盘，用 streaming / error 控制展示。 */
export type UiMessage = ChatMessage & {
  streaming?: boolean
  error?: string
}
