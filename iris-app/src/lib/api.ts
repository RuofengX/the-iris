// /api 客户端。除 SSE 外全部 JSON。

import { parseSse, type SseEvent } from "@/lib/sse"
import type {
  AgentInfo,
  AppState,
  BrowserInstance,
  BrowserSettings,
  BrowserTicket,
  CompactConfig,
  ContextBlockDetail,
  ContextSnapshot,
  ConversationSnapshot,
  ConversationSummary,
  Decision,
  OpenWindowResult,
  PeerCandidate,
  PeerInfo,
  PairStartResult,
  PairingSession,
  PolicyValue,
  ReferralPeer,
  WorkspaceInfo,
} from "@/lib/types"

export type RequestOptions = RequestInit & { allowNotFound?: boolean }

export class ApiError extends Error {
  status: number
  constructor(message: string, status: number) {
    super(message)
    this.name = "ApiError"
    this.status = status
  }
  get isNotFound(): boolean {
    return this.status === 404
  }
}

async function request<T>(path: string, init?: RequestOptions): Promise<T> {
  const { allowNotFound, ...rest } = init ?? {}
  const res = await fetch(path, {
    ...rest,
    headers: {
      ...((rest.body || (rest.method && !["GET", "HEAD", "OPTIONS"].includes(rest.method))) ? { "Content-Type": "application/json" } : {}),
      ...(rest.headers ?? {}),
    },
  })
  const text = await res.text()
  const body = text ? safeParse(text) : null
  // 兼容错误 HTTP 状态与 `{ error: string }` 错误信封，绝不把失败当成成功。
  const envelope = body as Record<string, unknown> | null
  const friendlyMessage =
    envelope && typeof envelope.message === "string" && envelope.message.trim()
      ? envelope.message
      : null
  const envelopeError =
    friendlyMessage ??
    (envelope && typeof envelope.error === "string" && envelope.error
      ? envelope.error
      : null)
  if (!res.ok || envelopeError) {
    // 新接口在旧后端没上线时返回 404：调用方可选择降级为空数据而不是报错。
    if (allowNotFound && res.status === 404) {
      return null as T
    }
    // 部分宿主只返回配对错误码，优先保留已翻译的服务端消息。
    if (!friendlyMessage && envelope?.error === "pin_mismatch_or_bad_sig") {
      const left = envelope.attempts_remaining
      const hint = typeof left !== "number" ? "" : left > 0 ? `，还可尝试 ${left} 次` : "，请重新配对"
      throw new ApiError(`配对码不正确${hint}`, res.status)
    }
    if (!friendlyMessage && envelope?.error === "attempts_exhausted") {
      throw new ApiError("配对码尝试次数已用完，请重新配对。", res.status)
    }
    const plainText = text.trim().replace(/^"|"$/g, "").trim()
    const fallback = plainText && !plainText.startsWith("{") && !plainText.startsWith("[")
      ? plainText.slice(0, 300)
      : `请求失败：${res.status}`
    throw new ApiError(envelopeError ?? fallback, res.status)
  }
  return body as T
}

/** 宽松请求：接口 404 或网络失败时返回 fallback，供新功能容错降级。 */
async function requestOr<T>(path: string, fallback: T, init?: RequestInit): Promise<T> {
  try {
    const result = await request<T | null>(path, { ...init, allowNotFound: true })
    return result === null ? fallback : result
  } catch {
    return fallback
  }
}

function safeParse(text: string): unknown {
  try {
    return JSON.parse(text)
  } catch {
    return null
  }
}

