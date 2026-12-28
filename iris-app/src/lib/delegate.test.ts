import assert from "node:assert/strict"
import test from "node:test"
import {
  extractSubagentRefs,
  findDelegateContext,
  normalizeAgentRef,
  parseDelegateOutput,
  resolveDelegateTarget,
  waitForDelegateContext,
} from "./delegate.ts"
import type { MessagePart, ToolPart } from "./types.ts"

function delegateTool(id: string, input: unknown, output: unknown, state: ToolPart["state"] = "output-available"): ToolPart {
  return {
    type: "tool",
    id,
    name: "delegate",
    input,
    state,
    ...(output === undefined ? {} : { output }),
  }
}

test("parseDelegateOutput 兼容对象、JSON 字符串与嵌套内容块", () => {
  assert.deepEqual(
    parseDelegateOutput({ agent_ref: "local:iris", context_id: "ctx-1", task_id: "t-1", state: "completed" }),
    { agentRef: "local:iris", contextId: "ctx-1", taskId: "t-1" }
  )
  assert.deepEqual(
    parseDelegateOutput(JSON.stringify({ agent_ref: "local:writer", context_id: "ctx-2" })),
    { agentRef: "local:writer", contextId: "ctx-2" }
  )
  assert.deepEqual(
    parseDelegateOutput([
      { type: "text", text: "{\"context_id\":\"ctx-3\"}" },
      { type: "json", value: { agent_ref: "peer:p1/writer", task_id: "t-3" } },
    ]),
    { agentRef: "peer:p1/writer", contextId: "ctx-3", taskId: "t-3" }
  )
  assert.deepEqual(parseDelegateOutput(undefined), {})
  assert.deepEqual(parseDelegateOutput("不是 JSON"), {})
  assert.deepEqual(parseDelegateOutput({ context_id: "  " }), {})
})

test("normalizeAgentRef：peer/local 原样，裸卡 id 补 local:，缺失回落 local:iris", () => {
  assert.equal(normalizeAgentRef("local:iris"), "local:iris")
  assert.equal(normalizeAgentRef("peer:p1/writer"), "peer:p1/writer")
  assert.equal(normalizeAgentRef("writer"), "local:writer")
  assert.equal(normalizeAgentRef("  writer "), "local:writer")
  assert.equal(normalizeAgentRef(undefined), "local:iris")
  assert.equal(normalizeAgentRef(""), "local:iris")
  assert.equal(normalizeAgentRef(null), "local:iris")
})

test("resolveDelegateTarget：output.agent_ref 优先于 input.target，缺省走 local:iris", () => {
  assert.deepEqual(
    resolveDelegateTarget({ input: { target: "writer", message: "写" }, output: { agent_ref: "local:writer", context_id: "ctx-1" } }),
    { agentRef: "local:writer", contextId: "ctx-1", taskId: undefined }
  )
  assert.deepEqual(
    resolveDelegateTarget({ input: { target: "writer", message: "写" }, output: undefined }),
    { agentRef: "local:writer", contextId: undefined, taskId: undefined }
  )
  assert.deepEqual(
    resolveDelegateTarget({ input: {}, output: undefined }),
    { agentRef: "local:iris", contextId: undefined, taskId: undefined }
  )
})

test("extractSubagentRefs：同一子会话的多次续接合并为一项，摘要取首个、状态取最新", () => {
  const parts: MessagePart[] = [
    delegateTool("t1", { target: "writer", message: "写一段介绍" }, { agent_ref: "writer", context_id: "ctx-1", state: "completed" }),
    { type: "text", text: "好的" },
    delegateTool("t2", { target: "local:writer", message: "再补一句" }, { agent_ref: "local:writer", context_id: "ctx-1", state: "working" }, "input-available"),
    delegateTool("t3", { target: "local:reviewer", message: "帮忙审查" }, { agent_ref: "local:reviewer", context_id: "ctx-2", state: "completed" }),
  ]
  const refs = extractSubagentRefs(parts)
  assert.equal(refs.length, 2)
  assert.deepEqual(refs[0], {
    agentRef: "local:writer",
    contextId: "ctx-1",
    summary: "写一段介绍",
    state: "running",
    toolCallId: "t2",
  })
  assert.equal(refs[1].agentRef, "local:reviewer")
  assert.equal(refs[1].state, "done")
})

