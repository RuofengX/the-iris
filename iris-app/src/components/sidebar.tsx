// 左侧常驻侧边栏（正常文档流 flex 子项，绝不浮层遮挡右侧会话）：
// 1) Radio「本机 / 远程」：本机 = 我自己发起的会话；远程 = 别的电脑在我这台机器上跑的会话（origin="peer"）。
// 2) 本机模式下：明面只放「新建会话」按钮，点击弹出便当盒大卡片网格选择要启动的智能体（不在明面做两段式选择）。
// 3) 会话按 updated_at 倒序，头像标明所用智能体；悬停按钮只做「归档」（立即归档，无二次确认，永不删除），
//    底部「归档会话」入口可查看已归档会话并一键取消归档。

import { useEffect, useMemo, useRef, useState } from "react"
import {
  ArchiveIcon,
  ChevronLeftIcon,
  LaptopIcon,
  NetworkIcon,
  PlusIcon,
  UnarchiveIcon,
} from "@/components/icons"
import { AgentAvatar } from "@/components/agent-avatar"
import { NewConversationDialog } from "@/components/new-conversation-dialog"
import { Button } from "@/components/ui/button"
import {
  countArchivedConversations,
  filterSidebarConversations,
} from "@/lib/conversation-archive"
import { cn } from "@/lib/utils"
import type { AgentInfo, ConversationSummary } from "@/lib/types"

export type AgentSidebarProps = {
  agents: AgentInfo[]
  conversations: ConversationSummary[]
  streamingIds: ReadonlySet<string>
  currentAgentRef: string
  currentConversationId: string | null
  onNewConversation: (agentRef: string) => void | Promise<void>
  onSelectConversation: (id: string) => void | Promise<void>
  onSetArchived: (id: string, archived: boolean) => void | Promise<void>
  onRefreshAgents?: () => void | Promise<void>
}

/** 把 agent_ref 解析成可读名称与来源徽标。 */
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

function modeOfConversation(conversation: ConversationSummary | undefined): "local" | "remote" {
  return conversation?.origin === "peer" ? "remote" : "local"
}

