// 左侧常驻会话栏（紧凑单行继承树）：
// - 单行会话行去掉头像与重复副标题，把宽度留给标题；右侧复用 .conv-row-meta 放紧凑时间，
//   悬停时按现有机制隐藏时间、浮现新窗口/归档按钮；待审批数字胶囊独立放在 meta 左侧，悬停不消失也不被遮挡；
// - 子代理行纯文本树行（无头像/图标），带细竖向引导线、chevron 展开折叠、运行态与选中高亮；
// - 顶部精简工具条支持按需展开即时过滤（过滤期间自动展开匹配分支并临时展开底部命中分区）；
// - 底部依次为可折叠的「归档会话」与「远程会话」；会话行带 data-ctx-* 属性供全局右键菜单使用。

import { useEffect, useMemo, useState, type ReactNode } from "react"
import {
  ArchiveIcon,
  ExternalLinkIcon,
  PlusIcon,
  SearchIcon,
  XIcon,
} from "@/components/icons"
import { NewConversationDialog } from "@/components/new-conversation-dialog"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { getContextLinks, type ContextLinkItem } from "@/lib/api"
import {
  buildSessionTree,
  filterSessionTree,
  type SessionTreeNode,
  type SubagentTreeNode,
} from "@/lib/session-tree"
import { cn } from "@/lib/utils"
import type { SubagentRef } from "@/lib/delegate"
import type { AgentInfo, ConversationSummary, OpenWindowInfo } from "@/lib/types"

type ContextRef = { agent_ref: string; context_id: string }

export type AgentSidebarProps = {
  agents: AgentInfo[]
  conversations: ConversationSummary[]
  streamingIds: ReadonlySet<string>
  currentAgentRef: string
  currentConversationId: string | null
  mainConversationId: string | null
  contextRef: ContextRef | null
  viewingSubagent: boolean
  viewingSubagentKey?: string | null
  openWindows?: OpenWindowInfo[]
  onSelectMain: () => void | Promise<void>
  onFocusWindow?: (label: string) => void | Promise<void>
  onViewSubagent: (ref: { agentRef: string; contextId: string; title?: string }) => void
  onOpenSubagentWindow: (ref: SubagentRef) => void | Promise<void>
  onOpenConversationWindow: (conversation: ConversationSummary) => void | Promise<void>
  onNewConversation: (agentRef: string) => void | Promise<void>
  onSelectConversation: (id: string) => void | Promise<void>
  onSetArchived: (id: string, archived: boolean) => void | Promise<void>
  onRefreshAgents?: () => void | Promise<void>
  onNotify?: (text: string) => void
}

export function describeAgent(
  agents: AgentInfo[],
  agentRef: string
): { name: string; badge: string; agent: AgentInfo | undefined } {
  const agent = agents.find((a) => a.ref === agentRef)
  if (agent) {
    return {
      name: agent.name || agent.ref,
      badge: agent.kind === "peer" ? agent.peer_name || "对端" : "本机",
      agent,
    }
  }
  if (agentRef.startsWith("peer:")) {
    const rest = agentRef.slice("peer:".length)
    const [peerId, card] = rest.split("/")
    return {
      name: card || peerId || agentRef,
      badge: peerId ? peerId.slice(0, 6) : "对端",
      agent: undefined,
    }
  }
  if (agentRef === "local:iris" || agentRef === "iris") {
    return { name: "Iris", badge: "本机", agent: undefined }
  }
  return {
    name: agentRef.replace(/^local:/, ""),
    badge: "本机",
    agent: undefined,
  }
}