function asArray<T>(value: unknown): T[] {
  if (Array.isArray(value)) return value as T[]
  if (value && typeof value === "object") {
    for (const key of ["items", "list", "data"]) {
      const inner = (value as Record<string, unknown>)[key]
      if (Array.isArray(inner)) return inner as T[]
    }
  }
  return []
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

export function getState(): Promise<AppState> {
  return request<AppState>("/api/state")
}

export function putProvider(input: {
  model: string
  base_url: string
  api_key: string
}): Promise<{ ok: true }> {
  return request("/api/provider", {
    method: "PUT",
    body: JSON.stringify(input),
  })
}

/** POST /api/approval/{id}：decision 为 once / session / deny（对齐现有后端）。 */
export function postApproval(id: string, decision: Decision): Promise<{ ok: true }> {
  return request(`/api/approval/${encodeURIComponent(id)}`, {
    method: "POST",
    body: JSON.stringify({ decision }),
  })
}

// ---------------------------------------------------------------------------
// 智能体目录与会话
// ---------------------------------------------------------------------------

/** GET /api/agents：统一智能体目录。接口未上线时返回 null，调用方降级到 /api/state。 */
export async function getAgents(): Promise<AgentInfo[] | null> {
  const res = await requestOr<unknown>("/api/agents", null)
  if (!isRecord(res)) return null
  return asArray<AgentInfo>(res.agents)
}

export type AgentCardDraft = {
  id: string
  name: string
  icon?: string
  description?: string
  system_prompt?: string
  model?: string
}

/** POST /api/cards：新建本机智能体卡（infer Registry::create 落库）。 */
export async function createAgentCard(input: AgentCardDraft): Promise<{ id: string }> {
  const res = await request<unknown>("/api/cards", {
    method: "POST",
    body: JSON.stringify(input),
  })
  if (!isRecord(res) || typeof res.id !== "string" || !res.id) {
    throw new Error("创建智能体卡返回格式异常")
  }
  return { id: res.id }
}

/** PATCH /api/cards/{id}：局部更新卡片字段（例如只改头像 icon）。 */
export async function patchAgentCard(
  id: string,
  patch: Record<string, unknown>
): Promise<void> {
  await request<unknown>(`/api/cards/${encodeURIComponent(id)}`, {
    method: "PATCH",
    body: JSON.stringify({ patch }),
  })
}

/** GET /api/conversations：会话摘要列表。接口未上线时返回 null，调用方降级单会话。 */
export async function listConversations(): Promise<ConversationSummary[] | null> {
  const res = await requestOr<unknown>("/api/conversations", null)
  if (res === null) return null
  return asArray<ConversationSummary>(res)
}

/** POST /api/conversations：新建会话记录。 */
export async function createConversation(input: {
  agent_ref: string
  title?: string
}): Promise<ConversationSummary> {
  const res = await request<unknown>("/api/conversations", {
    method: "POST",
    body: JSON.stringify(input),
  })
  if (!isRecord(res)) {
    throw new Error("新建会话返回格式异常")
  }
  // 兼容直接返回快照或外包一层 `conversation`。
  const inner = isRecord(res.conversation) ? res.conversation : res
  const id = String(inner.id ?? res.id ?? "")
  if (!id) {
    throw new Error("新建会话未返回会话 id")
  }
  return {
    ...(inner as unknown as ConversationSummary),
    id,
    agent_ref: String(inner.agent_ref ?? input.agent_ref),
    title: String(inner.title ?? input.title ?? new Date().toLocaleString("zh-CN")),
  }
}

/** GET /api/conversations/{id}：单条会话快照。 */
export function getConversation(id: string): Promise<ConversationSnapshot> {
  return request<ConversationSnapshot>(`/api/conversations/${encodeURIComponent(id)}`)
}

/** PATCH /api/conversations/{id}：改会话元数据（标题、归档状态）。 */
export function patchConversation(
  id: string,
  input: { title?: string; archived?: boolean }
): Promise<ConversationSummary> {
  return request(`/api/conversations/${encodeURIComponent(id)}`, {
    method: "PATCH",
    body: JSON.stringify(input),
  })
}

/** DELETE /api/conversations/{id}：底层接口保留兼容；界面统一走归档，不再调用删除。 */
export function deleteConversation(id: string): Promise<{ ok: true }> {
  return request(`/api/conversations/${encodeURIComponent(id)}`, {
    method: "DELETE",
  })
}

/** POST /api/conversations/{id}/reset：清空该会话活上下文与界面消息。 */
export function resetConversation(id: string): Promise<{ ok: true }> {
  return request(`/api/conversations/${encodeURIComponent(id)}/reset`, {
    method: "POST",
  })
}

export function cancelChat(conversationId: string): Promise<{ ok: true }> {
  return request("/api/chat/cancel", {
    method: "POST",
    body: JSON.stringify({ conversation_id: conversationId }),
  })
}

/** POST /api/archive：把选定话题存入长期记忆（不再清空当前会话上下文）。 */
export function archiveTopic(
  conversationId?: string
): Promise<{ ok: true; context_reset?: boolean; file?: string }> {
  return request("/api/archive", {
    method: "POST",
    body: JSON.stringify(conversationId ? { conversation_id: conversationId } : {}),
  })
}

export function putPolicyActive(name: string): Promise<{ ok: true }> {
  return request("/api/policy/active", {
    method: "PUT",
    body: JSON.stringify({ name }),
  })
}

export function putPolicySet(
  name: string,
  tools: Record<string, PolicyValue>
): Promise<{ ok: true }> {
  return request(`/api/policy/sets/${encodeURIComponent(name)}`, {
    method: "PUT",
    body: JSON.stringify({ tools }),
  })
}

/** POST /api/chat，返回原始 SSE 事件流。`conversation_id` 必填（后端缺失/空串会 400）。 */
export async function* streamChat(
  text: string,
  conversationId: string,
  signal?: AbortSignal
): AsyncGenerator<SseEvent> {
  if (!conversationId) {
    throw new ApiError("conversation_id 必填", 400)
  }
  const res = await fetch("/api/chat", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ text, conversation_id: conversationId }),
    signal,
  })
  if (!res.ok || !res.body) {
    const detail = await res.text().catch(() => "")
    const parsed = detail ? safeParse(detail) : null
    const message =
      (isRecord(parsed) &&
        (typeof parsed.error === "string" ? parsed.error : typeof parsed.message === "string" ? parsed.message : null)) ||
      detail ||
      `请求失败：${res.status}`
    throw new ApiError(message, res.status)
  }
  yield* parseSse(res.body, signal)
}

