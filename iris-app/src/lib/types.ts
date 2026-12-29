// 与 Rust 宿主 /api/state 对齐的类型。

import type { A2uiStyle, UiMode } from "./a2ui/types"

/** 工具的三元状态：开 / 审查 / 关（旧配置的 "deny" 读成 "off"）。 */
export type PolicyValue = "allow" | "ask" | "off"

/** 工具目录里的一条（`/api/state` 的 `tools`）。 */
export type ToolInfo = {
  name: string
  group: string
  description: string
}

export type AppState = {
  configured: boolean
  model: string | null
  base_url: string | null
  has_key: boolean
  policy: {
    active: string
    sets: Record<string, Record<string, PolicyValue>>
  }
  tools: ToolInfo[]
  runtime: { running: boolean; error?: string }
  session: { contextId: string | null; messages: ChatMessage[] }
  /** 本机免配对码开关（PRD 7.2 的 peer_open_pairing）。 */
  peer_open_pairing?: boolean
  /** 界面主题与工作区 revision（GET /api/state 的可选扩展）。 */
  ui?: {
    mode: UiMode
    a2ui_style: A2uiStyle
    experimental?: boolean
    workspace_revision: number
  }
}

/** 统一智能体目录里的一条（GET /api/agents）。 */
export type AgentInfo = {
  ref: string
  name: string
  /** 头像图标：emoji 或短符号；空/缺省用默认机器人符号。 */
  icon?: string
  description?: string
  kind: "local" | "peer"
  card_id: string
  peer_id?: string
  peer_name?: string
  shared?: boolean
  model?: string
  online?: boolean
}

/** 会话摘要（GET /api/conversations）。 */
export type ConversationSummary = {
  id: string
  agent_ref: string
  title: string
  context_id?: string | null
  task_id?: string | null
  created_at?: number
  updated_at?: number
  message_count?: number
  /** 归属：local（缺省）= 我发起的会话；peer = 对端通过 A2A 调进来产生的会话。 */
  origin?: "local" | "peer"
  /** 是否已归档：归档会话从主列表收起，在「归档会话」里查看，不会被删除。 */
  archived?: boolean
  peer_id?: string | null
  peer_name?: string | null
  /** 该会话内未决 ask 审批数量（对端会话在会话列表显示角标）。 */
  pending_approvals?: number
  /** 服务端是否正在执行该会话的回合。 */
  running?: boolean
}

/** 会话快照（GET /api/conversations/{id}）。 */
export type ConversationSnapshot = ConversationSummary & {
  messages?: ChatMessage[]
}

/** 已配对设备（GET /api/peers）。 */
export type PeerInfo = {
  peer_id: string
  name: string
  base_url?: string
  addrs?: string[]
  allowed_cards?: string[]
  allow_delegate?: boolean
  allow_peer_relay?: boolean
  sandbox?: string
  /** 该对端在我本机发起会话时可用的本机工具与三态权限（缺省全部关）。 */
  tool_policy?: Record<string, PolicyValue>
  last_seen_at?: number
  online?: boolean
  note?: string
}

/** 候选 / 待连接设备（mDNS、手动地址、引荐导入合并）。 */
export type PeerCandidate = {
  peer_id?: string
  name: string
  base_url?: string
  addrs?: string[]
  identity_pubkey?: string
  tls_fp?: string
  sources?: string[]
  source?: string
  source_peer_id?: string
  source_peer_name?: string
  open_pair?: boolean
  conflict?: boolean
  already_paired?: boolean
  last_seen_at?: number
}

/** 引荐列表里的一条（GET /api/peers/{peer_id}/referrals）。 */
export type ReferralPeer = {
  peer_id: string
  name: string
  base_url?: string
  addrs?: string[]
  identity_pubkey?: string
  tls_fp?: string
  last_seen_at?: number
}

/** 未完结配对会话（GET /api/peers/pairing-sessions）。 */
export type PairingSession = {
  pair_id: string
  role: "initiator" | "responder" | string
  peer_name?: string
  pin?: string | null
  state: string
  error?: string | null
  expires_in_secs?: number
}

