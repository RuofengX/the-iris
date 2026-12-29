// 会话流：模型直接输出的正文永久展开；思考与工具组成「过程分段」，
// 仅在当前正在运行的过程分段临时展开流式呈现，分段结束（正文开始或回合完成）立刻折叠。

import {
  ArrowRightIcon,
  CheckIcon,
  ChevronDownIcon,
  CopyIcon,
  ExternalLinkIcon,
  ShieldAlertIcon,
} from "@/components/icons"
import {
  Conversation as ConversationRoot,
  ConversationContent,
  ConversationScrollButton,
} from "@/components/ai-elements/conversation"
import {
  Message,
  MessageAction,
  MessageActions,
  MessageContent,
  MessageResponse,
} from "@/components/ai-elements/message"
import {
  Confirmation,
  ConfirmationAction,
  ConfirmationActions,
  ConfirmationRequest,
  ConfirmationTitle,
} from "@/components/ai-elements/confirmation"
import { ReasoningContent } from "@/components/ai-elements/reasoning"
import { Shimmer } from "@/components/ai-elements/shimmer"
import {
  Tool,
  ToolHeader,
  ToolInput,
  ToolOutput,
} from "@/components/ai-elements/tool"
import type { CompactBlockInfo, Decision, MessagePart, ToolPart, UiMessage } from "@/lib/types"
import { getContextBlock, getContextSnapshot } from "@/lib/api"
import { TaskBlockDetailDialog } from "@/components/task-block-detail-dialog"
import { Button } from "@/components/ui/button"
import { Collapsible, CollapsibleTrigger } from "@/components/ui/collapsible"
import { SmoothDisclosure } from "@/components/ui/smooth-disclosure"
import { GenerativeOrFallback } from "@/components/generative-ui"
import { InlineA2uiCard, InlineA2uiCollapsed } from "@/components/a2ui/inline-a2ui-card"
import { splitInlineA2ui } from "@/lib/a2ui/inline-segments"
import type { StreamViewOptions } from "@/lib/a2ui/context"
import { useUiMode } from "@/lib/a2ui/ui-mode-store"
import type { UiMode } from "@/lib/a2ui/types"
import { resolveGenerativeToolName } from "@/lib/generative-ui"
import {
  arrangeTurnBlocks,
  hasPendingApprovalIn,
  isReasoningTempOpen,
  segmentRenderBlocks,
  isSegmentLive,
  rejoinSplitFencedCode,
  summarizeProcessSegment,
  type ProcessItem,
} from "@/lib/process-segments"
import { formatToolCommand, isToolRunning } from "@/lib/tool-terminal"
import { resolveDelegateTarget } from "@/lib/delegate"
import { describeWindowOpenError, shortContextId } from "@/lib/window-url"
import { cn } from "@/lib/utils"
import { LayoutGroup, motion, useReducedMotion, type Transition } from "motion/react"
import { useState, type ReactNode, useEffect } from "react"

// 布局过渡统一用纯 tween 缓出（非 spring），与 SmoothDisclosure 的 0.2s 曲线保持一致，平滑滑到位、无回弹。
const GRID_LAYOUT_TRANSITION: Transition = {
  type: "tween",
  duration: 0.2,
  ease: [0.2, 0, 0, 1],
}

/** 委派卡上的「新窗口打开 / 在此查看」入口回调（主会话与统一底层会话视图共用）。 */
export type DelegateActions = {
  /** 点击「新窗口打开」：可能内部轮询等待子会话建立，失败时 throw 让卡片行内提示。 */
  onOpenWindow?: (tool: ToolPart) => void | Promise<void>
  /** 点击「在此查看」：在主窗口临时嵌入查看该子会话。 */
  onView?: (ref: { agentRef: string; contextId: string }) => void
}