// ---------------------------------------------------------------------------
// 工作区、多窗口与统一底层会话视图（contracts/session-workspace-impl.md）
// ---------------------------------------------------------------------------

/** GET /api/workspace：主工作台、折叠配置、已打开窗口与主窗口指令。 */
export function getWorkspace(): Promise<WorkspaceInfo> {
  return request<WorkspaceInfo>("/api/workspace")
}

/** PUT /api/workspace/compact：局部更新上下文折叠配置。 */
export function updateCompactConfig(
  patch: Partial<CompactConfig>
): Promise<{ ok: true; compact: CompactConfig }> {
  return request("/api/workspace/compact", {
    method: "PUT",
    body: JSON.stringify(patch),
  })
}

/** POST /api/windows：为一条底层会话打开专属副窗口（幂等聚焦）。 */
export function openSessionWindow(ref: {
  agent_ref: string
  context_id: string
}): Promise<OpenWindowResult> {
  return request<OpenWindowResult>("/api/windows", {
    method: "POST",
    body: JSON.stringify(ref),
  })
}

/** POST /api/windows/focus：聚焦已有窗口（label="main" 可附带要打开的目标会话）。 */
export function focusWindow(
  label: string,
  open?: { agent_ref: string; context_id: string }
): Promise<{ ok: true }> {
  return request("/api/windows/focus", {
    method: "POST",
    body: JSON.stringify(open ? { label, open } : { label }),
  })
}

/** GET /api/windows：已打开窗口列表（无头模式返回空列表，不报错）。 */
export function listOpenWindows(): Promise<{
  windows: WorkspaceInfo["open_windows"]
  main_open: boolean
}> {
  return request("/api/windows")
}

