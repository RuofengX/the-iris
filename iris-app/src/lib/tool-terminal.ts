// 工具调用的「终端卡」纯函数层：把工具名/参数变成一行命令，把宿主输出清洗成 stdout。
// 不在这里做任何 DOM 或 React 依赖，方便用 Node 直接测。

import type { ToolPart } from "./types"

export type OutputTone = "normal" | "dim" | "ok" | "error"

export type TerminalLine = {
  text: string
  tone: OutputTone
}

export type ParsedToolOutput =
  | { kind: "json"; compact: string; pretty: string }
  | { kind: "text"; lines: TerminalLine[]; tail: TerminalLine }
  | { kind: "empty" }

export type CommandSpec = {
  /** 加粗显示的命令本体（shell 的真实命令，或工具名）。 */
  bin: string
  /** 跟在后面的参数部分（不加粗，可为空）。 */
  args: string
  /** 右侧弱化的来源标签，例如 `shell`、`shell · /workspace`。 */
  tag?: string
  /** 完整命令文本（用于 title / 复制提示，保留原始换行）。 */
  fullCommand: string
}

export function isToolRunning(state: ToolPart["state"]): boolean {
  return state === "input-available" || state === "input-streaming"
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

function str(value: unknown): string | undefined {
  return typeof value === "string" ? value : undefined
}

function num(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined
}

function singleLine(text: string): string {
  return text.replace(/\s+/g, " ").trim()
}

function quoteArg(text: string): string {
  if (text === "") return '""'
  return /\s/.test(text) ? JSON.stringify(text) : text
}

function compactValue(value: unknown, max = 42): string {
  const raw = typeof value === "string" ? value : JSON.stringify(value)
  const one = singleLine(raw ?? String(value))
  return one.length > max ? `${one.slice(0, max - 1)}…` : one
}

/** 生成命令行：空参数不占位置；shell 用真实命令，不重复打印工具名和命令。 */
export function formatToolCommand(
  part: Pick<ToolPart, "name" | "input">
): CommandSpec {
  const input = isRecord(part.input) ? part.input : {}
  const name = part.name

  if (name === "shell" || name === "local_shell") {
    const action = str(input.action) ?? "run"
    if (action === "run" && str(input.command)) {
      const command = str(input.command) as string
      const cwd = str(input.cwd)
      const sandbox = str(input.sandbox)
      const scope = sandbox && sandbox !== "default" ? `沙箱:${sandbox}` : cwd
      return {
        bin: singleLine(command),
        args: "",
        tag: scope ? `${name} · ${scope}` : name,
        fullCommand: command,
      }
    }
    if (action !== "run") {
      const rest: string[] = [action]
      if (str(input.session)) rest.push(quoteArg(str(input.session) as string))
      if (str(input.input)) rest.push(quoteArg(compactValue(input.input, 48)))
      const full = `${name} ${rest.join(" ")}`
      return { bin: name, args: rest.join(" "), fullCommand: full }
    }
  }

  // 文件类工具：路径放位置参数，内容体不进命令行标题。
  if (name === "fs_list" || name === "local_fs_list") {
    const rest: string[] = []
    const path = str(input.path)
    if (path && path !== ".") rest.push(quoteArg(path))
    if (input.recursive === true) rest.push("-r")
    if (num(input.max_depth) !== undefined) rest.push("--depth", String(input.max_depth))
    const sb = str(input.sandbox)
    return {
      bin: name,
      args: rest.join(" "),
      tag: sb && sb !== "default" ? `沙箱:${sb}` : undefined,
      fullCommand: [name, ...rest].join(" "),
    }
  }

  const pathTools = new Set([
    "fs_read", "fs_write", "fs_edit", "fs_stat", "fs_mkdir", "fs_remove",
    "local_fs_read", "local_fs_write", "local_fs_edit", "local_fs_stat", "local_fs_mkdir", "local_fs_remove",
  ])
  if (pathTools.has(name) && str(input.path)) {
    const rest = [quoteArg(str(input.path) as string)]
    if (input.recursive === true) rest.push("-r")
    const sb = str(input.sandbox)
    return {
      bin: name,
      args: rest.join(" "),
      tag: sb && sb !== "default" ? `沙箱:${sb}` : undefined,
      fullCommand: `${name} ${rest.join(" ")}`,
    }
  }

  if (name.startsWith("sandbox_") && str(input.name)) {
    const arg = quoteArg(str(input.name) as string)
    return { bin: name, args: arg, fullCommand: `${name} ${arg}` }
  }

  // 通用 MCP / 图谱 / 记忆工具：挑最多 3 个短参数以 key=value 形式跟在工具名后。
  const rest: string[] = []
  let skipped = 0
  for (const [key, value] of Object.entries(input)) {
    if (value === undefined || value === null) continue
    if (rest.length >= 3) {
      skipped += 1
      continue
    }
    if (typeof value === "object" && !Array.isArray(value) && Object.keys(value).length > 3) {
      skipped += 1
      continue
    }
    rest.push(`${key}=${quoteArg(compactValue(value, 36))}`)
  }
  if (skipped > 0) rest.push("…")
  return {
    bin: name,
    args: rest.join(" "),
    fullCommand: [name, ...rest].join(" "),
  }
}

function inferTone(text: string): OutputTone {
  const t = text.trim()
  if (/^(错误|error\b|fatal\b|panic\b|失败)/i.test(t)) return "error"
  if (/^(✓|退出码[:：]?\s*0\b|exit\s+0\b)/i.test(t)) return "ok"
  return "normal"
}

function plainTextOutput(text: string): ParsedToolOutput {
  const all = text.split(/\r?\n/).map((l) => l.trimEnd()).filter((l) => l.trim().length > 0)
  const lines = all.map((line) => ({ text: line, tone: inferTone(line) }))
  if (lines.length === 0) {
    const empty: TerminalLine = { text: "（无输出）", tone: "dim" }
    return { kind: "text", lines: [empty], tail: empty }
  }
  return { kind: "text", lines, tail: lines[lines.length - 1] }
}

function normalizeLocalShell(parsed: Record<string, unknown>): ParsedToolOutput | null {
  if (!("exit_code" in parsed) || !("output" in parsed)) return null
  const code = typeof parsed.exit_code === "number" ? parsed.exit_code : null
  const body = typeof parsed.output === "string" ? parsed.output : String(parsed.output ?? "")
  const rawLines = body.split(/\r?\n/).map((l) => l.trimEnd()).filter((l) => l.trim().length > 0)
  const lines: TerminalLine[] = rawLines.map((line) => ({ text: line, tone: inferTone(line) }))
  const exitLine: TerminalLine = {
    text: code === null ? "exit ?" : `exit ${code}`,
    tone: code === 0 ? "dim" : "error",
  }
  lines.push(exitLine)

  // tail -1：优先最后一条真实输出；失败且无输出时给退出码，方便一眼看出原因。
  const lastBody = rawLines.length > 0 ? lines[rawLines.length - 1] : undefined
  const tail = code !== 0 && rawLines.length === 0 ? exitLine : (lastBody ?? exitLine)
  return { kind: "text", lines, tail }
}

/** 沙箱 shell 前台输出形如「退出码: 0\n标准输出:\n...\n标准错误:\n(空)\n」。 */
function normalizeSandboxShell(text: string): ParsedToolOutput | null {
  const match = text.match(/^退出码:\s*([^\n]+)\n/)
  if (!match || !text.includes("标准输出:")) return null

  const codeText = match[1].trim()
  const codeNum = Number.parseInt(codeText, 10)
  const afterHeader = text.slice(match[0].length)
  const sep = afterHeader.indexOf("\n标准错误:\n")
  const stdoutBlock = sep === -1 ? afterHeader : afterHeader.slice(0, sep)
  const stdoutPart = stdoutBlock.replace(/^标准输出:\s*\n/, "")
  const stderrPart = sep === -1 ? "" : afterHeader.slice(sep + "\n标准错误:\n".length)

  const cleanLines = (s: string) =>
    s.split(/\r?\n/)
      .map((l) => l.trimEnd())
      .filter((l) => l.trim().length > 0 && l.trim() !== "(空)" && l.trim() !== "没有输出")

  const stdoutLines = cleanLines(stdoutPart)
  const stderrLines = cleanLines(stderrPart)
  const lines: TerminalLine[] = [
    ...stdoutLines.map((line) => ({ text: line, tone: "normal" as const })),
    ...stderrLines.map((line) => ({ text: line, tone: codeNum !== 0 || stderrLines.length > 0 ? "error" as const : "dim" as const })),
  ]
  const exitLine: TerminalLine = {
    text: `exit ${codeText}`,
    tone: codeNum === 0 ? "dim" : "error",
  }
  lines.push(exitLine)

  let tail: TerminalLine = exitLine
  if (codeNum !== 0 && stderrLines.length > 0) {
    tail = { text: stderrLines[stderrLines.length - 1], tone: "error" }
  } else if (stdoutLines.length > 0) {
    tail = { text: stdoutLines[stdoutLines.length - 1], tone: "normal" }
  } else if (codeNum === 0) {
    tail = { text: `✓ exit ${codeText} · 无输出`, tone: "ok" }
  }
  return { kind: "text", lines, tail }
}

function tryParseJsonString(text: string): unknown {
  const t = text.trim()
  if (!(t.startsWith("{") || t.startsWith("["))) return undefined
  try {
    return JSON.parse(t) as unknown
  } catch {
    return undefined
  }
}

export function parseToolOutput(
  part: Pick<ToolPart, "state" | "output" | "errorText">
): ParsedToolOutput {
  if (part.state === "output-denied" || part.errorText === "已拒绝") {
    const line: TerminalLine = { text: "未执行：用户拒绝了本次调用", tone: "dim" }
    return { kind: "text", lines: [line], tail: line }
  }
  if (part.errorText === "已取消" || part.errorText === "已中断") {
    const line: TerminalLine = { text: part.errorText === "已取消" ? "已取消，未返回结果" : "已中断，未收到完整结果", tone: "dim" }
    return { kind: "text", lines: [line], tail: line }
  }
  if (part.errorText) {
    const raw = part.errorText.split(/\r?\n/).filter((l) => l.trim().length > 0)
    const quiet = part.errorText === "已取消" || part.errorText === "已中断" || part.errorText === "已拒绝" || part.errorText === "用户拒绝"
    const lines = (raw.length ? raw : [part.errorText]).map((text) => ({ text, tone: quiet ? "dim" as const : "error" as const }))
    return { kind: "text", lines, tail: lines[lines.length - 1] }
  }

  const output = part.output
  if (output === undefined || output === null || output === "") {
    return { kind: "empty" }
  }

  if (typeof output === "string") {
    const parsed = tryParseJsonString(output)
    if (parsed !== undefined) {
      if (isRecord(parsed)) {
        const localShell = normalizeLocalShell(parsed)
        if (localShell) return localShell
      }
      return { kind: "json", compact: JSON.stringify(parsed), pretty: JSON.stringify(parsed, null, 2) }
    }
    const shell = normalizeSandboxShell(output)
    if (shell) return shell
    return plainTextOutput(output)
  }

  if (typeof output === "object") {
    return { kind: "json", compact: JSON.stringify(output), pretty: JSON.stringify(output, null, 2) }
  }
  return plainTextOutput(String(output))
}

/** 正在运行、还没有 stdout 时显示的一行终端提示（不伪造命令输出，只是状态行）。 */
export function formatInputEcho(name: string, input: unknown): string | null {
  if (!isRecord(input)) return input === null || input === undefined ? null : compactValue(input, 80)
  const omit = new Set(["command", "sandbox"])
  if (name.includes("fs_")) {
    omit.add("path"); omit.add("recursive"); omit.add("max_depth")
  }
  if (name.startsWith("sandbox_")) omit.add("name")
  if (name === "shell" || name === "local_shell") {
    omit.add("action"); omit.add("session"); omit.add("input")
  }
  const entries = Object.entries(input).filter(([k, v]) => !omit.has(k) && v !== undefined && v !== null)
  if (entries.length === 0) return null
  return entries.map(([k, v]) => `${k}=${compactValue(v, 40)}`).join("  ")
}

export function runningStatusText(name: string): string {
  if (name.includes("shell")) return "等待进程输出与退出码"
  if (name.includes("fs_")) return "正在访问文件系统"
  return "正在执行工具调用"
}

export type JsonToken = {
  text: string
  kind: "key" | "string" | "number" | "literal" | "punct"
}

/** 轻量 JSON 行分词（React 节点渲染，不走 innerHTML；比加载整套 Shiki 更适合行内输出）。 */
export function tokenizeJsonLine(line: string): JsonToken[] {
  const tokens: JsonToken[] = []
  let i = 0
  while (i < line.length) {
    const ch = line[i]
    if (ch === '"') {
      let j = i + 1
      while (j < line.length) {
        if (line[j] === "\\") {
          j += 2
          continue
        }
        if (line[j] === '"') {
          j += 1
          break
        }
        j += 1
      }
      let k = j
      while (k < line.length && (line[k] === " " || line[k] === "\t")) k += 1
      const isKey = line[k] === ":"
      tokens.push({ text: line.slice(i, j), kind: isKey ? "key" : "string" })
      i = j
      continue
    }
    if (/[-0-9]/.test(ch) && /\d/.test(line[i + 1] ?? ch)) {
      const m = line.slice(i).match(/^-?\d+(\.\d+)?([eE][+-]?\d+)?/)
      if (m) {
        tokens.push({ text: m[0], kind: "number" })
        i += m[0].length
        continue
      }
    }
    if (line.startsWith("true", i) || line.startsWith("null", i)) {
      tokens.push({ text: line.slice(i, i + 4), kind: "literal" })
      i += 4
      continue
    }
    if (line.startsWith("false", i)) {
      tokens.push({ text: "false", kind: "literal" })
      i += 5
      continue
    }
    tokens.push({ text: ch, kind: "punct" })
    i += 1
  }
  return tokens
}
