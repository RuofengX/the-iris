import type { ConversationSummary } from "./types.ts"

export type SidebarMode = "local" | "remote"

export function conversationMode(c: ConversationSummary): SidebarMode {
  return c.origin === "peer" ? "remote" : "local"
}

/** 侧栏列表过滤：按本机/远程与「普通列表 / 归档会话」分开，按 updated_at 倒序。 */
export function filterSidebarConversations(
  conversations: ConversationSummary[],
  opts: { mode: SidebarMode; archivedView: boolean }
): ConversationSummary[] {
  return conversations
    .filter(
      (c) =>
        conversationMode(c) === opts.mode && Boolean(c.archived) === opts.archivedView
    )
    .sort((a, b) => (b.updated_at ?? 0) - (a.updated_at ?? 0))
}

export function countArchivedConversations(
  conversations: ConversationSummary[],
  mode: SidebarMode
): number {
  return conversations.filter(
    (c) => conversationMode(c) === mode && Boolean(c.archived)
  ).length
}

/** 归档当前打开的会话后，切到哪一条未归档会话：优先同来源的最近一条，其次任意未归档会话。 */
export function nextUnarchivedConversationId(
  conversations: ConversationSummary[],
  archivedId: string
): string | null {
  const remaining = conversations
    .filter((c) => c.id !== archivedId && !c.archived)
    .sort((a, b) => (b.updated_at ?? 0) - (a.updated_at ?? 0))
  const current = conversations.find((c) => c.id === archivedId)
  const currentMode: SidebarMode = current?.origin === "peer" ? "remote" : "local"
  const sameMode = remaining.find((c) => conversationMode(c) === currentMode)
  return (sameMode ?? remaining[0])?.id ?? null
}