/** GET /api/contexts/{context_id}：统一底层会话快照。 */
export function getContextSnapshot(
  agentRef: string,
  contextId: string
): Promise<ContextSnapshot> {
  return request<ContextSnapshot>(
    `/api/contexts/${encodeURIComponent(contextId)}?agent_ref=${encodeURIComponent(agentRef)}`
  )
}

/** POST /api/contexts/{context_id}/chat：在底层上下文里发一条消息（后台流走 /events）。 */
export function sendContextChat(
  agentRef: string,
  contextId: string,
  text: string
): Promise<{ ok: true }> {
  return request(`/api/contexts/${encodeURIComponent(contextId)}/chat`, {
    method: "POST",
    body: JSON.stringify({ agent_ref: agentRef, text }),
  })
}

/** POST /api/contexts/{context_id}/cancel：停止该上下文当前活跃回合。 */
export function cancelContextChat(
  agentRef: string,
  contextId: string
): Promise<{ ok: true }> {
  return request(`/api/contexts/${encodeURIComponent(contextId)}/cancel`, {
    method: "POST",
    body: JSON.stringify({ agent_ref: agentRef }),
  })
}

/** GET /api/contexts/{context_id}/compact/{block_id}：只读查看折叠块原文。 */
export function getContextBlock(
  agentRef: string,
  contextId: string,
  blockId: string
): Promise<ContextBlockDetail> {
  return request<ContextBlockDetail>(
    `/api/contexts/${encodeURIComponent(contextId)}/compact/${encodeURIComponent(blockId)}?agent_ref=${encodeURIComponent(agentRef)}`
  )
}

export type ContextEventHandlers = {
  onEvent: (event: string, payload: unknown) => void
  /** 连接断开并进入重连退避时通知（可选）。 */
  onError?: (error: Error) => void
}

/**
 * 订阅 `/api/contexts/{id}/events` 的 SSE 流：
 * - 用 `fetch` + `parseSse`（支持 headers 与取消，EventSource 不带自定义能力）；
 * - 断开后指数退避自动重连（0.5s → 5s）：重连会再收到首帧 `snapshot` 全量对齐，
 *   因此不会因为重连补发重复文字；
 * - 返回取消函数。
 */
export function subscribeContextEvents(
  agentRef: string,
  contextId: string,
  handlers: ContextEventHandlers
): () => void {
  let disposed = false
  let controller: AbortController | null = null
  let retryTimer: number | null = null
  let retryDelay = 500
  const MAX_DELAY = 5000

  const scheduleRetry = () => {
    if (disposed) return
    const delay = retryDelay
    retryDelay = Math.min(MAX_DELAY, Math.round(retryDelay * 1.6))
    retryTimer = window.setTimeout(() => {
      retryTimer = null
      void connect()
    }, delay)
  }

  const connect = async () => {
    if (disposed) return
    controller = new AbortController()
    try {
      const res = await fetch(
        `/api/contexts/${encodeURIComponent(contextId)}/events?agent_ref=${encodeURIComponent(agentRef)}`,
        {
          headers: { Accept: "text/event-stream" },
          signal: controller.signal,
          cache: "no-store",
        }
      )
      if (!res.ok || !res.body) {
        const detail = await res.text().catch(() => "")
        throw new ApiError(detail || `订阅失败：${res.status}`, res.status)
      }
      // 连上即重置退避，正常断开（服务端结束）也按首次延迟重连。
      retryDelay = 500
      for await (const event of parseSse(res.body, controller.signal)) {
        if (disposed) break
        const payload = safeParse(event.data)
        handlers.onEvent(event.event, payload ?? event.data)
      }
    } catch (err) {
      if (disposed || controller?.signal.aborted) return
      handlers.onError?.(err instanceof Error ? err : new Error(String(err)))
    }
    if (!disposed) scheduleRetry()
  }

  void connect()

  return () => {
    disposed = true
    if (retryTimer !== null) {
      window.clearTimeout(retryTimer)
      retryTimer = null
    }
    controller?.abort()
    controller = null
  }
}