export function AgentSidebar({
  agents,
  conversations,
  streamingIds,
  currentConversationId,
  viewingSubagent,
  viewingSubagentKey,
  onViewSubagent,
  onOpenSubagentWindow,
  onOpenConversationWindow,
  onNewConversation,
  onSelectConversation,
  onSetArchived,
  onRefreshAgents,
  onNotify,
}: AgentSidebarProps) {
  const [newDialogOpen, setNewDialogOpen] = useState(false)
  const [links, setLinks] = useState<ContextLinkItem[]>([])
  const [archivedOpen, setArchivedOpen] = useState(false)
  // 远程区默认只在确有远程会话时展开：无远程会话时收起为单行标题，不常驻空提示占地。
  const [remoteOpen, setRemoteOpen] = useState(() =>
    conversations.some((c) => c.origin === "peer")
  )
  const [filterOpen, setFilterOpen] = useState(false)
  const [query, setQuery] = useState("")

  // 轮询委派父子链接：主会话刚派生子代理后几秒内即出现在继承树里。
  useEffect(() => {
    let disposed = false
    const load = async () => {
      try {
        const next = await getContextLinks()
        if (!disposed) setLinks(next)
      } catch {
        // 接口暂不可用时保留已有链接，下轮再试。
      }
    }
    void load()
    const timer = window.setInterval(() => void load(), 2000)
    return () => {
      disposed = true
      window.clearInterval(timer)
    }
  }, [])

  const localConversations = useMemo(
    () =>
      conversations.filter(
        (c) => c.origin !== "peer" && (!c.archived || c.id === currentConversationId)
      ),
    [conversations, currentConversationId]
  )
  const archivedConversations = useMemo(
    () => conversations.filter((c) => c.archived && c.id !== currentConversationId),
    [conversations, currentConversationId]
  )
  const remoteConversations = useMemo(
    () => conversations.filter((c) => c.origin === "peer"),
    [conversations]
  )

  const tree = useMemo(
    () => buildSessionTree(localConversations, links),
    [localConversations, links]
  )
  const archivedTree = useMemo(
    () => buildSessionTree(archivedConversations, links),
    [archivedConversations, links]
  )
  const remoteTree = useMemo(
    () => buildSessionTree(remoteConversations, links),
    [remoteConversations, links]
  )

  const isFiltering = query.trim().length > 0
  const visibleTree = useMemo(() => filterSessionTree(tree, query), [tree, query])
  const visibleArchivedTree = useMemo(
    () => filterSessionTree(archivedTree, query),
    [archivedTree, query]
  )
  const visibleRemoteTree = useMemo(
    () => filterSessionTree(remoteTree, query),
    [remoteTree, query]
  )
  const noFilterMatch =
    isFiltering &&
    visibleTree.length === 0 &&
    visibleArchivedTree.length === 0 &&
    visibleRemoteTree.length === 0

  const closeFilter = () => {
    setFilterOpen(false)
    setQuery("")
  }

  const openSubagentWindow = async (node: SubagentTreeNode) => {
    const ref: SubagentRef = {
      agentRef: node.agentRef,
      contextId: node.contextId,
      summary: node.title,
      state: "running",
      toolCallId: node.key,
    }
    try {
      await onOpenSubagentWindow(ref)
    } catch (err) {
      onNotify?.(err instanceof Error ? err.message : "无法打开新窗口")
    }
  }

  const renderSubagentNode = (node: SubagentTreeNode, depth: number): ReactNode => {
    const hasKids = node.children.length > 0
    const active =
      Boolean(viewingSubagent) &&
      viewingSubagentKey != null &&
      viewingSubagentKey === `${node.agentRef}!${node.contextId}`
    const agentInfo = describeAgent(agents, node.agentRef)
    const running = Boolean(node.running)
    const pending = node.pendingApprovals ?? 0
    const metaContent = running ? (
      <span className="conv-run-text">
        <span className="conv-run-dot animate-pulse" />
        运行中
      </span>
    ) : node.updatedAt ? (
      formatUpdatedAt(node.updatedAt)
    ) : (
      ""
    )

    return (
      <div key={node.key} className="min-w-0">
        <div
          className={cn(
            "conv-row group relative flex min-h-[24px] min-w-0 items-center rounded-none border border-transparent transition-[background-color,box-shadow]",
            active && "conv-current"
          )}
          data-ctx-agent-ref={node.agentRef}
          data-ctx-context-id={node.contextId}
          data-ctx-title={node.title}
        >
          <Button
            aria-current={active ? "page" : undefined}
            className="conv-row-main h-[22px] min-h-[22px] min-w-0 flex-1 justify-start rounded-none px-1.5 py-0 text-left text-xs font-normal leading-4 hover:bg-transparent"
            onClick={() =>
              onViewSubagent({
                agentRef: node.agentRef,
                contextId: node.contextId,
                title: node.title,
              })
            }
            title={`${node.title}\n${agentInfo.name} · ${agentInfo.badge}`}
            type="button"
            variant="ghost"
          >
            {depth > 0 && (
              <span aria-hidden="true" className="flex-none" style={{ width: depth * 6 }} />
            )}
            <span
              aria-hidden="true"
              className="sb-level-bar"
              style={{ background: LEVEL_BAR_COLORS[(depth - 1) % LEVEL_BAR_COLORS.length] }}
            />
            <span className={cn("min-w-0 flex-1 truncate leading-4", active && "font-medium")}>
              {node.title}
            </span>
            {pending > 0 && (
              <span className="conv-row-pending" title={`${pending} 条待审批`}>
                {pending > 99 ? "99+" : pending}
              </span>
            )}
            <span className="conv-row-meta ml-auto shrink-0 text-right leading-4 text-muted-foreground tabular-nums">
              {metaContent}
            </span>
          </Button>
          <button
            aria-label={`在独立窗口打开子代理 ${node.title}`}
            className="conv-row-archive conv-row-window"
            onClick={() => void openSubagentWindow(node)}
            title="新窗口打开"
            type="button"
          >
            <ExternalLinkIcon className="size-3" strokeWidth={1.5} />
          </button>
        </div>
        {hasKids && (
          <div className="min-w-0">
            {node.children.map((child) => renderSubagentNode(child, depth + 1))}
          </div>
        )}
      </div>
    )
  }

  const renderTreeGroup = (items: SessionTreeNode[]) =>
    items.map(({ conversation, children }) => (
      <div key={conversation.id} className="min-w-0">
        {renderConversationRow(conversation, false)}
        {children.length > 0 && (
          <div className="min-w-0">
            {children.map((node) => renderSubagentNode(node, 1))}
          </div>
        )}
      </div>
    ))

  return (
    <div className="session-rail flex h-full flex-col overflow-hidden bg-sidebar text-sidebar-foreground">
      {/* 第一个直接子 div：顶部工具条容器；过滤框收起时不占任何额外高度。
          内层用 header/form 而非 div，避开部分皮肤对 div:first-child 的旧版式选择器。 */}
      <div className="shrink-0 border-b border-border/45">
        <header className="flex h-7 items-center justify-between gap-1.5 px-3">
          <span className="flex min-w-0 items-center text-xs font-medium leading-none text-foreground">
            会话
          </span>
          <span className="flex shrink-0 items-center gap-0.5">
            <Button
              aria-label="新建会话"
              className="h-7 gap-0.5 rounded-none px-1.5 text-xs font-normal leading-none text-muted-foreground hover:text-foreground"
              onClick={() => setNewDialogOpen(true)}
              size="sm"
              title="新建会话"
              type="button"
              variant="ghost"
            >
              <PlusIcon className="size-3" strokeWidth={1.6} />
              新建
            </Button>
            <Button
              aria-expanded={filterOpen}
              aria-label={filterOpen ? "关闭过滤" : "过滤会话"}
              className={cn(
                "size-6 rounded-none p-0 text-muted-foreground hover:text-foreground",
                filterOpen && "bg-muted text-foreground"
              )}
              onClick={() => (filterOpen ? closeFilter() : setFilterOpen(true))}
              size="icon-xs"
              title="过滤会话"
              type="button"
              variant="ghost"
            >
              <SearchIcon className="size-3" strokeWidth={1.6} />
            </Button>
          </span>
        </header>
        {filterOpen && (
          <form
            className="flex h-7 items-center gap-1 px-2.5 pb-1"
            onSubmit={(event) => event.preventDefault()}
            role="search"
          >
            <SearchIcon className="size-3 shrink-0 text-muted-foreground" strokeWidth={1.5} />
            <Input
              aria-label="过滤会话或子代理"
              autoFocus
              className="h-5 flex-1 rounded-none border-0 bg-transparent px-1 text-xs leading-4 shadow-none focus-visible:border-transparent focus-visible:ring-0"
              onChange={(event) => setQuery(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Escape") {
                  event.preventDefault()
                  closeFilter()
                }
              }}
              placeholder="过滤标题或子代理…"
              type="text"
              value={query}
            />
            <button
              aria-label="清空并关闭过滤"
              className="flex size-4 shrink-0 items-center justify-center rounded-[3px] text-muted-foreground hover:text-foreground"
              onClick={closeFilter}
              title="清空并关闭（Esc）"
              type="button"
            >
              <XIcon className="size-3" strokeWidth={1.6} />
            </button>
          </form>
        )}
      </div>

      <NewConversationDialog
        agents={agents}
        onAgentsChanged={async () => {
          await onRefreshAgents?.()
        }}
        onOpenChange={setNewDialogOpen}
        onSelectAgent={async (agentRef) => {
          await onNewConversation(agentRef)
        }}
        open={newDialogOpen}
      />

      {/* 主继承树滚动区：本地会话与它们的子代理子树 */}
      <div className="min-h-0 flex-1 overflow-y-auto px-1 py-1">
        {noFilterMatch ? (
          <p className="px-1.5 py-1 text-xs leading-4 text-muted-foreground">无匹配会话</p>
        ) : tree.length === 0 ? (
          <p className="px-1.5 py-1 text-xs leading-4 text-muted-foreground">
            还没有会话，点击上方「新建」开始
          </p>
        ) : (
          <div className="flex flex-col">{renderTreeGroup(visibleTree)}</div>
        )}
      </div>

      {/* 归档会话：可折叠；过滤时只展示有命中的分区并临时展开 */}
      {(!isFiltering || visibleArchivedTree.length > 0) && (
        <div className="max-h-[32vh] shrink-0 overflow-y-auto border-t border-border/50 px-1">
          <SidebarSection
            bare
            count={visibleArchivedTree.length}
                        open={isFiltering ? true : archivedOpen}
            onToggle={() => {
              if (!isFiltering) setArchivedOpen((v) => !v)
            }}
            title="归档会话"
          >
            {visibleArchivedTree.length === 0 ? (
              <p className="px-1.5 text-xs leading-6 text-muted-foreground">暂无归档会话</p>
            ) : (
              visibleArchivedTree.map(({ conversation }) =>
                renderConversationRow(conversation, true)
              )
            )}
          </SidebarSection>
        </div>
      )}

      {/* 远程会话：固定最底部、可折叠 */}
      {(!isFiltering || visibleRemoteTree.length > 0) && (
        <div className="max-h-[32vh] shrink-0 overflow-y-auto border-t border-border/50 px-1">
          <SidebarSection
            bare
            count={visibleRemoteTree.length}
                        open={isFiltering ? true : remoteOpen}
            onToggle={() => {
              if (!isFiltering) setRemoteOpen((v) => !v)
            }}
            title="远程会话"
          >
            {visibleRemoteTree.length === 0 ? (
              <p className="px-1.5 text-xs leading-6 text-muted-foreground">暂无远程会话</p>
            ) : (
              <div className="flex flex-col">{renderTreeGroup(visibleRemoteTree)}</div>
            )}
          </SidebarSection>
        </div>
      )}
    </div>
  )

  function renderConversationRow(
    conversation: ConversationSummary,
    archived: boolean
  ) {
    const active = !viewingSubagent && conversation.id === currentConversationId
    const pending = conversation.pending_approvals ?? 0
    const running = Boolean(conversation.running) || streamingIds.has(conversation.id)
    const agentInfo = describeAgent(agents, conversation.agent_ref)
    const canOpenWindow = Boolean(conversation.context_id)
    const isRemote = conversation.origin === "peer"
    const isDefaultAgent =
      conversation.agent_ref === "local:iris" || conversation.agent_ref === "iris"
    // 默认本机 Iris 不显示来源标签；非默认卡片/对端会话给一个轻量小标签，完整来源进 title。
    const badgeText = isRemote
      ? conversation.peer_name || "远程"
      : !isDefaultAgent
        ? agentInfo.name
        : null
    const sourceLabel = isRemote
      ? conversation.peer_name || "远程会话"
      : `${agentInfo.name} · ${agentInfo.badge}`
    const titleText = conversation.title || "未命名会话"
    const hoverDetail = [
      titleText,
      sourceLabel,
      running ? "运行中" : "",
      pending > 0 ? `${pending} 条待审批` : "",
    ]
      .filter(Boolean)
      .join("\n")
    const metaContent = running ? (
      <span className="conv-run-text">
        <span className="conv-run-dot animate-pulse" />
        运行中
      </span>
    ) : (
      formatUpdatedAt(conversation.updated_at)
    )

    return (
      <div
        className={cn(
          "conv-row group relative flex min-h-[24px] min-w-0 items-center rounded-none border border-transparent transition-[background-color,box-shadow]",
          active && "conv-current"
        )}
        data-ctx-agent-ref={conversation.agent_ref}
        data-ctx-archived={archived ? "1" : "0"}
        data-ctx-context-id={conversation.context_id ?? ""}
        data-ctx-conversation-id={conversation.id}
        data-ctx-title={titleText}
        key={conversation.id}
      >
        <Button
          aria-current={active ? "page" : undefined}
          className={cn(
            "conv-row-main h-[22px] min-h-[22px] min-w-0 flex-1 justify-start rounded-none px-1.5 py-0 text-left text-xs font-normal leading-4 hover:bg-transparent",
            // 归档行的「取消归档」按钮常显在右侧：用主按钮右边距让位，不额外放 spacer，也不显示时间。
            archived && "mr-[62px]"
          )}
          onClick={() => {
            void onSelectConversation(conversation.id)
          }}
          title={hoverDetail}
          type="button"
          variant="ghost"
        >
          {badgeText && (
            <span className="max-w-20 min-w-0 shrink truncate rounded-[3px] bg-muted/70 px-1 text-[10px] leading-4 text-muted-foreground">
              {badgeText}
            </span>
          )}
          <span className={cn("min-w-0 flex-1 truncate leading-4", active && "font-medium")}>
            {titleText}
          </span>
          {pending > 0 && !archived && (
            <span className="conv-row-pending" title={`${pending} 条待审批`}>
              {pending > 99 ? "99+" : pending}
            </span>
          )}
          {!archived && (
            <span className="conv-row-meta ml-auto shrink-0 text-right leading-4 text-muted-foreground tabular-nums">
              {metaContent}
            </span>
          )}
        </Button>
        {canOpenWindow && !archived && (
          <button
            aria-label={`在独立窗口打开会话 ${titleText}`}
            className="conv-row-archive conv-row-window"
            onClick={() => {
              Promise.resolve(onOpenConversationWindow(conversation)).catch((err: unknown) => {
                onNotify?.(err instanceof Error ? err.message : "无法打开新窗口")
              })
            }}
            title="新窗口打开"
            type="button"
          >
            <ExternalLinkIcon className="size-3" strokeWidth={1.5} />
          </button>
        )}
        {archived ? (
          <button
            aria-label={`取消归档会话 ${titleText}`}
            className="conv-row-archive conv-row-unarchive"
            onClick={() => void onSetArchived(conversation.id, false)}
            title="取消归档"
            type="button"
          >
            取消归档
          </button>
        ) : (
          <button
            aria-label={`归档会话 ${titleText}`}
            className="conv-row-archive"
            onClick={() => void onSetArchived(conversation.id, true)}
            title="归档"
            type="button"
          >
            <ArchiveIcon className="size-3" strokeWidth={1.5} />
          </button>
        )}
      </div>
    )
  }
}

