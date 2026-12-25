// 会话流：模型直接输出的正文永久展开；思考与工具组成「过程分段」，
// 仅在当前正在运行的过程分段临时展开流式呈现，分段结束（正文开始或回合完成）立刻折叠。

import {
  CheckIcon,
  ChevronDownIcon,
  CopyIcon,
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
import type { Decision, MessagePart, ToolPart, UiMessage } from "@/lib/types"
import { Button } from "@/components/ui/button"
import { Collapsible, CollapsibleTrigger } from "@/components/ui/collapsible"
import { SmoothDisclosure } from "@/components/ui/smooth-disclosure"
import { GenerativeOrFallback } from "@/components/generative-ui"
import { resolveGenerativeToolName } from "@/lib/generative-ui"
import {
  buildTurnSegments,
  hasPendingApprovalIn,
  isReasoningTempOpen,
  segmentRenderBlocks,
  isSegmentLive,
  rejoinSplitFencedCode,
  summarizeProcessSegment,
  type ProcessItem,
} from "@/lib/process-segments"
import { formatToolCommand, isToolRunning } from "@/lib/tool-terminal"
import { cn } from "@/lib/utils"
import { LayoutGroup, motion, useReducedMotion, type Transition } from "motion/react"
import { useState, type ReactNode } from "react"

// 布局过渡统一用纯 tween 缓出（非 spring），与 SmoothDisclosure 的 0.2s 曲线保持一致，平滑滑到位、无回弹。
const GRID_LAYOUT_TRANSITION: Transition = {
  type: "tween",
  duration: 0.2,
  ease: [0.2, 0, 0, 1],
}

/** 把 render_ui 生成式卡片拆成独立可见块，其余文本与过程工具照常走分段折叠规则。 */
function buildAssistantBlocks(
  parts: MessagePart[],
  streaming: boolean,
  onApproval: (tool: ToolPart, decision: Decision) => Promise<void>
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
          fallback={<ToolPartView part={part} onApproval={onApproval} />}
        />
      )
      continue
    }
    const segs = buildTurnSegments(group.items)
    for (const seg of segs) {
      if (seg.kind === "text") {
        blocks.push(
          <MessageResponse key={`text-${seq++}`} className="mb-0 text-reading">
            {seg.part.text}
          </MessageResponse>
        )
      } else {
        blocks.push(
          <ProcessSegmentView
            key={`proc-${seq++}`}
            items={seg.items}
            live={group.isTail && isSegmentLive(seg, segs, streaming)}
            onApproval={onApproval}
          />
        )
      }
    }
  }
  return blocks
}

export type ChatConversationProps = {
  messages: UiMessage[]
  onApproval: (tool: ToolPart, decision: Decision) => Promise<void>
}

export function ChatConversation({
  messages,
  onApproval,
}: ChatConversationProps) {
  const reduceMotion = useReducedMotion()

  if (!messages.length) return null

  return (
    <ConversationRoot initial={reduceMotion ? "instant" : "smooth"} resize={reduceMotion ? "instant" : "smooth"} className="iris-conversation min-h-0 flex-1 overflow-x-clip bg-transparent">
      <ConversationContent scrollClassName="overflow-x-hidden overflow-y-auto" className="app-column-inner min-h-full gap-7 py-8">
        {messages.map((message) => (
          <MessageView key={message.id} message={message} onApproval={onApproval} />
        ))}
      </ConversationContent>
      <ConversationScrollButton aria-label="回到底部" />
    </ConversationRoot>
  )
}