// ---------------------------------------------------------------------------
// 设备配对与对端
// ---------------------------------------------------------------------------

/** GET /api/peers：已配对设备列表。 */
export async function getPeers(): Promise<{
  peers: PeerInfo[]
  open_pairing?: boolean
}> {
  const res = await requestOr<unknown>("/api/peers", null)
  if (res === null) return { peers: [] }
  if (Array.isArray(res)) return { peers: res as PeerInfo[] }
  if (!isRecord(res)) return { peers: [] }
  return {
    peers: asArray<PeerInfo>(res.peers),
    ...(typeof res.open_pairing === "boolean"
      ? { open_pairing: res.open_pairing }
      : {}),
  }
}

/** PUT /api/peers/open-pairing：切换本机免配对码开关（仅人工界面调用）。 */
export function putOpenPairing(enabled: boolean): Promise<{ open_pairing?: boolean }> {
  return request("/api/peers/open-pairing", {
    method: "PUT",
    body: JSON.stringify({ enabled }),
  })
}

/** GET /api/peers/candidates：候选 / 待连接设备。 */
export async function getPeerCandidates(): Promise<PeerCandidate[]> {
  const res = await requestOr<unknown>("/api/peers/candidates", null)
  if (res === null) return []
  return asArray<PeerCandidate>(isRecord(res) ? (res.candidates ?? res) : res).map(
    (raw) => normalizeCandidate(raw)
  )
}

/** GET /api/peers/discovered：mDNS 附近设备（旧/补充接口）。 */
export async function getPeerDiscovered(): Promise<PeerCandidate[]> {
  const res = await requestOr<unknown>("/api/peers/discovered", null)
  if (res === null) return []
  return asArray<PeerCandidate>(isRecord(res) ? (res.discovered ?? res) : res).map(
    (raw) => normalizeCandidate(raw)
  )
}

function normalizeCandidate(raw: unknown): PeerCandidate {
  const obj = isRecord(raw) ? raw : {}
  const addrs = Array.isArray(obj.addrs)
    ? obj.addrs.filter((a): a is string => typeof a === "string")
    : []
  const sources = Array.isArray(obj.sources)
    ? obj.sources.filter((a): a is string => typeof a === "string")
    : typeof obj.source === "string"
      ? [obj.source]
      : []
  return {
    peer_id: typeof obj.peer_id === "string" ? obj.peer_id : undefined,
    name: String(obj.name ?? obj.peer_name ?? obj.hostname ?? obj.peer_id ?? "未知设备"),
    base_url: typeof obj.base_url === "string" ? obj.base_url : undefined,
    addrs,
    identity_pubkey:
      typeof obj.identity_pubkey === "string" ? obj.identity_pubkey : undefined,
    tls_fp: typeof obj.tls_fp === "string" ? obj.tls_fp : undefined,
    sources,
    source: typeof obj.source === "string" ? obj.source : undefined,
    source_peer_id:
      typeof obj.source_peer_id === "string" ? obj.source_peer_id : undefined,
    source_peer_name:
      typeof obj.source_peer_name === "string" ? obj.source_peer_name : undefined,
    open_pair: typeof obj.open_pair === "boolean" ? obj.open_pair : undefined,
    conflict: obj.conflict === true,
    already_paired: obj.already_paired === true,
    last_seen_at:
      typeof obj.last_seen_at === "number" ? obj.last_seen_at : undefined,
  }
}

/** POST /api/peers/pair/start：A 手动单台发起配对。 */
export async function startPair(input: {
  address?: string
  peer_id?: string
}): Promise<PairStartResult> {
  const res = await request<unknown>("/api/peers/pair/start", {
    method: "POST",
    body: JSON.stringify(input),
  })
  if (!isRecord(res) || typeof res.pair_id !== "string") {
    throw new Error("配对发起返回格式异常")
  }
  return {
    pair_id: res.pair_id,
    mode: typeof res.mode === "string" ? res.mode : undefined,
    status: typeof res.status === "string" ? res.status : undefined,
  }
}

