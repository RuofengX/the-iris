import assert from "node:assert/strict"
import test from "node:test"
import {
  countArchivedConversations,
  filterSidebarConversations,
  nextUnarchivedConversationId,
} from "./conversation-archive.ts"
import type { ConversationSummary } from "./types.ts"

function conv(id: string, origin: "local" | "peer", archived: boolean, updated: number): ConversationSummary {
  return { id, origin, archived, agent_ref: "local:iris", title: id, updated_at: updated }
}

test("普通列表与归档会话分离，归档不混进我的会话", () => {
  const list = [
    conv("a", "local", false, 10),
    conv("b", "local", true, 99),
    conv("c", "local", false, 20),
    conv("p", "peer", false, 50),
  ]
  assert.deepEqual(
    filterSidebarConversations(list, { mode: "local", archivedView: false }).map((c) => c.id),
    ["c", "a"]
  )
  assert.deepEqual(
    filterSidebarConversations(list, { mode: "local", archivedView: true }).map((c) => c.id),
    ["b"]
  )
  assert.equal(countArchivedConversations(list, "local"), 1)
})

test("归档当前会话后选中下一条未归档会话，不会选中已归档的", () => {
  const list = [conv("a", "local", false, 10), conv("b", "local", true, 99), conv("c", "local", false, 20)]
  assert.equal(nextUnarchivedConversationId(list, "c"), "a")
  assert.equal(nextUnarchivedConversationId([conv("only", "local", true, 1)], "only"), null)
})