export function AgentSidebar({
  agents,
  conversations,
  streamingIds,
  currentAgentRef,
  currentConversationId,
  onNewConversation,
  onSelectConversation,
  onSetArchived,
  onRefreshAgents,
}: AgentSidebarProps) {
  const [mode, setMode] = useState<"local" | "remote">(() => modeOfConversation(
    conversations.find((c) => c.id === currentConversationId)
  ))
  const [archivedView, setArchivedView] = useState(false)
  const [newDialogOpen, setNewDialogOpen] = useState(false)

  // 当前打开的会话变化时，radio 跟随它的来源（本机 / 远程）；轮询刷新或手动切 radio 不硬弹回。
  const lastSyncedRef = useRef({ id: "\0init", agentRef: "" })
  useEffect(() => {
    const ref = currentAgentRef || conversations.find((c) => c.id === currentConversationId)?.agent_ref || "local:iris"
    if (lastSyncedRef.current.id !== (currentConversationId ?? "") || lastSyncedRef.current.agentRef !== ref) {
      lastSyncedRef.current = { id: currentConversationId ?? "", agentRef: ref }
      setMode(modeOfConversation(conversations.find((c) => c.id === currentConversationId)))
    }
  }, [currentConversationId, currentAgentRef, conversations])

  const visibleConversations = useMemo(
    () => filterSidebarConversations(conversations, { mode, archivedView }),
    [conversations, mode, archivedView]
  )
  const archivedCount = countArchivedConversations(conversations, mode)

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="rail-top shrink-0 p-2.5">
        <div
          aria-label="会话来源"
          onKeyDown={(event) => {
            if (!["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Home", "End"].includes(event.key)) return
            event.preventDefault()
            const radios = event.currentTarget.querySelectorAll<HTMLButtonElement>('[role="radio"]')
            const index = event.key === "Home" ? 0 : event.key === "End" ? 1 : Number(mode === "local")
            radios[index].click()
            radios[index].focus()
          }}
          className="iris-segments w-full"
          role="radiogroup"
        >
          {([["local", "本机"], ["remote", "远程"]] as const).map(([value, label]) => (
            <Button
              aria-checked={mode === value}
              className={cn(
                "h-6 flex-1 rounded-[4px] border-transparent px-2 py-0 text-xs font-normal leading-4",
                mode === value
                  ? "font-medium"
                  : "text-muted-foreground hover:text-foreground"
              )}
              key={value}
              onClick={() => {
                setMode(value)
                setArchivedView(false)
              }}
              role="radio"
              tabIndex={mode === value ? 0 : -1}
              size="xs"
              type="button"
              variant="ghost"
            >
              {value === "local" ? <LaptopIcon className="size-3 shrink-0" /> : <NetworkIcon className="size-3 shrink-0" />}
              {label}
            </Button>
          ))}
        </div>

        {mode === "local" ? (
          <Button
            className="new-session-btn mt-3 h-8 w-full justify-start gap-2 rounded-[5px] px-2 py-0 text-xs font-medium leading-4"
            onClick={() => {
              setArchivedView(false)
              setNewDialogOpen(true)
            }}
            title="选择智能体并新建会话"
            type="button"
            variant="outline"
          >
            <PlusIcon className="new-session-icon size-3.5 shrink-0" strokeWidth={1.8} />
            <span className="leading-4">新建会话</span>
          </Button>
        ) : (
          <div className="mt-3 px-2 text-caption text-muted-foreground">
            由其他设备发起，在本机运行。
          </div>
        )}
      </div>

      <NewConversationDialog
        agents={agents}
        onAgentsChanged={async () => {
          await onRefreshAgents?.()
        }}
        onOpenChange={setNewDialogOpen}
        onSelectAgent={async (agentRef) => {
          setArchivedView(false)
          await onNewConversation(agentRef)
        }}
        open={newDialogOpen}
      />

      <div className="rail-conversations mt-1 flex min-h-0 flex-1 flex-col">
        <div className="flex h-7 shrink-0 items-center justify-between px-2.5 text-caption leading-4 text-muted-foreground">
          <span className="px-2">
            {archivedView ? "归档会话" : mode === "remote" ? "远程会话" : "我的会话"}
          </span>
          <span className="px-2 font-mono tabular-nums">{visibleConversations.length}</span>
        </div>
        <div className="min-h-0 flex-1 overflow-y-auto px-2.5 pb-2.5">
          {visibleConversations.length === 0 && (
            <p className="px-2 py-4 text-center text-caption text-muted-foreground">
              {archivedView
                ? "暂无归档会话"
                : mode === "remote"
                  ? "暂无远程会话"
                  : "暂无会话，点上方「新建会话」开始"}
            </p>
          )}
          <div className="flex flex-col gap-0.5">
            {visibleConversations.map((conversation) => {
              const active = conversation.id === currentConversationId
              const pending = conversation.pending_approvals ?? 0
              const running = Boolean(conversation.running) || streamingIds.has(conversation.id)
              const agentInfo = describeAgent(agents, conversation.agent_ref)
              const agentTitle = `智能体：${agentInfo.name}`
              const actionLabel = archivedView ? "取消归档" : "归档"
              return (
                <div
                  className={cn(
                    "conv-row group relative flex min-h-[30px] min-w-0 items-center rounded-[5px] border border-transparent transition-[background-color,box-shadow]",
                    active && "conv-current"
                  )}
                  key={conversation.id}
                >
                  <Button
                    aria-current={active ? "page" : undefined}
                    aria-label={[
                      conversation.title || "未命名会话",
                      archivedView ? "已归档" : null,
                      conversation.peer_name,
                      pending ? `${pending} 条待审批` : running ? "运行中" : null,
                    ].filter(Boolean).join("，")}
                    className="conv-row-main h-auto min-h-[30px] min-w-0 flex-1 justify-start gap-2 rounded-[5px] px-2 py-1 text-left text-xs font-normal hover:bg-transparent"
                    onClick={() => {
                      void onSelectConversation(conversation.id)
                    }}
                    title={
                      conversation.origin === "peer"
                        ? `${agentTitle}\n来自「${conversation.peer_name || "对端"}」的会话：${conversation.title}`
                        : `${agentTitle}\n${conversation.title || "未命名会话"}`
                    }
                    type="button"
                    variant="ghost"
                  >
                    <span className="conv-row-icon relative flex size-6 shrink-0 items-center justify-center">
                      <AgentAvatar icon={agentInfo.agent?.icon} size="sm" />
                      {(pending || running) && (
                        <span
                          className={cn(
                            "absolute -bottom-0.5 -right-0.5 size-2 rounded-full ring-2 ring-sidebar",
                            pending ? "bg-[#c28b45]" : "bg-[#4f9478]"
                          )}
                          title={pending ? `${pending} 条待审批` : "运行中"}
                        />
                      )}
                    </span>
                    <span className="min-w-0 flex-1">
                      <span className={cn("block truncate leading-4", active && "font-medium")}>{conversation.title || "未命名会话"}</span>
                      {conversation.origin === "peer" && (
                        <span className="block truncate text-caption leading-4 text-muted-foreground">{conversation.peer_name || "其他设备"}</span>
                      )}
                    </span>
                    <span className="conv-row-meta ml-auto shrink-0 text-right text-caption text-muted-foreground tabular-nums">{formatUpdatedAt(conversation.updated_at)}</span>
                  </Button>
                  <Button
                    aria-label={`${actionLabel}会话 ${conversation.title || "未命名会话"}`}
                    className="conv-row-archive absolute top-1/2 right-[5px] size-5 p-0 text-muted-foreground opacity-0 hover:text-foreground"
                    onClick={() => void onSetArchived(conversation.id, !archivedView)}
                    title={actionLabel}
                    type="button"
                    variant="ghost"
                  >
                    {archivedView ? (
                      <UnarchiveIcon className="size-3.5" strokeWidth={1.5} />
                    ) : (
                      <ArchiveIcon className="size-3.5" strokeWidth={1.5} />
                    )}
                  </Button>
                </div>
              )
            })}
          </div>
        </div>
      </div>

      <div className="shrink-0 border-t border-border/50 p-2">
        {archivedView ? (
          <Button
            className="h-8 w-full justify-start gap-1.5 rounded-[5px] px-2 text-xs font-normal text-muted-foreground hover:text-foreground"
            onClick={() => setArchivedView(false)}
            type="button"
            variant="ghost"
          >
            <ChevronLeftIcon className="size-3.5 shrink-0" />
            <span>返回会话列表</span>
          </Button>
        ) : (
          <Button
            className="h-8 w-full justify-start gap-2 rounded-[5px] px-2 text-xs font-normal text-muted-foreground hover:text-foreground"
            onClick={() => setArchivedView(true)}
            title="查看已归档的会话（归档不会删除会话）"
            type="button"
            variant="ghost"
          >
            <ArchiveIcon className="size-3.5 shrink-0" />
            <span className="flex-1 text-left">归档会话</span>
            <span className="font-mono text-caption tabular-nums">{archivedCount}</span>
          </Button>
        )}
      </div>
    </div>
  )
}

function formatUpdatedAt(ts?: number): string {
  if (!ts) return ""
  const diffSec = Math.max(0, Math.floor(Date.now() / 1000) - ts)
  if (diffSec < 60) return "刚刚"
  if (diffSec < 3600) return `${Math.floor(diffSec / 60)}分钟`
  if (diffSec < 86400) return `${Math.floor(diffSec / 3600)}小时`
  const d = new Date(ts * 1000)
  return `${d.getMonth() + 1}/${d.getDate()}`
}
