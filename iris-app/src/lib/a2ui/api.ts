// A2UI 主工作区与界面主题 `/api/ui/*` 客户端（共享基础层，由父线程维护）。
// 路由契约见 docs/design/contracts/iris-app.md 12.1.2：避开上游已占用的 `/api/workspace*`。

import { parseSse } from "@/lib/sse"
import type { AgentToRendererMessage } from "@a2ui/web_core/v1_0"
import type { A2uiStyle, UiMode } from "./types"

export type UiWorkspaceSnapshot = {
  schema_version: number
  surface_id: string
  revision: number
  messages: AgentToRendererMessage[]
}

export type UiWorkspaceSseEvent = {
  type: string
  mode?: UiMode
  style?: A2uiStyle
  a2ui_style?: A2uiStyle
  experimental?: boolean
  revision?: number
  base_revision?: number
  messages?: AgentToRendererMessage[]
  source?: unknown
  reason?: string
}

export type UiCommitResult = {
  ok?: boolean
  revision: number
  [key: string]: unknown
}

/** 携带状态码与结构化字段的错误（用于识别 revision_conflict 与 error 码）。 */
export class UiApiError extends Error {
  status: number
  code?: string
  revision?: number

  constructor(message: string, status: number, code?: string, revision?: number) {
    super(message)
    this.name = "UiApiError"
    this.status = status
    this.code = code
    this.revision = revision
  }
}

async function uiRequest<T>(path: string, method = "GET", body?: unknown): Promise<T> {
  const isWrite = method !== "GET" && method !== "HEAD"
  const res = await fetch(path, {
    method,
    cache: "no-store",
    headers: isWrite ? { "Content-Type": "application/json" } : undefined,
    body: isWrite ? JSON.stringify(body ?? {}) : undefined,
  })
  const text = await res.text()
  let parsed: unknown = null
  if (text) {
    try {
      parsed = JSON.parse(text)
    } catch {
      parsed = null
    }
  }
  const obj = parsed && typeof parsed === "object" ? (parsed as Record<string, unknown>) : null
  const code = typeof obj?.error === "string" ? obj.error : undefined
  const friendly =
    (typeof obj?.message === "string" && obj.message) ||
    (code && code !== "revision_conflict" ? code : undefined) ||
    (!code ? text.trim() : undefined)
  if (!res.ok || (code && res.status >= 200 && res.status < 300 && code !== "ok")) {
    const revision = typeof obj?.revision === "number" ? obj.revision : undefined
    const msg = friendly || (code === "revision_conflict" ? "界面已被更新，请基于最新版本重试" : `请求失败：${res.status}`)
    throw new UiApiError(msg, res.status, code, revision)
  }
  return parsed as T
}

export function getUiWorkspace(): Promise<UiWorkspaceSnapshot> {
  return uiRequest<UiWorkspaceSnapshot>("/api/ui/workspace")
}

export function setUiMode(mode: UiMode): Promise<{ mode: UiMode }> {
  return uiRequest<{ mode: UiMode }>("/api/ui/mode", "PUT", { mode })
}

export function setUiStyle(style: A2uiStyle): Promise<{ style: A2uiStyle }> {
  return uiRequest<{ style: A2uiStyle }>("/api/ui/style", "PUT", { style })
}

export function setUiExperimental(experimental: boolean): Promise<{ experimental: boolean }> {
  return uiRequest<{ experimental: boolean }>("/api/ui/experimental", "PUT", { experimental })
}

export function commitUiWorkspaceMessages(input: {
  expected_revision: number
  messages: AgentToRendererMessage[]
  reason?: string
}): Promise<UiCommitResult> {
  return uiRequest<UiCommitResult>("/api/ui/workspace/messages", "POST", input)
}

export function undoUiWorkspace(reason?: string): Promise<UiCommitResult> {
  return uiRequest<UiCommitResult>("/api/ui/workspace/undo", "POST", reason ? { reason } : {})
}

export function resetUiWorkspace(reason?: string): Promise<UiCommitResult> {
  return uiRequest<UiCommitResult>("/api/ui/workspace/reset", "POST", reason ? { reason } : {})
}

/**
 * 订阅常驻 SSE `/api/ui/workspace/events`：兼容命名事件（`event: hello/mode/ui_style/workspace`）
 * 与 JSON 内嵌 `type` 字段两种发送方式；断开后按 0.5s→5s 指数退避重连，重连后回调 `onReconnect`
 * 供调用方重新拉取全量快照对齐。返回取消函数。
 */
export function subscribeUiWorkspaceEvents(handlers: {
  onEvent: (event: UiWorkspaceSseEvent) => void
  onReconnect?: () => void
  onError?: (err: Error) => void
}): () => void {
  let disposed = false
  let controller: AbortController | null = null
  let retryTimer: number | null = null
  let retryDelay = 500
  let connectedOnce = false

  const scheduleRetry = () => {
    if (disposed) return
    const delay = retryDelay
    retryDelay = Math.min(5000, Math.round(retryDelay * 1.6))
    retryTimer = window.setTimeout(() => {
      retryTimer = null
      void connect()
    }, delay)
  }

  const connect = async () => {
    if (disposed) return
    controller = new AbortController()
    try {
      const res = await fetch("/api/ui/workspace/events", {
        headers: { Accept: "text/event-stream" },
        signal: controller.signal,
        cache: "no-store",
      })
      if (!res.ok || !res.body) {
        throw new UiApiError(`工作区事件订阅失败：${res.status}`, res.status)
      }
      retryDelay = 500
      if (connectedOnce) handlers.onReconnect?.()
      connectedOnce = true
      for await (const raw of parseSse(res.body, controller.signal)) {
        if (disposed) break
        let payload: unknown = null
        try {
          payload = JSON.parse(raw.data)
        } catch {
          payload = null
        }
        if (!payload || typeof payload !== "object") continue
        const obj = payload as Record<string, unknown>
        const type = typeof obj.type === "string" ? obj.type : raw.event && raw.event !== "message" ? raw.event : ""
        if (!type) continue
        handlers.onEvent({ ...(obj as UiWorkspaceSseEvent), type })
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