function MessageView({
  message,
  onApproval,
}: {
  message: UiMessage
  onApproval: (tool: ToolPart, decision: Decision) => Promise<void>
}) {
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
  const assistantBlocks = buildAssistantBlocks(message.parts, streaming, onApproval)

  if (!hasContent && !streaming) return null

  return (
    <Message from="assistant" className="max-w-full">
      <MessageContent
        className="w-full gap-2.5 overflow-visible text-xs leading-relaxed"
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
}: {
  items: ProcessItem[]
  live: boolean
  onApproval: (tool: ToolPart, decision: Decision) => Promise<void>
}) {
  const reduceMotion = useReducedMotion()
  const hasApproval = hasPendingApprovalIn(items)
  const [open, setOpen] = useState(live)
  const [prevLive, setPrevLive] = useState(live)
  // instant 初值为 true：初次挂载会话直接呈现正确折叠/展开态，不播入场过渡。
  const [instant, setInstant] = useState(true)
  // 渲染期同步：分段运行态翻转时直接跟随 live，并跳过过渡，避免与正文出现叠加抖高。
  if (prevLive !== live) {
    setPrevLive(live)
    setOpen(live)
    setInstant(true)
  }

  const isOpen = hasApproval || open
  const summary = summarizeProcessSegment(items)

  return (
    <div className="process-segment w-full" data-live={live ? "true" : "false"} data-open={isOpen ? "true" : "false"}>
      <Button
        type="button"
        variant="ghost"
        aria-expanded={isOpen}
        disabled={hasApproval}
        onClick={() => {
          setInstant(false)
          setOpen((value) => !value)
        }}
        className="group h-auto max-w-full justify-start gap-1.5 whitespace-normal rounded-none px-0 py-0.5 text-xs font-normal text-muted-foreground hover:bg-transparent hover:text-foreground disabled:opacity-100"
      >
        <span className="leading-4">{summary}</span>
        <ChevronDownIcon
          className={cn("size-3 shrink-0 transition-transform duration-200", isOpen ? "rotate-0" : "-rotate-90")}
          strokeWidth={1.5}
        />
        {live && <Shimmer className="ml-1 text-caption" duration={1.6}>进行中</Shimmer>}
      </Button>

      <SmoothDisclosure open={isOpen} instant={Boolean(instant || reduceMotion)}>
        <div className="mt-0.5 mb-1 flex flex-col gap-1.5">
          {segmentRenderBlocks(items).map((block, blockIndex) =>
            block.kind === "reasoning" ? (
              <ProcessReasoningItem
                key={`reasoning-${block.itemIndex}`}
                text={block.item.text}
                tempOpen={isReasoningTempOpen({
                  segmentLive: live,
                  isLastInSegment: block.itemIndex === items.length - 1,
                })}
              />
            ) : (
              <LayoutGroup key={`tools-${blockIndex}`}>
                <div
                  className="tool-tile-grid grid items-start gap-2"
                  style={{ gridTemplateColumns: "repeat(auto-fit, minmax(min(100%, 200px), 1fr))" }}
                >
                  {block.tools.map((toolPart) => (
                    <ToolPartView key={toolPart.id} part={toolPart} onApproval={onApproval} inGrid />
                  ))}
                </div>
              </LayoutGroup>
            )
          )}
        </div>
      </SmoothDisclosure>
    </div>
  )
}

function ProcessReasoningItem({ text, tempOpen }: { text: string; tempOpen: boolean }) {
  const reduceMotion = useReducedMotion()
  const [open, setOpen] = useState(tempOpen)
  const [prevTempOpen, setPrevTempOpen] = useState(tempOpen)
  const [instant, setInstant] = useState(true)
  // 自动跟随 tempOpen 时不播过渡；手动点击时在 onOpenChange 里恢复平滑过渡。
  if (prevTempOpen !== tempOpen) {
    setPrevTempOpen(tempOpen)
    setOpen(tempOpen)
    setInstant(true)
  }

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
        className="flex h-auto w-fit items-center gap-1 rounded-none px-0 py-0.5 text-xs font-normal leading-4 text-muted-foreground outline-none transition-colors duration-150 hover:text-foreground"
      >
        {tempOpen ? (
          <Shimmer className="text-xs" duration={1.6}>正在思考…</Shimmer>
        ) : (
          <span className="leading-4">思考过程</span>
        )}
        <ChevronDownIcon
          className={cn("size-3 shrink-0 transition-transform duration-200", open ? "rotate-0" : "-rotate-90")}
          strokeWidth={1.5}
        />
      </CollapsibleTrigger>
      <SmoothDisclosure open={open} instant={Boolean(instant || reduceMotion)}>
        <ReasoningContent
          forceMount
          className="mt-0 pt-0.5 pb-1 pl-3 text-xs leading-relaxed text-muted-foreground"
        >
          {text}
        </ReasoningContent>
      </SmoothDisclosure>
    </Collapsible>
  )
}

function ToolPartView({
  part,
  onApproval,
  inGrid = false,
}: {
  part: ToolPart
  onApproval: (tool: ToolPart, decision: Decision) => Promise<void>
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
