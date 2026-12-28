// 窗口 URL 参数约定（与后端生成的副窗口 URL 一致）：
// - 副窗口：`?window_role=conversation&window_label=<label>&agent_ref=<...>&context_id=<...>`
// - 主窗口：无参数或 `window_role=main`。
// 解析/生成都是纯函数，方便 `node --test` 单测。

export type WindowRole = "main" | "conversation"

export type WindowTarget = {
  role: WindowRole
  /** 副窗口的 Tauri 窗口 label（主窗口为 null）。 */
  label: string | null
  /** 副窗口目标会话的身份；参数不全时为 null。 */
  session: { agent_ref: string; context_id: string } | null
}

export const MAIN_WINDOW_ROLE: WindowRole = "main"

/** 解析 `location.search` 字符串，得到当前窗口角色与目标会话。 */
export function parseWindowTarget(search: string): WindowTarget {
  const params = new URLSearchParams(search.startsWith("?") ? search.slice(1) : search)
  const rawRole = params.get("window_role")
  const role: WindowRole = rawRole === "conversation" ? "conversation" : "main"
  if (role === "main") {
    return { role, label: null, session: null }
  }
  const agentRef = (params.get("agent_ref") ?? "").trim()
  const contextId = (params.get("context_id") ?? "").trim()
  const label = (params.get("window_label") ?? "").trim() || null
  return {
    role,
    label,
    session: agentRef && contextId ? { agent_ref: agentRef, context_id: contextId } : null,
  }
}

/** 生成副窗口 URL 查询串（与后端 `POST /api/windows` 生成的 URL 参数同构）。 */
export function conversationWindowSearch(input: {
  label?: string
  agent_ref: string
  context_id: string
}): string {
  const params = new URLSearchParams()
  params.set("window_role", "conversation")
  if (input.label) params.set("window_label", input.label)
  params.set("agent_ref", input.agent_ref)
  params.set("context_id", input.context_id)
  return `?${params.toString()}`
}

/** 主窗口的查询串：显式 `window_role=main`（也可留空）。 */
export function mainWindowSearch(): string {
  return "?window_role=main"
}

/** 上下文 id 的短展示形式（窗口标题/侧栏用）。 */
export function shortContextId(contextId: string): string {
  const trimmed = contextId.trim()
  if (trimmed.length <= 12) return trimmed
  return `${trimmed.slice(0, 8)}…${trimmed.slice(-3)}`
}

/** 把「新窗口打开」的失败转成一句友好中文（501 无头模式、503 桌面未就绪等）。 */
export function describeWindowOpenError(err: unknown): string {
  const status =
    typeof err === "object" && err !== null && typeof (err as { status?: unknown }).status === "number"
      ? (err as { status: number }).status
      : null
  const raw = (() => {
    if (err instanceof Error) return err.message
    if (typeof err === "string") return err
    if (typeof err === "object" && err !== null) {
      const message = (err as { message?: unknown }).message
      if (typeof message === "string") return message
    }
    return ""
  })()
  if (status === 501 || raw.includes("无头")) return "当前环境不支持桌面窗口"
  if (status === 503) return "桌面窗口尚未就绪，请稍候重试"
  if (status === 400) return raw.trim() || "会话参数不完整，无法打开窗口"
  if (raw) return raw
  return "无法打开新窗口"
}