function SidebarSection({
  title,
  count,
  open,
  onToggle,
  children,
}: {
  title: string
  count?: number
  open: boolean
  onToggle: () => void
  bare?: boolean
  icon?: ReactNode
  children: ReactNode
}) {
  // 底部折叠区标题行与会话行同一套尺寸：24px 高、12px 字号、0 圆角、6px 左右内边距、0 行距。
  return (
    <div className="min-w-0">
      <button
        aria-expanded={open}
        className="flex h-6 w-full min-w-0 items-center rounded-none px-1.5 text-xs leading-4 text-muted-foreground transition-colors hover:bg-muted/60 hover:text-foreground"
        onClick={onToggle}
        type="button"
      >
        <span className="min-w-0 flex-1 truncate text-left leading-4">{title}</span>
        {typeof count === "number" && (
          <span className="shrink-0 rounded-[3px] bg-muted/70 px-1.5 text-xs leading-4 tabular-nums text-muted-foreground">
            {count}
          </span>
        )}
      </button>
      {open && <div className="flex flex-col">{children}</div>}
    </div>
  )
}

// 子代理层级小竖条配色：按深度循环，柔和区分层级。
const LEVEL_BAR_COLORS = ["#5b8def", "#8b7ec8", "#4f9478", "#c28b45"]

// 紧凑时间格式：刚刚 / 5m / 今天 HH:mm / 昨天 / 更早 M/D，适配 48px 时间槽。
function formatUpdatedAt(ts?: number): string {
  if (!ts) return ""
  const now = new Date()
  const d = new Date(ts * 1000)
  const diffSec = Math.max(0, Math.floor(now.getTime() / 1000 - ts))
  if (diffSec < 60) return "刚刚"
  if (diffSec < 3600) return `${Math.floor(diffSec / 60)}m`
  if (d.toDateString() === now.toDateString()) {
    return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`
  }
  const yesterday = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1)
  if (d.toDateString() === yesterday.toDateString()) return "昨天"
  return `${d.getMonth() + 1}/${d.getDate()}`
}