/** 把 render_ui 生成式卡片拆成独立可见块，其余文本与过程工具照常走分段折叠规则。 */
function buildAssistantBlocks(
  parts: MessagePart[],
  streaming: boolean,
  onApproval: (tool: ToolPart, decision: Decision) => Promise<void>,
  delegateActions?: DelegateActions,
  uiMode: UiMode = "preset_compact",
  onSendMessage?: (text: string) => void | Promise<void>
): ReactNode[] {
  const isGenPart = (part: MessagePart) =>
    part.type === "tool" &&
    resolveGenerativeToolName({ type: part.type, name: part.name }) === "render_ui"

  // 先修复被工具调用截断的未闭合代码围栏，避免拆段后闭合围栏错位成新开围栏吞掉正文。
  const balancedParts = rejoinSplitFencedCode(parts)
  const groups: Array<{ items: MessagePart[]; isTail: boolean }> = []
  let current: MessagePart[] = []
  for (let i = 0; i < balancedParts.length; i += 1) {
    const part = balancedParts[i]
    if (isGenPart(part)) {
      if (current.length) {
        groups.push({ items: current, isTail: false })
        current = []
      }
      groups.push({ items: [part], isTail: i === balancedParts.length - 1 })
    } else {
      current.push(part)
    }
  }
  if (current.length) groups.push({ items: current, isTail: true })

  const blocks: ReactNode[] = []
  let seq = 0
  for (const group of groups) {
    if (group.items.length === 1 && isGenPart(group.items[0])) {
      const part = group.items[0] as ToolPart
      blocks.push(
        <GenerativeOrFallback
          key={`gen-${part.id}-${seq++}`}
          part={part}
          fallback={<ToolPartView part={part} onApproval={onApproval} delegateActions={delegateActions} />}
        />
      )
      continue
    }
    const arranged = arrangeTurnBlocks(group.items)
    arranged.forEach((block, blockIdx) => {
      if (block.kind === "text") {
        const blockFinalize = !(streaming && group.isTail && blockIdx === arranged.length - 1)
        const segments = splitInlineA2ui(block.text, uiMode, blockFinalize)
        const baseKey = `text-${seq++}`
        // 无内联标记时保持原有单个 MessageResponse DOM，避免多余包裹影响排版。
        if (segments.length === 1 && segments[0].kind === "text") {
          blocks.push(
            <MessageResponse key={baseKey} className="mb-0 text-reading">
              {block.text}
            </MessageResponse>
          )
          return
        }
        segments.forEach((segment, segIdx) => {
          if (segment.kind === "text") {
            blocks.push(
              <MessageResponse key={`${baseKey}-${segIdx}`} className="mb-0 text-reading">
                {segment.text}
              </MessageResponse>
            )
          } else if (segment.kind === "a2ui") {
            blocks.push(
              <InlineA2uiCard
                key={`${baseKey}-a2ui-${segIdx}`}
                dsl={segment.dsl}
                streaming={Boolean(segment.streaming)}
                onSendMessage={onSendMessage}
              />
            )
          } else {
            blocks.push(
              <InlineA2uiCollapsed key={`${baseKey}-collapsed-${segIdx}`} count={segment.count} />
            )
          }
        })
      } else {
        blocks.push(
          <ProcessSegmentView
            key={`proc-${seq++}`}
            items={block.items}
            live={group.isTail && streaming && blockIdx === arranged.length - 1}
            onApproval={onApproval}
            delegateActions={delegateActions}
          />
        )
      }
    })
  }
  return blocks
}

export type ChatConversationProps = {
  messages: UiMessage[]
  onApproval: (tool: ToolPart, decision: Decision) => Promise<void>
  /** 委派卡操作入口；不传则委派卡不显示操作行。 */
  delegateActions?: DelegateActions
  /** 当前会话底层上下文：传入后折叠任务段直接在会话流顶部以卡片形式呈现，不再挤在侧栏。 */
  compactContext?: { agent_ref: string; context_id: string } | null
  /** 内联 <a2ui> 卡片在未挂载窗口上下文时的可选消息发送兜底。 */
  onSendMessage?: (text: string) => void | Promise<void>
  /** A2UI `MessageStreamView` 传入的对话流展示配置（不传时保持原默认气泡流）。 */
  streamView?: StreamViewOptions
}

function isPendingApprovalTool(part: MessagePart): boolean {
  return (
    part.type === "tool" &&
    (part.state === "approval-requested" || (part.approval !== undefined && !part.approval.decision))
  )
}

function applyStreamViewFilter(messages: UiMessage[], view: StreamViewOptions | undefined): UiMessage[] {
  if (!view) return messages
  const { showTools = true, showReasoning = true } = view
  if (showTools && showReasoning) return messages
  return messages.map((m) => ({
    ...m,
    parts: m.parts.filter((part) => {
      if (part.type === "reasoning") return showReasoning
      if (part.type === "tool") {
        // 安全底线：待用户审批的工具卡绝不因 showTools=false 被隐藏。
        if (isPendingApprovalTool(part)) return true
        return showTools || resolveGenerativeToolName({ type: part.type, name: part.name }) === "render_ui"
      }
      return true
    }),
  }))
}

