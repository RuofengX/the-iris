import assert from "node:assert/strict"
import test from "node:test"
import {
  formatToolCommand,
  parseToolOutput,
  tokenizeJsonLine,
} from "./tool-terminal.ts"
import type { ToolPart } from "./types"

const base = (patch: Partial<ToolPart>): ToolPart => ({
  type: "tool",
  id: "c1",
  name: "sandbox_list",
  input: {},
  state: "output-available",
  ...patch,
})

test("空参数的 sandbox_list 只显示命令名，不带 {}", () => {
  const c = formatToolCommand(base({ input: {} }))
  assert.equal(c.bin, "sandbox_list")
  assert.equal(c.args, "")
})

test("shell 直接用真实命令作标题，右侧只标工具来源", () => {
  const c = formatToolCommand(base({
    name: "shell",
    input: { action: "run", command: "cargo build --release", mode: "foreground" },
  }))
  assert.equal(c.bin, "cargo build --release")
  assert.equal(c.args, "")
  assert.equal(c.tag, "shell")
})

test("fs_list 参数跟在命令后，带 -r", () => {
  const c = formatToolCommand(base({
    name: "fs_list",
    input: { path: "/workspace/target/release", recursive: true },
  }))
  assert.equal(c.bin, "fs_list")
  assert.equal(c.args, "/workspace/target/release -r")
})

test("local_shell JSON 输出清洗成 stdout + exit，不显示协议包装", () => {
  const out = parseToolOutput(base({
    name: "local_shell",
    output: JSON.stringify({ exit_code: 0, output: "hello\nworld\n" }),
  }))
  assert.equal(out.kind, "text")
  if (out.kind === "text") {
    assert.equal(out.tail.text, "world")
    assert.deepEqual(out.lines.map((l) => l.text), ["hello", "world", "exit 0"])
  }
})

test("沙箱 shell 段落去掉 标准输出/标准错误/(空)，tail 留最后一条真实输出", () => {
  const raw = "退出码: 0\n标准输出:\nline1\nline2\n标准错误:\n(空)\n"
  const out = parseToolOutput(base({ name: "shell", output: raw }))
  assert.equal(out.kind, "text")
  if (out.kind === "text") {
    assert.equal(out.tail.text, "line2")
    assert.ok(out.lines.every((l) => !l.text.includes("标准输出") && !l.text.includes("标准错误") && l.text !== "(空)"))
  }
})

test("非零退出码且有 stderr 时，tail 优先显示错误行", () => {
  const raw = "退出码: 2\n标准输出:\npartial\n标准错误:\nerror: failed to compile\n"
  const out = parseToolOutput(base({ name: "shell", output: raw }))
  assert.equal(out.kind, "text")
  if (out.kind === "text") {
    assert.equal(out.tail.tone, "error")
    assert.equal(out.tail.text, "error: failed to compile")
  }
})

test("JSON 字符串输出给紧凑单行与多行格式化", () => {
  const out = parseToolOutput(base({ output: '[{"tenant":"default","running":true}]' }))
  assert.equal(out.kind, "json")
  if (out.kind === "json") {
    assert.equal(out.compact, '[{"tenant":"default","running":true}]')
    assert.ok(out.pretty.includes("\n"))
  }
})

test("errorText 默认 tail 就是错误内容", () => {
  const out = parseToolOutput(base({ state: "output-error", errorText: "用户拒绝", output: undefined }))
  assert.equal(out.kind, "text")
  if (out.kind === "text") assert.equal(out.tail.text, "用户拒绝")
})

test("展开补充参数不重复命令，全在命令行展示时返回 null", async () => {
  const { formatInputEcho } = await import("./tool-terminal.ts")
  assert.equal(formatInputEcho("fs_list", { path: "/workspace" }), null)
  assert.equal(formatInputEcho("sandbox_list", {}), null)
  assert.equal(formatInputEcho("shell", { action: "run", command: "ls -la", mode: "foreground" }), "mode=foreground")
})

test("JSON 分词区分 key、字符串值、数字和布尔", () => {
  const tokens = tokenizeJsonLine('{ "a": "x", "n": -12, "b": true }')
  assert.ok(tokens.some((t) => t.kind === "key" && t.text === '"a"'))
  assert.ok(tokens.some((t) => t.kind === "string" && t.text === '"x"'))
  assert.ok(tokens.some((t) => t.kind === "number" && t.text === "-12"))
  assert.ok(tokens.some((t) => t.kind === "literal" && t.text === "true"))
})

test("拒绝与中断的结果行给出解释而不是重复状态标签", () => {
  const denied = parseToolOutput({ state: "output-denied", errorText: "已拒绝" })
  assert.equal(denied.kind === "text" && denied.tail.text, "未执行：用户拒绝了本次调用")
  const cancelled = parseToolOutput({ state: "output-error", errorText: "已取消" })
  assert.equal(cancelled.kind === "text" && cancelled.tail.text, "已取消，未返回结果")
})

test("指定非 default 沙箱时在标签里展示沙箱名且不重复进参数行", async () => {
  const { formatInputEcho } = await import("./tool-terminal.ts")
  const shell = formatToolCommand({ name: "shell", input: { command: "cargo test", sandbox: "dev-1" } })
  assert.equal(shell.bin, "cargo test")
  assert.equal(shell.tag, "shell · 沙箱:dev-1")
  assert.equal(formatInputEcho("shell", { command: "cargo test", sandbox: "dev-1" }), null)
  const fs = formatToolCommand({ name: "fs_list", input: { path: "src", sandbox: "dev-1" } })
  assert.equal(fs.tag, "沙箱:dev-1")
  assert.equal(formatToolCommand({ name: "shell", input: { command: "ls", sandbox: "default" } }).tag, "shell")
})
