import assert from "node:assert/strict"
import test from "node:test"
import { buildSessionTree, filterSessionTree } from "./session-tree.ts"

test("继承树：子代理挂父会话下且支持多级嵌套、去重与防环", () => {
  const conversations = [
    { id: "c1", agent_ref: "local:iris", title: "主会话", context_id: "ctx-a" },
    { id: "c2", agent_ref: "local:iris", title: "另一条顶层", context_id: "ctx-b" },
  ] as never[]
  const links = [
    { child_context_id: "ctx-s1", parent_context_id: "ctx-a", agent_ref: "local:iris", summary: "查资料" },
    { child_context_id: "ctx-s2", parent_context_id: "ctx-s1", agent_ref: "local:iris", summary: "子子代理" },
    // 重复链接不重复展示
    { child_context_id: "ctx-s1", parent_context_id: "ctx-a", agent_ref: "local:iris", summary: "查资料" },
  ]
  const tree = buildSessionTree(conversations, links as never)
  assert.equal(tree.length, 2)
  assert.equal(tree[0].children.length, 1)
  assert.equal(tree[0].children[0].title, "查资料")
  assert.equal(tree[0].children[0].children.length, 1)
  assert.equal(tree[0].children[0].children[0].title, "子子代理")
  assert.equal(tree[1].children.length, 0)

  // 若子会话也在 conversations 中，不重复成为顶层
  const withFormalChild = [
    ...conversations,
    { id: "c3", agent_ref: "local:iris", title: "正式子会话标题", context_id: "ctx-s1" },
  ] as never[]
  const tree2 = buildSessionTree(withFormalChild, links as never)
  assert.equal(tree2.length, 2)
  assert.equal(tree2[0].children[0].title, "正式子会话标题")
})

test("会话树过滤：空 query 原样返回，根标题命中保留整棵子树与原引用", () => {
  const conversations = [
    { id: "c1", agent_ref: "local:iris", title: "浏览器自动化", context_id: "ctx-a" },
    { id: "c2", agent_ref: "local:iris", title: "代码审查 Review", context_id: "ctx-b" },
  ] as never[]
  const links = [
    { child_context_id: "ctx-s1", parent_context_id: "ctx-a", agent_ref: "local:iris", summary: "抓取网页" },
    { child_context_id: "ctx-s2", parent_context_id: "ctx-b", agent_ref: "local:iris", summary: "检查类型" },
  ]
  const tree = buildSessionTree(conversations, links as never)

  assert.equal(filterSessionTree(tree, "   "), tree)
  assert.equal(filterSessionTree(tree, ""), tree)

  const matched = filterSessionTree(tree, "review")
  assert.equal(matched.length, 1)
  assert.equal(matched[0].conversation.id, "c2")

  const rootHit = filterSessionTree(tree, "浏览器")
  assert.equal(rootHit.length, 1)
  assert.equal(rootHit[0], tree[0])
  assert.equal(rootHit[0].children, tree[0].children)
  assert.equal(rootHit[0].children.length, 1)
})

test("会话树过滤：子代理 summary 命中保留祖先链并剪掉无关分支，无匹配返回空数组", () => {
  const conversations = [
    { id: "c1", agent_ref: "local:iris", title: "主会话甲", context_id: "ctx-a" },
    { id: "c2", agent_ref: "local:iris", title: "主会话乙", context_id: "ctx-b" },
  ] as never[]
  const links = [
    { child_context_id: "ctx-s1", parent_context_id: "ctx-a", agent_ref: "local:iris", summary: "调研 Playwright 方案" },
    { child_context_id: "ctx-s2", parent_context_id: "ctx-a", agent_ref: "local:iris", summary: "整理会议纪要" },
    { child_context_id: "ctx-s3", parent_context_id: "ctx-s1", agent_ref: "local:iris", summary: "孙代理跑测试" },
    { child_context_id: "ctx-s4", parent_context_id: "ctx-b", agent_ref: "local:iris", summary: "部署服务" },
  ]
  const tree = buildSessionTree(conversations, links as never)

  const filtered = filterSessionTree(tree, "playwright")
  assert.equal(filtered.length, 1)
  assert.equal(filtered[0].conversation.id, "c1")
  assert.equal(filtered[0].children.length, 1)
  assert.equal(filtered[0].children[0].contextId, "ctx-s1")
  assert.equal(filtered[0].children[0].children.length, 1)
  assert.equal(filtered[0].children[0].children[0].contextId, "ctx-s3")
  // 不改动原树
  assert.equal(tree[0].children.length, 2)

  // 孙代理命中时保留两层祖先链
  const deep = filterSessionTree(tree, "跑测试")
  assert.equal(deep.length, 1)
  assert.equal(deep[0].children[0].contextId, "ctx-s1")
  assert.equal(deep[0].children[0].children[0].contextId, "ctx-s3")

  assert.deepEqual(filterSessionTree(tree, "完全不存在的词xyz"), [])
})
