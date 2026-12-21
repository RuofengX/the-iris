// /api 客户端。除 SSE 外全部 JSON。

import { parseSse, type SseEvent } from "@/lib/sse"
import type { AppState, Decision, PolicyValue } from "@/lib/types"

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const res = await fetch(path, {
    ...init,
    headers: {
      ...(init?.body ? { "Content-Type": "application/json" } : {}),
      ...(init?.headers ?? {}),
    },
  })
  const text = await res.text()
  const body = text ? safeParse(text) : null
  if (!res.ok) {
    const message =
      (body && typeof body === "object" && "error" in body
        ? String((body as { error: unknown }).error)
        : null) ?? `请求失败：${res.status}`
    throw new Error(message)
  }
  return body as T
}

function safeParse(text: string): unknown {
  try {
    return JSON.parse(text)
  } catch {
    return null
  }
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

export function postApproval(id: string, decision: Decision): Promise<{ ok: true }> {
  return request(`/api/approval/${encodeURIComponent(id)}`, {
    method: "POST",
    body: JSON.stringify({ decision }),
  })
}

export function cancelChat(): Promise<{ ok: true }> {
  return request("/api/chat/cancel", { method: "POST" })
}

export function resetSession(): Promise<{ ok: true }> {
  return request("/api/session/reset", { method: "POST" })
}

export function archiveTopic(): Promise<{ ok: true }> {
  return request("/api/archive", { method: "POST" })
}

export function putTools(tools: Record<string, boolean>): Promise<{ ok: true }> {
  return request("/api/tools", { method: "PUT", body: JSON.stringify({ tools }) })
}

export function putPrefs(prefs: { show_reasoning?: boolean }): Promise<{ ok: true }> {
  return request("/api/prefs", { method: "PUT", body: JSON.stringify(prefs) })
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

/** POST /api/chat，返回原始 SSE 事件流。 */
export async function* streamChat(
  text: string,
  signal?: AbortSignal
): AsyncGenerator<SseEvent> {
  const res = await fetch("/api/chat", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ text }),
    signal,
  })
  if (!res.ok || !res.body) {
    const detail = await res.text().catch(() => "")
    throw new Error(detail || `请求失败：${res.status}`)
  }
  yield* parseSse(res.body, signal)
}