test("extractSubagentRefs：尚无 contextId 的委派保留为启动中项，解析出正式项后不再重复", () => {
  const pendingOnly: MessagePart[] = [
    delegateTool("t1", { target: "writer", message: "写" }, undefined, "input-available"),
  ]
  const pendingRefs = extractSubagentRefs(pendingOnly)
  assert.equal(pendingRefs.length, 1)
  assert.equal(pendingRefs[0].contextId, null)
  assert.equal(pendingRefs[0].state, "running")

  const withResolved: MessagePart[] = [
    ...pendingOnly,
    delegateTool("t1", { target: "writer", message: "写" }, { agent_ref: "local:writer", context_id: "ctx-9" }),
  ]
  const refs = extractSubagentRefs(withResolved)
  assert.equal(refs.length, 1)
  assert.equal(refs[0].contextId, "ctx-9")
  assert.equal(refs[0].state, "done")
})

test("extractSubagentRefs：忽略非 delegate 工具且兼容乱序输出字符串", () => {
  const parts: MessagePart[] = [
    { type: "tool", id: "x", name: "local_shell", input: { command: "ls" }, state: "output-available", output: "ok" },
    delegateTool("t2", { target: "peer:p1/writer", message: "远端任务" }, JSON.stringify({ context_id: "ctx-r", task_id: "task-r" }), "output-error"),
    delegateTool("t1", { target: "reviewer", message: "审查" }, JSON.stringify({ agent_ref: "local:reviewer", context_id: "ctx-a" })),
  ]
  const refs = extractSubagentRefs(parts)
  assert.deepEqual(refs.map((r) => r.agentRef), ["peer:p1/writer", "local:reviewer"])
  assert.equal(refs[0].state, "error")
  assert.equal(refs[1].state, "done")
})

test("findDelegateContext：按工具调用 id 找到委派卡并报告 contextId 与失败态", () => {
  const parts: MessagePart[] = [
    delegateTool("t1", { target: "writer" }, { agent_ref: "local:writer", context_id: "ctx-1" }),
    delegateTool("t2", { target: "writer" }, undefined, "output-error"),
  ]
  assert.deepEqual(findDelegateContext(parts, "t1"), {
    agentRef: "local:writer",
    contextId: "ctx-1",
    failed: false,
    errorText: undefined,
  })
  const failed = findDelegateContext(parts, "t2")
  assert.equal(failed?.contextId, null)
  assert.equal(failed?.failed, true)
  assert.equal(findDelegateContext(parts, "missing"), null)
})

test("waitForDelegateContext：轮询等到 context_id 即成功；失败立即返回不卡死；超时返回 timeout", async () => {
  const sleep = async () => {}

  let polls = 0
  const success = await waitForDelegateContext({
    toolCallId: "t1",
    poll: async () => {
      polls += 1
      return polls < 3
        ? [delegateTool("t1", { target: "writer" }, undefined, "input-available")]
        : [delegateTool("t1", { target: "writer" }, { agent_ref: "writer", context_id: "ctx-1" })]
    },
    sleep,
  })
  assert.deepEqual(success, { ok: true, agentRef: "local:writer", contextId: "ctx-1" })
  assert.equal(polls, 3)

  let failurePolls = 0
  const failed = await waitForDelegateContext({
    toolCallId: "t1",
    poll: async () => {
      failurePolls += 1
      return [delegateTool("t1", { target: "writer" }, undefined, "output-error")]
    },
    sleep,
    maxAttempts: 15,
  })
  assert.equal(failed.ok, false)
  assert.equal(failed.ok === false ? failed.reason : null, "failed")
  assert.equal(failurePolls, 1)

  let timeoutPolls = 0
  const timedOut = await waitForDelegateContext({
    toolCallId: "t1",
    poll: async () => {
      timeoutPolls += 1
      return [delegateTool("t1", { target: "writer" }, undefined, "input-available")]
    },
    sleep,
    maxAttempts: 4,
  })
  assert.equal(timedOut.ok, false)
  assert.equal(timedOut.ok === false ? timedOut.reason : null, "timeout")
  assert.equal(timeoutPolls, 4)
})

test("delegate 运行中仅凭 input 或早期 output 里的 context_id 就能提取子代理", () => {
  const refs = extractSubagentRefs([
    {
      type: "tool",
      id: "del-early-1",
      name: "delegate",
      state: "input-available",
      input: { target: "local:iris", message: "找一张雪山壁纸", context_id: "ctx-child-123" },
      output: { agent_ref: "local:iris", context_id: "ctx-child-123", task_id: "task-1" },
    },
  ] as never)
  assert.equal(refs.length, 1)
  assert.equal(refs[0].contextId, "ctx-child-123")
})