/** POST /api/peers/pair/{pair_id}/pin：提交 6 位配对码。 */
export function submitPairPin(pairId: string, pin: string): Promise<unknown> {
  return request(`/api/peers/pair/${encodeURIComponent(pairId)}/pin`, {
    method: "POST",
    body: JSON.stringify({ pin }),
  })
}

/** POST /api/peers/pair/{pair_id}/confirm-direct：确认免配对码直接配对。 */
export function confirmDirectPair(pairId: string): Promise<unknown> {
  return request(`/api/peers/pair/${encodeURIComponent(pairId)}/confirm-direct`, {
    method: "POST",
  })
}

/** POST /api/peers/pair/{pair_id}/cancel：取消配对会话。 */
export function cancelPair(pairId: string): Promise<{ ok: true }> {
  return request(`/api/peers/pair/${encodeURIComponent(pairId)}/cancel`, {
    method: "POST",
  })
}

/** GET /api/peers/pairing-sessions：未完结配对会话列表。 */
export async function getPairingSessions(): Promise<PairingSession[]> {
  const res = await requestOr<unknown>("/api/peers/pairing-sessions", [])
  const raw = asArray<unknown>(
    isRecord(res) && res.sessions !== undefined ? res.sessions : res
  )
  return raw
    .filter(isRecord)
    .map((obj) => ({
      pair_id: String(obj.pair_id ?? ""),
      role: String(obj.role ?? "initiator"),
      peer_name:
        typeof obj.peer_name === "string" ? obj.peer_name : undefined,
      pin: typeof obj.pin === "string" ? obj.pin : null,
      state: String(obj.state ?? ""),
      error: typeof obj.error === "string" ? obj.error : null,
      expires_in_secs:
        typeof obj.expires_in_secs === "number" ? obj.expires_in_secs : undefined,
    }))
    .filter((s) => s.pair_id.length > 0)
}

/** POST /api/peers/import：把对端引荐写入候选列表（只导入不配对）。 */
export function importReferrals(input: {
  from_peer_ids: string[]
  all_paired: boolean
}): Promise<{ imported?: number; skipped_already_paired?: number; conflicts?: unknown[] }> {
  return request("/api/peers/import", {
    method: "POST",
    body: JSON.stringify(input),
  })
}

/** GET /api/peers/{peer_id}/referrals：拉取某已配对设备的引荐列表。 */
export async function getPeerReferrals(peerId: string): Promise<ReferralPeer[]> {
  const res = await requestOr<unknown>(
    `/api/peers/${encodeURIComponent(peerId)}/referrals`,
    []
  )
  return asArray<unknown>(
    isRecord(res) && res.peers !== undefined ? res.peers : res
  ).filter(isRecord) as unknown as ReferralPeer[]
}

/** PUT /api/peers/{peer_id}：修改对端 ACL / 备注名。 */
export function putPeer(
  peerId: string,
  input: {
    allowed_cards?: string[]
    allow_delegate?: boolean
    allow_peer_relay?: boolean
    /** 远程会话权限：这只对端在我本机跑会话时能用哪些本机工具。 */
    tool_policy?: Record<string, PolicyValue>
    note?: string
  }
): Promise<unknown> {
  return request(`/api/peers/${encodeURIComponent(peerId)}`, {
    method: "PUT",
    body: JSON.stringify(input),
  })
}

/** DELETE /api/peers/{peer_id}：解绑设备。 */
export function deletePeer(peerId: string): Promise<{ ok: true }> {
  return request(`/api/peers/${encodeURIComponent(peerId)}`, {
    method: "DELETE",
  })
}

// ---------------------------------------------------------------------------
// 内嵌浏览器
// ---------------------------------------------------------------------------

