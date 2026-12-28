// 侧栏继承树（会话 + 子代理子树）纯函数构建，方便 node --test 直接单测。
import type { ConversationSummary } from "./types.ts"
import type { ContextLinkItem } from "./api.ts"

export type SubagentTreeNode = {
  key: string
  contextId: string
  agentRef: string
  title: string
  children: SubagentTreeNode[]
  /** 子代理若已有正式会话记录，带出时间与运行状态供紧凑行展示。 */
  updatedAt?: number
  running?: boolean
  pendingApprovals?: number
}

export type SessionTreeNode = {
  conversation: ConversationSummary
  children: SubagentTreeNode[]
}

/**
 * 按上下文父子链接把子代理挂到所属会话树下（支持多级子代理嵌套，防环）。
 * - 已拥有正式会话记录但本身是某会话子代理的 context，归入父节点下而不重复出现在顶层；
 * - `excludeRoots`（如归档或远程会话）不作为主树根，但它们的子代理仍挂在它们各自节点下供归档/远程列表复用。
 */
export function buildSessionTree(
  conversations: ConversationSummary[],
  links: ContextLinkItem[]
): SessionTreeNode[] {
  const convByContext = new Map<string, ConversationSummary>()
  for (const c of conversations) {
    if (c.context_id) convByContext.set(c.context_id, c)
  }

  const childrenByParent = new Map<string, ContextLinkItem[]>()
  const childIds = new Set<string>()
  for (const link of links) {
    const cid = link.child_context_id?.trim()
    const pid = link.parent_context_id?.trim()
    if (!cid || !pid || cid === pid) continue
    childIds.add(cid)
    const list = childrenByParent.get(pid) ?? []
    if (!list.some((item) => item.child_context_id === cid)) {
      list.push({ ...link, child_context_id: cid, parent_context_id: pid })
      childrenByParent.set(pid, list)
    }
  }

  const makeSubagent = (link: ContextLinkItem, ancestors: Set<string>): SubagentTreeNode => {
    const cid = link.child_context_id
    const formal = convByContext.get(cid)
    const summary = (link.summary ?? "").replace(/\s+/g, " ").trim()
    const title = formal?.title?.trim() || summary || (link.agent_ref || "子代理").replace(/^local:/, "")
    const nextAncestors = new Set(ancestors)
    nextAncestors.add(cid)
    const kids: SubagentTreeNode[] = []
    for (const childLink of childrenByParent.get(cid) ?? []) {
      if (nextAncestors.has(childLink.child_context_id)) continue
      kids.push(makeSubagent(childLink, nextAncestors))
    }
    return {
      key: cid,
      contextId: cid,
      agentRef: formal?.agent_ref || link.agent_ref || "local:iris",
      title: title.length > 80 ? title.slice(0, 80) : title,
      children: kids,
      updatedAt: formal?.updated_at,
      running: formal?.running,
      pendingApprovals: formal?.pending_approvals,
    }
  }

  const roots: SessionTreeNode[] = []
  for (const c of conversations) {
    const cid = c.context_id ?? ""
    if (cid && childIds.has(cid)) continue
    const children: SubagentTreeNode[] = []
    const ancestors = new Set<string>(cid ? [cid] : [])
    for (const link of childrenByParent.get(cid) ?? []) {
      if (ancestors.has(link.child_context_id)) continue
      children.push(makeSubagent(link, ancestors))
    }
    roots.push({ conversation: c, children })
  }
  return roots
}

/**
 * 侧栏会话树即时过滤（不区分大小写子串匹配）：
 * - 空 query 原样返回传入数组引用；
 * - 根会话标题命中时保留整棵子树与原节点引用；
 * - 子代理标题命中时保留其完整子树与祖先链，未命中且无命中后代的节点被剪掉；
 * - 仅祖先链被保留时返回浅拷贝节点并替换 children，不改动原树。
 */
export function filterSessionTree(
  nodes: SessionTreeNode[],
  query: string
): SessionTreeNode[] {
  const q = query.trim().toLowerCase()
  if (!q) return nodes

  const filterSubagent = (node: SubagentTreeNode): SubagentTreeNode | null => {
    if (node.title.toLowerCase().includes(q)) return node
    const kids = node.children
      .map(filterSubagent)
      .filter((n): n is SubagentTreeNode => n !== null)
    return kids.length > 0 ? { ...node, children: kids } : null
  }

  const result: SessionTreeNode[] = []
  for (const item of nodes) {
    if (item.conversation.title.toLowerCase().includes(q)) {
      result.push(item)
      continue
    }
    const children = item.children
      .map(filterSubagent)
      .filter((n): n is SubagentTreeNode => n !== null)
    if (children.length > 0) result.push({ ...item, children })
  }
  return result
}
