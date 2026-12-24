// 左侧常驻侧边栏（正常文档流 flex 子项，绝不浮层遮挡右侧会话）：
// 1) Radio「本机 / 远程」：本机 = 我自己发起的会话；远程 = 别的电脑在我这台机器上跑的会话（origin="peer"）。
// 2) 本机模式下：本机智能体列表 + 「新建」按钮（外部智能体通过对话里的 delegate 调用，不单独建会话）。
// 3) 纯按 updated_at 倒序会话列表。
// 行为严格分离：只选待新建目标、新建按钮只负责创建、会话行只负责打开。

import { useEffect, useMemo, useRef, useState } from "react"
import { BotIcon, ChatIcon, CheckIcon, LaptopIcon, NetworkIcon, PlusIcon, Trash2Icon } from "@/components/icons"
import { Button } from "@/components/ui/button"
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
  onDeleteConversation: (id: string) => void | Promise<void>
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

function agentSubLabel(agent: AgentInfo): string {
  if (agent.kind === "peer") return agent.peer_name || "远程"
  if (agent.model && agent.model !== "default") return agent.model
  return agent.ref === "local:iris" || agent.card_id === "iris" ? "默认卡" : "自建卡"
}

export function AgentSidebar({
  agents,
  conversations,
  streamingIds,
  currentAgentRef,
  currentConversationId,
  onNewConversation,
  onSelectConversation,
  onDeleteConversation,
}: AgentSidebarProps) {
  const [mode, setMode] = useState<"local" | "remote">(() => modeOfConversation(
    conversations.find((c) => c.id === currentConversationId)
  ))
  const [draftAgentRef, setDraftAgentRef] = useState<string>(currentAgentRef)
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null)

  // 当前打开的会话变化时，radio 跟随它的来源（本机 / 远程）；轮询刷新或手动切 radio 不硬弹回。
  const lastSyncedRef = useRef({ id: "\0init", agentRef: "" })
  useEffect(() => {
    const ref = currentAgentRef || conversations.find((c) => c.id === currentConversationId)?.agent_ref || "local:iris"
    if (lastSyncedRef.current.id !== (currentConversationId ?? "") || lastSyncedRef.current.agentRef !== ref) {
      lastSyncedRef.current = { id: currentConversationId ?? "", agentRef: ref }
      setMode(modeOfConversation(conversations.find((c) => c.id === currentConversationId)))
      setDraftAgentRef(ref)
    }
  }, [currentConversationId, currentAgentRef, conversations])

  // 只有本机卡可以作为「新建会话」的对话目标；外部智能体通过对话里的 delegate 调用。
  const groupAgents = useMemo(
    () => (mode === "local" ? agents.filter((a) => a.kind !== "peer") : []),
    [agents, mode]
  )
  const selectValue = groupAgents.some((a) => a.ref === draftAgentRef)
    ? draftAgentRef
    : (groupAgents[0]?.ref ?? "")

  const visibleConversations = useMemo(
    () =>
      conversations
        .filter((c) => modeOfConversation(c) === mode)
        .sort((a, b) => (b.updated_at ?? 0) - (a.updated_at ?? 0)),
    [conversations, mode]
  )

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
                setConfirmDeleteId(null)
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
          groupAgents.length > 0 ? (
            <div
              aria-label="新会话智能体"
              className="agent-list mt-3 flex max-h-[min(26dvh,168px)] flex-col gap-1 overflow-y-auto"
              role="group"
            >
              <p className="agent-list-label mb-1 px-2 text-caption leading-4 text-muted-foreground">选择智能体</p>
              {groupAgents.map((agent) => {
                const selected = agent.ref === selectValue
                const sub = agentSubLabel(agent)
                return (
                  <Button
                    aria-pressed={selected}
                    className={cn(
                      "agent-option-btn h-[30px] w-full min-w-0 justify-start gap-2 rounded-[5px] px-2 py-0 text-left text-xs font-normal leading-4",
                      selected ? "text-foreground" : "text-muted-foreground"
                    )}
                    key={agent.ref}
                    onClick={() => setDraftAgentRef(agent.ref)}
                    title={`${agent.name} · ${sub}`}
                    type="button"
                    variant="ghost"
                  >
                    <BotIcon className="agent-option-icon size-3.5 shrink-0" strokeWidth={1.6} />
                    <span className="agent-option-name min-w-0 flex-1 truncate text-xs font-medium leading-4">{agent.name || agent.ref}</span>
                    <span className="agent-option-sub ml-auto max-w-[44%] shrink-0 truncate text-caption leading-4 text-muted-foreground">{sub}</span>
                    {selected && <CheckIcon className="agent-option-check size-3 shrink-0" strokeWidth={1.8} />}
                  </Button>
                )
              })}
            </div>
          ) : (
            <div className="mt-2 flex h-[30px] items-center rounded-[5px] border border-dashed border-border/60 px-2 text-caption text-muted-foreground">
              暂无本机智能体
            </div>
          )
        ) : (
          <div className="mt-3 px-2 text-caption text-muted-foreground">
            由其他设备发起，在本机运行。
          </div>
        )}

        {mode === "local" && (
          <Button
            className="new-session-btn mt-2 h-[30px] w-full justify-start gap-2 rounded-[5px] px-2 py-0 text-xs font-medium leading-4"
            disabled={!selectValue}
            onClick={() => {
              if (selectValue) void onNewConversation(selectValue)
            }}
            title={selectValue ? `使用 ${describeAgent(agents, selectValue).name} 新建会话` : "暂无可新建的智能体"}
            type="button"
            variant="outline"
          >
            <PlusIcon className="new-session-icon size-3.5 shrink-0" strokeWidth={1.8} />
            <span className="leading-4">新建会话</span>
          </Button>
        )}
      </div>

      <div className="rail-conversations mt-1 flex min-h-0 flex-1 flex-col">
        <div className="flex h-7 shrink-0 items-center justify-between px-2.5 text-caption leading-4 text-muted-foreground">
          <span className="px-2">{mode === "remote" ? "远程会话" : "我的会话"}</span>
          <span className="px-2 font-mono tabular-nums">{visibleConversations.length}</span>
        </div>
        <div className="min-h-0 flex-1 overflow-y-auto px-2.5 pb-2.5">
          {visibleConversations.length === 0 && (
            <p className="px-2 py-4 text-center text-caption text-muted-foreground">
              {mode === "remote" ? "暂无远程会话" : "暂无会话，点上方「新建」开始"}
            </p>
          )}
          <div className="flex flex-col gap-0.5">
            {visibleConversations.map((conversation) => {
              const active = conversation.id === currentConversationId
              const pending = conversation.pending_approvals ?? 0
              const running = Boolean(conversation.running) || streamingIds.has(conversation.id)
              const confirming = confirmDeleteId === conversation.id
              return (
                <div
                  className={cn(
                    "conv-row group relative flex min-h-[30px] min-w-0 items-center rounded-[5px] border border-transparent transition-[background-color,box-shadow]",
                    active && "conv-current"
                  )}
                  key={conversation.id}
                >
                  {confirming ? (
                    <div className="flex min-h-[30px] w-full items-center justify-between gap-1 px-2">
                      <span className="truncate text-caption text-destructive">确认删除？</span>
                      <div className="flex shrink-0 items-center gap-0.5">
                        <Button
                          className="text-destructive"
                          onClick={() => {
                            setConfirmDeleteId(null)
                            void onDeleteConversation(conversation.id)
                          }}
                          size="xs"
                          type="button"
                          variant="ghost"
                        >
                          删除
                        </Button>
                        <Button
                          autoFocus
                          className="text-muted-foreground"
                          onClick={() => setConfirmDeleteId(null)}
                          size="xs"
                          type="button"
                          variant="ghost"
                        >
                          取消
                        </Button>
                      </div>
                    </div>
                  ) : (
                    <>
                      <Button
                        aria-current={active ? "page" : undefined}
                        aria-label={[
                          conversation.title || "未命名会话",
                          conversation.peer_name,
                          pending ? `${pending} 条待审批` : running ? "运行中" : null,
                        ].filter(Boolean).join("，")}
                        className="conv-row-main h-auto min-h-[30px] min-w-0 flex-1 justify-start gap-2 rounded-[5px] px-2 py-1 text-left text-xs font-normal hover:bg-transparent"
                        onClick={() => {
                          setConfirmDeleteId(null)
                          void onSelectConversation(conversation.id)
                        }}
                        title={
                          conversation.origin === "peer"
                            ? `来自「${conversation.peer_name || "对端"}」的会话：${conversation.title}`
                            : conversation.title || "未命名会话"
                        }
                        type="button"
                        variant="ghost"
                      >
                        <span className="conv-row-icon flex size-3.5 shrink-0 items-center justify-center">
                          {pending || running ? (
                            <span className={cn("size-2 rounded-full", pending ? "bg-[#c28b45]" : "bg-[#4f9478]")}
                              title={pending ? `${pending} 条待审批` : "运行中"} />
                          ) : <ChatIcon className="size-3.5 text-muted-foreground" />}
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
                        aria-label={`删除会话 ${conversation.title || "未命名会话"}`}
                        className="conv-row-trash absolute top-1/2 right-[5px] size-5 p-0 text-muted-foreground opacity-0 hover:text-destructive"
                        onClick={() => setConfirmDeleteId(conversation.id)}
                        title="删除会话记录"
                        type="button"
                        variant="ghost"
                      >
                        <Trash2Icon className="size-3.5" strokeWidth={1.5} />
                      </Button>
                    </>
                  )}
                </div>
              )
            })}
          </div>
        </div>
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