function normalizeInstance(raw: unknown): BrowserInstance | null {
  if (!isRecord(raw)) return null
  const id = raw.instance_id ?? raw.id
  if (typeof id !== "string" || !id) return null
  return {
    instance_id: id,
    conversation_id:
      typeof raw.conversation_id === "string" ? raw.conversation_id : undefined,
    created_by_scope:
      typeof raw.created_by_scope === "string" ? raw.created_by_scope : undefined,
    tabs: Array.isArray(raw.tabs)
      ? (raw.tabs as BrowserInstance["tabs"])
      : undefined,
    input_state:
      typeof raw.input_state === "string" ? raw.input_state : undefined,
    window_mode: typeof raw.window_mode === "string" ? raw.window_mode : undefined,
    headless: raw.headless === true,
    title: typeof raw.title === "string" ? raw.title : undefined,
  }
}

/** GET /api/browser/instances：全部浏览器实例。接口未上线时返回空数组。 */
export async function getBrowserInstances(): Promise<BrowserInstance[]> {
  const res = await requestOr<unknown>("/api/browser/instances", [])
  const raw = asArray<unknown>(
    isRecord(res) && res.instances !== undefined ? res.instances : res
  )
  return raw
    .map(normalizeInstance)
    .filter((i): i is BrowserInstance => i !== null)
}

/** GET /api/browser/instances/{id}：单实例详情。 */
export async function getBrowserInstance(
  instanceId: string
): Promise<BrowserInstance | null> {
  const res = await requestOr<unknown>(
    `/api/browser/instances/${encodeURIComponent(instanceId)}`,
    null
  )
  const inner = isRecord(res) && isRecord(res.instance) ? res.instance : res
  return normalizeInstance(inner)
}

/** GET /api/browser/settings：读浏览器启动设置（可执行文件路径与启动超时）。 */
export function getBrowserSettings(): Promise<BrowserSettings> {
  return request<BrowserSettings>("/api/browser/settings")
}

/** PUT /api/browser/settings：保存浏览器启动设置并立即对后续新实例生效。 */
export function saveBrowserSettings(input: {
  executable?: string
  startup_timeout_secs?: number
}): Promise<BrowserSettings> {
  return request<BrowserSettings>("/api/browser/settings", {
    method: "PUT",
    body: JSON.stringify(input),
  })
}

/** POST /api/browser/settings/pick：弹原生文件选择框挑浏览器 exe，返回绝对路径（取消为 null）。 */
export async function pickBrowserExecutable(): Promise<string | null> {
  const res = await request<{ path?: string | null }>("/api/browser/settings/pick", {
    method: "POST",
    body: "{}",
  })
  return typeof res?.path === "string" && res.path.trim() ? res.path : null
}

/** POST /api/browser/open：为某会话新建浏览器实例。 */
export async function openBrowser(input: {
  conversation_id?: string
  url?: string
  instance_id?: string
}): Promise<BrowserInstance | null> {
  const res = await request<unknown>("/api/browser/open", {
    method: "POST",
    body: JSON.stringify({ url: "about:blank", ...input }),
  })
  const inner = isRecord(res) && isRecord(res.instance) ? res.instance : res
  return normalizeInstance(inner)
}

/** POST /api/browser/ticket：取一次性 WS 票据与画面输入鉴权 token。 */
export function getBrowserTicket(
  instanceId: string
): Promise<BrowserTicket & { expires_in_secs?: number }> {
  return request<BrowserTicket & { expires_in_secs?: number }>(
    "/api/browser/ticket",
    {
      method: "POST",
      body: JSON.stringify({ instance_id: instanceId }),
    }
  )
}

/** POST /api/browser/instances/{id}/tabs：新建标签。 */
export async function browserNewTab(
  instanceId: string,
  url = "about:blank"
): Promise<BrowserInstance | null> {
  const res = await request<unknown>(
    `/api/browser/instances/${encodeURIComponent(instanceId)}/tabs`,
    { method: "POST", body: JSON.stringify({ url }) }
  )
  const inner = isRecord(res) && isRecord(res.instance) ? res.instance : res
  return normalizeInstance(inner)
}

