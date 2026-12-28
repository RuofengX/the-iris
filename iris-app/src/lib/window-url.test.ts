import assert from "node:assert/strict"
import test from "node:test"
import {
  conversationWindowSearch,
  describeWindowOpenError,
  mainWindowSearch,
  parseWindowTarget,
  shortContextId,
} from "./window-url.ts"

test("parseWindowTarget：无参数或 window_role=main 都算主窗口", () => {
  assert.deepEqual(parseWindowTarget(""), { role: "main", label: null, session: null })
  assert.deepEqual(parseWindowTarget("?window_role=main"), { role: "main", label: null, session: null })
  assert.deepEqual(parseWindowTarget("?studio=1"), { role: "main", label: null, session: null })
})

test("parseWindowTarget：副窗口解析出 label 与目标会话", () => {
  const search = conversationWindowSearch({
    label: "win-s_ab12cd34ef56",
    agent_ref: "peer:p1/writer",
    context_id: "ctx 含 空格",
  })
  assert.deepEqual(parseWindowTarget(search), {
    role: "conversation",
    label: "win-s_ab12cd34ef56",
    session: { agent_ref: "peer:p1/writer", context_id: "ctx 含 空格" },
  })
})

test("parseWindowTarget：副窗口参数不全时 session 为 null，不抛错", () => {
  assert.deepEqual(parseWindowTarget("?window_role=conversation"), {
    role: "conversation",
    label: null,
    session: null,
  })
  assert.deepEqual(
    parseWindowTarget("?window_role=conversation&agent_ref=local:iris"),
    { role: "conversation", label: null, session: null }
  )
})

test("查询串生成与解析互逆（含特殊字符转义）", () => {
  const input = { agent_ref: "local:writer", context_id: "ctx+1/2?3" }
  assert.deepEqual(parseWindowTarget(conversationWindowSearch(input)).session, input)
  assert.deepEqual(parseWindowTarget(mainWindowSearch()), { role: "main", label: null, session: null })
})

test("shortContextId：短 id 原样，长 id 首尾保留中间省略", () => {
  assert.equal(shortContextId("ctx-1"), "ctx-1")
  assert.equal(shortContextId("123456789012"), "123456789012")
  assert.equal(shortContextId("1234567890123456"), "12345678…456")
})

test("describeWindowOpenError：501/无头提示桌面窗口不支持，503 提示稍候重试", () => {
  assert.equal(describeWindowOpenError({ status: 501, message: "无头模式不支持桌面窗口" }), "当前环境不支持桌面窗口")
  assert.equal(describeWindowOpenError(new Error("无头模式不支持桌面窗口")), "当前环境不支持桌面窗口")
  assert.equal(describeWindowOpenError({ status: 503, message: "x" }), "桌面窗口尚未就绪，请稍候重试")
  assert.equal(describeWindowOpenError({ status: 400, message: "context_id 必填" }), "context_id 必填")
  assert.equal(describeWindowOpenError(new Error("其他失败")), "其他失败")
  assert.equal(describeWindowOpenError(undefined), "无法打开新窗口")
})