/** POST /api/peers/pair/start 的返回。 */
export type PairStartResult = {
  pair_id: string
  mode?: "pin" | "open" | string
  status?: string
}

/** 内嵌浏览器的标签页。 */
export type BrowserTab = {
  tab_id: string
  index: number
  title: string
  url: string
  active: boolean
}

/** 内嵌浏览器实例（GET /api/browser/instances 与单实例详情）。 */
export type BrowserSettings = {
  /** 手动配置的浏览器可执行文件路径（空字符串为自动探测）。 */
  executable: string
  startup_timeout_secs: number
  effective_executable: string | null
}

export type BrowserInstance = {
  instance_id: string
  conversation_id?: string
  created_by_scope?: string
  tabs?: BrowserTab[]
  input_state?: "locked" | "unlocked" | string
  window_mode?: string
  headless?: boolean
  title?: string
}

/** 内嵌画面 WebSocket 票据（POST /api/browser/ticket）。 */
export type BrowserTicket = {
  ticket: string
  view_token?: string
  expires_in_secs?: number
}

export type ToolState =
  | "input-streaming"
  | "input-available"
  | "approval-requested"
  | "approval-responded"
  | "output-available"
  | "output-error"
  | "output-denied"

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

/** 一条对话在界面里的运行态（按 conversation_id 分开存）。 */
export type ConversationRuntime = {
  id: string
  agent_ref: string
  title: string
  context_id: string | null
  task_id: string | null
  messages: UiMessage[]
  streaming: boolean
}

// ---------------------------------------------------------------------------
// 会话多窗口与底层上下文折叠（contracts/session-workspace-impl.md 第 3、4 节）
// ---------------------------------------------------------------------------

/** 上下文折叠配置（与 Rust `core::compact::CompactConfig` 的 JSON 字段一一对应）。 */
export type CompactConfig = {
  enabled: boolean
  model_context_limit: number
  nudge_start_ratio: number
  nudge_growth_ratio: number
  keep_recent_turns: number
  min_range_chars: number
  min_summary_chars: number
  max_summary_chars: number
  tier2_suggest_chars: number
  max_decompress_chars: number
}

/** 会话里已形成的一个折叠块摘要（`ContextSnapshot.compact.blocks` 的一项）。 */
export type CompactBlockInfo = {
  block_id: string
  tier: string
  topic: string | null
  summary: string
  summary_preview: string
  folded_chars: number
  start_ref: string
  end_ref: string
}

/** 单个上下文的折叠用量与块列表。 */
export type ContextCompact = {
  enabled: boolean
  model_context_limit: number
  view_tokens_estimate: number
  usage_ratio: number
  blocks?: CompactBlockInfo[]
}

/** `GET /api/contexts/{context_id}` 与会话流首帧 `snapshot` 的形状。 */
export type ContextSnapshot = {
  agent_ref: string
  context_id: string
  messages?: UiMessage[]
  compact?: ContextCompact
  running?: boolean
  pending_approvals?: number
  seq?: number
}

/** `GET /api/contexts/{id}/compact/{block_id}`：折叠块的摘要与原文消息。 */
export type ContextBlockDetail = {
  block_id: string
  topic?: string | null
  summary?: string
  messages?: UiMessage[]
}

/** 一条已作为独立桌面窗口打开的会话。 */
export type OpenWindowInfo = {
  label: string
  agent_ref: string
  context_id: string
}

/** 主窗口切换指令（`POST /api/windows/focus` 带 `open` 时写入）。 */
export type WindowDirective = {
  label: string
  agent_ref?: string | null
  context_id?: string | null
  seq: number
}

/** `GET /api/workspace` 的响应。 */
export type WorkspaceInfo = {
  main_conversation_id: string
  compact: CompactConfig
  open_windows: OpenWindowInfo[]
  window_directives?: WindowDirective[]
}

/** `POST /api/windows` 的响应。 */
export type OpenWindowResult = {
  label: string
  created: boolean
  agent_ref: string
  context_id: string
}

/** 一个底层会话（智能体 + 上下文）的引用：新窗口、嵌式查看、子代理列表共用。 */
export type SessionRef = {
  agent_ref: string
  context_id: string
}