function MessageStreamItem({
  message,
  index,
  layout,
  compactTools,
  showTimestampIndex,
  onApproval,
  delegateActions,
  onSendMessage,
}: {
  message: UiMessage
  index: number
  layout: "bubble" | "compact" | "card" | "log"
  compactTools?: boolean
  showTimestampIndex: boolean
  onApproval: (tool: ToolPart, decision: Decision) => Promise<void>
  delegateActions?: DelegateActions
  onSendMessage?: (text: string) => void | Promise<void>
}) {
  if (layout === "bubble") {
    return (
      <MessageView
        message={message}
        onApproval={onApproval}
        delegateActions={delegateActions}
        onSendMessage={onSendMessage}
      />
    )
  }

  const text = message.parts
    .filter((p) => p.type === "text")
    .map((p) => (p.type === "text" ? p.text : ""))
    .join("")
  const toolCount = message.parts.filter((p) => p.type === "tool").length
  const pendingApprovals = message.parts.filter(isPendingApprovalTool)

  if (layout === "compact") {
    return (
      <div
        className="flex flex-col gap-1 rounded-sm border-b border-border/35 px-3 py-1.5 text-xs leading-5"
        data-stream-item={layout}
        data-message-id={message.id}
      >
        <div className="flex min-w-0 items-start gap-2">
          <span
            className={cn(
              "w-12 shrink-0 font-mono text-caption",
              message.role === "user" ? "text-primary" : "text-muted-foreground"
            )}
          >
            {message.role === "user" ? "用户" : "Iris"}
          </span>
          <span className="min-w-0 flex-1 whitespace-pre-wrap text-foreground">{text}</span>
        </div>
        {pendingApprovals.map((pt) =>
          pt.type === "tool" ? (
            <ToolPartView key={pt.id} part={pt} onApproval={onApproval} delegateActions={delegateActions} />
          ) : null
        )}
        {(compactTools !== false && toolCount > 0) && (
          <span className="pl-14 text-caption text-muted-foreground">{toolCount} 次工具调用</span>
        )}
      </div>
    )
  }

  if (layout === "log") {
    return (
      <div
        className="flex flex-col border-b border-border/20 px-3 py-1 font-mono text-[12px] leading-5"
        data-stream-item={layout}
        data-message-id={message.id}
      >
        <div className="flex gap-2">
          <span className="shrink-0 text-muted-foreground">{String(index + 1).padStart(3, "0")}</span>
          <span className={cn("shrink-0", message.role === "user" ? "text-primary" : "text-emerald-500")}>
            [{message.role === "user" ? "USER" : "IRIS"}]
          </span>
          <span className="min-w-0 flex-1 whitespace-pre-wrap">{text}</span>
        </div>
        {pendingApprovals.map((pt) =>
          pt.type === "tool" ? (
            <ToolPartView key={pt.id} part={pt} onApproval={onApproval} delegateActions={delegateActions} />
          ) : null
        )}
      </div>
    )
  }

  // layout === "card"
  return (
    <div
      className="flex flex-col gap-2 rounded-md border border-border/60 bg-card/70 p-3 text-sm shadow-sm"
      data-stream-item={layout}
      data-message-id={message.id}
    >
      <div className="flex items-center justify-between gap-2 border-b border-border/40 pb-1.5 text-caption text-muted-foreground">
        <span className="font-medium text-foreground">{message.role === "user" ? "用户消息" : "Iris 回复"}</span>
        {showTimestampIndex && <span className="font-mono">#{index + 1}</span>}
      </div>
      <div className="flex flex-col gap-2">
        <MessageView
          message={message}
          onApproval={onApproval}
          delegateActions={delegateActions}
          onSendMessage={onSendMessage}
        />
      </div>
    </div>
  )
}

export function ChatConversation({
  messages,
  onApproval,
  delegateActions,
  compactContext,
  onSendMessage,
  streamView,
}: ChatConversationProps) {
  const reduceMotion = useReducedMotion()
  const layout = streamView?.layout ?? "bubble"
  const visibleMessages = applyStreamViewFilter(messages, streamView)

  if (!messages.length && !compactContext && !streamView?.emptyText) return null

  const headerNode = streamView?.headerText ? (
    <div
      className="sticky top-0 z-10 flex items-center justify-between border-b border-border/40 bg-background/90 px-3 py-1.5 text-xs font-medium text-muted-foreground backdrop-blur"
      data-stream-header
    >
      {streamView.headerText}
    </div>
  ) : null

  if (layout === "compact" || layout === "log") {
    return (
      <ConversationRoot
        initial={reduceMotion ? "instant" : "smooth"}
        resize={reduceMotion ? "instant" : "smooth"}
        className="iris-conversation min-h-0 flex-1 overflow-x-clip bg-transparent"
      >
        {headerNode}
        <ConversationContent
          scrollClassName="overflow-x-hidden overflow-y-auto"
          className={cn(layout === "compact" ? "gap-0.5 py-1" : "gap-0 py-1", "min-h-full w-full")}
        >
          {compactContext && (
            <CompactBlocksInStream agentRef={compactContext.agent_ref} contextId={compactContext.context_id} />
          )}
          {visibleMessages.map((message, idx) => (
            <MessageStreamItem
              key={message.id}
              message={message}
              index={idx}
              layout={layout}
              compactTools={streamView?.compactTools}
              showTimestampIndex={Boolean(streamView?.showTimestamps)}
              onApproval={onApproval}
              delegateActions={delegateActions}
              onSendMessage={onSendMessage}
            />
          ))}
          {!messages.length && streamView?.emptyText && (
            <div className="px-3 py-8 text-center text-xs text-muted-foreground">{streamView.emptyText}</div>
          )}
        </ConversationContent>
        <ConversationScrollButton aria-label="回到底部" />
      </ConversationRoot>
    )
  }

  return (
    <ConversationRoot initial={reduceMotion ? "instant" : "smooth"} resize={reduceMotion ? "instant" : "smooth"} className="iris-conversation min-h-0 flex-1 overflow-x-clip bg-transparent">
      {headerNode}
      <ConversationContent scrollClassName="overflow-x-hidden overflow-y-auto" className={cn("app-column-inner min-h-full gap-4 py-4", streamView?.compactTools && "gap-2")}>
        {compactContext && (
          <CompactBlocksInStream agentRef={compactContext.agent_ref} contextId={compactContext.context_id} />
        )}
        {visibleMessages.map((message, idx) => (
          layout === "card" ? (
            <MessageStreamItem
              key={message.id}
              message={message}
              index={idx}
              layout="card"
              showTimestampIndex={Boolean(streamView?.showTimestamps)}
              onApproval={onApproval}
              delegateActions={delegateActions}
              onSendMessage={onSendMessage}
            />
          ) : (
            <MessageView key={message.id} message={message} onApproval={onApproval} delegateActions={delegateActions} onSendMessage={onSendMessage} />
          )
        ))}
        {!messages.length && streamView?.emptyText && (
          <div className="py-8 text-center text-xs text-muted-foreground">{streamView.emptyText}</div>
        )}
      </ConversationContent>
      <ConversationScrollButton aria-label="回到底部" />
    </ConversationRoot>
  )
}

function CompactBlocksInStream({
  agentRef,
  contextId,
}: {
  agentRef: string
  contextId: string
}) {
  const [blocks, setBlocks] = useState<CompactBlockInfo[]>([])
  const [expanded, setExpanded] = useState<Record<string, boolean>>({})
  const [detail, setDetail] = useState<{
    block: CompactBlockInfo
    loading: boolean
    error: string | null
    summary?: string
    topic?: string
    messages: Array<{ id: string; role: string; text: string }>
  } | null>(null)

  useEffect(() => {
    let disposed = false
    setBlocks([])
    const load = async () => {
      try {
        const snap = await getContextSnapshot(agentRef, contextId)
        if (!disposed) setBlocks(snap.compact?.blocks ?? [])
      } catch {
        // 快照暂不可用时静默保留旧列表。
      }
    }
    void load()
    const timer = window.setInterval(() => void load(), 3000)
    return () => {
      disposed = true
      window.clearInterval(timer)
    }
  }, [agentRef, contextId])

  if (!blocks.length) return null

  const openDetail = async (block: CompactBlockInfo) => {
    setDetail({ block, loading: true, error: null, messages: [] })
    try {
      const d = await getContextBlock(agentRef, contextId, block.block_id)
      setDetail((prev) =>
        prev && prev.block.block_id === block.block_id
          ? {
              block,
              loading: false,
              error: null,
              summary: d.summary ?? block.summary,
              topic: d.topic ?? block.topic ?? undefined,
              messages: (d.messages ?? []).map((m) => ({
                id: m.id,
                role: m.role,
                text: (m.parts ?? [])
                  .filter((pt) => pt.type === "text")
                  .map((pt) => pt.text ?? "")
                  .join(""),
              })),
            }
          : prev
      )
    } catch (err) {
      setDetail((prev) =>
        prev && prev.block.block_id === block.block_id
          ? { block, loading: false, error: err instanceof Error ? err.message : "无法读取折叠段原文", messages: [] }
          : prev
      )
    }
  }

  return (
    <div className="mb-0.5 flex flex-col gap-1" data-compact-blocks-in-stream>
      {blocks.map((block) => {
        const open = Boolean(expanded[block.block_id])
        return (
          <div
            key={block.block_id}
            className="rounded-[4px] border border-border/45 bg-muted/20 px-2 py-1.5 text-xs leading-4"
          >
            <div className="flex min-w-0 items-center gap-2">
              <span className="shrink-0 rounded bg-primary/10 px-1.5 py-0.5 font-mono text-[11px] leading-4 text-primary">
                {block.tier}
              </span>
              <button
                type="button"
                className="min-w-0 flex-1 truncate text-left font-medium text-foreground hover:underline"
                onClick={() => setExpanded((prev) => ({ ...prev, [block.block_id]: !prev[block.block_id] }))}
              >
                {block.topic || "已折叠的任务段"}
              </button>
              <span className="shrink-0 text-caption text-muted-foreground">
                折叠约 {block.folded_chars.toLocaleString()} 字
              </span>
              <button
                type="button"
                className="shrink-0 text-caption text-muted-foreground hover:text-foreground"
                onClick={() => void openDetail(block)}
              >
                查看原文
              </button>
            </div>
            {open && block.summary && (
              <p className="mt-1.5 border-t border-border/40 pt-1.5 whitespace-pre-wrap text-muted-foreground">
                {block.summary}
              </p>
            )}
          </div>
        )
      })}
      <TaskBlockDetailDialog
        block={detail ? { ...detail.block, summary: detail.summary ?? detail.block.summary, topic: detail.topic ?? detail.block.topic } : null}
        error={detail?.error ?? null}
        loading={detail?.loading ?? false}
        messages={detail?.messages ?? []}
        onOpenChange={(next) => {
          if (!next) setDetail(null)
        }}
      />
    </div>
  )
}

function MessageView({
  message,
  onApproval,
  delegateActions,
  onSendMessage,
}: {
  message: UiMessage
  onApproval: (tool: ToolPart, decision: Decision) => Promise<void>
  delegateActions?: DelegateActions
  onSendMessage?: (text: string) => void | Promise<void>
}) {
  const { mode: uiMode } = useUiMode()
  const from = message.role
  const streaming = Boolean(message.streaming)

  if (from === "user") {
    const text = message.parts
      .map((part) => (part.type === "text" ? part.text : ""))
      .join("")
    return (
      <Message from="user">
        <MessageContent
          className="rounded-md whitespace-pre-wrap text-reading"
        >
          {text}
        </MessageContent>
      </Message>
    )
  }

  const text = message.parts
    .map((part) => (part.type === "text" ? part.text : ""))
    .join("")
  const hasContent = message.parts.length > 0 || Boolean(message.error)
  const assistantBlocks = buildAssistantBlocks(
    message.parts,
    streaming,
    onApproval,
    delegateActions,
    uiMode,
    onSendMessage
  )

  if (!hasContent && !streaming) return null

  return (
    <Message from="assistant" className="max-w-full">
      <MessageContent
        className="w-full gap-1.5 overflow-visible text-reading"
      >
        {assistantBlocks}

        {streaming && message.parts.length === 0 && !message.error && (
          <Shimmer className="text-xs" duration={1.6}>正在思考…</Shimmer>
        )}

        {message.error && (
          <div role="alert" className="iris-error">
            {message.error}
          </div>
        )}

        {!streaming && hasContent && text.trim().length > 0 && (
          <MessageActions className="mt-1 flex items-center gap-1 text-muted-foreground/70">
            <CopyAction text={text} />
          </MessageActions>
        )}
      </MessageContent>
    </Message>
  )
}

function ProcessSegmentView({
  items,
  live,
  onApproval,
  delegateActions,
}: {
  items: ProcessItem[]
  live: boolean
  onApproval: (tool: ToolPart, decision: Decision) => Promise<void>
  delegateActions?: DelegateActions
}) {
  const reduceMotion = useReducedMotion()
  const hasApproval = hasPendingApprovalIn(items)
  const [open, setOpen] = useState(live)
  const [prevLive, setPrevLive] = useState(live)
  const [instant, setInstant] = useState(true)
  if (prevLive !== live) {
    setPrevLive(live)
    setOpen(live)
    setInstant(true)
  }

  const isOpen = hasApproval || open
  const renderBlocks = segmentRenderBlocks(items)
  const reasoningBlocks = renderBlocks.filter((b) => b.kind === "reasoning")
  const toolBlocks = renderBlocks.filter((b) => b.kind !== "reasoning")
  // 思考已拆成独立折叠条，工具折叠条的摘要只统计工具次数，不再重复写「思考了 N 次」。
  const toolSummary = summarizeProcessSegment(toolBlocks.flatMap((block) => block.tools))

  return (
    <div className="process-segment flex w-full flex-col gap-1" data-live={live ? "true" : "false"} data-open={isOpen ? "true" : "false"}>
      {reasoningBlocks.map((block) => (
        <ProcessReasoningItem
          key={`reasoning-${block.itemIndex}`}
          text={block.item.text}
          streaming={live && block.itemIndex === items.length - 1}
        />
      ))}
      {toolBlocks.length > 0 && (
        <Collapsible
          className="w-full"
          open={isOpen}
          onOpenChange={(next) => {
            if (hasApproval) return
            setInstant(false)
            setOpen(next)
          }}
        >
          <CollapsibleTrigger
            type="button"
            disabled={hasApproval}
            className={PROCESS_TRIGGER_CLASS}
          >
            <ChevronDownIcon
              className={cn("size-3 shrink-0 transition-transform duration-200", isOpen ? "rotate-0" : "-rotate-90")}
              strokeWidth={1.6}
            />
            <span className="truncate leading-4">{toolSummary}</span>
            {live && <Shimmer className="ml-1 shrink-0 text-caption" duration={1.6}>进行中</Shimmer>}
          </CollapsibleTrigger>
          <SmoothDisclosure open={isOpen} instant={Boolean(instant || reduceMotion)}>
            <div className="mt-0.5 mb-0.5 flex flex-col gap-1">
              {toolBlocks.map((block, blockIndex) => (
                <LayoutGroup key={`tools-${blockIndex}`}>
                  <div
                    className="tool-tile-grid grid items-start gap-1.5"
                    style={{ gridTemplateColumns: "repeat(auto-fit, minmax(min(100%, 200px), 1fr))" }}
                  >
                    {block.tools.map((toolPart) => (
                      <ToolPartView key={toolPart.id} part={toolPart} onApproval={onApproval} delegateActions={delegateActions} inGrid />
                    ))}
                  </div>
                </LayoutGroup>
              ))}
            </div>
          </SmoothDisclosure>
        </Collapsible>
      )}
    </div>
  )
}

// 思考与工具折叠条共用的触发器几何：左侧 12px chevron + 6px 间距 + 12px/16px 文字，
// 统一 24px 行高、零水平内边距（同时避免 Button 默认 has-[>svg]:px-2.5 把文字右推 10px）。
const PROCESS_TRIGGER_CLASS = "process-toggle flex h-6 w-fit max-w-full min-w-0 items-center gap-1 rounded-[4px] px-0 py-0 text-left text-xs font-normal leading-4 text-muted-foreground outline-none transition-colors duration-150 hover:bg-transparent hover:text-foreground focus-visible:text-foreground disabled:cursor-default disabled:opacity-100"

function ProcessReasoningItem({ text, streaming }: { text: string; streaming: boolean }) {
  const reduceMotion = useReducedMotion()
  // 思考内容默认折叠；用户点击展开后保持用户选择，内容实时流式更新。
  const [open, setOpen] = useState(false)
  const [instant, setInstant] = useState(true)

  return (
    <Collapsible
      className="w-full"
      open={open}
      onOpenChange={(next) => {
        setInstant(false)
        setOpen(next)
      }}
    >
      <CollapsibleTrigger
        type="button"
        aria-expanded={open}
        className={PROCESS_TRIGGER_CLASS}
      >
        <ChevronDownIcon
          className={cn("size-3 shrink-0 transition-transform duration-200", open ? "rotate-0" : "-rotate-90")}
          strokeWidth={1.6}
        />
        {streaming ? (
          <Shimmer className="text-xs leading-4" duration={1.6}>正在思考…</Shimmer>
        ) : (
          <span className="leading-4">思考过程</span>
        )}
      </CollapsibleTrigger>
      <SmoothDisclosure open={open} instant={Boolean(instant || reduceMotion)}>
        {/* 引导竖线对齐 chevron 中心（x=6px），正文左缘对齐触发器文字左缘（6+1+11=18px），缩进层级清晰不跳动 */}
        <div className="mt-0.5 mb-1 ml-1.5 border-l border-border/60 pl-[11px]">
          <ReasoningContent
            forceMount
            className="max-h-[280px] overflow-x-hidden overflow-y-auto pr-2 pb-1 text-xs leading-relaxed text-muted-foreground"
          >
            {text}
          </ReasoningContent>
        </div>
      </SmoothDisclosure>
    </Collapsible>
  )
}

function ToolPartView({
  part,
  onApproval,
  delegateActions,
  inGrid = false,
}: {
  part: ToolPart
  onApproval: (tool: ToolPart, decision: Decision) => Promise<void>
  delegateActions?: DelegateActions
  inGrid?: boolean
}) {
  const reduceMotion = useReducedMotion()
  const running = isToolRunning(part.state)
  const pending = part.state === "approval-requested" && !part.approval?.decision
  // userPinned：用户手动点开看完整详情（跨满整行）；未手动点开时遵循紧凑偏好——
  // 运行中多列紧凑显示体现并行，完成后自动占满整行（tail -1）。
  const [userPinned, setUserPinned] = useState(false)
  const [prevRunning, setPrevRunning] = useState(running)
  const [submitting, setSubmitting] = useState<Decision | null>(null)
  // 运行状态翻转（开始运行或跑完）时清掉手动钉住，回到该状态的默认宽度并触发平滑过渡。
  if (prevRunning !== running) {
    setPrevRunning(running)
    setUserPinned(false)
  }

  const compact = !userPinned && running
  const spanFull = !running || userPinned
  const command = formatToolCommand(part)

  async function choose(decision: Decision) {
    if (submitting) return
    setSubmitting(decision)
    try {
      await onApproval(part, decision)
    } catch {
      // App 已提示失败，保留审批卡供重试。
    } finally {
      setSubmitting(null)
    }
  }

  const card = (
    <Tool
      active={part.state === "input-available"}
      open={userPinned}
      onOpenChange={setUserPinned}
      data-compact={compact ? "true" : "false"}
    >
      <ToolHeader
        args={command.args}
        command={command.bin}
        errorText={part.errorText}
        state={part.state}
        tag={command.tag}
        title={command.fullCommand}
      />

      {part.name === "delegate" && <DelegateActionRow part={part} actions={delegateActions} />}

      {/* 所有工具（含 browser_*）一律渲染工具卡：命令标题 + 参数回显 + 运行状态/结果摘要，不按工具名过滤 */}
      {!pending && (
        <div
          role="button"
          tabIndex={0}
          aria-expanded={userPinned}
          onClick={() => {
            if (window.getSelection()?.toString()) return
            setUserPinned((value) => !value)
          }}
          onKeyDown={(event) => {
            if (event.key !== "Enter" && event.key !== " ") return
            event.preventDefault()
            setUserPinned((value) => !value)
          }}
          title={userPinned ? "点击收起详情" : "点击展开查看完整内容"}
          className="cursor-pointer"
        >
          <ToolOutput expanded={false} toolPart={part} />
          <ToolInput input={part.input} toolName={part.name} />
        </div>
      )}
      <SmoothDisclosure open={userPinned} instant={Boolean(reduceMotion)}>
        <div className="border-t border-border/50">
          <ToolOutput expanded toolPart={part} />
          <ToolInput full input={part.input} toolName={part.name} />
        </div>
      </SmoothDisclosure>
      {pending && (
        <ApprovalGate
          part={part}
          submitting={submitting}
          onChoose={(decision) => void choose(decision)}
        />
      )}
    </Tool>
  )

  if (!inGrid) return card

  return (
    <motion.div
      layout={!reduceMotion}
      transition={GRID_LAYOUT_TRANSITION}
      className="min-w-0"
      style={{ gridColumn: spanFull ? "1 / -1" : undefined }}
    >
      {card}
    </motion.div>
  )
}

/**
 * 委派卡操作行：「新窗口打开」与「在此查看」。
 * - 已有 `context_id` 时直接打开/查看；
 * - 没有时由 `onOpenWindow`（App 或统一会话视图）轮询等待子会话建立，期间按钮显示「打开中…」
 *   并防重复提交；失败时在按钮下方给一行非阻塞小字并恢复可点。
 */
function DelegateActionRow({ part, actions }: { part: ToolPart; actions?: DelegateActions }) {
  const [opening, setOpening] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const { agentRef, contextId } = resolveDelegateTarget(part)
  const canOpenWindow = typeof actions?.onOpenWindow === "function"
  const canView = Boolean(contextId && actions?.onView)
  if (!canOpenWindow && !canView) return null

  async function handleOpenWindow() {
    if (opening || !actions?.onOpenWindow) return
    setOpening(true)
    setError(null)
    try {
      await actions.onOpenWindow(part)
    } catch (err) {
      setError(describeWindowOpenError(err))
    } finally {
      setOpening(false)
    }
  }

  return (
    <div className="delegate-actions flex flex-col gap-1 border-t border-border/50 px-2 py-1" data-delegate-actions="">
      <div className="flex flex-wrap items-center gap-1.5">
        {canOpenWindow && (
          <Button
            aria-busy={opening}
            className="h-6 gap-1 rounded-[4px] px-2 text-caption font-normal"
            disabled={opening}
            onClick={() => void handleOpenWindow()}
            size="xs"
            title="在独立桌面窗口打开这个子会话"
            type="button"
            variant="outline"
          >
            <ExternalLinkIcon className="size-3" strokeWidth={1.6} />
            {opening ? "打开中…" : "新窗口打开"}
          </Button>
        )}
        {canView && (
          <Button
            className="h-6 gap-1 rounded-[4px] px-2 text-caption font-normal"
            onClick={() => actions?.onView?.({ agentRef, contextId: contextId as string })}
            size="xs"
            title="在主窗口里临时查看这个子会话"
            type="button"
            variant="ghost"
          >
            <ArrowRightIcon className="size-3" strokeWidth={1.6} />
            在此查看
          </Button>
        )}
        {contextId && (
          <span
            className="ml-auto truncate font-mono text-caption text-muted-foreground"
            title={`子会话上下文：${contextId}`}
          >
            上下文 {shortContextId(contextId)}
          </span>
        )}
      </div>
      {error && (
        <span role="status" className="text-caption leading-4 text-destructive">
          {error}
        </span>
      )}
    </div>
  )
}

function ApprovalGate({
  part,
  submitting,
  onChoose,
}: {
  part: ToolPart
  submitting: Decision | null
  onChoose: (decision: Decision) => void
}) {
  const busy = submitting !== null
  return (
    <Confirmation
      approval={{ id: part.approval?.id ?? "pending" }}
      className="rounded-none border-x-0 border-b-0 border-t border-amber-500/15 bg-amber-500/[0.06] px-3 py-2.5"
      state="approval-requested"
    >
      <ConfirmationRequest>
        <div className="flex w-full flex-wrap items-center justify-between gap-x-2 gap-y-2">
          <ConfirmationTitle className="min-w-0 text-caption text-foreground/85">
            <span className="flex min-w-0 items-center gap-1.5">
              <ShieldAlertIcon className="size-3.5 shrink-0 text-amber-700 dark:text-amber-300" strokeWidth={1.5} />
              <span className="font-medium">允许在本机执行此操作？</span>
            </span>
          </ConfirmationTitle>
          <ConfirmationActions className="ml-auto gap-1.5 self-end">
            <ConfirmationAction
              disabled={busy}
              onClick={() => onChoose("once")}
              size="xs"
              variant="default"
            >
              <CheckIcon className="size-3" strokeWidth={1.6} />
              {submitting === "once" ? "提交中" : "允许一次"}
            </ConfirmationAction>
            <ConfirmationAction
              disabled={busy}
              onClick={() => onChoose("session")}
              size="xs"
              variant="outline"
            >
              {submitting === "session" ? "提交中" : "本会话允许"}
            </ConfirmationAction>
            <ConfirmationAction
              className="text-destructive hover:text-destructive"
              disabled={busy}
              onClick={() => onChoose("deny")}
              size="xs"
              variant="ghost"
            >
              {submitting === "deny" ? "提交中" : "拒绝"}
            </ConfirmationAction>
          </ConfirmationActions>
        </div>
      </ConfirmationRequest>
    </Confirmation>
  )
}

function CopyAction({ text }: { text: string }) {
  const [copied, setCopied] = useState(false)

  async function handleCopy() {
    try {
      await navigator.clipboard.writeText(text)
      setCopied(true)
      setTimeout(() => setCopied(false), 1500)
    } catch {
      setCopied(false)
    }
  }

  return (
    <MessageAction
      aria-label={copied ? "已复制" : "复制"}
      onClick={handleCopy}
      tooltip={copied ? "已复制" : "复制"}
      className="size-[22px] rounded-[4px] p-0 text-muted-foreground/70 transition-colors duration-150 hover:bg-muted/70 hover:text-foreground"
    >
      {copied ? (
        <CheckIcon size={13} className="size-[13px]" strokeWidth={1.6} />
      ) : (
        <CopyIcon size={13} className="size-[13px]" strokeWidth={1.5} />
      )}
    </MessageAction>
  )
}
