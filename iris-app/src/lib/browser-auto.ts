// 浏览器自动展开判定（纯函数）：模型在本窗口回合中新调用 browser_open / browser_open_tab 时，
// 返回需要展示到面板的实例 id（可能是 null 表示后端自动建了实例但 id 稍后在输出里给出）。

type PartLike = { type: string; name?: string; id?: string; state?: string; output?: unknown }

function extractInstanceId(output: unknown, depth = 0): string | null {
  if (depth > 4 || output === null || output === undefined) return null
  if (typeof output === "string") {
    try {
      return extractInstanceId(JSON.parse(output), depth + 1)
    } catch {
      return null
    }
  }
  if (Array.isArray(output)) {
    for (const item of output) {
      const found = extractInstanceId(item, depth + 1)
      if (found) return found
    }
    return null
  }
  if (typeof output === "object") {
    const rec = output as Record<string, unknown>
    if (typeof rec.instance_id === "string" && rec.instance_id.trim()) return rec.instance_id.trim()
    for (const key of ["output", "value", "result", "content", "data"]) {
      if (key in rec) {
        const found = extractInstanceId(rec[key], depth + 1)
        if (found) return found
      }
    }
  }
  return null
}

/**
 * 找出新出现的浏览器打开工具调用（首次调用 seenIds 时用初始消息初始化不算「新」，避免打开旧会话时自动弹浏览器）。
 * 返回 undefined 表示没有新打开动作；否则返回实例 id（可解析到的话）。
 */
export function detectNewBrowserOpen(
  seenIds: Set<string>,
  messages: Array<{ parts: PartLike[] }>
): string | null | undefined {
  const MARK = "__browser_seen_initialized__"
  if (!seenIds.has(MARK)) {
    seenIds.add(MARK)
    for (const message of messages) {
      for (const part of message.parts) {
        if (part.type === "tool" && part.id) seenIds.add(part.id)
      }
    }
    return undefined
  }
  let found: string | null | undefined = undefined
  for (const message of messages) {
    for (const part of message.parts) {
      if (part.type !== "tool" || (part.name !== "browser_open" && part.name !== "browser_open_tab")) continue
      const id = part.id || `${part.name}-${messages.length}`
      if (seenIds.has(id)) continue
      seenIds.add(id)
      // 新出现的浏览器打开工具（刚发起或已完成都自动展开面板；id 没出来也先展开）
      found = extractInstanceId(part.output)
    }
  }
  return found
}
