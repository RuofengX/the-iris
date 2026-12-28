import assert from "node:assert/strict"
import test from "node:test"
import { detectNewBrowserOpen } from "./browser-auto.ts"

test("detectNewBrowserOpen：首次初始化已见过的卡不触发，新 browser_open 触发并解析 instance_id", () => {
  const seen = new Set<string>()
  const initMsgs = [{ parts: [{ type: "tool", name: "browser_open", id: "old-1", output: { instance_id: "bi_old" } }] }]
  assert.equal(detectNewBrowserOpen(seen, initMsgs), undefined)
  const next = [...initMsgs, { parts: [{ type: "tool", name: "browser_open", id: "new-2", output: JSON.stringify({ instance_id: "bi_new2" }) }] }]
  assert.equal(detectNewBrowserOpen(seen, next), "bi_new2")
  // 同一 id 不重复触发
  assert.equal(detectNewBrowserOpen(seen, next), undefined)
})

test("detectNewBrowserOpen：刚发起尚无 output 时也返回 null 触发面板展开", () => {
  const seen = new Set<string>()
  detectNewBrowserOpen(seen, [])
  assert.equal(detectNewBrowserOpen(seen, [{ parts: [{ type: "tool", name: "browser_open", id: "p1", state: "input-available" }] }]), null)
})