/** POST /api/browser/instances/{id}/tabs/{tab_id}/activate：切换标签。 */
export async function browserActivateTab(
  instanceId: string,
  tabId: string
): Promise<BrowserInstance | null> {
  const res = await request<unknown>(
    `/api/browser/instances/${encodeURIComponent(instanceId)}/tabs/${encodeURIComponent(tabId)}/activate`,
    { method: "POST", body: "{}" }
  )
  const inner = isRecord(res) && isRecord(res.instance) ? res.instance : res
  return normalizeInstance(inner)
}

/** DELETE /api/browser/instances/{id}/tabs/{tab_id}：关闭标签。 */
export async function browserCloseTab(
  instanceId: string,
  tabId: string
): Promise<BrowserInstance | null> {
  const res = await request<unknown>(
    `/api/browser/instances/${encodeURIComponent(instanceId)}/tabs/${encodeURIComponent(tabId)}`,
    { method: "DELETE" }
  )
  const inner = isRecord(res) && isRecord(res.instance) ? res.instance : res
  return normalizeInstance(inner)
}

/** POST /api/browser/instances/{id}/navigate：地址栏导航。 */
export async function browserNavigate(
  instanceId: string,
  tabId: string,
  url: string
): Promise<BrowserInstance | null> {
  const res = await request<unknown>(
    `/api/browser/instances/${encodeURIComponent(instanceId)}/navigate`,
    { method: "POST", body: JSON.stringify({ tab_id: tabId, url }) }
  )
  const inner = isRecord(res) && isRecord(res.instance) ? res.instance : res
  return normalizeInstance(inner)
}

/** POST /api/browser/instances/{id}/focus：把原生 Chrome 窗口置前。 */
export function browserFocus(instanceId: string): Promise<unknown> {
  return request(`/api/browser/instances/${encodeURIComponent(instanceId)}/focus`, {
    method: "POST",
    body: "{}",
  })
}

/** POST /api/browser/instances/{id}/control：解锁 / 重新锁定（仅界面可调）。 */
export function browserControl(
  instanceId: string,
  action: "unlock" | "lock"
): Promise<unknown> {
  return request(`/api/browser/instances/${encodeURIComponent(instanceId)}/control`, {
    method: "POST",
    body: JSON.stringify({ action }),
  })
}

/** POST /api/browser/input：解锁态下的画面键鼠输入转发。 */
/** POST /api/browser/instances/{id}/viewport：调整真实浏览器视口尺寸（让页面响应式重排）。 */
export function browserSetViewport(
  instanceId: string,
  width: number,
  height: number,
  deviceScaleFactor = 1
): Promise<unknown> {
  return request(`/api/browser/instances/${encodeURIComponent(instanceId)}/viewport`, {
    method: "POST",
    body: JSON.stringify({ width, height, device_scale_factor: deviceScaleFactor }),
  })
}

export function browserInput(payload: BrowserInputPayload): Promise<unknown> {
  return request("/api/browser/input", {
    method: "POST",
    body: JSON.stringify(payload),
  })
}

export type BrowserInputEvent =
  | {
      kind: "mouse"
      event_type: "mousePressed" | "mouseReleased" | "mouseMoved" | "mouseWheel"
      x: number
      y: number
      button?: "left" | "right" | "middle"
      click_count?: number
      delta_x?: number
      delta_y?: number
      modifiers?: number
    }
  | {
      kind: "key"
      event_type: "keyDown" | "keyUp"
      key: string
      code?: string
      text?: string
      modifiers?: number
    }
  | {
      kind: "text"
      text: string
    }

export type BrowserInputPayload = {
  instance_id: string
  tab_id?: string
  view_token?: string
} & BrowserInputEvent
/** 委派父子上下文链接（GET /api/context-links），供侧栏构建继承树。 */
export type ContextLinkItem = {
  child_context_id: string
  parent_context_id: string
  agent_ref?: string
  summary?: string
}

export async function getContextLinks(): Promise<ContextLinkItem[]> {
  const res = await request<{ links?: ContextLinkItem[] }>("/api/context-links")
  return Array.isArray(res.links) ? res.links : []
}
