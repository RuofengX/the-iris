// 自写 SSE 解析：fetch 返回的 ReadableStream 按行累积，空行分隔事件。
// 只支持本项目用到的 `event:` / `data:` 字段，跨 chunk 自动拼接。

export type SseEvent = { event: string; data: string }

export async function* parseSse(
  stream: ReadableStream<Uint8Array>,
  signal?: AbortSignal
): AsyncGenerator<SseEvent> {
  const reader = stream.getReader()
  const decoder = new TextDecoder()
  let buffer = ""
  let eventName = "message"
  let dataLines: string[] = []

  const take = (): SseEvent | null => {
    if (dataLines.length === 0) {
      eventName = "message"
      return null
    }
    const event = { event: eventName, data: dataLines.join("\n") }
    eventName = "message"
    dataLines = []
    return event
  }

  // 逐行喂入：返回 null 表示未遇到空行
  const feedLine = (line: string): SseEvent | null => {
    if (line === "") {
      return take()
    }
    if (line.startsWith(":")) {
      return null
    }
    const colon = line.indexOf(":")
    const field = colon === -1 ? line : line.slice(0, colon)
    let value = colon === -1 ? "" : line.slice(colon + 1)
    if (value.startsWith(" ")) {
      value = value.slice(1)
    }
    if (field === "event") {
      eventName = value
    } else if (field === "data") {
      dataLines.push(value)
    }
    return null
  }

  try {
    while (true) {
      if (signal?.aborted) {
        break
      }
      const { done, value } = await reader.read()
      if (done) {
        break
      }
      buffer += decoder.decode(value, { stream: true })
      let newline = buffer.indexOf("\n")
      while (newline !== -1) {
        const rawLine = buffer.slice(0, newline)
        buffer = buffer.slice(newline + 1)
        const event = feedLine(rawLine.endsWith("\r") ? rawLine.slice(0, -1) : rawLine)
        if (event) {
          yield event
        }
        newline = buffer.indexOf("\n")
      }
    }

    buffer += decoder.decode()
    if (buffer.endsWith("\r")) {
      buffer = buffer.slice(0, -1)
    }
    if (buffer.length > 0) {
      const event = feedLine(buffer)
      if (event) {
        yield event
      }
    }
    const tail = take()
    if (tail) {
      yield tail
    }
  } finally {
    reader.releaseLock()
  }
}
